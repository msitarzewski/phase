// SPDX-License-Identifier: AGPL-3.0-or-later

//! LUCID M5 — local-or-DHT router.
//!
//! Per-request decision: do we serve this inference job locally, hand it
//! off to a peer over the Phase DHT, or refuse outright? The router glues
//! together the four pieces of LUCID's prior milestones:
//!
//! - [`phase_protocol::Worker`] (M2/M3): the local inference backend.
//! - [`crate::ModelRegistry`] (M6): "who on the DHT has this model loaded?".
//! - [`crate::PolicyEngine`] (M7): operator-controlled gating.
//! - `phase_net::Discovery` (substrate): libp2p transport for both the DHT
//!   and the peer-relay request/response protocol.
//!
//! ## Decision order
//!
//! 1. `local_only && !(local has model loaded)` → `Refused("local-only
//!    requested but model not loaded locally")`. The privacy posture flag
//!    is non-negotiable.
//! 2. Operator policy ([`PolicyEngine::should_serve`]) says pause →
//!    `Refused(PauseReason)`.
//! 3. Local worker has the model loaded → `Local`.
//! 4. Otherwise: authorized circle provider, or explicitly opted-in public
//!    text provider from the separate signed public catalog.
//! 5. No peers → `Refused("no peers serving model X")`.
//!
//! ## Compatibility and admission boundaries
//!
//! - **Live-first relay.** v2 forwards ordered worker events as they arrive.
//!   The bounded v1 batch path is used only when protocol negotiation proves
//!   the peer has not enabled v2 and no output has been exposed.
//! - **Multi-peer failover.** When the DHT returns more than one peer for
//!   a model, the first (registry-ranked) peer is the primary and the rest
//!   ride along on the [`RouteDecision`] as `fallback_peers`; `execute`
//!   walks them in order if the primary fails before output. Public routes
//!   never automatically retry or spot-check another stranger.
//! - **No fits-in-VRAM check before local dispatch.** Worker layer does
//!   its own admission control via `WorkerError::Capacity`. The router
//!   surfaces that as a 503 to the client.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_stream::stream;
use phase_identity::NodeIdentity;
use phase_net::{
    Discovery, JobRelayRequest, JobRelayResponse, JobRelayStreamControlKind, JobRelayStreamFrame,
    JobRelayStreamFrameKind, JobRelayStreamHandler, JobRelayStreamOpen, PeerId,
    JOB_RELAY_STREAM_MAX_OPEN_BYTES, JOB_RELAY_STREAM_SCHEMA_VERSION,
};
use phase_protocol::{
    CommitmentAccumulator, Completion, DynWorker, JobEvent, JobHandle, JobId, JobMetrics,
    JobResult, JobSpec, JobStream, ProgressUpdate, SignedManifest, SignedReceipt, WorkerError,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{oneshot, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout, timeout_at, Instant as TokioInstant};
use tracing::{debug, error, info, warn};

mod capabilities;
pub(crate) use capabilities::CapabilityPreflightError;
pub use capabilities::{make_capability_relay_handler, RemoteCapability};
pub mod queue;
pub(crate) mod tools;

use queue::{
    Admission, QueueCaller, QueueTicket, SlotPermit, SlotQueue, SlotQueueConfig, TicketUpdate,
    QUEUE_WAIT_TIMEOUT_REASON,
};

/// SEC-06: hard ceiling on the total prompt/message character length a relay
/// peer may submit, enforced in the authz/policy gate *before* dispatch. A
/// hostile peer can otherwise ship a multi-megabyte prompt to exhaust GPU
/// context memory even with `max_tokens` clamped. 256 KiB of text is far
/// beyond any legitimate chat turn while staying under the 256 KiB relay
/// request frame cap (SEC-06, discovery.rs).
const MAX_PROMPT_CHARS: usize = 256 * 1024;
const MAX_EMBEDDING_INPUTS: usize = 128;
const MAX_EMBEDDING_ENTRY_CHARS: usize = 64 * 1024;
const MAX_REMOTE_REPLAY_ENTRIES: usize = 65_536;
/// Serving-side whole-job bound for relayed work: queue wait (≤ 120 s),
/// prefill (≤ 180 s) and decode must all fit. Matches [`RELAY_TIMEOUT`].
const INBOUND_RELAY_JOB_TIMEOUT: Duration = Duration::from_secs(10 * 60);

use crate::consumer::ConsumerControl;
use crate::policy::{PauseReason, PolicyDecision, PolicyEngine};
use crate::public_guard::{EphemeralPublicTransport, PublicTransportLease};
use crate::registry::{
    normalize_model_alias, ModelCapabilities, ModelCid, ModelRegistry, PublicTextPlacement,
};
use crate::reputation::{
    AssessmentClass, EvidenceContext, EvidenceOutcome, EvidenceRuntime, SpotCheckEvidence,
    SPOT_CHECK_METHOD,
};
use crate::worker_llama::{ResidentModelKind, ResidentModels};

/// How long the requesting side will wait for a relay response. CBOR is
/// cheap; the real time is the serving peer's inference. Ten minutes covers
/// a full slot-queue wait (120 s), a long-context prefill (180 s) and a long
/// generation on a slow GPU before we give up. Stays inside the 15-minute
/// relay deadline and remote manifest TTL bounds.
pub const RELAY_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const EVIDENCE_PROTOCOL_LIVE: &str = "/phase/job-relay-stream/2.0.0";
const EVIDENCE_PROTOCOL_BATCH: &str = "/phase/job-relay/1.0.0";
const EVIDENCE_PROTOCOL_REDUNDANT: &str = "/phase/redundant-check/1.0.0";
const EVIDENCE_SOFTWARE_VERSION: &str = concat!("lucidd/", env!("CARGO_PKG_VERSION"));
const REDUNDANT_SAMPLE_DOMAIN: &[u8] = b"lucid-redundant-sample:v1\0";
const SPOT_CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SPOT_CHECK_TOKENS: u32 = 1_024;
const MAX_SPOT_CHECK_INPUT_BYTES: usize = 16 * 1_024;
const MAX_SPOT_CHECK_OUTPUT_BYTES: usize = 64 * 1_024;
const MAX_SPOT_CHECK_OUTPUT_CHUNKS: u64 = 4_096;

// ---------------------------------------------------------------------------
// Public API types
// ---------------------------------------------------------------------------

/// Trust tier is assigned by the local operator and authenticated transport,
/// never by a caller-supplied tier label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTier {
    Local,
    TrustedCircle,
    PublicPool,
}

/// Where this request will be served.
#[derive(Debug, Clone)]
pub enum RouteVia {
    /// Dispatch to the local worker.
    Local,
    /// Dispatch to the local coordinator offloading layers to Tier-1
    /// trusted-circle RPC peers (`--llama-rpc-servers`).
    TrustedCircleSharded,
    /// Relay to a Trusted Circle peer over `/phase/job-relay/1.0.0`.
    Peer { peer_id: PeerId },
    /// Relay to an explicitly opted-in Public Pool peer (whole-model text-only,
    /// zero multi-stranger failover, immutably bound to the PublicPool tier).
    PublicPool { peer_id: PeerId },
    /// Refuse — the reason is human-readable for the HTTP layer.
    Refused { reason: String },
}

/// Outcome of a routing decision.
#[derive(Debug, Clone)]
pub struct RouteDecision {
    pub via: RouteVia,
    pub model_id: String,
    /// Additional peers (ranked, primary first excluded) to fail over to
    /// if the primary peer relay fails. Empty for Local / Refused / single-peer.
    pub fallback_peers: Vec<PeerId>,
    /// Human-readable account of policy, evidence ordering, and cold-start
    /// opportunity. This is explanatory only, never a correctness claim.
    pub explanation: String,
    /// `X-Lucid-Local-Only`: carried to the dispatch, where the local
    /// worker enforces it against the instance that actually serves (a
    /// slice plan may change between routing and execution).
    pub local_only: bool,
}

/// Operator-owned limits for automatic and explicit redundant verification.
/// Disabled by default; at most one two-peer check may run concurrently per
/// router, and sampling is keyed by the local identity to resist requester
/// grinding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RedundantVerificationConfig {
    pub enabled: bool,
    pub sample_cap_permille: u16,
}

/// Caller assertion that a job has explicitly been judged deterministic for
/// commitment comparison. This is an operator/integration API, not a field
/// accepted from an untrusted inference request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeterministicVerificationEligibility {
    _private: (),
}

impl DeterministicVerificationEligibility {
    pub const fn operator_approved() -> Self {
        Self { _private: () }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedundantCheckResult {
    SkippedDisabled,
    SkippedSampling,
    SkippedBusy,
    Agreement {
        commitment: [u8; 32],
    },
    Disagreement {
        primary_commitment: [u8; 32],
        duplicate_commitment: [u8; 32],
    },
    Incomparable,
}

type RoutedExecution = (JobHandle, JobStream, ReceiptVerification);
pub(crate) type SpotCheckResult = oneshot::Receiver<RedundantCheckResult>;

#[derive(Clone, Copy)]
struct SpotCheckPair {
    primary: PeerId,
    validator: PeerId,
}

#[derive(Clone, Copy)]
struct SpotCheckOutput {
    commitment: [u8; 32],
    text_digest: [u8; 32],
}

struct SpotCheckComparison {
    primary: SpotCheckOutput,
    validator: SpotCheckOutput,
    capability_digest: [u8; 32],
}

/// SEC-05: receipt verification status for a dispatched job, surfaced to the
/// HTTP layer so it can set `X-Lucid-Receipt-Verified`.
///
/// The local path is `Local` (the worker is us — no peer receipt to bind).
/// The peer path is `Verified` when the worker's `SignedReceipt` passed every
/// check (signature, job_id bind, worker-pubkey→PeerId bind, commitment
/// replay), `Failed` when a check did not hold (the terminal API state is
/// failed rather than claiming verified success), or `Unverifiable` when a
/// permitted legacy v1 peer shipped no receipt at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptVerification {
    /// Served locally — no peer receipt to verify.
    Local,
    /// Peer receipt verified and bound to the dispatched job + peer.
    Verified,
    /// Peer receipt present but a check failed (signature/bind/commitment).
    Failed,
    /// Peer returned no receipt (pre-SEC-05 serving node).
    Unverifiable,
    /// Live peer stream is still in progress; verification happens only when
    /// the terminal receipt arrives and is bound to the delivered chunks.
    Pending,
}

impl ReceiptVerification {
    /// Value for the `X-Lucid-Receipt-Verified` header, or `None` to omit
    /// (the local path doesn't carry a peer-receipt assertion).
    pub fn header_value(&self) -> Option<&'static str> {
        match self {
            ReceiptVerification::Local => None,
            ReceiptVerification::Verified => Some("true"),
            ReceiptVerification::Failed => Some("false"),
            ReceiptVerification::Unverifiable => Some("unverifiable"),
            ReceiptVerification::Pending => Some("pending"),
        }
    }
}

/// Prefix of every `X-Lucid-Local-Only` refusal.
pub(crate) const LOCAL_ONLY_REFUSAL_PREFIX: &str = "local-only requested but";

/// The refusal for a local-only request whose model would run (partly) on
/// trusted-circle RPC helpers.
pub(crate) fn local_only_offload_refusal(model_id: &str) -> String {
    format!(
        "{LOCAL_ONLY_REFUSAL_PREFIX} model '{model_id}' runs on trusted-circle RPC layer offload"
    )
}

tokio::task_local! {
    /// Set for the duration of a local dispatch whose request asked for
    /// `X-Lucid-Local-Only`. The job spec has no field for it, so it rides
    /// along with the dispatch future, queued or not.
    static LOCAL_ONLY_DISPATCH: bool;
    static PUBLIC_POOL_DISPATCH: bool;
    /// Set while a request that chose the Public Pool by model name is sent.
    static NAMED_PUBLIC_DISPATCH: bool;
}

/// Send a request, noting whether it chose the Public Pool by model name. That
/// needs the switch for other apps, which is read again just before the prompt
/// leaves: checking a new provider can take seconds, and the user may turn the
/// switch off meanwhile.
pub(crate) async fn dispatch_named_public<F, Fut>(by_name: bool, dispatch: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    NAMED_PUBLIC_DISPATCH
        .scope(by_name, async move { dispatch().await })
        .await
}

/// Run a local dispatch with its `X-Lucid-Local-Only` posture visible to
/// the worker ([`local_only_dispatch`]). The dispatch future is also
/// created inside the scope, so a worker that reads the posture when called
/// (not only when polled) sees it too.
pub(crate) async fn dispatch_with_local_only<F, Fut>(local_only: bool, dispatch: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    LOCAL_ONLY_DISPATCH
        .scope(local_only, async move { dispatch().await })
        .await
}

/// Whether the dispatch being executed asked for `X-Lucid-Local-Only`
/// (`false` outside a router dispatch, e.g. an inbound relay job).
pub(crate) fn local_only_dispatch() -> bool {
    LOCAL_ONLY_DISPATCH
        .try_with(|local_only| *local_only)
        .unwrap_or(false)
}

/// Public jobs are whole-model text requests; only coordinator-owned enrolled
/// helper placement may be separately opted in by the provider.
pub(crate) fn is_public_text_job(job: &JobSpec) -> bool {
    matches!(job, JobSpec::Inference(spec)
        if !spec.uses_tools()
            && spec.resume_from.is_none()
            && spec.messages.iter().all(|message| message.images.is_empty()))
}

pub(crate) fn public_pool_dispatch() -> bool {
    PUBLIC_POOL_DISPATCH
        .try_with(|public| *public)
        .unwrap_or(false)
}

pub(crate) async fn dispatch_with_public_pool<F, Fut>(public: bool, dispatch: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    PUBLIC_POOL_DISPATCH
        .scope(public, dispatch_with_local_only(public, dispatch))
        .await
}

/// A worker error that is really a refusal (slice quorum not met, or a
/// local-only request that would reach helpers) is reported as one, so HTTP
/// answers `503` (with `Retry-After` for quorum) rather than a failure.
fn worker_dispatch_error(error: WorkerError) -> RouterError {
    match error {
        WorkerError::Other(reason)
            if reason.starts_with(crate::cluster::quorum::QUORUM_REFUSAL_PREFIX)
                || reason.starts_with(LOCAL_ONLY_REFUSAL_PREFIX) =>
        {
            RouterError::Refused { reason }
        }
        other => RouterError::Worker(other),
    }
}

/// Dispatch failures that mean "no capacity right now", not "broken":
/// a full local queue, a worker at capacity, or a peer refusing busy.
pub(crate) fn is_busy_dispatch_error(error: &RouterError) -> bool {
    match error {
        RouterError::Worker(WorkerError::Capacity) => true,
        RouterError::Relay(reason) => reason.strip_prefix("peer refused: ").is_some_and(|rest| {
            rest == "busy"
                || rest.starts_with("busy:")
                || rest.starts_with("busy ")
                || rest.starts_with("busy,")
        }),
        _ => false,
    }
}

/// Relay failures that a peer that answered reported back
/// (`peer refused: ...`: a policy or authorization refusal, or a failure the
/// peer hit while serving), not transport or local failures. A busy refusal
/// is a retry signal and ranks separately. Ranked above transport failures
/// during failover so an offline peer cannot hide them.
fn is_peer_refusal(error: &RouterError) -> bool {
    matches!(error, RouterError::Relay(reason) if reason.starts_with("peer refused: "))
        && !is_busy_dispatch_error(error)
}

/// Pick the error to surface after every peer attempt failed before any
/// output. Rank: busy (the caller retries on `503`), then any refusal from a
/// peer that answered, then any other failure. Among equals the first
/// attempt's error is kept.
///
/// When this node itself refused to dispatch to the first peer (for example
/// its trust tier changed after routing), that local refusal ranks with the
/// peer refusals, so a later peer's refusal does not replace it.
fn select_failover_error(errors: Vec<RouterError>) -> RouterError {
    errors
        .into_iter()
        .enumerate()
        .min_by_key(|(index, error)| {
            let first_attempt_local_refusal =
                *index == 0 && matches!(error, RouterError::Refused { .. });
            if is_busy_dispatch_error(error) {
                0u8
            } else if is_peer_refusal(error) || first_attempt_local_refusal {
                1
            } else {
                2
            }
        })
        .map(|(_, error)| error)
        .expect("first error present")
}

/// Maximum characters kept for one attempt summary in the aggregated
/// failover log line.
const FAILOVER_LOG_REASON_MAX_CHARS: usize = 120;

/// One attempt's error reduced to a log-safe, bounded summary. A remote peer
/// controls the `Rejected` reason text, so the failover log lines never
/// print that text raw: every peer refusal becomes a fixed label (`busy` or
/// `peer refused`), and any other error text has control characters removed,
/// whitespace collapsed, and length capped. (The HTTP handlers still log the
/// one surfaced error as they did before.)
fn failover_log_summary(error: &RouterError) -> String {
    if is_busy_dispatch_error(error) {
        return "busy".to_string();
    }
    if is_peer_refusal(error) {
        return "peer refused".to_string();
    }
    let cleaned: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= FAILOVER_LOG_REASON_MAX_CHARS {
        collapsed
    } else {
        let mut bounded: String = collapsed
            .chars()
            .take(FAILOVER_LOG_REASON_MAX_CHARS)
            .collect();
        bounded.push('…');
        bounded
    }
}

impl RouteDecision {
    /// Short label suitable for the `X-Lucid-Routed-Via` response header.
    /// Returns `None` on `Refused` — the HTTP layer omits the header in
    /// that case.
    pub fn header_value(&self) -> Option<String> {
        match &self.via {
            RouteVia::Local => Some("local".to_string()),
            RouteVia::TrustedCircleSharded => Some(
                crate::shard_plan::ShardTrustTier::TrustedCircle
                    .trust_label()
                    .to_string(),
            ),
            RouteVia::Peer { peer_id } => {
                let s = peer_id.to_string();
                let short: String = s
                    .chars()
                    .rev()
                    .take(8)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                Some(format!("peer:{short}"))
            }
            RouteVia::PublicPool { .. } => Some("public-pool".to_string()),
            RouteVia::Refused { .. } => None,
        }
    }
}

/// Errors `execute` can return.
#[derive(Debug, Error)]
pub enum RouterError {
    #[error("router refused: {reason}")]
    Refused { reason: String },
    #[error("local worker error: {0}")]
    Worker(#[from] WorkerError),
    #[error("peer relay error: {0}")]
    Relay(String),
    #[error("router has no local worker")]
    NoLocalWorker,
    /// The signed job is larger than a peer relay accepts. Remote peers
    /// keep the 256 KiB relay bound; long contexts must run locally.
    #[error("request too large for a peer relay: {bytes} bytes > {limit}-byte limit")]
    RequestTooLarge { bytes: usize, limit: usize },
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Passive client-observed inference speed for one `(PeerId, ModelCid)`.
/// Never populated from provider self-reports; updated only after a verified
/// receipt completes.
#[derive(Debug, Clone, Copy)]
struct PeerPerfSample {
    ttft_ms: u64,
    /// Smoothed tokens/sec multiplied by 10 (e.g., 425 = 42.5 tok/s).
    tok_per_s_x10: u64,
    updated_at: std::time::Instant,
}

const MAX_TRACKED_PEER_PERF: usize = 512;
const MAX_TRACKED_PUBLIC_TURNS: usize = 4096;
const PUBLIC_TURN_TTL: Duration = Duration::from_secs(10 * 60);
const PEER_PERF_TTL: Duration = Duration::from_secs(15 * 60);

/// Aggregate, PII-free public community pool telemetry (no PeerIds or IPs).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PublicPoolNetworkStats {
    pub providers_online: usize,
    pub models_available: usize,
    pub pooled_gpu_bytes: u64,
    pub median_rtt_ms: Option<u64>,
    pub avg_tok_per_s: Option<f64>,
}

fn reachability_path_rank(path: phase_net::ReachabilityPath) -> u8 {
    match path {
        phase_net::ReachabilityPath::Direct => 3,
        phase_net::ReachabilityPath::Dcutr => 2,
        phase_net::ReachabilityPath::Relayed => 1,
        phase_net::ReachabilityPath::Unknown => 0,
    }
}

fn candidate_tier_rank(class: AssessmentClass) -> u8 {
    match class {
        AssessmentClass::Blocked => 0,
        AssessmentClass::Quarantined => 1,
        AssessmentClass::Probation => 2,
        AssessmentClass::ColdStart | AssessmentClass::Observed => 3,
        AssessmentClass::Pinned => 4,
    }
}

/// Pure, total-order sort key for candidate ranking (smaller sorts first).
/// Guarantees strict weak ordering so `sort_by_cached_key` can never cycle or panic:
/// 1. Integrity class tier (Pinned > ColdStart/Observed > Probation)
/// 2. Not in refusal backoff
/// 3. 10-point integrity score band (reputation always outranks load/speed)
/// 4. Least in-flight load within the same integrity band
/// 5. Best connection path (Direct > DCUtR > Relayed > Unknown)
/// 6. 50 ms ping RTT tier (lower latency elevated; unknown sorts after measured)
/// 7. Client-observed throughput (tok/s) and TTFT within the same ping tier
/// 8. Exact ping RTT, then exact integrity scores and canonical PeerId text.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct CandidateRankKey {
    tier: std::cmp::Reverse<u8>,
    in_refusal_backoff: bool,
    score_band: std::cmp::Reverse<i32>,
    in_flight: usize,
    path_rank: std::cmp::Reverse<u8>,
    rtt_band: u64,
    tok_per_s_x10: std::cmp::Reverse<u64>,
    ttft_ms: u64,
    rtt_ms: u64,
    ranking_score: std::cmp::Reverse<i32>,
    raw_score: std::cmp::Reverse<i16>,
    confidence_permille: std::cmp::Reverse<u16>,
    peer_id: String,
}

fn candidate_rank_key(
    assessment: &crate::reputation::PeerAssessment,
    in_flight: usize,
    transport: Option<&phase_net::PeerTransportMetrics>,
    perf: Option<&PeerPerfSample>,
) -> CandidateRankKey {
    let path_rank = transport
        .map(|m| reachability_path_rank(m.path))
        .unwrap_or(0);
    let rtt_ms = transport.and_then(|m| m.rtt_ms);
    let rtt_band = rtt_ms.map(|r| r / 50).unwrap_or(u64::MAX);
    let tok_per_s_x10 = perf.map(|p| p.tok_per_s_x10).unwrap_or(0);
    let ttft_ms = perf.map(|p| p.ttft_ms).unwrap_or(u64::MAX);
    let ranking_score = assessment.ranking_score();
    CandidateRankKey {
        tier: std::cmp::Reverse(candidate_tier_rank(assessment.class)),
        in_refusal_backoff: assessment.refusal_backoff_until_unix_ms.is_some(),
        score_band: std::cmp::Reverse(ranking_score.div_euclid(10)),
        in_flight,
        path_rank: std::cmp::Reverse(path_rank),
        rtt_band,
        tok_per_s_x10: std::cmp::Reverse(tok_per_s_x10),
        ttft_ms,
        rtt_ms: rtt_ms.unwrap_or(u64::MAX),
        ranking_score: std::cmp::Reverse(ranking_score),
        raw_score: std::cmp::Reverse(assessment.score),
        confidence_permille: std::cmp::Reverse(assessment.confidence_permille),
        peer_id: assessment.peer_id.clone(),
    }
}

/// Per-request router. Cheap to clone — every field is `Arc`/handle-shaped.
#[derive(Clone)]
pub struct Router {
    local_worker: Option<Arc<dyn DynWorker>>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    identity: NodeIdentity,
    phase_net: Arc<Discovery>,
    evidence: Option<Arc<EvidenceRuntime>>,
    consumer: Option<Arc<ConsumerControl>>,
    allow_open_peers: bool,
    public_config: Option<Arc<crate::node_config::NodeConfigStore>>,
    public_transport: Option<Arc<EphemeralPublicTransport>>,
    local_worker_uses_rpc_offload: bool,
    resident_models: ResidentModels,
    redundant_config: RedundantVerificationConfig,
    redundant_gate: Arc<Semaphore>,
    /// Live count of active remote jobs dispatched to each peer, used to spread
    /// concurrent requests across equally-ranked healthy peers.
    in_flight_by_peer: Arc<std::sync::Mutex<std::collections::HashMap<PeerId, usize>>>,
    /// Passive client-observed TTFT & tok/s EWMA per `(PeerId, ModelCid)`.
    peer_perf: Arc<std::sync::Mutex<std::collections::HashMap<(PeerId, ModelCid), PeerPerfSample>>>,
    /// Public Pool provider that took each web chat turn, by the gateway's
    /// random turn ID.
    public_turns:
        Arc<std::sync::Mutex<std::collections::HashMap<String, (PeerId, std::time::Instant)>>>,
    /// Execution slots shared with the inbound relay handlers. `None` keeps
    /// direct, unqueued local dispatch (library embedders, unit tests).
    slot_queue: Option<Arc<SlotQueue>>,
    /// Slice-quorum plans, when this coordinator splits models across
    /// trusted-circle helpers automatically.
    cluster_quorum: Option<crate::cluster::quorum::QuorumHandle>,
    /// Budgeted canary qualifier for public-pool providers before sending
    /// real user chats to an untested stranger.
    canary_qualifier: Option<Arc<crate::public_guard::CanaryQualifier>>,
}

pub(crate) const VISION_BACKEND_REFUSAL_PREFIX: &str =
    "image inputs are not supported by any eligible vision model";

pub(crate) fn vision_backend_refusal(model_id: &str) -> String {
    format!("{VISION_BACKEND_REFUSAL_PREFIX} for model '{model_id}'")
}

pub(crate) fn is_vision_backend_refusal(reason: &str) -> bool {
    reason.starts_with(VISION_BACKEND_REFUSAL_PREFIX)
}

pub(crate) struct ReadyChatModel {
    pub caps: ModelCapabilities,
    pub decision: RouteDecision,
}

pub(crate) fn is_virtual_chat_alias(model: &str) -> bool {
    normalize_model_alias(model)
        .is_ok_and(|alias| matches!(without_latest(&alias), "auto" | "lucid"))
}

fn without_latest(alias: &str) -> &str {
    alias.strip_suffix(":latest").unwrap_or(alias)
}

fn chat_model_rank(caps: &ModelCapabilities) -> (bool, Reverse<u32>, &str, [u8; 32]) {
    (
        !tools::backend_supports_tool_calling(&caps.backend),
        Reverse(caps.context_length),
        &caps.model_id,
        caps.model_cid.0,
    )
}

struct InFlightPeerGuard {
    peer_id: PeerId,
    counts: Arc<std::sync::Mutex<std::collections::HashMap<PeerId, usize>>>,
}

pub(crate) fn find_local_model_by_alias<'a>(
    models: &'a [ModelCapabilities],
    alias: &str,
) -> Option<&'a ModelCapabilities> {
    models
        .iter()
        .find(|caps| caps.model_id == alias)
        .or_else(|| {
            if let Some(bare) = alias.strip_suffix(":latest") {
                models.iter().find(|caps| caps.model_id == bare)
            } else if !alias.contains(':') {
                models
                    .iter()
                    .find(|caps| caps.model_id.strip_suffix(":latest") == Some(alias))
            } else {
                None
            }
        })
}

impl Drop for InFlightPeerGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.counts.lock() {
            if let Some(entry) = map.get_mut(&self.peer_id) {
                *entry = entry.saturating_sub(1);
                if *entry == 0 {
                    map.remove(&self.peer_id);
                }
            }
        }
    }
}

const PUBLIC_TRANSPORT_UNAVAILABLE: &str = "public pool ephemeral transport is unavailable";

fn public_transport_unavailable() -> RouterError {
    RouterError::Refused {
        reason: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
    }
}

/// Preserve the job identifier and expiry when replacing a locally signed
/// envelope at the dispatch boundary. Never refresh an expired manifest or
/// turn an invalid signature into a valid one.
fn bind_public_manifest(
    job: SignedManifest<JobSpec>,
    identity: &NodeIdentity,
) -> Result<SignedManifest<JobSpec>, RouterError> {
    job.verify_for_remote_execution()
        .map_err(|_| RouterError::Refused {
            reason: "invalid public job manifest".into(),
        })?;
    if job.signer_pubkey == hex::encode(identity.verifying_key().to_bytes()) {
        return Ok(job);
    }
    let mut builder = phase_manifest::ManifestBuilder::new(job.payload)
        .schema_version(job.schema_version)
        .created_at(job.created_at);
    if let Some(expires_at) = job.expires_at {
        builder = builder.expires_at(expires_at);
    }
    builder
        .sign_with(identity)
        .map_err(|e| RouterError::Relay(format!("sign public job: {e}")))
}

impl Router {
    /// Build a router.
    ///
    /// `local_worker = None` puts the daemon in **consume-only mode** —
    /// every request is routed to a peer (or refused). This is the
    /// `--no-local-worker` CLI path: a node with no GPU still wants to be
    /// a useful client.
    pub fn new(
        local_worker: Option<Arc<dyn DynWorker>>,
        registry: Arc<ModelRegistry>,
        policy: Arc<PolicyEngine>,
        identity: NodeIdentity,
        phase_net: Arc<Discovery>,
    ) -> Self {
        Self {
            local_worker,
            registry,
            policy,
            identity,
            phase_net,
            evidence: None,
            consumer: None,
            allow_open_peers: false,
            public_config: None,
            public_transport: None,
            local_worker_uses_rpc_offload: false,
            resident_models: ResidentModels::none(),
            redundant_config: RedundantVerificationConfig::default(),
            redundant_gate: Arc::new(Semaphore::new(1)),
            in_flight_by_peer: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            peer_perf: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            public_turns: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            slot_queue: None,
            cluster_quorum: None,
            canary_qualifier: None,
        }
    }

    /// Route local models by their slice-quorum plan: a ready plan that uses
    /// no helper is plain local (and satisfies local-only), one that uses
    /// helpers is trusted-circle-sharded, and a model whose quorum is not
    /// ready is refused with a `cluster quorum not met` reason.
    pub fn with_cluster_quorum(mut self, quorum: crate::cluster::quorum::QuorumHandle) -> Self {
        self.cluster_quorum = Some(quorum);
        self
    }

    /// The slice-quorum plans, when attached.
    pub fn cluster_quorum(&self) -> Option<&crate::cluster::quorum::QuorumHandle> {
        self.cluster_quorum.as_ref()
    }

    /// Queue local dispatch on the execution slots shared with the inbound
    /// relay handlers (see [`make_inbound_relay_handlers_with_queue`]), so
    /// local and remote work never double-book the worker.
    pub fn with_slot_queue(mut self, queue: Arc<SlotQueue>) -> Self {
        self.slot_queue = Some(queue);
        self
    }

    /// The shared execution-slot queue, when one is attached.
    pub fn slot_queue(&self) -> Option<&Arc<SlotQueue>> {
        self.slot_queue.as_ref()
    }

    /// Attach live enrollment grants and the operator's open-network opt-in.
    pub fn with_remote_access(
        mut self,
        consumer: Option<Arc<ConsumerControl>>,
        allow_open_peers: bool,
    ) -> Self {
        self.consumer = consumer;
        self.allow_open_peers = allow_open_peers;
        self
    }

    /// Attach live independent public-pool consent; the legacy open-peer
    /// development option is not a public-pool permission.
    pub fn with_public_config(mut self, config: Arc<crate::node_config::NodeConfigStore>) -> Self {
        self.public_config = Some(config);
        self
    }

    /// Attach the dedicated public consumer transport. Absence is deliberately
    /// fail-closed, including for library callers constructing a Router.
    pub fn with_public_transport(mut self, transport: Arc<EphemeralPublicTransport>) -> Self {
        self.public_transport = Some(transport);
        self
    }

    pub(crate) fn public_transport(&self) -> Option<&Arc<EphemeralPublicTransport>> {
        self.public_transport.as_ref()
    }

    fn public_transport_controller(&self) -> Result<&EphemeralPublicTransport, RouterError> {
        if !self.public_consuming() {
            return Err(RouterError::Refused {
                reason: "public community pool consumption is disabled".into(),
            });
        }
        self.public_transport
            .as_deref()
            .ok_or_else(public_transport_unavailable)
    }

    async fn acquire_public_transport(&self) -> Result<PublicTransportLease, RouterError> {
        self.public_transport_controller()?
            .acquire()
            .await
            .map_err(|_| public_transport_unavailable())
    }

    /// Catalog probes and preflight are metadata work, not user sessions.
    /// They still sign and send on the selected ephemeral identity only.
    async fn acquire_public_background_transport(
        &self,
    ) -> Result<PublicTransportLease, RouterError> {
        self.public_transport_controller()?
            .acquire_background()
            .await
            .map_err(|_| public_transport_unavailable())
    }

    async fn public_transport_active(&self) -> bool {
        if let Some(transport) = &self.public_transport {
            self.public_consuming() && transport.active().await
        } else {
            false
        }
    }

    async fn public_transport_metrics(&self) -> HashMap<PeerId, phase_net::PeerTransportMetrics> {
        if let Some(transport) = &self.public_transport {
            if let Some(discovery) = transport.discovery().await {
                return discovery.peer_transport_metrics();
            }
        }
        HashMap::new()
    }

    /// Use the selected route's signing identity before creating any HTTP
    /// job envelope; dispatch rechecks this identity at the wire boundary.
    pub(crate) async fn sign_for_route(
        &self,
        decision: &RouteDecision,
        builder: phase_manifest::ManifestBuilder<JobSpec>,
        local_identity: &NodeIdentity,
    ) -> Result<SignedManifest<JobSpec>, RouterError> {
        if matches!(decision.via, RouteVia::PublicPool { .. }) {
            let transport = self.acquire_public_transport().await?;
            return builder
                .sign_with(&transport.identity)
                .map_err(|e| RouterError::Relay(format!("sign public job: {e}")));
        }
        builder
            .sign_with(local_identity)
            .map_err(|e| RouterError::Relay(format!("sign job: {e}")))
    }

    /// Attach a budgeted canary qualifier so new public-pool providers pass
    /// a deterministic probe before receiving real user prompts.
    pub fn with_canary_qualifier(
        mut self,
        qualifier: Arc<crate::public_guard::CanaryQualifier>,
    ) -> Self {
        self.canary_qualifier = Some(qualifier);
        self
    }

    /// Classify a [`RouteDecision`] into the separated [`RouteClass`] for
    /// `X-Lucid-Route` response provenance. Bound immutably to the selected
    /// [`RouteVia`] variant so concurrent peer-tier changes cannot create a
    /// mismatch between executed tier and reported provenance.
    pub fn route_class_for_decision(
        &self,
        decision: &RouteDecision,
    ) -> crate::public_guard::RouteClass {
        match &decision.via {
            RouteVia::Local => crate::public_guard::RouteClass::Local,
            RouteVia::TrustedCircleSharded => crate::public_guard::RouteClass::TrustedCircleSharded,
            RouteVia::PublicPool { .. } => crate::public_guard::RouteClass::PublicPool,
            RouteVia::Peer { .. } => crate::public_guard::RouteClass::TrustedCircle,
            RouteVia::Refused { .. } => crate::public_guard::RouteClass::Unknown,
        }
    }

    fn public_turn_provider(&self, turn: &str) -> Option<PeerId> {
        let turns = self
            .public_turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        turns
            .get(turn)
            .filter(|(_, at)| at.elapsed() <= PUBLIC_TURN_TTL)
            .map(|(peer_id, _)| *peer_id)
    }

    /// The provider that takes `turn`: `peer_id`, unless another request of the
    /// turn was first. `None` when too many turns are live to remember one more;
    /// a live turn is never forgotten, or its next request could reach a second
    /// stranger.
    fn bind_public_turn(&self, turn: &str, peer_id: PeerId) -> Option<PeerId> {
        let mut turns = self
            .public_turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        turns.retain(|_, (_, at)| at.elapsed() <= PUBLIC_TURN_TTL);
        if let Some((bound, _)) = turns.get(turn) {
            return Some(*bound);
        }
        if turns.len() >= MAX_TRACKED_PUBLIC_TURNS {
            return None;
        }
        turns.insert(turn.to_owned(), (peer_id, std::time::Instant::now()));
        Some(peer_id)
    }

    /// Route strictly to an eligible, routable Public Pool provider for
    /// `model_id`, never falling back to local or Trusted Circle capacity
    /// and never populating multi-stranger failover chains.
    pub async fn route_public_only(&self, model_id: &str) -> (RouteDecision, Option<ModelCid>) {
        self.route_public_turn(model_id, None, false).await
    }

    /// [`Self::route_public_only`] for one of several requests that belong to
    /// the same chat turn. All of them go to the provider that took the first
    /// one, or are refused once it is gone: a turn never reaches two strangers.
    /// `continues` says that a provider has already seen the turn, so it is also
    /// refused when nothing here remembers which one (after a restart, say).
    pub async fn route_public_turn(
        &self,
        model_id: &str,
        turn: Option<&str>,
        continues: bool,
    ) -> (RouteDecision, Option<ModelCid>) {
        if !self.public_consuming() {
            return (
                RouteDecision {
                    local_only: false,
                    via: RouteVia::Refused {
                        reason: "public community pool consumption is disabled".to_string(),
                    },
                    model_id: model_id.to_string(),
                    fallback_peers: Vec::new(),
                    explanation: "public_consume_enabled is false".to_string(),
                },
                None,
            );
        }
        if !self.public_transport_active().await {
            return (
                RouteDecision {
                    local_only: false,
                    via: RouteVia::Refused {
                        reason: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                    },
                    model_id: model_id.to_string(),
                    fallback_peers: Vec::new(),
                    explanation: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                },
                None,
            );
        }
        let remote_alias = normalize_model_alias(model_id).unwrap_or_else(|_| model_id.to_string());
        let authorized_issuers = self.authorized_issuers();
        let offers = self
            .registry
            .find_public_pool_peers_by_model_id(&remote_alias)
            .await;
        let mut candidates = self.eligible_public_candidates(offers, &authorized_issuers);
        let provider = turn.and_then(|turn| self.public_turn_provider(turn));
        if provider.is_some() || continues {
            candidates.retain(|(peer_id, _)| Some(*peer_id) == provider);
        }
        let (peers, ranking_explanation) = self.rank_remote_candidates(candidates).await;
        let chosen = match (turn, peers.first()) {
            (Some(turn), Some((first, _))) => self.bind_public_turn(turn, *first),
            (_, first) => first.map(|(peer_id, _)| *peer_id),
        };
        if let Some((peer_id, caps)) = peers
            .into_iter()
            .find(|(peer_id, _)| Some(*peer_id) == chosen)
        {
            return (
                RouteDecision {
                    local_only: false,
                    via: RouteVia::PublicPool { peer_id },
                    model_id: caps.model_id,
                    fallback_peers: Vec::new(),
                    explanation: ranking_explanation,
                },
                Some(caps.model_cid),
            );
        }
        (
            RouteDecision {
                local_only: false,
                via: RouteVia::Refused {
                    reason: format!("no public-pool providers serving model '{model_id}'"),
                },
                model_id: model_id.to_string(),
                fallback_peers: Vec::new(),
                explanation: ranking_explanation,
            },
            None,
        )
    }

    fn public_consuming(&self) -> bool {
        self.public_config
            .as_ref()
            .is_some_and(|cfg| cfg.public_consume_enabled())
    }

    fn peer_tier(&self, peer: &PeerId, issuers: &HashSet<PeerId>) -> Option<PeerTier> {
        if peer == self.phase_net.local_peer_id() {
            return None;
        }
        if self.remote_peer_allowed(peer, issuers, false) {
            return Some(PeerTier::TrustedCircle);
        }
        if self.public_consuming()
            && self.registry.is_public_pool_peer(peer)
            && self.remote_peer_allowed(peer, issuers, true)
        {
            return Some(PeerTier::PublicPool);
        }
        // Legacy library-only development fixtures, not the daemon's pool.
        if cfg!(test)
            && self.public_config.is_none()
            && self.allow_open_peers
            && !self.registry.is_public_pool_peer(peer)
            && self.remote_peer_allowed(peer, issuers, true)
        {
            return Some(PeerTier::TrustedCircle);
        }
        None
    }

    fn eligible_public_candidates(
        &self,
        offers: Vec<(PeerId, ModelCapabilities)>,
        issuers: &HashSet<PeerId>,
    ) -> Vec<(PeerId, ModelCapabilities)> {
        // Public rendezvous metadata may not authorize a trusted-circle
        // dispatch — even if a grant changes while ranking these offers.
        offers
            .into_iter()
            .filter(|(peer, caps)| {
                self.peer_tier(peer, issuers) == Some(PeerTier::PublicPool) && caps.supports_chat()
            })
            .collect()
    }

    /// Mark the local worker as using Tier-1 RPC layer offload (`--llama-rpc-servers`).
    /// When enabled, `X-Lucid-Local-Only` requests are refused (because activations
    /// leave this host for RPC peers) and local dispatch reports
    /// `"trusted-circle-sharded"` instead of `"local"`.
    pub fn with_local_rpc_offload(mut self, uses_rpc_offload: bool) -> Self {
        self.local_worker_uses_rpc_offload = uses_rpc_offload;
        self
    }

    pub fn local_worker_uses_rpc_offload(&self) -> bool {
        self.local_worker_uses_rpc_offload
    }

    /// Attach local evidence-based ordering without changing existing callers.
    pub fn with_evidence_runtime(mut self, evidence: Arc<EvidenceRuntime>) -> Self {
        let expected_observer = node_identity_peer_id(&self.identity);
        if expected_observer != evidence.observer_peer_id() {
            error!(
                expected = %expected_observer,
                observed = %evidence.observer_peer_id(),
                "refusing evidence runtime bound to a different local identity"
            );
            return self;
        }
        self.evidence = Some(evidence);
        self
    }

    /// Configure redundant checking. Values above 1000‰ are clamped; checks
    /// remain limited by a non-queueing one-per-router gate.
    pub fn with_redundant_verification(mut self, mut config: RedundantVerificationConfig) -> Self {
        config.sample_cap_permille = config.sample_cap_permille.min(1_000);
        self.redundant_config = config;
        self
    }

    /// Share the worker's synchronous readiness snapshot with virtual alias selection.
    pub fn with_resident_models(mut self, models: ResidentModels) -> Self {
        self.resident_models = models;
        self
    }

    /// Resolve a virtual chat alias or preflight an explicitly requested model.
    /// This is a metadata decision only. Normal dispatch still enforces policy,
    /// local-only, current quorum, queue admission and receipt verification.
    pub(crate) async fn ready_chat_model(
        &self,
        requested: &str,
        local_only: bool,
        requires_tools: bool,
    ) -> Option<ReadyChatModel> {
        self.ready_chat_model_with_capabilities(requested, local_only, requires_tools, false)
            .await
    }

    pub(crate) async fn ready_chat_model_with_capabilities(
        &self,
        requested: &str,
        local_only: bool,
        requires_tools: bool,
        requires_vision: bool,
    ) -> Option<ReadyChatModel> {
        let requested = normalize_model_alias(requested).ok()?;
        let virtual_alias = is_virtual_chat_alias(&requested);
        let requested_cid = ModelCid::from_hex(&requested).ok();
        let matches_requested = |caps: &ModelCapabilities| match requested_cid {
            Some(cid) => cid == caps.model_cid,
            None => without_latest(&caps.model_id) == without_latest(&requested),
        };
        let eligible = |caps: &ModelCapabilities| {
            caps.supports_chat()
                && (!requires_tools || tools::backend_supports_tool_calling(&caps.backend))
                && (!requires_vision || caps.supports_vision())
                && matches!(
                    self.policy.should_serve_self(&caps.model_id),
                    PolicyDecision::Allow
                )
        };

        let local = self.registry.local_models_async().await;
        let installed = self.registry.local_installed_async().await;
        let local_exact = if let Some(cid) = requested_cid {
            local.iter().find(|caps| caps.model_cid == cid)
        } else {
            find_local_model_by_alias(&local, &requested)
        };
        if let Some(caps) = local_exact {
            return if eligible(caps) {
                self.ready_local_chat_model(caps, local_only, requires_tools, requires_vision)
                    .await
            } else {
                None
            };
        }
        if requested_cid.is_none()
            && installed
                .iter()
                .any(|model| without_latest(&model.model_id) == without_latest(&requested))
        {
            // The exact installed alias owns its name even when it is offline.
            return None;
        }

        if virtual_alias {
            let residents = self.resident_models.snapshot();
            let mut candidates: Vec<_> = local.iter().filter(|caps| eligible(caps)).collect();
            candidates.sort_by(|left, right| {
                let warm = |caps: &ModelCapabilities| {
                    residents.iter().any(|model| {
                        model.kind == ResidentModelKind::Generation
                            && !model.trusted_circle_sharded
                            && (model.model_id == caps.model_id
                                || ModelCid::from_hex(&model.model_id).ok() == Some(caps.model_cid))
                    })
                };
                (!warm(left), chat_model_rank(left)).cmp(&(!warm(right), chat_model_rank(right)))
            });
            let mut sharded = None;
            for caps in candidates {
                if let Some(ready) = self
                    .ready_local_chat_model(caps, local_only, requires_tools, requires_vision)
                    .await
                {
                    if matches!(ready.decision.via, RouteVia::Local) {
                        return Some(ready);
                    }
                    sharded.get_or_insert(ready);
                }
            }
            if sharded.is_some() {
                return sharded;
            }
        }

        if local_only {
            return None;
        }
        let authorized = self.authorized_issuers();
        let public_fallback_possible =
            !requires_tools && !requires_vision && self.public_consuming();
        let public_offers = if public_fallback_possible {
            self.registry.public_pool_offers().await
        } else {
            Vec::new()
        };
        let known_public = public_offers
            .iter()
            .any(|(_, caps)| virtual_alias || matches_requested(caps));
        let mut offers = self.chat_model_offers(&authorized).await;
        if public_fallback_possible && (requested_cid.is_some() || known_public) {
            // The private single-key cache may know an exact model even if
            // it is absent from the publisher catalog. It is still checked
            // against current Trusted Circle authorization before ranking.
            if let Ok(cached) = self.registry.cached_peers_by_model_id(&requested).await {
                offers.extend(cached.into_iter().filter(|(peer, _)| {
                    self.peer_tier(peer, &authorized) == Some(PeerTier::TrustedCircle)
                }));
            }
        }
        // Catalog refresh is bounded and only needed when the current
        // snapshot cannot satisfy a private selection. It asks for the
        // circle's general lists, never for the requested model, so it is
        // also safe for a CID or a model the Public Pool offers.
        let exact = offers.iter().any(|(_, caps)| matches_requested(caps));
        if !offers.iter().any(|(_, caps)| {
            eligible(caps) && ((virtual_alias && !exact) || matches_requested(caps))
        }) {
            let _ = self.registry.discover_network_models().await;
            offers = self.chat_model_offers(&authorized).await;
        }

        let exact = offers.iter().any(|(_, caps)| matches_requested(caps));
        offers.retain(|(_, caps)| {
            eligible(caps) && ((virtual_alias && !exact) || matches_requested(caps))
        });
        let public_candidates = offers.is_empty() && public_fallback_possible;
        if public_candidates {
            if !self.public_transport_active().await {
                return None;
            }
            offers = public_offers;
            let exact = offers.iter().any(|(_, caps)| matches_requested(caps));
            offers.retain(|(_, caps)| {
                eligible(caps) && ((virtual_alias && !exact) || matches_requested(caps))
            });
            offers = self.eligible_public_candidates(offers, &authorized);
        }
        // A model alias used by two authorized publishers for different
        // weights is ambiguous. CID requests can still select either one.
        let mut alias_cids = HashMap::new();
        let mut conflicts = HashSet::new();
        for (_, caps) in &offers {
            let alias = without_latest(&caps.model_id).to_owned();
            if alias_cids
                .insert(alias.clone(), caps.model_cid)
                .is_some_and(|cid| cid != caps.model_cid)
            {
                conflicts.insert(alias);
            }
        }
        offers.retain(|(_, caps)| {
            eligible(caps) && !conflicts.contains(without_latest(&caps.model_id))
        });
        offers.sort_by(|(left_peer, left), (right_peer, right)| {
            (chat_model_rank(left), left_peer).cmp(&(chat_model_rank(right), right_peer))
        });
        let (_, best) = offers.first()?;
        let mut peers = offers
            .iter()
            .filter(|(_, caps)| caps.model_cid == best.model_cid && caps.model_id == best.model_id)
            .cloned()
            .collect::<Vec<_>>();
        // Keep one per peer, preserving deterministic registry order where
        // evidence-based ranking has no preference.
        peers.sort_by_key(|(peer, _)| *peer);
        peers.dedup_by_key(|(peer, _)| *peer);
        let (peers, explanation) = self.rank_remote_candidates(peers).await;
        let mut peers = peers.into_iter();
        let (peer_id, caps) = peers.next()?;
        let is_public = public_candidates;
        Some(ReadyChatModel {
            decision: RouteDecision {
                local_only,
                model_id: caps.model_id.clone(),
                via: if is_public {
                    RouteVia::PublicPool { peer_id }
                } else {
                    RouteVia::Peer { peer_id }
                },
                fallback_peers: if is_public {
                    Vec::new()
                } else {
                    peers.map(|(peer, _)| peer).collect()
                },
                explanation,
            },
            caps,
        })
    }

    async fn ready_local_chat_model(
        &self,
        caps: &ModelCapabilities,
        local_only: bool,
        requires_tools: bool,
        requires_vision: bool,
    ) -> Option<ReadyChatModel> {
        self.local_worker.as_ref()?;
        let (mut decision, _) = self
            .route_with_local_snapshot(
                &caps.model_cid.to_hex(),
                local_only,
                requires_tools,
                requires_vision,
                std::slice::from_ref(caps),
            )
            .await;
        if !matches!(
            decision.via,
            RouteVia::Local | RouteVia::TrustedCircleSharded
        ) {
            return None;
        }
        decision.model_id.clone_from(&caps.model_id);
        Some(ReadyChatModel {
            decision,
            caps: caps.clone(),
        })
    }

    async fn chat_model_offers(
        &self,
        authorized: &HashSet<PeerId>,
    ) -> Vec<(PeerId, ModelCapabilities)> {
        self.registry
            .cached_network_offers()
            .await
            .into_iter()
            .filter(|(peer, _)| {
                peer != self.phase_net.local_peer_id()
                    && self.remote_peer_allowed(peer, authorized, false)
            })
            .collect()
    }

    /// Choose where to serve `model_id`. Pure decision step — no side
    /// effects, no worker dispatch.
    pub async fn route(&self, model_id: &str, local_only: bool) -> RouteDecision {
        self.route_with_cid(model_id, local_only).await.0
    }

    pub(crate) async fn route_with_cid(
        &self,
        model_id: &str,
        local_only: bool,
    ) -> (RouteDecision, Option<ModelCid>) {
        self.route_with_requirements(model_id, local_only, false)
            .await
    }

    /// [`Self::route_with_cid`] with capability requirements. With
    /// `requires_tools`, only `llama.cpp`-backed local and remote candidates
    /// are eligible. Remote candidates still running v0.2.0 cannot decode
    /// the tool fields, so they reject the manifest signature and `execute`
    /// fails over to the next candidate.
    pub(crate) async fn route_with_requirements(
        &self,
        model_id: &str,
        local_only: bool,
        requires_tools: bool,
    ) -> (RouteDecision, Option<ModelCid>) {
        self.route_with_capabilities(model_id, local_only, requires_tools, false)
            .await
    }

    pub(crate) async fn route_with_capabilities(
        &self,
        model_id: &str,
        local_only: bool,
        requires_tools: bool,
        requires_vision: bool,
    ) -> (RouteDecision, Option<ModelCid>) {
        let local_models = self.registry.local_models_async().await;
        self.route_with_local_snapshot(
            model_id,
            local_only,
            requires_tools,
            requires_vision,
            &local_models,
        )
        .await
    }

    async fn route_with_local_snapshot(
        &self,
        model_id: &str,
        local_only: bool,
        requires_tools: bool,
        requires_vision: bool,
        local_models: &[ModelCapabilities],
    ) -> (RouteDecision, Option<ModelCid>) {
        let has_local_worker = self.local_worker.is_some();
        let requested_cid = ModelCid::from_hex(model_id).ok();
        let normalized_alias = normalize_model_alias(model_id).ok();
        let local_model = match requested_cid {
            Some(cid) => local_models.iter().find(|caps| caps.model_cid == cid),
            None => normalized_alias
                .as_deref()
                .and_then(|alias| find_local_model_by_alias(local_models, alias)),
        };
        let local_has_model = local_model.is_some();
        let local_vision_filtered =
            requires_vision && local_model.is_some_and(|caps| !caps.supports_vision());
        let local_model_for_job = local_model.filter(|caps| {
            (!requires_tools || tools::backend_supports_tool_calling(&caps.backend))
                && (!requires_vision || caps.supports_vision())
        });
        let policy_model_id = local_model
            .map(|caps| caps.model_id.as_str())
            .or(normalized_alias.as_deref())
            .unwrap_or(model_id);
        // With slice planning, whether layers leave this host is decided per
        // model by its active plan rather than for the whole worker.
        let quorum_route = match (&self.cluster_quorum, local_model) {
            (Some(quorum), Some(caps)) if has_local_worker => {
                quorum.route_quorum(&caps.model_cid.to_hex())
            }
            _ => crate::cluster::quorum::RouteQuorum::Unmanaged,
        };
        let (model_uses_offload, max_helper_rtt_ms) = match &quorum_route {
            crate::cluster::quorum::RouteQuorum::Ready {
                uses_helpers,
                max_helper_rtt_ms,
            } => (*uses_helpers, *max_helper_rtt_ms),
            // No plan yet (it may still turn out local-only): refused below
            // with the retryable quorum reason rather than as offloaded.
            crate::cluster::quorum::RouteQuorum::NotReady { .. } => (false, None),
            crate::cluster::quorum::RouteQuorum::Unmanaged => {
                (self.local_worker_uses_rpc_offload, None)
            }
        };

        // 1. Local-only privacy posture wins over everything else.
        //    A local worker using Tier-1 RPC layer offload ships prompt-derived
        //    activations to trusted-circle peers, so it does not satisfy
        //    `X-Lucid-Local-Only`.
        if local_only && !(has_local_worker && local_has_model && !model_uses_offload) {
            let reason = if has_local_worker && local_has_model && model_uses_offload {
                local_only_offload_refusal(model_id)
            } else {
                format!("{LOCAL_ONLY_REFUSAL_PREFIX} model '{model_id}' not loaded locally")
            };
            return (
                RouteDecision {
                    local_only,
                    via: RouteVia::Refused { reason },
                    model_id: model_id.to_string(),
                    fallback_peers: Vec::new(),
                    explanation: "local-only privacy policy refused non-local routing".to_string(),
                },
                None,
            );
        }
        if local_only && local_model_for_job.is_none() {
            let (reason, explanation) = if local_vision_filtered {
                (
                    vision_backend_refusal(model_id),
                    "local-only request includes images, which the local model does not support",
                )
            } else {
                (
                    tools::tool_backend_refusal(model_id),
                    "local-only request needs tool calling, which the local backend does not support",
                )
            };
            return (
                RouteDecision {
                    local_only,
                    via: RouteVia::Refused { reason },
                    model_id: model_id.to_string(),
                    fallback_peers: Vec::new(),
                    explanation: explanation.to_string(),
                },
                None,
            );
        }

        // 2. Local has the model — fast path (labelled honestly if RPC-offloaded).
        //    `should_serve_self` honors ONLY `manual_pause` (this node's local
        //    worker is paused). It must NOT block outbound client chats to
        //    authorized remote Trusted Circle peers when this device is in
        //    Client Mode or has local sharing paused.
        if let Some(local_model) = local_model_for_job.filter(|_| has_local_worker) {
            match self.policy.should_serve_self(policy_model_id) {
                PolicyDecision::Allow => {}
                PolicyDecision::Pause { reason } => {
                    return (
                        RouteDecision {
                            local_only,
                            via: RouteVia::Refused {
                                reason: pause_reason_string(&reason),
                            },
                            model_id: model_id.to_string(),
                            fallback_peers: Vec::new(),
                            explanation: "operator policy refused local execution while paused"
                                .to_string(),
                        },
                        None,
                    );
                }
            }
            if let crate::cluster::quorum::RouteQuorum::NotReady { reason } = quorum_route {
                return (
                    RouteDecision {
                        local_only,
                        via: RouteVia::Refused { reason },
                        model_id: model_id.to_string(),
                        fallback_peers: Vec::new(),
                        explanation: "the model's trusted-circle slices are not all online"
                            .to_string(),
                    },
                    None,
                );
            }
            // Home-cluster remote delegation: when local execution would have to
            // shard across WAN helpers (`rtt_ms > WAN_RTT_THRESHOLD_MS`, e.g.
            // coffee shop <-> home), check if an *enrolled* trusted-circle peer
            // already serves this exact `model_cid`. Delegating the full prompt
            // once over `/phase/job-relay/2.0.0` eliminates per-token WAN RTT!
            if model_uses_offload
                && !local_only
                && max_helper_rtt_ms
                    .is_some_and(|rtt| rtt > crate::cluster::quorum::WAN_RTT_THRESHOLD_MS)
            {
                let local_peer = *self.phase_net.local_peer_id();
                if let Ok(candidates) = self
                    .registry
                    .find_peers_for_model(&local_model.model_cid)
                    .await
                {
                    let authorized_issuers = self.authorized_issuers();
                    let trusted_home: Vec<_> = candidates
                        .into_iter()
                        .filter(|(peer, caps)| {
                            *peer != local_peer
                                && caps.model_cid == local_model.model_cid
                                && self.remote_peer_allowed(peer, &authorized_issuers, false)
                                && (!requires_tools
                                    || tools::backend_supports_tool_calling(&caps.backend))
                                && (!requires_vision || caps.supports_vision())
                        })
                        .collect();
                    if !trusted_home.is_empty() {
                        let (ranked, _) = self.rank_remote_candidates(trusted_home).await;
                        let mut iter = ranked.into_iter();
                        if let Some((peer_id, caps)) = iter.next() {
                            let fallback_peers: Vec<PeerId> = iter.map(|(p, _)| p).collect();
                            return (
                                RouteDecision {
                                    local_only,
                                    via: RouteVia::Peer { peer_id },
                                    model_id: model_id.to_string(),
                                    fallback_peers,
                                    explanation: format!(
                                        "delegated to enrolled home coordinator over /phase/job-relay/2.0.0 (avoiding {}ms WAN per-token sharding RTT)",
                                        max_helper_rtt_ms.unwrap_or(0)
                                    ),
                                },
                                Some(caps.model_cid),
                            );
                        }
                    }
                }
            }
            let (via, explanation) = if model_uses_offload {
                (
                    RouteVia::TrustedCircleSharded,
                    "local coordinator offloads layers to trusted-circle RPC peers; remote reputation was not consulted"
                        .to_string(),
                )
            } else {
                (
                    RouteVia::Local,
                    "local worker is loaded; remote reputation was not consulted".to_string(),
                )
            };
            return (
                RouteDecision {
                    local_only,
                    via,
                    model_id: model_id.to_string(),
                    fallback_peers: Vec::new(),
                    explanation,
                },
                Some(local_model.model_cid),
            );
        }

        // 4. Preserve Ollama's bare alias lookup after checking both local names.
        let remote_alias = normalized_alias.as_deref().unwrap_or(model_id);
        let bare = remote_alias.strip_suffix(":latest").unwrap_or(remote_alias);
        // Do not reinterpret a tagged, 64-hex alias as a raw CID after
        // stripping :latest. Raw CIDs match immutable content only.
        let remote_alias = if requested_cid.is_none() && ModelCid::from_hex(bare).is_ok() {
            remote_alias
        } else {
            bare
        };
        let public_fallback_possible =
            !requires_tools && !requires_vision && self.public_consuming();
        // Snapshot public metadata *before* deciding whether a primary DHT
        // lookup is permissible. An alias that appears in the public catalog
        // while a private lookup is in flight cannot become a public route
        // for the same request: the persistent key has already been exposed.
        let (known_public, public_offers) = if public_fallback_possible {
            self.registry.public_model_snapshot(remote_alias).await
        } else {
            (false, Vec::new())
        };
        let lookup = if public_fallback_possible && (requested_cid.is_some() || known_public) {
            // A text request for a CID (even a cold/unknown one) or a known
            // public alias must never reveal that key to the persistent
            // transport. Local and Trusted Circle routes win first.
            self.circle_peers_without_model_lookup(remote_alias).await
        } else {
            self.registry.find_peers_by_model_id(remote_alias).await
        };
        let peers = match lookup {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "registry lookup failed");
                Vec::new()
            }
        };
        let authorized_issuers = self.authorized_issuers();
        let advertised = peers.len();
        let peers: Vec<_> = peers
            .into_iter()
            .filter(|(peer, _)| {
                self.peer_tier(peer, &authorized_issuers) == Some(PeerTier::TrustedCircle)
            })
            .collect();
        let filtered = advertised > peers.len();
        let authorized = peers.len();
        let peers_after_tools: Vec<_> = peers
            .into_iter()
            .filter(|(_, caps)| {
                !requires_tools || tools::backend_supports_tool_calling(&caps.backend)
            })
            .collect();
        let after_tools = peers_after_tools.len();
        let peers: Vec<_> = peers_after_tools
            .into_iter()
            .filter(|(_, caps)| !requires_vision || caps.supports_vision())
            .collect();
        let vision_filtered =
            after_tools > peers.len() || (local_vision_filtered && has_local_worker);
        let tool_filtered = authorized > after_tools
            || (requires_tools && local_has_model && has_local_worker && !local_vision_filtered);
        let public_candidates = peers.is_empty() && public_fallback_possible;
        let peers = if public_candidates {
            if !self.public_transport_active().await {
                return (
                    RouteDecision {
                        local_only,
                        via: RouteVia::Refused {
                            reason: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                        },
                        model_id: model_id.to_string(),
                        fallback_peers: Vec::new(),
                        explanation: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                    },
                    None,
                );
            }
            self.eligible_public_candidates(public_offers, &authorized_issuers)
        } else {
            peers
        };
        let (peers, ranking_explanation) = self.rank_remote_candidates(peers).await;
        let mut iter = peers.into_iter();
        if let Some((peer_id, caps)) = iter.next() {
            debug!(
                model = %model_id,
                peer = %peer_id,
                quant = %caps.quantization,
                "routing to peer"
            );
            // Keep the remaining peers in the registry's ranking order as the
            // failover chain — `execute()` walks them if the primary relay
            // fails. Public pool routes bind immutably to `RouteVia::PublicPool`
            // with an empty failover chain so prompts never spray to multiple
            // strangers.
            let (via, fallback_peers) = if public_candidates {
                if !self.public_transport_active().await {
                    return (
                        RouteDecision {
                            local_only,
                            via: RouteVia::Refused {
                                reason: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                            },
                            model_id: model_id.to_string(),
                            fallback_peers: Vec::new(),
                            explanation: PUBLIC_TRANSPORT_UNAVAILABLE.into(),
                        },
                        None,
                    );
                }
                (RouteVia::PublicPool { peer_id }, Vec::new())
            } else {
                (RouteVia::Peer { peer_id }, iter.map(|(p, _)| p).collect())
            };
            return (
                RouteDecision {
                    local_only,
                    via,
                    model_id: model_id.to_string(),
                    fallback_peers,
                    explanation: ranking_explanation,
                },
                Some(caps.model_cid),
            );
        }

        // 5. Nobody can serve.
        (
            RouteDecision {
                local_only,
                via: RouteVia::Refused {
                    reason: if vision_filtered {
                        vision_backend_refusal(model_id)
                    } else if tool_filtered {
                        tools::tool_backend_refusal(model_id)
                    } else if filtered {
                        format!("no authorized peers serving model '{model_id}'")
                    } else {
                        format!("no peers serving model '{model_id}'")
                    },
                },
                model_id: model_id.to_string(),
                fallback_peers: Vec::new(),
                explanation: ranking_explanation,
            },
            None,
        )
    }

    /// Peers for a model or CID, found without asking the persistent transport
    /// for that model. When no Trusted Circle peer is cached for it, the
    /// circle's general model lists are refreshed once; those requests do not
    /// say which model is wanted.
    async fn circle_peers_without_model_lookup(
        &self,
        model_id: &str,
    ) -> anyhow::Result<Vec<(PeerId, ModelCapabilities)>> {
        let cached = self.registry.cached_peers_by_model_id(model_id).await;
        let issuers = self.authorized_issuers();
        if cached.as_ref().is_ok_and(|peers| {
            peers
                .iter()
                .any(|(peer, _)| self.peer_tier(peer, &issuers) == Some(PeerTier::TrustedCircle))
        }) {
            return cached;
        }
        let _ = self.registry.discover_network_models().await;
        self.registry.cached_peers_by_model_id(model_id).await
    }

    fn authorized_issuers(&self) -> HashSet<PeerId> {
        self.consumer
            .iter()
            .flat_map(|consumer| consumer.authorized_issuer_peers())
            .collect()
    }

    fn remote_peer_allowed(
        &self,
        peer: &PeerId,
        authorized_issuers: &HashSet<PeerId>,
        allow_open_peers: bool,
    ) -> bool {
        let operator = match &self.evidence {
            Some(runtime) => match runtime.operator_override(peer) {
                Ok(operator) => operator,
                Err(error) => {
                    tracing::error!(%error, "could not read peer routing overrides");
                    return false;
                }
            },
            None => Default::default(),
        };
        !operator.blocked
            && (operator.pinned || allow_open_peers || authorized_issuers.contains(peer))
    }

    /// True when this router is permitted to dispatch a remote inference job to
    /// `peer` (authorized circle peer, pinned peer, or open peer when enabled,
    /// and never operator-blocked).
    pub fn can_request_remote_provider(&self, peer: &PeerId) -> bool {
        self.classify_remote_provider(peer).is_some()
    }

    /// Summarize live, routable Public Community Pool capacity and latency
    /// without exposing any PeerIds, IPs, or raw hardware identifiers.
    pub async fn public_pool_network_stats(&self) -> PublicPoolNetworkStats {
        if !self.public_transport_active().await {
            return PublicPoolNetworkStats::default();
        }
        let catalog = self.registry.public_pool_catalog_stats().await;
        if catalog.providers.is_empty() {
            return PublicPoolNetworkStats::default();
        }
        let issuers = self.authorized_issuers();
        let mut eligible: Vec<(PeerId, u64, HashSet<ModelCid>)> = catalog
            .providers
            .into_iter()
            .filter(|(peer, _)| self.peer_tier(peer, &issuers) == Some(PeerTier::PublicPool))
            .map(|(peer, (bytes, models))| (peer, bytes, models))
            .collect();
        if let Some(runtime) = &self.evidence {
            let ids: Vec<PeerId> = eligible.iter().map(|(p, _, _)| *p).collect();
            match runtime.assess_peers(&ids, unix_time_ms()).await {
                Ok(assessments) => {
                    eligible = eligible
                        .into_iter()
                        .zip(assessments)
                        .filter(|(_, a)| a.class.is_routable())
                        .map(|(entry, _)| entry)
                        .collect();
                }
                Err(_) => return PublicPoolNetworkStats::default(),
            }
        }
        let providers_online = eligible.len();
        let mut unique_models: HashSet<ModelCid> = HashSet::new();
        let mut pooled_gpu_bytes: u64 = 0;
        for (_, bytes, models) in &eligible {
            pooled_gpu_bytes = pooled_gpu_bytes.saturating_add(*bytes);
            unique_models.extend(models.iter().copied());
        }
        let transport = self.public_transport_metrics().await;
        let mut rtts: Vec<u64> = eligible
            .iter()
            .filter_map(|(peer, _, _)| transport.get(peer).and_then(|m| m.rtt_ms))
            .collect();
        rtts.sort_unstable();
        let median_rtt_ms = if rtts.is_empty() {
            None
        } else {
            Some(rtts[rtts.len() / 2])
        };
        let now = std::time::Instant::now();
        let peer_set: HashSet<PeerId> = eligible.iter().map(|(p, _, _)| *p).collect();
        let avg_tok_per_s = self.peer_perf.lock().ok().and_then(|map| {
            let samples: Vec<u64> = map
                .iter()
                .filter(|((peer, _), s)| {
                    peer_set.contains(peer)
                        && now.saturating_duration_since(s.updated_at) <= PEER_PERF_TTL
                        && s.tok_per_s_x10 > 0
                })
                .map(|(_, s)| s.tok_per_s_x10)
                .collect();
            if samples.is_empty() {
                None
            } else {
                let sum: u64 = samples.iter().sum();
                Some((sum as f64 / samples.len() as f64) / 10.0)
            }
        });
        PublicPoolNetworkStats {
            providers_online,
            models_available: unique_models.len(),
            pooled_gpu_bytes,
            median_rtt_ms,
            avg_tok_per_s,
        }
    }

    /// The current authorized provider tier, independently of receipt or
    /// reputation verification. Callers must not treat PublicPool as verified.
    pub fn classify_remote_provider(&self, peer: &PeerId) -> Option<PeerTier> {
        self.peer_tier(peer, &self.authorized_issuers())
    }

    async fn rank_remote_candidates(
        &self,
        peers: Vec<(PeerId, ModelCapabilities)>,
    ) -> (Vec<(PeerId, ModelCapabilities)>, String) {
        let Some(runtime) = &self.evidence else {
            return (
                peers,
                "evidence ordering disabled; preserved deterministic registry order".to_string(),
            );
        };
        let peer_ids = peers.iter().map(|(peer, _)| *peer).collect::<Vec<_>>();
        let assessments = match runtime.assess_peers(&peer_ids, unix_time_ms()).await {
            Ok(assessments) => assessments,
            Err(error) => {
                error!(%error, "routing evidence assessment failed; failing closed");
                return (
                    Vec::new(),
                    format!(
                        "evidence assessment failed ({error}); failed closed without routing to unassessed peers"
                    ),
                );
            }
        };

        let mut blocked_count = 0usize;
        let mut quarantined_count = 0usize;
        let mut allowed = Vec::with_capacity(peers.len());
        for (candidate, assessment) in peers.into_iter().zip(assessments) {
            if assessment.class.is_routable() {
                allowed.push((candidate, assessment));
            } else if assessment.class == AssessmentClass::Blocked {
                blocked_count += 1;
            } else {
                quarantined_count += 1;
            }
        }
        let in_flight_snapshot = self
            .in_flight_by_peer
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        let transport_snapshot = self.phase_net.peer_transport_metrics();
        let public_transport_snapshot = self.public_transport_metrics().await;
        let authorized_issuers = self.authorized_issuers();
        let perf_now = std::time::Instant::now();
        let perf_snapshot: std::collections::HashMap<(PeerId, ModelCid), PeerPerfSample> = self
            .peer_perf
            .lock()
            .map(|m| {
                m.iter()
                    .filter(|(_, s)| {
                        perf_now.saturating_duration_since(s.updated_at) <= PEER_PERF_TTL
                    })
                    .map(|(k, v)| (*k, *v))
                    .collect()
            })
            .unwrap_or_default();
        allowed.sort_by_cached_key(|(candidate, assessment)| {
            let load = in_flight_snapshot.get(&candidate.0).copied().unwrap_or(0);
            let tx = if self.peer_tier(&candidate.0, &authorized_issuers)
                == Some(PeerTier::PublicPool)
            {
                public_transport_snapshot.get(&candidate.0)
            } else {
                transport_snapshot.get(&candidate.0)
            };
            let perf = perf_snapshot.get(&(candidate.0, candidate.1.model_cid));
            candidate_rank_key(assessment, load, tx, perf)
        });

        // Preserve one bounded cold-start opportunity near the front without
        // letting unlimited fresh identities displace an observed or pinned
        // primary. Remaining cold peers stay deterministically ordered.
        if let Some(cold_index) = allowed
            .iter()
            .position(|(_, assessment)| assessment.class == AssessmentClass::ColdStart)
        {
            let has_observed = allowed
                .iter()
                .any(|(_, assessment)| assessment.class != AssessmentClass::ColdStart);
            if has_observed && cold_index > 1 {
                let cold = allowed.remove(cold_index);
                allowed.insert(1, cold);
            }
        }

        let selected_explanation = allowed
            .first()
            .map(|(_, assessment)| assessment.explanation.as_str())
            .unwrap_or("no candidate remained after local operator blocks and quarantine");
        let quarantine_note = if quarantined_count > 0 {
            format!("; filtered {quarantined_count} quarantined peer(s)")
        } else {
            String::new()
        };
        let explanation = format!(
            "local evidence ordered {} candidates; filtered {blocked_count} operator-blocked peer(s){quarantine_note}; one cold-start fallback is promoted when available; selected assessment: {selected_explanation}",
            allowed.len()
        );
        (
            allowed
                .into_iter()
                .map(|(candidate, _)| candidate)
                .collect(),
            explanation,
        )
    }

    /// Execute `job` according to `decision`. Returns the same
    /// `(JobHandle, JobStream)` shape the underlying `Worker::execute`
    /// would — so the HTTP layer's NDJSON loop doesn't have to care
    /// whether the bytes are coming from a local worker or a peer relay.
    pub async fn execute(
        &self,
        decision: &RouteDecision,
        job: SignedManifest<JobSpec>,
    ) -> Result<RoutedExecution, RouterError> {
        let (execution, _) = self.execute_with_spot_check(decision, job).await?;
        Ok(execution)
    }

    pub(crate) async fn execute_with_spot_check(
        &self,
        decision: &RouteDecision,
        job: SignedManifest<JobSpec>,
    ) -> Result<(RoutedExecution, Option<SpotCheckResult>), RouterError> {
        // Routing never sends a local-only request to a peer; a decision
        // that says otherwise is refused rather than dispatched.
        if decision.local_only
            && matches!(
                decision.via,
                RouteVia::Peer { .. } | RouteVia::PublicPool { .. }
            )
        {
            return Err(RouterError::Refused {
                reason: format!(
                    "{LOCAL_ONLY_REFUSAL_PREFIX} model '{}' was routed to a network peer",
                    decision.model_id
                ),
            });
        }
        match &decision.via {
            RouteVia::Refused { reason } => Err(RouterError::Refused {
                reason: reason.clone(),
            }),
            RouteVia::Local | RouteVia::TrustedCircleSharded => {
                let worker = self
                    .local_worker
                    .as_ref()
                    .ok_or(RouterError::NoLocalWorker)?
                    .clone();
                let local_only = decision.local_only;
                let Some(queue) = self.slot_queue.as_ref() else {
                    let (handle, stream) =
                        dispatch_with_local_only(local_only, || worker.execute_boxed(job))
                            .await
                            .map_err(worker_dispatch_error)?;
                    return Ok(((handle, stream, ReceiptVerification::Local), None));
                };
                let execution = match queue.admit(QueueCaller::Local) {
                    Err(_) => return Err(RouterError::Worker(WorkerError::Capacity)),
                    Ok(Admission::Ready(permit)) => {
                        let (handle, stream) =
                            dispatch_with_local_only(local_only, || worker.execute_boxed(job))
                                .await
                                .map_err(worker_dispatch_error)?;
                        (
                            handle,
                            stream_holding_permit(stream, permit),
                            ReceiptVerification::Local,
                        )
                    }
                    Ok(Admission::Queued(ticket)) => {
                        queued_local_execution(worker, job, ticket, local_only)?
                    }
                };
                Ok((execution, None))
            }
            RouteVia::PublicPool { peer_id } => {
                let encoded = serde_json::to_vec(&job)
                    .map_err(|e| RouterError::Relay(format!("encode SignedManifest: {e}")))?
                    .len();
                if encoded > JOB_RELAY_STREAM_MAX_OPEN_BYTES {
                    return Err(RouterError::RequestTooLarge {
                        bytes: encoded,
                        limit: JOB_RELAY_STREAM_MAX_OPEN_BYTES,
                    });
                }
                // Exactly one stranger receives a prompt, even on failure.
                if !is_public_text_job(&job.payload) {
                    return Err(RouterError::Refused {
                        reason: "public pool accepts whole-model text-only jobs".into(),
                    });
                }
                return self
                    .execute_via_peer_tracked(*peer_id, job, PeerTier::PublicPool)
                    .await
                    .map(|execution| (execution, None));
            }
            // Multi-peer failover: try the primary peer first; if its relay
            // fails, walk `decision.fallback_peers` in ranking order. The
            // ranking comes from the registry (route step 4). `SignedManifest`
            // is Clone, so each attempt gets its own copy of the job.
            RouteVia::Peer { peer_id } => {
                // Peers keep the 256 KiB relay bound even though local HTTP
                // accepts long contexts. Refuse up front instead of letting
                // every candidate fail (and collect transport evidence) on a
                // request no peer can accept.
                let encoded = serde_json::to_vec(&job)
                    .map_err(|e| RouterError::Relay(format!("encode SignedManifest: {e}")))?
                    .len();
                if encoded > JOB_RELAY_STREAM_MAX_OPEN_BYTES {
                    return Err(RouterError::RequestTooLarge {
                        bytes: encoded,
                        limit: JOB_RELAY_STREAM_MAX_OPEN_BYTES,
                    });
                }
                let issuers = self.authorized_issuers();
                // A stale/hand-built route may contain public candidates.
                // Never silently downgrade a trusted route to a stranger.
                let fallback_peers: Vec<_> = decision
                    .fallback_peers
                    .iter()
                    .copied()
                    .filter(|peer| self.peer_tier(peer, &issuers) == Some(PeerTier::TrustedCircle))
                    .collect();
                match self
                    .execute_via_peer_tracked(*peer_id, job.clone(), PeerTier::TrustedCircle)
                    .await
                {
                    Ok(execution) => Ok(self.attach_redundant_probe(
                        *peer_id,
                        fallback_peers.first().copied(),
                        job,
                        execution,
                    )),
                    Err(first_err) => {
                        let mut errors = vec![first_err];
                        for (index, fb) in fallback_peers.iter().enumerate() {
                            if self.peer_tier(fb, &self.authorized_issuers())
                                != Some(PeerTier::TrustedCircle)
                            {
                                continue;
                            }
                            warn!(failed_peer = %peer_id, next = %fb, "relay failed; failing over to next peer");
                            match self
                                .execute_via_peer_tracked(*fb, job.clone(), PeerTier::TrustedCircle)
                                .await
                            {
                                Ok(execution) => {
                                    let duplicate = fallback_peers[index + 1..]
                                        .iter()
                                        .copied()
                                        .find(|candidate| candidate != fb);
                                    return Ok(
                                        self.attach_redundant_probe(*fb, duplicate, job, execution)
                                    );
                                }
                                Err(e) => {
                                    warn!(
                                        peer = %fb,
                                        error = %failover_log_summary(&e),
                                        "fallback peer also failed"
                                    );
                                    errors.push(e);
                                }
                            }
                        }
                        let reasons: Vec<String> =
                            errors.iter().map(failover_log_summary).collect();
                        let final_error = select_failover_error(errors);
                        warn!(
                            attempts = reasons.len(),
                            reasons = %reasons.join(" | "),
                            error = %failover_log_summary(&final_error),
                            "all peer attempts failed; surfacing the final dispatch error"
                        );
                        Err(final_error)
                    }
                }
            }
        }
    }

    async fn execute_via_peer_tracked(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
        tier: PeerTier,
    ) -> Result<(JobHandle, JobStream, ReceiptVerification), RouterError> {
        {
            if let Ok(mut map) = self.in_flight_by_peer.lock() {
                *map.entry(peer_id).or_insert(0) += 1;
            }
        }
        let guard = InFlightPeerGuard {
            peer_id,
            counts: Arc::clone(&self.in_flight_by_peer),
        };
        let (handle, mut inner_stream, verification) =
            self.execute_via_peer_for_tier(peer_id, job, tier).await?;
        let tracked_stream: JobStream = Box::pin(stream! {
            let _guard = guard;
            while let Some(event) = futures::StreamExt::next(&mut inner_stream).await {
                yield event;
            }
        });
        Ok((handle, tracked_stream, verification))
    }

    fn attach_redundant_probe(
        &self,
        primary_peer: PeerId,
        duplicate_peer: Option<PeerId>,
        job: SignedManifest<JobSpec>,
        execution: RoutedExecution,
    ) -> (RoutedExecution, Option<SpotCheckResult>) {
        let Some(duplicate_peer) = duplicate_peer else {
            return (execution, None);
        };
        let Some(permit) = self.try_begin_redundant_probe(&job, primary_peer, duplicate_peer)
        else {
            return (execution, None);
        };

        let (handle, mut primary_stream, verification) = execution;
        if !matches!(
            verification,
            ReceiptVerification::Verified | ReceiptVerification::Pending
        ) {
            return ((handle, primary_stream, verification), None);
        }
        let pair = SpotCheckPair {
            primary: primary_peer,
            validator: duplicate_peer,
        };
        let (primary_tx, primary_rx) = oneshot::channel();
        let (verdict_tx, verdict_rx) = oneshot::channel();
        let observed_primary: JobStream = Box::pin(stream! {
            let mut transcript = SpotCheckTranscript::default();
            while let Some(event) = futures::StreamExt::next(&mut primary_stream).await {
                transcript.observe(&event);
                yield event;
            }
            // The verified live and batch relays only deliver a successful
            // terminal after verifying the signed receipt for this exact peer.
            let _ = primary_tx.send(transcript.finish());
        });

        let router = self.clone();
        tokio::spawn(async move {
            let comparison = timeout(SPOT_CHECK_TIMEOUT, async {
                let (primary, (validator, capability_digest)) =
                    tokio::try_join!(async { primary_rx.await.ok().flatten().ok_or(()) }, async {
                        let capability_digest =
                            router.spot_check_capabilities(pair, &job).await.ok_or(())?;
                        let validator = router
                            .spot_check_peer_output(pair.validator, &job)
                            .await
                            .ok_or(())?;
                        Ok((validator, capability_digest))
                    })
                    .ok()?;
                Some(SpotCheckComparison {
                    primary,
                    validator,
                    capability_digest,
                })
            })
            .await
            .ok()
            .flatten();
            let result = router.record_spot_check(pair, &job, comparison).await;
            // Release the spot-check concurrency permit before notifying the
            // caller so sequential callers never race on `redundant_gate`.
            drop(permit);
            let _ = verdict_tx.send(result);
        });

        ((handle, observed_primary, verification), Some(verdict_rx))
    }

    /// Compare only peers whose current signed advertisements attest the same
    /// backend and quantization for the exact immutable model CID. The
    /// registry has already verified each advertisement's signature and
    /// signer→PeerId binding. Missing, expired, or semantically different
    /// capabilities are incomparable and must never generate negative
    /// reputation evidence from output disagreement.
    async fn spot_check_capabilities(
        &self,
        pair: SpotCheckPair,
        job: &SignedManifest<JobSpec>,
    ) -> Option<[u8; 32]> {
        let JobSpec::Inference(spec) = &job.payload else {
            return None;
        };
        let model_cid = ModelCid::from_hex(&spec.model_cid).ok()?;
        let peers = self.registry.find_peers_for_model(&model_cid).await.ok()?;
        let primary = peers
            .iter()
            .find_map(|(peer, caps)| (*peer == pair.primary).then_some(caps))?;
        let duplicate = peers
            .iter()
            .find_map(|(peer, caps)| (*peer == pair.validator).then_some(caps))?;
        if !capabilities_are_redundancy_equivalent(primary, duplicate) {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"lucid-spot-check-capabilities:v1\0");
        hasher.update(primary.backend.as_bytes());
        hasher.update([0]);
        hasher.update(primary.quantization.as_bytes());
        hasher.update(primary.context_length.to_be_bytes());
        Some(hasher.finalize().into())
    }

    fn try_begin_redundant_probe(
        &self,
        job: &SignedManifest<JobSpec>,
        primary_peer: PeerId,
        duplicate_peer: PeerId,
    ) -> Option<OwnedSemaphorePermit> {
        if !self.redundant_config.enabled
            || self.evidence.is_none()
            || validate_redundant_job_eligibility(&job.payload).is_err()
        {
            return None;
        }
        let manifest_hash = job.manifest_hash().ok()?;
        if !redundant_sample_selected(
            &self.identity,
            manifest_hash,
            self.redundant_config.sample_cap_permille,
        ) {
            return None;
        }
        if !self.spot_check_peers_allowed(SpotCheckPair {
            primary: primary_peer,
            validator: duplicate_peer,
        }) {
            return None;
        }
        Arc::clone(&self.redundant_gate).try_acquire_owned().ok()
    }

    fn spot_check_peers_allowed(&self, pair: SpotCheckPair) -> bool {
        let observer = node_identity_peer_id(&self.identity);
        if pair.primary == pair.validator || pair.primary == observer || pair.validator == observer
        {
            return false;
        }
        let issuers = self.authorized_issuers();
        self.remote_peer_allowed(&pair.primary, &issuers, false)
            && self.remote_peer_allowed(&pair.validator, &issuers, false)
    }

    async fn spot_check_peer_output(
        &self,
        peer: PeerId,
        job: &SignedManifest<JobSpec>,
    ) -> Option<SpotCheckOutput> {
        if !self.remote_peer_allowed(&peer, &self.authorized_issuers(), false) {
            return None;
        }
        // The live relay carries the check deadline to the server and cancels
        // when dropped. A batch fallback cannot cancel in-flight work.
        let (handle, mut stream, verification) = self
            .execute_via_peer_live(
                peer,
                job.clone(),
                SPOT_CHECK_TIMEOUT,
                PeerTier::TrustedCircle,
            )
            .await
            .ok()?;
        if !matches!(
            verification,
            ReceiptVerification::Verified | ReceiptVerification::Pending
        ) {
            return None;
        }
        let mut transcript = SpotCheckTranscript::default();
        while let Some(event) = futures::StreamExt::next(&mut stream).await {
            transcript.observe(&event);
            if transcript.invalid {
                handle.cancel();
                return None;
            }
        }
        let output = transcript.finish()?;
        let receipt = handle.finish().await.ok()?;
        (receipt.result.output_commitment == output.commitment).then_some(output)
    }

    /// Prefer the real v2 bidirectional stream. A v1 batch fallback is
    /// permitted only when protocol negotiation/default-handler refusal proves
    /// the peer has not enabled v2, and only before any output was delivered.
    #[cfg(test)]
    async fn execute_via_peer(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
    ) -> Result<RoutedExecution, RouterError> {
        self.execute_via_peer_for_tier(peer_id, job, PeerTier::TrustedCircle)
            .await
    }

    async fn ensure_public_canary_qualified(
        &self,
        peer_id: PeerId,
        model_cid: &str,
        transport: Arc<PublicTransportLease>,
    ) -> Result<(), RouterError> {
        let Some(qualifier) = &self.canary_qualifier else {
            if self.evidence.is_some() {
                return Err(RouterError::Refused {
                    reason: "public provider canary qualifier is not configured".into(),
                });
            }
            return Ok(());
        };
        // Bind qualification to the immutable model CID (never a mutable alias).
        let cid_key = format!("cid:{model_cid}");
        let now = unix_time_ms();
        match qualifier
            .admit(&peer_id, &cid_key, now)
            .map_err(|_| RouterError::Refused {
                reason: "public provider canary qualification failed".into(),
            })? {
            crate::public_guard::CanaryAdmission::Qualified { .. } => Ok(()),
            crate::public_guard::CanaryAdmission::AwaitingProbe { .. }
            | crate::public_guard::CanaryAdmission::BudgetExhausted { .. } => {
                Err(RouterError::Refused {
                    reason: "public provider is awaiting canary qualification".into(),
                })
            }
            crate::public_guard::CanaryAdmission::Probe(probe) => {
                let guard = qualifier.guard_probe(&peer_id, &cid_key, probe.probe_id);
                let mut sampling = phase_protocol::SamplingParams::default();
                sampling
                    .params
                    .insert("temperature".to_string(), "0".to_string());
                sampling
                    .params
                    .insert("seed".to_string(), probe.seed.to_string());
                let probe_spec = JobSpec::Inference(phase_protocol::InferenceJobSpec {
                    model_cid: model_cid.to_string(),
                    messages: vec![phase_protocol::ChatMessage {
                        role: phase_protocol::ChatRole::User,
                        content: probe.prompt.clone(),
                        images: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        name: None,
                    }],
                    prompt: None,
                    resume_from: None,
                    sampling,
                    max_tokens: Some(probe.max_output_tokens),
                    stream: true,
                    tools: Vec::new(),
                    tool_choice: None,
                    parallel_tool_calls: None,
                });
                let probe_manifest = phase_manifest::ManifestBuilder::new(probe_spec)
                    .expires_at(chrono::Utc::now() + chrono::Duration::minutes(2))
                    .sign_with(&transport.identity)
                    .map_err(|e| RouterError::Relay(format!("sign canary probe: {e}")))?;
                let probe_timeout = qualifier.config().probe_timeout;
                let (text, completion, receipt_verified) = match self
                    .execute_via_peer_live_inner(
                        peer_id,
                        probe_manifest.clone(),
                        probe_timeout,
                        PeerTier::PublicPool,
                        false,
                        Some(transport),
                    )
                    .await
                {
                    Ok((handle, mut stream, initial_ver)) => {
                        let mut text = String::new();
                        let mut completion = crate::public_guard::CanaryCompletion::Stop;
                        let mut errored = false;
                        while let Some(ev) = futures::StreamExt::next(&mut stream).await {
                            match ev {
                                JobEvent::Output(chunk) => match std::str::from_utf8(&chunk.data) {
                                    Ok(s) if text.len().saturating_add(s.len()) <= 4096 => {
                                        text.push_str(s);
                                    }
                                    _ => {
                                        errored = true;
                                        completion = crate::public_guard::CanaryCompletion::Error;
                                    }
                                },
                                JobEvent::Final { result, error } => {
                                    if error.is_some() {
                                        errored = true;
                                        completion = crate::public_guard::CanaryCompletion::Error;
                                    } else {
                                        completion = match result.completion {
                                            phase_protocol::Completion::Stop => {
                                                crate::public_guard::CanaryCompletion::Stop
                                            }
                                            phase_protocol::Completion::Length => {
                                                crate::public_guard::CanaryCompletion::Length
                                            }
                                            phase_protocol::Completion::Cancelled => {
                                                crate::public_guard::CanaryCompletion::Cancelled
                                            }
                                            phase_protocol::Completion::Error
                                            | phase_protocol::Completion::ToolCalls
                                            | _ => {
                                                errored = true;
                                                crate::public_guard::CanaryCompletion::Error
                                            }
                                        };
                                    }
                                }
                                _ => {}
                            }
                        }
                        let final_ver = match handle.finish().await {
                            Ok(_) => ReceiptVerification::Verified,
                            Err(_) => {
                                if initial_ver == ReceiptVerification::Verified {
                                    ReceiptVerification::Verified
                                } else {
                                    ReceiptVerification::Failed
                                }
                            }
                        };
                        (
                            text,
                            if errored {
                                crate::public_guard::CanaryCompletion::Error
                            } else {
                                completion
                            },
                            final_ver == ReceiptVerification::Verified,
                        )
                    }
                    Err(transport_err) => {
                        tracing::warn!(
                            peer = %peer_id,
                            model_cid = %cid_key,
                            error = %transport_err,
                            "public provider canary probe transport error"
                        );
                        return Err(RouterError::Refused {
                            reason: "public provider unreachable during canary qualification"
                                .into(),
                        });
                    }
                };
                let reply = crate::public_guard::CanaryReply {
                    text: &text,
                    reported_model: None,
                    completion,
                    receipt_verified,
                };
                match guard.record_reply(&reply, unix_time_ms()).map_err(|_| {
                    RouterError::Refused {
                        reason: "public provider canary check failed".into(),
                    }
                })? {
                    crate::public_guard::CanaryVerdict::Pass { .. } => Ok(()),
                    crate::public_guard::CanaryVerdict::Fail(failure) => {
                        tracing::warn!(
                            peer = %peer_id,
                            model_cid = %cid_key,
                            ?failure,
                            completion = ?reply.completion,
                            receipt_verified = reply.receipt_verified,
                            "public provider failed canary qualification"
                        );
                        if failure.is_integrity_failure() {
                            self.record_remote_outcome(
                                peer_id,
                                &probe_manifest,
                                crate::reputation::CANARY_QUALIFICATION_METHOD,
                                EvidenceOutcome::CanaryQualificationFailure,
                                None,
                            )
                            .await;
                        }
                        Err(RouterError::Refused {
                            reason: "public provider failed canary qualification".into(),
                        })
                    }
                }
            }
        }
    }

    async fn execute_via_peer_for_tier(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
        expected_tier: PeerTier,
    ) -> Result<RoutedExecution, RouterError> {
        let tier = self
            .peer_tier(&peer_id, &self.authorized_issuers())
            .ok_or_else(|| RouterError::Refused {
                reason: "serving peer is no longer authorized for remote requests".to_string(),
            })?;
        if tier != expected_tier {
            return Err(RouterError::Refused {
                reason: "peer trust tier changed before dispatch".into(),
            });
        }
        if tier == PeerTier::PublicPool && !is_public_text_job(&job.payload) {
            return Err(RouterError::Refused {
                reason: "public pool accepts whole-model text-only jobs".into(),
            });
        }
        let public_transport = if tier == PeerTier::PublicPool {
            Some(Arc::new(self.acquire_public_transport().await?))
        } else {
            None
        };
        if let Some(transport) = &public_transport {
            let JobSpec::Inference(spec) = &job.payload else {
                unreachable!("text job validated")
            };
            let matched_model_id = self
                .registry
                .public_pool_offers()
                .await
                .into_iter()
                .find(|(peer, caps)| *peer == peer_id && caps.model_cid.to_hex() == spec.model_cid)
                .map(|(_, caps)| caps.model_id);
            let Some(matched_model_id) = matched_model_id else {
                return Err(RouterError::Refused {
                    reason: "public provider offer is no longer eligible".into(),
                });
            };
            if self.peer_tier(&peer_id, &self.authorized_issuers()) != Some(PeerTier::PublicPool) {
                return Err(RouterError::Refused {
                    reason: "public provider offer is no longer eligible".into(),
                });
            }
            // Enforce current quarantine and refusal-backoff state right before
            // dispatch (fail closed if security evidence cannot be evaluated).
            if let Some(runtime) = &self.evidence {
                let now = unix_time_ms();
                let assessment = runtime
                    .assess_peers(&[peer_id], now)
                    .await
                    .ok()
                    .and_then(|mut list| list.pop());
                match assessment {
                    Some(a)
                        if a.class.is_routable()
                            && a.refusal_backoff_until_unix_ms
                                .is_none_or(|until| until <= now) => {}
                    _ => {
                        return Err(RouterError::Refused {
                            reason: "public provider is quarantined or in backoff".into(),
                        });
                    }
                }
            }
            let _ = matched_model_id;
            self.ensure_public_canary_qualified(peer_id, &spec.model_cid, transport.clone())
                .await?;
            // Re-check reputation after awaiting canary qualification so a
            // concurrent integrity strike or quarantine is enforced fail-closed.
            if let Some(runtime) = &self.evidence {
                let now = unix_time_ms();
                let assessment = runtime
                    .assess_peers(&[peer_id], now)
                    .await
                    .ok()
                    .and_then(|mut list| list.pop());
                match assessment {
                    Some(a)
                        if a.class.is_routable()
                            && a.refusal_backoff_until_unix_ms
                                .is_none_or(|until| until <= now) => {}
                    _ => {
                        return Err(RouterError::Refused {
                            reason: "public provider is quarantined or in backoff".into(),
                        });
                    }
                }
            }
        }
        match self
            .execute_via_peer_live_inner(
                peer_id,
                job.clone(),
                RELAY_TIMEOUT,
                tier,
                true,
                public_transport,
            )
            .await
        {
            Ok(stream) => Ok(stream),
            Err(RouterError::Relay(reason))
                if tier != PeerTier::PublicPool
                    && (reason.contains("remote does not support")
                        || reason.contains("no live relay handler installed")) =>
            {
                warn!(peer = %peer_id, %reason, "live relay unavailable; using explicit v1 batch compatibility");
                self.record_remote_outcome(
                    peer_id,
                    &job,
                    EVIDENCE_PROTOCOL_LIVE,
                    EvidenceOutcome::PreOutputDiscoveryFailure,
                    None,
                )
                .await;
                if self.peer_tier(&peer_id, &self.authorized_issuers())
                    != Some(PeerTier::TrustedCircle)
                {
                    return Err(RouterError::Refused {
                        reason: "peer trust tier changed before batch dispatch".into(),
                    });
                }
                let result = self.execute_via_peer_batch(peer_id, job.clone()).await;
                if let Err(error) = &result {
                    self.record_remote_outcome(
                        peer_id,
                        &job,
                        EVIDENCE_PROTOCOL_BATCH,
                        classify_relay_failure(error, false),
                        None,
                    )
                    .await;
                }
                result
            }
            Err(error) => {
                self.record_remote_outcome(
                    peer_id,
                    &job,
                    EVIDENCE_PROTOCOL_LIVE,
                    classify_relay_failure(&error, false),
                    None,
                )
                .await;
                Err(error)
            }
        }
    }

    async fn record_remote_outcome(
        &self,
        peer_id: PeerId,
        job: &SignedManifest<JobSpec>,
        protocol_version: &'static str,
        outcome: EvidenceOutcome,
        output_commitment: Option<[u8; 32]>,
    ) {
        let Some(runtime) = &self.evidence else {
            return;
        };
        let context = match evidence_context(
            runtime.observer_peer_id(),
            peer_id,
            job,
            protocol_version,
        ) {
            Ok(context) => context,
            Err(error) => {
                error!(peer = %peer_id, %error, "could not construct remote execution evidence");
                return;
            }
        };
        if let Err(error) = runtime.record(context, outcome, output_commitment).await {
            error!(peer = %peer_id, ?outcome, %error, "failed to persist remote execution evidence");
        }
        if outcome.is_integrity_strike() {
            if let Some(qualifier) = &self.canary_qualifier {
                let _ = qualifier.revoke(&peer_id);
            }
        }
    }

    async fn execute_via_peer_live(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
        job_timeout: Duration,
        tier: PeerTier,
    ) -> Result<(JobHandle, JobStream, ReceiptVerification), RouterError> {
        self.execute_via_peer_live_inner(peer_id, job, job_timeout, tier, true, None)
            .await
    }

    async fn execute_via_peer_live_inner(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
        job_timeout: Duration,
        tier: PeerTier,
        record_evidence: bool,
        public_transport: Option<Arc<PublicTransportLease>>,
    ) -> Result<(JobHandle, JobStream, ReceiptVerification), RouterError> {
        // Recheck after any catalog/reputation awaits, before opening a stream.
        if self.peer_tier(&peer_id, &self.authorized_issuers()) != Some(tier) {
            return Err(RouterError::Refused {
                reason: "peer trust tier changed before dispatch".into(),
            });
        }
        if tier == PeerTier::PublicPool
            && NAMED_PUBLIC_DISPATCH
                .try_with(|by_name| *by_name)
                .unwrap_or(false)
            && !self
                .public_config
                .as_ref()
                .is_some_and(|cfg| cfg.public_consume_apps_enabled())
        {
            return Err(RouterError::Refused {
                reason: crate::ollama::PUBLIC_POOL_APPS_OFF.into(),
            });
        }
        let (discovery, job) = match tier {
            PeerTier::PublicPool => {
                let transport = public_transport
                    .as_ref()
                    .ok_or_else(public_transport_unavailable)?;
                (
                    transport.discovery.clone(),
                    bind_public_manifest(job, &transport.identity)?,
                )
            }
            PeerTier::TrustedCircle => (self.phase_net.clone(), job),
            PeerTier::Local => {
                return Err(RouterError::Refused {
                    reason: "local route cannot open a peer relay".into(),
                })
            }
        };
        let manifest_hash = job
            .manifest_hash()
            .map_err(|e| RouterError::Relay(format!("manifest hash: {e}")))?;
        let job_id = JobId(manifest_hash);
        let evidence_runtime = if record_evidence {
            self.evidence.clone()
        } else {
            None
        };
        let evidence_context = evidence_runtime.as_ref().and_then(|runtime| {
            match evidence_context(
                runtime.observer_peer_id(),
                peer_id,
                &job,
                EVIDENCE_PROTOCOL_LIVE,
            ) {
                Ok(context) => Some(context),
                Err(error) => {
                    error!(peer = %peer_id, %error, "could not construct live relay evidence context");
                    None
                }
            }
        });
        let payload = serde_json::to_vec(&job)
            .map_err(|e| RouterError::Relay(format!("encode SignedManifest: {e}")))?;
        let deadline_unix_ms = unix_time_ms().saturating_add(job_timeout.as_millis() as u64);
        let mut remote = discovery
            .open_job_relay_stream(
                peer_id,
                JobRelayStreamOpen {
                    schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                    job_id: manifest_hash,
                    payload,
                    deadline_unix_ms,
                    idle_timeout_ms: 30_000,
                },
            )
            .await
            .map_err(|e| RouterError::Relay(format!("open live relay: {e}")))?;

        // Wait for the explicit decision before returning a JobStream. This
        // is the only point at which legacy fallback is safe: no worker event
        // has reached the HTTP caller yet.
        match timeout(Duration::from_secs(30), remote.next_frame()).await {
            Ok(Some(Ok(JobRelayStreamFrame {
                kind: JobRelayStreamFrameKind::Accepted,
                ..
            }))) => {}
            Ok(Some(Ok(JobRelayStreamFrame {
                kind: JobRelayStreamFrameKind::Rejected { reason },
                ..
            }))) => {
                if tier == PeerTier::PublicPool {
                    return Err(RouterError::Relay(
                        "public provider rejected request".into(),
                    ));
                }
                return Err(RouterError::Relay(format!("peer refused: {reason}")));
            }
            Ok(Some(Ok(frame))) => {
                return Err(RouterError::Relay(format!(
                    "live relay returned {:?} before acceptance",
                    frame.kind
                )));
            }
            Ok(Some(Err(error))) => {
                return Err(RouterError::Relay(format!("live relay decision: {error}")));
            }
            Ok(None) => {
                return Err(RouterError::Relay(
                    "live relay closed before decision".into(),
                ))
            }
            Err(_) => return Err(RouterError::Relay("live relay decision timed out".into())),
        }

        // A remote executor's signed result must also honour the request's
        // tool contract before it counts as a verified success.
        let tool_policy = match &job.payload {
            JobSpec::Inference(spec) => Some(tools::ToolCallPolicy::for_spec(spec)),
            _ => None,
        };
        let perf_model_cid = match &job.payload {
            JobSpec::Inference(spec) => ModelCid::from_hex(&spec.model_cid).ok(),
            _ => None,
        };
        let peer_perf = Arc::clone(&self.peer_perf);
        let canary_qualifier = self.canary_qualifier.clone();
        let stream_started = std::time::Instant::now();
        let (handle, mut producer) = JobHandle::new(job_id);
        let stream: JobStream = Box::pin(stream! {
            // Keep the identity's session lease for the entire remote stream.
            let _public_transport = public_transport;
            let mut commitment = CommitmentAccumulator::new();
            let mut expected_output_sequence = 0_u64;
            let mut terminal: Option<(JobResult, Option<String>)> = None;
            let mut progress_frames = 0_u32;
            let mut tool_calls = tools::ToolCallCollector::default();
            let mut tool_call_error: Option<String> = None;
            let mut first_token_ms: Option<u64> = None;
            let mut token_chunks: u64 = 0;

            while let Some(frame_result) = remote.next_frame().await {
                let frame = match frame_result {
                    Ok(frame) => frame,
                    Err(error) => {
                        let (output_commitment, output_chunk_count) = commitment.finalize();
                        persist_runtime_outcome(
                            &evidence_runtime,
                            &evidence_context, &canary_qualifier,
                            if output_chunk_count == 0 {
                                EvidenceOutcome::PreOutputTransportFailure
                            } else {
                                EvidenceOutcome::MidStreamTransportLoss
                            },
                            observed_commitment(output_commitment, output_chunk_count),
                        ).await;
                        yield failed_terminal_event(
                            manifest_hash,
                            output_commitment,
                            output_chunk_count,
                            format!("live relay transport verification failed: {error}"),
                        );
                        return;
                    }
                };

                match frame.kind {
                    JobRelayStreamFrameKind::Event { payload, terminal: declared_terminal } => {
                        let event: JobEvent = match serde_json::from_slice(&payload) {
                            Ok(event) => event,
                            Err(error) => {
                                let _ = remote.cancel("malformed worker event").await;
                                let (output_commitment, output_chunk_count) = commitment.finalize();
                                persist_runtime_outcome(
                                    &evidence_runtime,
                                    &evidence_context, &canary_qualifier,
                                    EvidenceOutcome::SequenceMismatch,
                                    observed_commitment(output_commitment, output_chunk_count),
                                ).await;
                                yield failed_terminal_event(
                                    manifest_hash,
                                    output_commitment,
                                    output_chunk_count,
                                    format!("decode live worker event: {error}"),
                                );
                                return;
                            }
                        };
                        match event {
                            JobEvent::Output(chunk) if !declared_terminal => {
                                if tier == PeerTier::PublicPool && chunk.kind != "token" {
                                    let _ = remote.cancel("unsupported public output").await;
                                    let (output_commitment, output_chunk_count) = commitment.finalize();
                                    persist_runtime_outcome(
                                        &evidence_runtime, &evidence_context, &canary_qualifier,
                                        EvidenceOutcome::JobMismatch,
                                        observed_commitment(output_commitment, output_chunk_count),
                                    ).await;
                                    yield failed_terminal_event(manifest_hash, output_commitment, output_chunk_count,
                                        "public provider produced nontext output".into());
                                    return;
                                }
                                if chunk.seq != expected_output_sequence {
                                    let _ = remote.cancel("invalid output sequence").await;
                                    let (output_commitment, output_chunk_count) = commitment.finalize();
                                    persist_runtime_outcome(
                                        &evidence_runtime,
                                        &evidence_context, &canary_qualifier,
                                        EvidenceOutcome::SequenceMismatch,
                                        observed_commitment(output_commitment, output_chunk_count),
                                    ).await;
                                    yield failed_terminal_event(
                                        manifest_hash,
                                        output_commitment,
                                        output_chunk_count,
                                        format!(
                                            "expected output sequence {expected_output_sequence}, got {}",
                                            chunk.seq
                                        ),
                                    );
                                    return;
                                }
                                expected_output_sequence = expected_output_sequence.saturating_add(1);
                                if chunk.kind == "token" && !chunk.data.is_empty() {
                                    if first_token_ms.is_none() {
                                        first_token_ms = Some(
                                            (stream_started.elapsed().as_millis() as u64).max(1),
                                        );
                                    }
                                    token_chunks = token_chunks.saturating_add(1);
                                }
                                commitment.update(&chunk);
                                if tool_policy.is_some() && tool_call_error.is_none() {
                                    if let Err(error) = tool_calls.observe(&chunk) {
                                        tool_call_error = Some(error);
                                    }
                                }
                                yield JobEvent::Output(chunk);
                            }
                            JobEvent::Progress(progress) if !declared_terminal => {
                                progress_frames = progress_frames.saturating_add(1);
                                if progress_frames > 1024
                                    || progress.message.as_ref().is_some_and(|m| m.len() > 1024)
                                {
                                    let _ = remote.cancel("progress frame limit exceeded").await;
                                    let (output_commitment, output_chunk_count) = commitment.finalize();
                                    persist_runtime_outcome(
                                        &evidence_runtime,
                                        &evidence_context, &canary_qualifier,
                                        EvidenceOutcome::SequenceMismatch,
                                        observed_commitment(output_commitment, output_chunk_count),
                                    ).await;
                                    yield failed_terminal_event(
                                        manifest_hash,
                                        output_commitment,
                                        output_chunk_count,
                                        "progress frame limit exceeded".to_string(),
                                    );
                                    return;
                                }
                                yield JobEvent::Progress(progress);
                            }
                            JobEvent::Final { result, error } if declared_terminal => {
                                if terminal.is_some() {
                                    let _ = remote.cancel("duplicate terminal event").await;
                                    let (output_commitment, output_chunk_count) = commitment.finalize();
                                    persist_runtime_outcome(
                                        &evidence_runtime,
                                        &evidence_context, &canary_qualifier,
                                        EvidenceOutcome::SequenceMismatch,
                                        observed_commitment(output_commitment, output_chunk_count),
                                    ).await;
                                    yield failed_terminal_event(
                                        manifest_hash,
                                        output_commitment,
                                        output_chunk_count,
                                        "duplicate terminal event".to_string(),
                                    );
                                    return;
                                }
                                terminal = Some((result, error));
                            }
                            _ => {
                                let _ = remote.cancel("event kind disagrees with terminal marker").await;
                                let (output_commitment, output_chunk_count) = commitment.finalize();
                                persist_runtime_outcome(
                                    &evidence_runtime,
                                    &evidence_context, &canary_qualifier,
                                    EvidenceOutcome::SequenceMismatch,
                                    observed_commitment(output_commitment, output_chunk_count),
                                ).await;
                                yield failed_terminal_event(
                                    manifest_hash,
                                    output_commitment,
                                    output_chunk_count,
                                    "event kind disagrees with terminal marker".to_string(),
                                );
                                return;
                            }
                        }
                    }
                    JobRelayStreamFrameKind::Receipt { payload } => {
                        let Some((terminal_result, terminal_error)) = terminal.take() else {
                            let (output_commitment, output_chunk_count) = commitment.finalize();
                            persist_runtime_outcome(
                                &evidence_runtime,
                                &evidence_context, &canary_qualifier,
                                EvidenceOutcome::MissingTerminalEvent,
                                observed_commitment(output_commitment, output_chunk_count),
                            ).await;
                            yield failed_terminal_event(
                                manifest_hash,
                                output_commitment,
                                output_chunk_count,
                                "receipt arrived without terminal event".to_string(),
                            );
                            return;
                        };
                        let (replayed_commitment, replayed_count) = commitment.finalize();
                        match verify_peer_receipt_evidence(
                            &payload,
                            manifest_hash,
                            peer_id,
                            replayed_commitment,
                            replayed_count,
                            &terminal_result,
                        ) {
                            Ok(receipt) => {
                                let tool_outcome = match (&tool_policy, &tool_call_error) {
                                    (_, Some(error)) => Err(error.clone()),
                                    (Some(policy), None) => policy
                                        .check_outcome(&receipt.result.completion, tool_calls.calls()),
                                    (None, None) => Ok(()),
                                };
                                if let Err(reason) = tool_outcome {
                                    warn!(peer = %peer_id, "live relay result violates the request's tool contract");
                                    persist_runtime_outcome(
                                        &evidence_runtime,
                                        &evidence_context, &canary_qualifier,
                                        EvidenceOutcome::JobMismatch,
                                        Some(receipt.result.output_commitment),
                                    ).await;
                                    yield failed_terminal_event(
                                        manifest_hash,
                                        receipt.result.output_commitment,
                                        receipt.result.output_chunk_count,
                                        format!("peer tool-call result violates the request: {reason}"),
                                    );
                                    return;
                                }
                                persist_runtime_outcome(
                                    &evidence_runtime,
                                    &evidence_context, &canary_qualifier,
                                    completion_outcome(&receipt.result.completion),
                                    Some(receipt.result.output_commitment),
                                ).await;
                                if record_evidence
                                    && matches!(
                                        completion_outcome(&receipt.result.completion),
                                        EvidenceOutcome::VerifiedSuccessfulCompletion
                                    )
                                {
                                    if let Some(cid) = perf_model_cid {
                                        let elapsed_ms =
                                            (stream_started.elapsed().as_millis() as u64).max(1);
                                        let ttft_ms =
                                            first_token_ms.unwrap_or(elapsed_ms).clamp(1, 600_000);
                                        // Use strictly client-observed streamed token chunks
                                        // (never provider self-reported completion_tokens).
                                        let tok_per_s_x10 = if token_chunks > 0 {
                                            ((token_chunks as u128 * 10_000) / elapsed_ms as u128)
                                                .min(100_000) as u64
                                        } else {
                                            0
                                        };
                                        if let Ok(mut map) = peer_perf.lock() {
                                            let now = std::time::Instant::now();
                                            if !map.contains_key(&(peer_id, cid))
                                                && map.len() >= MAX_TRACKED_PEER_PERF
                                            {
                                                map.retain(|_, v| {
                                                    now.saturating_duration_since(v.updated_at)
                                                        <= PEER_PERF_TTL
                                                });
                                                if map.len() >= MAX_TRACKED_PEER_PERF {
                                                    if let Some(oldest) = map
                                                        .iter()
                                                        .min_by_key(|(_, v)| v.updated_at)
                                                        .map(|(k, _)| *k)
                                                    {
                                                        map.remove(&oldest);
                                                    }
                                                }
                                            }
                                            map.entry((peer_id, cid))
                                                .and_modify(|prev| {
                                                    prev.ttft_ms = (prev.ttft_ms + ttft_ms) / 2;
                                                    if tok_per_s_x10 > 0 {
                                                        prev.tok_per_s_x10 = if prev.tok_per_s_x10
                                                            > 0
                                                        {
                                                            (prev.tok_per_s_x10 + tok_per_s_x10) / 2
                                                        } else {
                                                            tok_per_s_x10
                                                        };
                                                    }
                                                    prev.updated_at = now;
                                                })
                                                .or_insert(PeerPerfSample {
                                                    ttft_ms,
                                                    tok_per_s_x10,
                                                    updated_at: now,
                                                });
                                        }
                                    }
                                }
                                producer.deliver_receipt(receipt);
                                yield JobEvent::Final {
                                    result: terminal_result,
                                    error: terminal_error,
                                };
                                let _ = remote.acknowledge_receipt().await;
                            }
                            Err(error) => {
                                warn!(peer = %peer_id, %error, "live relay receipt verification failed");
                                persist_runtime_outcome(
                                    &evidence_runtime,
                                    &evidence_context, &canary_qualifier,
                                    classify_receipt_failure(&error),
                                    observed_commitment(replayed_commitment, replayed_count),
                                ).await;
                                yield failed_terminal_event(
                                    manifest_hash,
                                    replayed_commitment,
                                    replayed_count,
                                    error,
                                );
                            }
                        }
                        return;
                    }
                    JobRelayStreamFrameKind::Failed { reason } => {
                        let (output_commitment, output_chunk_count) = commitment.finalize();
                        persist_runtime_outcome(
                            &evidence_runtime,
                            &evidence_context, &canary_qualifier,
                            live_failure_outcome(&reason, output_chunk_count),
                            observed_commitment(output_commitment, output_chunk_count),
                        ).await;
                        yield failed_terminal_event(
                            manifest_hash,
                            output_commitment,
                            output_chunk_count,
                            format!("serving peer failed: {reason}"),
                        );
                        return;
                    }
                    JobRelayStreamFrameKind::Accepted | JobRelayStreamFrameKind::Rejected { .. } => {
                        let (output_commitment, output_chunk_count) = commitment.finalize();
                        persist_runtime_outcome(
                            &evidence_runtime,
                            &evidence_context, &canary_qualifier,
                            EvidenceOutcome::SequenceMismatch,
                            observed_commitment(output_commitment, output_chunk_count),
                        ).await;
                        yield failed_terminal_event(
                            manifest_hash,
                            output_commitment,
                            output_chunk_count,
                            "duplicate live relay decision".to_string(),
                        );
                        return;
                    }
                }
            }

            let (output_commitment, output_chunk_count) = commitment.finalize();
            persist_runtime_outcome(
                &evidence_runtime,
                &evidence_context, &canary_qualifier,
                if terminal.is_some() {
                    EvidenceOutcome::MissingReceipt
                } else {
                    EvidenceOutcome::MissingTerminalEvent
                },
                observed_commitment(output_commitment, output_chunk_count),
            ).await;
            yield failed_terminal_event(
                manifest_hash,
                output_commitment,
                output_chunk_count,
                "live relay ended without a verified receipt".to_string(),
            );
        });
        Ok((handle, stream, ReceiptVerification::Pending))
    }

    /// Build a synthetic `(JobHandle, JobStream)` pair backed by the legacy
    /// v1 request/response wire. This path is explicitly labeled compatibility
    /// behavior and never masquerades as genuine first-token streaming.
    async fn execute_via_peer_batch(
        &self,
        peer_id: PeerId,
        job: SignedManifest<JobSpec>,
    ) -> Result<(JobHandle, JobStream, ReceiptVerification), RouterError> {
        // Compute the JobId up front (mirrors what a local worker would
        // do via manifest_hash) so the caller's NDJSON loop can log it.
        let manifest_hash = job
            .manifest_hash()
            .map_err(|e| RouterError::Relay(format!("manifest hash: {e}")))?;
        let job_id = JobId(manifest_hash);

        // Encode the request payload as JSON. We initially tried bincode
        // 1.x but `SignedManifest` has `expires_at: Option<DateTime<Utc>>`
        // with `#[serde(skip_serializing_if = "Option::is_none")]`, which
        // bincode 1.x can't roundtrip. JSON costs us a few extra bytes on
        // the wire (~1-2KB per relay request) in exchange for compatibility
        // with every serde-friendly type — fine for v0.1.
        let payload = serde_json::to_vec(&job)
            .map_err(|e| RouterError::Relay(format!("encode SignedManifest: {e}")))?;
        let request = JobRelayRequest { payload };

        info!(
            peer = %peer_id,
            job = %job_id,
            payload_bytes = request.payload.len(),
            "relay: sending job to peer"
        );

        // Fire-and-await with a wall-clock cap.
        let response = timeout(
            RELAY_TIMEOUT,
            self.phase_net.send_job_relay(peer_id, request),
        )
        .await
        .map_err(|_| RouterError::Relay(format!("peer {peer_id} relay timed out")))?
        .map_err(|e| RouterError::Relay(format!("send_job_relay: {e}")))?;

        let (events_bytes, receipt_bytes) = match response {
            JobRelayResponse::Ok { events, receipt } => (events, receipt),
            JobRelayResponse::Err { reason } => {
                return Err(RouterError::Relay(format!("peer refused: {reason}")));
            }
        };

        let events: Vec<JobEvent> = serde_json::from_slice(&events_bytes)
            .map_err(|e| RouterError::Relay(format!("decode peer events: {e}")))?;
        debug!(
            peer = %peer_id,
            job = %job_id,
            count = events.len(),
            "relay: peer returned event batch"
        );

        // A legacy batch is usable in v0.2 only when its receipt is fully
        // security-equivalent: exact signed result, job, PeerId, sequence,
        // terminal, commitment, and chunk-count bindings must all pass.
        let receipt =
            require_verified_peer_batch_receipt(&receipt_bytes, &events, manifest_hash, peer_id)?;
        if let JobSpec::Inference(spec) = &job.payload {
            if let Err(reason) = batch_tool_outcome(spec, &events, &receipt.result.completion) {
                self.record_remote_outcome(
                    peer_id,
                    &job,
                    EVIDENCE_PROTOCOL_BATCH,
                    EvidenceOutcome::JobMismatch,
                    Some(receipt.result.output_commitment),
                )
                .await;
                return Err(RouterError::Relay(format!(
                    "peer tool-call result violates the request: {reason}"
                )));
            }
        }
        self.record_remote_outcome(
            peer_id,
            &job,
            EVIDENCE_PROTOCOL_BATCH,
            completion_outcome(&receipt.result.completion),
            Some(receipt.result.output_commitment),
        )
        .await;

        // Synthesize the handle/stream pair. SEC-05: if the peer shipped a
        // receipt, deliver it through the handle so the Ollama layer's
        // `handle.finish()` resolves with the real `SignedReceipt` (matching
        // the local path) instead of `WorkerError::Dropped`.
        let (handle, mut producer) = JobHandle::new(job_id);
        producer.deliver_receipt(receipt);
        let stream: JobStream = Box::pin(stream! {
            // Keep the producer alive for the duration of the stream so the
            // delivered receipt remains available to `handle.finish()`.
            let _producer = producer;
            for ev in events {
                yield ev;
            }
        });
        Ok((handle, stream, ReceiptVerification::Verified))
    }

    /// Run a bounded check without exposing either execution's output to a caller.
    pub async fn check_redundant_execution(
        &self,
        job: SignedManifest<JobSpec>,
        primary_peer: PeerId,
        duplicate_peer: PeerId,
        _eligibility: DeterministicVerificationEligibility,
    ) -> Result<RedundantCheckResult, RouterError> {
        if !self.redundant_config.enabled || self.evidence.is_none() {
            return Ok(RedundantCheckResult::SkippedDisabled);
        }
        let pair = SpotCheckPair {
            primary: primary_peer,
            validator: duplicate_peer,
        };
        if !self.spot_check_peers_allowed(pair) {
            return Err(RouterError::Refused {
                reason: "spot checks require two distinct authorized remote peers".to_string(),
            });
        }
        validate_redundant_job_eligibility(&job.payload)?;
        let manifest_hash = job
            .manifest_hash()
            .map_err(|error| RouterError::Relay(format!("manifest hash: {error}")))?;
        if !redundant_sample_selected(
            &self.identity,
            manifest_hash,
            self.redundant_config.sample_cap_permille,
        ) {
            return Ok(RedundantCheckResult::SkippedSampling);
        }
        let Ok(_permit) = Arc::clone(&self.redundant_gate).try_acquire_owned() else {
            return Ok(RedundantCheckResult::SkippedBusy);
        };

        let comparison = timeout(SPOT_CHECK_TIMEOUT, async {
            let capability_digest = self.spot_check_capabilities(pair, &job).await?;
            let job = &job;
            let checked_output =
                |peer| async move { self.spot_check_peer_output(peer, job).await.ok_or(()) };
            let (primary, validator) =
                tokio::try_join!(checked_output(pair.primary), checked_output(pair.validator))
                    .ok()?;
            Some(SpotCheckComparison {
                primary,
                validator,
                capability_digest,
            })
        })
        .await
        .ok()
        .flatten();
        Ok(self.record_spot_check(pair, &job, comparison).await)
    }

    async fn record_spot_check(
        &self,
        pair: SpotCheckPair,
        job: &SignedManifest<JobSpec>,
        comparison: Option<SpotCheckComparison>,
    ) -> RedundantCheckResult {
        let Some(evidence) = &self.evidence else {
            return RedundantCheckResult::Incomparable;
        };
        let Some(comparison) = comparison else {
            self.record_remote_outcome(
                pair.primary,
                job,
                EVIDENCE_PROTOCOL_REDUNDANT,
                EvidenceOutcome::RedundantExecutionIncomparableResult,
                None,
            )
            .await;
            return RedundantCheckResult::Incomparable;
        };
        let Ok(context) = evidence_context(
            evidence.observer_peer_id(),
            pair.primary,
            job,
            SPOT_CHECK_METHOD,
        ) else {
            return RedundantCheckResult::Incomparable;
        };
        let (outcome, result) = compare_spot_check(pair.validator, &comparison);
        match evidence
            .record(context, outcome, Some(comparison.primary.commitment))
            .await
        {
            Ok(_) => result,
            Err(error) => {
                warn!(%error, "could not persist verified spot-check evidence");
                RedundantCheckResult::Incomparable
            }
        }
    }
}

fn unix_time_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

fn validate_redundant_job_eligibility(job: &JobSpec) -> Result<(), RouterError> {
    match job {
        // Tool calls are side-effect requests the client executes; sampling
        // them twice has no agreed equivalence contract, and a duplicate
        // dispatch would hand tool definitions to a second executor.
        JobSpec::Inference(spec) if spec.uses_tools() => Err(RouterError::Relay(
            "spot checks are disabled for tool-calling requests".to_string(),
        )),
        JobSpec::Inference(spec)
            if spec.resume_from.is_none()
                && matches!(spec.max_tokens, Some(1..=MAX_SPOT_CHECK_TOKENS))
                && spec.sampling.params.get("temperature").and_then(|value| value.parse::<f64>().ok()) == Some(0.0)
                && spec
                    .sampling
                    .params
                    .get("seed")
                    .is_some_and(|seed| seed.parse::<u32>().is_ok())
                && ModelCid::from_hex(&spec.model_cid).is_ok()
                && spec.messages.iter().all(|message| message.images.is_empty())
                && spec.messages.iter().fold(
                    spec.prompt.as_ref().map_or(0, String::len),
                    |bytes, message| bytes.saturating_add(message.content.len())
                ) <= MAX_SPOT_CHECK_INPUT_BYTES =>
        {
            Ok(())
        }
        JobSpec::Inference(_) => Err(RouterError::Relay(
            "spot checks require bounded, non-resumed text inference with an exact model CID, a fixed seed, and zero temperature".to_string(),
        )),
        JobSpec::Embedding(_) => Err(RouterError::Relay(
            "embedding redundancy is disabled until an approved numeric-tolerance and backend-equivalence contract exists; byte commitments are not a cross-backend correctness metric".to_string(),
        )),
        JobSpec::Wasm(_) => Err(RouterError::Relay(
            "redundant verification is not supported for WASM jobs".to_string(),
        )),
        _ => Err(RouterError::Relay(
            "redundant verification is not supported for this job kind".to_string(),
        )),
    }
}

fn redundant_sample_selected(
    identity: &NodeIdentity,
    manifest_hash: [u8; 32],
    sample_cap_permille: u16,
) -> bool {
    if sample_cap_permille == 0 {
        return false;
    }
    if sample_cap_permille >= 1_000 {
        return true;
    }
    let mut material = Vec::with_capacity(REDUNDANT_SAMPLE_DOMAIN.len() + manifest_hash.len());
    material.extend_from_slice(REDUNDANT_SAMPLE_DOMAIN);
    material.extend_from_slice(&manifest_hash);
    let keyed_sample = identity.sign(&material).to_bytes();
    let draw = u64::from_be_bytes(keyed_sample[..8].try_into().expect("signature is 64 bytes"));
    let threshold = (u128::from(u64::MAX) + 1) * u128::from(sample_cap_permille) / 1_000;
    u128::from(draw) < threshold
}

/// Hash canonical text bytes without storing text or depending on chunk boundaries.
#[derive(Default)]
struct SpotCheckTranscript {
    digest: Sha256,
    bytes: usize,
    chunks: u64,
    terminal: Option<[u8; 32]>,
    invalid: bool,
}

impl SpotCheckTranscript {
    fn observe(&mut self, event: &JobEvent) {
        if self.invalid || self.terminal.is_some() {
            self.invalid = true;
            return;
        }
        match event {
            JobEvent::Output(chunk)
                if chunk.kind == "token"
                    && chunk.seq == self.chunks
                    && std::str::from_utf8(&chunk.data).is_ok() =>
            {
                self.bytes = self.bytes.saturating_add(chunk.data.len());
                self.chunks += 1;
                if self.bytes > MAX_SPOT_CHECK_OUTPUT_BYTES
                    || self.chunks > MAX_SPOT_CHECK_OUTPUT_CHUNKS
                {
                    self.invalid = true;
                } else {
                    self.digest.update(&chunk.data);
                }
            }
            JobEvent::Progress(_) => {}
            JobEvent::Final { result, error }
                if error.is_none()
                    && matches!(result.completion, Completion::Stop | Completion::Length)
                    && result.output_chunk_count == self.chunks
                    && self.bytes > 0 =>
            {
                self.terminal = Some(result.output_commitment);
            }
            _ => self.invalid = true,
        }
    }

    fn finish(self) -> Option<SpotCheckOutput> {
        if self.invalid {
            return None;
        }
        Some(SpotCheckOutput {
            commitment: self.terminal?,
            text_digest: self.digest.finalize().into(),
        })
    }
}

fn compare_spot_check(
    validator_peer: PeerId,
    comparison: &SpotCheckComparison,
) -> (EvidenceOutcome, RedundantCheckResult) {
    let evidence = SpotCheckEvidence {
        validator_peer,
        validator_commitment: comparison.validator.commitment,
        primary_text_digest: comparison.primary.text_digest,
        validator_text_digest: comparison.validator.text_digest,
        capability_digest: comparison.capability_digest,
    };
    if evidence.primary_text_digest == evidence.validator_text_digest {
        (
            EvidenceOutcome::VerifiedSpotCheckAgreement(evidence),
            RedundantCheckResult::Agreement {
                commitment: comparison.primary.commitment,
            },
        )
    } else {
        (
            EvidenceOutcome::VerifiedSpotCheckDisagreement(evidence),
            RedundantCheckResult::Disagreement {
                primary_commitment: comparison.primary.commitment,
                duplicate_commitment: comparison.validator.commitment,
            },
        )
    }
}

fn capabilities_are_redundancy_equivalent(
    primary: &ModelCapabilities,
    duplicate: &ModelCapabilities,
) -> bool {
    primary.model_cid == duplicate.model_cid
        && primary.backend == duplicate.backend
        && primary.quantization == duplicate.quantization
        && primary.context_length == duplicate.context_length
}

fn evidence_context(
    observer_peer_id: PeerId,
    remote_peer_id: PeerId,
    job: &SignedManifest<JobSpec>,
    protocol_version: &'static str,
) -> Result<EvidenceContext, String> {
    let job_spec_hash = job
        .manifest_hash()
        .map_err(|error| format!("manifest hash: {error}"))?;
    let model_cid = match &job.payload {
        JobSpec::Inference(spec) => ModelCid::from_hex(&spec.model_cid),
        JobSpec::Embedding(spec) => ModelCid::from_hex(&spec.model_cid),
        JobSpec::Wasm(_) => return Err("WASM is not routable through LUCID peers".to_string()),
        _ => return Err("unsupported LUCID evidence job kind".to_string()),
    }
    .map_err(|error| format!("evidence model CID: {error}"))?;
    Ok(EvidenceContext {
        observer_peer_id,
        remote_peer_id,
        job_spec_hash,
        job_class: job.payload.kind(),
        model_cid,
        protocol_version: protocol_version.to_string(),
        software_version: EVIDENCE_SOFTWARE_VERSION.to_string(),
        observed_at_unix_ms: unix_time_ms(),
    })
}

async fn persist_runtime_outcome(
    runtime: &Option<Arc<EvidenceRuntime>>,
    context: &Option<EvidenceContext>,
    canary_qualifier: &Option<Arc<crate::public_guard::CanaryQualifier>>,
    outcome: EvidenceOutcome,
    output_commitment: Option<[u8; 32]>,
) {
    if outcome.is_integrity_strike() {
        if let (Some(qualifier), Some(ctx)) = (canary_qualifier, context) {
            let _ = qualifier.revoke(&ctx.remote_peer_id);
        }
    }
    let (Some(runtime), Some(context)) = (runtime, context) else {
        return;
    };
    if let Err(error) = runtime
        .record(context.clone(), outcome, output_commitment)
        .await
    {
        error!(?outcome, %error, "failed to persist remote execution evidence");
    }
}

fn observed_commitment(commitment: [u8; 32], chunk_count: u64) -> Option<[u8; 32]> {
    (chunk_count > 0).then_some(commitment)
}

/// Check a verified batch against the request's tool contract.
fn batch_tool_outcome(
    spec: &phase_protocol::InferenceJobSpec,
    events: &[JobEvent],
    completion: &Completion,
) -> Result<(), String> {
    let mut calls = tools::ToolCallCollector::default();
    for event in events {
        if let JobEvent::Output(chunk) = event {
            calls.observe(chunk)?;
        }
    }
    tools::ToolCallPolicy::for_spec(spec).check_outcome(completion, calls.calls())
}

fn completion_outcome(completion: &Completion) -> EvidenceOutcome {
    match completion {
        Completion::Stop | Completion::Length | Completion::ToolCalls => {
            EvidenceOutcome::VerifiedSuccessfulCompletion
        }
        Completion::Cancelled => EvidenceOutcome::VerifiedCancellation,
        Completion::Error => EvidenceOutcome::VerifiedWorkerError,
        _ => EvidenceOutcome::VerifiedWorkerError,
    }
}

fn classify_receipt_failure(reason: &str) -> EvidenceOutcome {
    let reason = reason.to_ascii_lowercase();
    if reason.contains("no terminal receipt") || reason.contains("no receipt") {
        EvidenceOutcome::MissingReceipt
    } else if reason.contains("signature")
        || reason.contains("receipt schema")
        || reason.contains("receipt failed to decode")
    {
        EvidenceOutcome::InvalidReceiptSignature
    } else if reason.contains("worker key") || reason.contains("peerid") {
        EvidenceOutcome::SignerPeerIdMismatch
    } else if reason.contains("job_id") || reason.contains("job result") {
        EvidenceOutcome::JobMismatch
    } else if reason.contains("job_spec_hash") || reason.contains("manifest") {
        EvidenceOutcome::ManifestMismatch
    } else if reason.contains("chunk count") {
        EvidenceOutcome::ChunkCountMismatch
    } else if reason.contains("commitment") || reason.contains("delivered output") {
        EvidenceOutcome::OutputCommitmentMismatch
    } else {
        EvidenceOutcome::InvalidReceiptSignature
    }
}

/// Evidence for a `Failed` frame on an accepted live relay. A job that gave
/// up in the serving peer's slot queue before any output is load, not a
/// transport fault, so it is recorded like a busy refusal.
fn live_failure_outcome(reason: &str, output_chunk_count: u64) -> EvidenceOutcome {
    if output_chunk_count == 0 && reason.starts_with("busy") {
        EvidenceOutcome::CapacityRefusal
    } else if output_chunk_count == 0 && reason.starts_with(POLICY_REFUSAL_PREFIX) {
        EvidenceOutcome::PolicyRefusal
    } else if output_chunk_count == 0 {
        EvidenceOutcome::PreOutputTransportFailure
    } else {
        EvidenceOutcome::MidStreamTransportLoss
    }
}

fn classify_relay_failure(error: &RouterError, output_started: bool) -> EvidenceOutcome {
    let reason = error.to_string().to_ascii_lowercase();
    if reason.contains("remote does not support")
        || reason.contains("no live relay handler installed")
        || reason.contains("discovery")
    {
        EvidenceOutcome::PreOutputDiscoveryFailure
    } else if reason.contains("peer refused") || reason.contains("policy") {
        if reason.contains("busy") || reason.contains("capacity") || reason.contains("concurrent") {
            EvidenceOutcome::CapacityRefusal
        } else {
            EvidenceOutcome::PolicyRefusal
        }
    } else if reason.contains("timed out") || reason.contains("deadline") {
        EvidenceOutcome::DeadlineTimeout
    } else if reason.contains("no terminal receipt") || reason.contains("no receipt") {
        EvidenceOutcome::MissingReceipt
    } else if reason.contains("signature")
        || reason.contains("receipt schema")
        || reason.contains("receipt failed to decode")
    {
        EvidenceOutcome::InvalidReceiptSignature
    } else if reason.contains("worker key") || reason.contains("peerid") {
        EvidenceOutcome::SignerPeerIdMismatch
    } else if reason.contains("job_id") || reason.contains("job result") {
        EvidenceOutcome::JobMismatch
    } else if reason.contains("job_spec_hash") || reason.contains("manifest") {
        EvidenceOutcome::ManifestMismatch
    } else if reason.contains("chunk count") {
        EvidenceOutcome::ChunkCountMismatch
    } else if reason.contains("commitment") || reason.contains("delivered output") {
        EvidenceOutcome::OutputCommitmentMismatch
    } else if reason.contains("sequence")
        || reason.contains("decode peer events")
        || reason.contains("reordered")
        || reason.contains("duplicate terminal")
        || reason.contains("after terminal")
    {
        EvidenceOutcome::SequenceMismatch
    } else if reason.contains("missing terminal") || reason.contains("without terminal") {
        EvidenceOutcome::MissingTerminalEvent
    } else if reason.contains("receipt") {
        classify_receipt_failure(&reason)
    } else if output_started {
        EvidenceOutcome::MidStreamTransportLoss
    } else {
        EvidenceOutcome::PreOutputTransportFailure
    }
}

fn failed_terminal_event(
    manifest_hash: [u8; 32],
    output_commitment: [u8; 32],
    output_chunk_count: u64,
    error: String,
) -> JobEvent {
    JobEvent::Final {
        result: JobResult {
            job_spec_hash: manifest_hash,
            output_commitment,
            output_chunk_count,
            completion: Completion::Error,
            resumption: None,
            metrics: JobMetrics::default(),
        },
        error: Some(error),
    }
}

fn cancelled_terminal_event(manifest_hash: [u8; 32]) -> JobEvent {
    let (output_commitment, output_chunk_count) = CommitmentAccumulator::new().finalize();
    JobEvent::Final {
        result: JobResult {
            job_spec_hash: manifest_hash,
            output_commitment,
            output_chunk_count,
            completion: Completion::Cancelled,
            resumption: None,
            metrics: JobMetrics::default(),
        },
        error: None,
    }
}

/// Keep an execution slot for as long as the worker stream is consumed. The
/// slot is released when the stream ends or is dropped.
fn stream_holding_permit(mut inner: JobStream, permit: SlotPermit) -> JobStream {
    Box::pin(stream! {
        let _permit = permit;
        while let Some(event) = futures::StreamExt::next(&mut inner).await {
            yield event;
        }
    })
}

/// How often a queued local job re-reports its position. Keeps HTTP
/// clients and proxies from timing out an idle response while it waits.
const LOCAL_QUEUE_HEARTBEAT: Duration = Duration::from_secs(10);

enum LocalQueueStep {
    Granted(SlotPermit),
    Position(queue::QueueStatus),
    Finished(JobEvent),
}

/// A local job that has to wait for a slot. Returns at once, so the HTTP
/// layer can start its response and stream the queue position; the job goes
/// to the worker when a slot frees and keeps it until the stream ends or is
/// dropped. The returned handle cancels the wait or the running job, and
/// resolves to the worker's own signed receipt.
fn queued_local_execution(
    worker: Arc<dyn DynWorker>,
    job: SignedManifest<JobSpec>,
    mut ticket: QueueTicket,
    local_only: bool,
) -> Result<RoutedExecution, RouterError> {
    let manifest_hash = job
        .manifest_hash()
        .map_err(|e| WorkerError::BadManifest(format!("manifest hash: {e}")))?;
    // A queued job must still reach the worker before its manifest expires.
    let job_deadline = job.expires_at.map(|expires_at| {
        let remaining = (expires_at - chrono::Utc::now())
            .to_std()
            .unwrap_or_default();
        TokioInstant::now() + remaining
    });
    let wait_deadline = ticket.wait_deadline(job_deadline);
    let (handle, mut producer) = JobHandle::new(JobId(manifest_hash));
    let stream: JobStream = Box::pin(stream! {
        let queue_failure = |reason: &str| {
            let (commitment, count) = CommitmentAccumulator::new().finalize();
            failed_terminal_event(manifest_hash, commitment, count, reason.to_string())
        };
        yield JobEvent::Progress(queue::queued_progress(ticket.status()));
        let mut heartbeat = tokio::time::interval_at(
            TokioInstant::now() + LOCAL_QUEUE_HEARTBEAT,
            LOCAL_QUEUE_HEARTBEAT,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let permit = loop {
            let step = tokio::select! {
                biased;
                _ = producer.cancelled() => {
                    LocalQueueStep::Finished(cancelled_terminal_event(manifest_hash))
                }
                update = ticket.next_update_before(wait_deadline) => match update {
                    Some(TicketUpdate::Granted(permit)) => LocalQueueStep::Granted(permit),
                    Some(TicketUpdate::Moved(status)) => LocalQueueStep::Position(status),
                    Some(TicketUpdate::Closed) => LocalQueueStep::Finished(queue_failure("busy: slot queue closed")),
                    None => LocalQueueStep::Finished(queue_failure(QUEUE_WAIT_TIMEOUT_REASON)),
                },
                _ = heartbeat.tick() => {
                    ticket.refresh();
                    LocalQueueStep::Position(ticket.status())
                }
            };
            match step {
                LocalQueueStep::Granted(permit) => break permit,
                LocalQueueStep::Position(status) => {
                    yield JobEvent::Progress(queue::queued_progress(status));
                }
                LocalQueueStep::Finished(event) => {
                    drop(ticket);
                    yield event;
                    return;
                }
            }
        };
        drop(ticket);
        yield JobEvent::Progress(queue::dispatched_progress());

        // A slow reader can suspend us at the progress yield past the deadline.
        if TokioInstant::now() >= wait_deadline
            || job.expires_at.is_some_and(|expiry| expiry <= chrono::Utc::now())
        {
            drop(permit);
            yield queue_failure(QUEUE_WAIT_TIMEOUT_REASON);
            return;
        }

        let dispatched = tokio::select! {
            biased;
            _ = producer.cancelled() => None,
            // The posture travels with the job through the wait: by now the
            // slice plan may differ from the one routing saw.
            result = dispatch_with_local_only(local_only, || worker.execute_boxed(job)) => Some(result),
        };
        let (inner_handle, mut inner_stream) = match dispatched {
            None => {
                yield cancelled_terminal_event(manifest_hash);
                return;
            }
            Some(Ok(execution)) => execution,
            Some(Err(error)) => {
                let (commitment, count) = CommitmentAccumulator::new().finalize();
                yield failed_terminal_event(
                    manifest_hash,
                    commitment,
                    count,
                    format!("local worker dispatch failed: {error}"),
                );
                return;
            }
        };
        let mut cancel_forwarded = false;
        loop {
            let next = tokio::select! {
                biased;
                _ = producer.cancelled(), if !cancel_forwarded => None,
                event = futures::StreamExt::next(&mut inner_stream) => Some(event),
            };
            match next {
                None => {
                    inner_handle.cancel();
                    cancel_forwarded = true;
                }
                Some(None) => break,
                Some(Some(event)) => yield event,
            }
        }
        // The worker signed its receipt before its terminal event; relay it
        // unchanged so the caller verifies the worker's own signature.
        if let Ok(receipt) = inner_handle.finish().await {
            producer.deliver_receipt(receipt);
        }
        drop(permit);
    });
    Ok((handle, stream, ReceiptVerification::Local))
}

fn verify_peer_receipt_evidence(
    receipt_bytes: &[u8],
    manifest_hash: [u8; 32],
    peer_id: PeerId,
    replayed_commitment: [u8; 32],
    replayed_count: u64,
    terminal_result: &JobResult,
) -> Result<SignedReceipt<JobResult>, String> {
    if receipt_bytes.is_empty() {
        return Err("peer returned no terminal receipt".to_string());
    }
    let receipt: SignedReceipt<JobResult> = serde_json::from_slice(receipt_bytes)
        .map_err(|error| format!("receipt failed to decode: {error}"))?;
    if receipt.schema_version != phase_receipt::SCHEMA_VERSION {
        return Err(format!(
            "unsupported receipt schema {}; expected {}",
            receipt.schema_version,
            phase_receipt::SCHEMA_VERSION
        ));
    }
    receipt
        .verify()
        .map_err(|error| format!("receipt signature verification failed: {error}"))?;
    if receipt.job_id_bytes() != Some(manifest_hash) {
        return Err("receipt job_id does not match dispatched manifest".to_string());
    }
    if worker_pubkey_to_peer_id(&receipt.worker_pubkey) != Some(peer_id) {
        return Err("receipt worker key does not match dispatched PeerId".to_string());
    }
    if terminal_result.job_spec_hash != manifest_hash
        || receipt.result.job_spec_hash != manifest_hash
    {
        return Err("terminal/receipt job_spec_hash does not match manifest".to_string());
    }
    if replayed_count != terminal_result.output_chunk_count {
        return Err("delivered output chunk count does not match terminal result".to_string());
    }
    if replayed_commitment != terminal_result.output_commitment {
        return Err("delivered output does not match terminal commitment".to_string());
    }
    if receipt.result != *terminal_result {
        return Err("signed receipt job result does not exactly match terminal result".to_string());
    }
    Ok(receipt)
}

/// SEC-05: verify a peer-served `SignedReceipt<JobResult>` and bind it to the
/// dispatched job and delivering peer.
///
/// Checks, in order:
/// 1. **Signature** — `receipt.verify()` proves the `worker_pubkey` signed
///    this exact `(job_id, JobResult)`.
/// 2. **job_id bind** — `receipt.job_id` must equal the `manifest_hash` we
///    dispatched (a malicious worker can sign any job_id it likes, so this
///    pins the receipt to *our* request).
/// 3. **worker-pubkey → PeerId bind** — the Ed25519 `worker_pubkey` must
///    derive to the libp2p `PeerId` we dispatched to (same primitive as
///    `registry.rs::peer_id_from_ed25519_pubkey`), so a third party can't
///    relay someone else's valid receipt.
/// 4. **commitment replay** — recompute the `CommitmentAccumulator` over the
///    received `OutputChunk`s and compare to the signed
///    `result.output_commitment` (+ chunk count), detecting tampered or
///    truncated output.
#[cfg(test)]
fn verify_peer_receipt(
    receipt_bytes: &[u8],
    events: &[JobEvent],
    manifest_hash: [u8; 32],
    peer_id: PeerId,
) -> ReceiptVerification {
    if receipt_bytes.is_empty() {
        warn!(peer = %peer_id, "relay: peer returned no receipt (pre-SEC-05 node) — unverifiable");
        return ReceiptVerification::Unverifiable;
    }
    match verified_peer_receipt_from_events(receipt_bytes, events, manifest_hash, peer_id) {
        Ok(_) => {
            debug!(peer = %peer_id, job = %JobId(manifest_hash), "relay: receipt verified + bound");
            ReceiptVerification::Verified
        }
        Err(error) => {
            warn!(peer = %peer_id, %error, "relay: receipt verification FAILED");
            ReceiptVerification::Failed
        }
    }
}

fn verified_peer_receipt_from_events(
    receipt_bytes: &[u8],
    events: &[JobEvent],
    manifest_hash: [u8; 32],
    peer_id: PeerId,
) -> Result<SignedReceipt<JobResult>, String> {
    let mut acc = CommitmentAccumulator::new();
    let mut final_result: Option<&JobResult> = None;
    let mut expected_output_sequence = 0_u64;
    for event in events {
        match event {
            JobEvent::Output(chunk)
                if final_result.is_none() && chunk.seq == expected_output_sequence =>
            {
                expected_output_sequence = expected_output_sequence.saturating_add(1);
                acc.update(chunk);
            }
            JobEvent::Progress(_) if final_result.is_none() => {}
            JobEvent::Final { result, .. } if final_result.is_none() => {
                final_result = Some(result);
            }
            JobEvent::Output(chunk) if final_result.is_none() => {
                return Err(format!(
                    "output sequence mismatch: expected {expected_output_sequence}, got {}",
                    chunk.seq
                ));
            }
            JobEvent::Final { .. } => return Err("duplicate terminal event".to_string()),
            JobEvent::Output(_) | JobEvent::Progress(_) => {
                return Err("event occurred after terminal event".to_string());
            }
            _ => {}
        }
    }
    let terminal_result = final_result.ok_or_else(|| "missing terminal event".to_string())?;
    let (replayed_commitment, replayed_count) = acc.finalize();
    verify_peer_receipt_evidence(
        receipt_bytes,
        manifest_hash,
        peer_id,
        replayed_commitment,
        replayed_count,
        terminal_result,
    )
}

/// Enforce the v1 compatibility boundary used by
/// [`Router::execute_via_peer_batch`]. Classification remains useful for
/// observability, but a legacy batch is never executable unless its receipt
/// and complete event transcript are fully verified.
fn require_verified_peer_batch_receipt(
    receipt_bytes: &[u8],
    events: &[JobEvent],
    manifest_hash: [u8; 32],
    peer_id: PeerId,
) -> Result<SignedReceipt<JobResult>, RouterError> {
    verified_peer_receipt_from_events(receipt_bytes, events, manifest_hash, peer_id)
        .map_err(RouterError::Relay)
}

/// Derive a libp2p `PeerId` from a hex-encoded Ed25519 verifying key (the
/// `worker_pubkey` field of a `SignedReceipt`). Same primitive as
/// `registry.rs::peer_id_from_ed25519_pubkey`, adapted for the hex input the
/// receipt carries. Returns `None` on malformed hex / invalid key bytes.
fn worker_pubkey_to_peer_id(pubkey_hex: &str) -> Option<PeerId> {
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let bytes = hex_decode_32(pubkey_hex)?;
    let ed = ed25519::PublicKey::try_from_bytes(&bytes).ok()?;
    let pk: PublicKey = ed.into();
    Some(PeerId::from(pk))
}

fn node_identity_peer_id(identity: &NodeIdentity) -> PeerId {
    use phase_net::libp2p_identity::{ed25519, PublicKey};
    let bytes = identity.verifying_key().to_bytes();
    let key = ed25519::PublicKey::try_from_bytes(&bytes)
        .expect("NodeIdentity always contains a valid Ed25519 public key");
    PeerId::from(PublicKey::from(key))
}

/// Decode exactly 32 bytes from a lowercase/uppercase hex string. `None` if
/// the length is wrong or any nibble is non-hex.
fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = s.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[2 * i] as char).to_digit(16)?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16)?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// Stringify a [`PauseReason`] for the HTTP body. Stable, human-readable —
/// the operator pastes this into a bug report.
fn pause_reason_string(reason: &PauseReason) -> String {
    match reason {
        PauseReason::Manual => "operator paused (manual)".to_string(),
        PauseReason::OnBattery => "on battery".to_string(),
        PauseReason::ThermalLimit {
            current_c,
            threshold_c,
        } => {
            format!("thermal limit hit ({current_c} °C >= {threshold_c} °C)")
        }
        PauseReason::OutsideTimeWindow => "outside serving time window".to_string(),
        PauseReason::ConcurrencyLimit => "concurrency limit reached".to_string(),
        PauseReason::ModelNotInAllowlist { model_id } => {
            format!("model '{model_id}' not in operator allowlist")
        }
        PauseReason::SystemPaused => "system paused".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Inbound relay handler (serving side)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemoteReplayKey {
    signer_pubkey: String,
    manifest_hash: [u8; 32],
}

/// Process-local, fail-closed replay admission shared by v1 and v2. Entries
/// remain until the signed manifest expires; when the bounded table is full of
/// still-valid entries, new work is refused rather than evicting replay proof.
/// Restart persistence remains an explicit residual risk for this release.
#[derive(Default)]
struct RemoteReplayCache {
    expires_at_unix_ms: AsyncMutex<HashMap<RemoteReplayKey, i64>>,
}

#[derive(Clone)]
struct InboundRelayContext {
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    /// Execution slots shared by v1, v2 and (in the daemon) local dispatch.
    /// Its remote ceiling follows `max_concurrent_remote_jobs` live.
    slots: Arc<SlotQueue>,
    replay_cache: Arc<RemoteReplayCache>,
    /// Separate replay cache for public-pool callers so strangers can never
    /// fill or evict Trusted Circle replay entries.
    public_replay_cache: Arc<RemoteReplayCache>,
    /// Optional metadata-only Activity Monitor telemetry tracker shared with
    /// `/api/lucid/telemetry`. Never receives prompts, replies, PeerIds, or IPs.
    telemetry: Option<Arc<crate::ollama::TelemetryTracker>>,
    /// Whether the local worker dispatches layers over trusted-circle shard-RPC.
    sharded_route: bool,
    /// When set (Auto mode with implicit local worker), inbound remote jobs
    /// fail closed unless `providing_enabled` is currently `true` in `node.toml`.
    auto_providing_config: Option<Arc<crate::node_config::NodeConfigStore>>,
    public_config: Option<Arc<crate::node_config::NodeConfigStore>>,
}

impl InboundRelayContext {
    fn new(
        worker: Arc<dyn DynWorker>,
        registry: Arc<ModelRegistry>,
        policy: Arc<PolicyEngine>,
    ) -> Self {
        let slots = SlotQueue::with_policy(SlotQueueConfig::default(), policy.clone());
        Self::with_queue(worker, registry, policy, slots)
    }

    fn with_queue(
        worker: Arc<dyn DynWorker>,
        registry: Arc<ModelRegistry>,
        policy: Arc<PolicyEngine>,
        slots: Arc<SlotQueue>,
    ) -> Self {
        Self {
            worker,
            registry,
            policy,
            slots,
            replay_cache: Arc::new(RemoteReplayCache::default()),
            public_replay_cache: Arc::new(RemoteReplayCache::default()),
            telemetry: None,
            sharded_route: false,
            auto_providing_config: None,
            public_config: None,
        }
    }

    fn providing_allowed(&self, tier: PeerTier) -> Result<(), &'static str> {
        if tier == PeerTier::PublicPool {
            return if self
                .public_config
                .as_ref()
                .is_some_and(|cfg| cfg.public_donate_enabled())
            {
                Ok(())
            } else {
                Err("public donation is disabled")
            };
        }
        if self
            .auto_providing_config
            .as_ref()
            .is_some_and(|cfg| !cfg.snapshot().providing_enabled)
        {
            return Err("compute sharing is disabled on this node");
        }
        Ok(())
    }

    fn route_label(&self, tier: PeerTier) -> &'static str {
        if tier == PeerTier::PublicPool {
            "public-pool"
        } else if self.sharded_route {
            crate::shard_plan::ShardTrustTier::TrustedCircle.trust_label()
        } else {
            "local"
        }
    }
}

impl RemoteReplayCache {
    async fn admit(
        &self,
        job: &SignedManifest<JobSpec>,
        manifest_hash: [u8; 32],
    ) -> Result<(), String> {
        let expires_at = job
            .expires_at
            .as_ref()
            .ok_or_else(|| "remote manifest expiry missing after verification".to_string())?
            .timestamp_millis();
        let now = chrono::Utc::now().timestamp_millis();
        let key = RemoteReplayKey {
            signer_pubkey: job.signer_pubkey.clone(),
            manifest_hash,
        };
        let mut entries = self.expires_at_unix_ms.lock().await;
        entries.retain(|_, expiry| *expiry > now);
        if entries.contains_key(&key) {
            return Err("remote manifest replay rejected".to_string());
        }
        if entries.len() >= MAX_REMOTE_REPLAY_ENTRIES {
            return Err("remote replay cache capacity reached; refusing new work".to_string());
        }
        entries.insert(key, expires_at);
        Ok(())
    }
}

fn validate_remote_embedding_input(input: &[String]) -> Result<usize, String> {
    if input.is_empty() {
        return Err("embedding input must contain at least one non-empty entry".to_string());
    }
    if input.len() > MAX_EMBEDDING_INPUTS {
        return Err(format!(
            "embedding input count {} exceeds {MAX_EMBEDDING_INPUTS}",
            input.len()
        ));
    }
    let mut total_chars = 0_usize;
    for (index, entry) in input.iter().enumerate() {
        let entry_chars = entry.chars().count();
        if entry_chars == 0 {
            return Err(format!("embedding input {index} is empty"));
        }
        if entry_chars > MAX_EMBEDDING_ENTRY_CHARS {
            return Err(format!(
                "embedding input {index} exceeds {MAX_EMBEDDING_ENTRY_CHARS} characters"
            ));
        }
        total_chars = total_chars
            .checked_add(entry_chars)
            .ok_or_else(|| "embedding input character count overflow".to_string())?;
        if total_chars > MAX_PROMPT_CHARS {
            return Err(format!(
                "embedding input exceeds {MAX_PROMPT_CHARS} aggregate characters"
            ));
        }
    }
    Ok(total_chars)
}

/// Relay refusal for a model file that this peer does not offer because it
/// is larger than the peer's memory.
const LOCAL_UNFIT_RELAY_REFUSAL: &str = "this peer does not offer this model";

/// Validate an inbound relay job and admit it to an execution slot.
///
/// Admission order: decode + manifest verification → authorization →
/// size/token/tool bounds → model check → policy → fit limit → slot admission
/// (`admit_slot`) → replay-cache admission. Replay admission runs last so a
/// request refused as busy never consumes its replay entry and can be
/// retried, and so nothing that fails validation ever holds a slot.
async fn prepare_inbound_relay<S>(
    delivering_peer: PeerId,
    bytes: Vec<u8>,
    expected_job_id: Option<[u8; 32]>,
    context: &InboundRelayContext,
    admit_slot: impl FnOnce(&Arc<SlotQueue>, QueueCaller) -> Result<S, String>,
) -> Result<(S, SignedManifest<JobSpec>, String, PeerTier), String> {
    let job: SignedManifest<JobSpec> =
        serde_json::from_slice(&bytes).map_err(|e| format!("decode SignedManifest: {e}"))?;
    job.verify_for_remote_execution()
        .map_err(|e| format!("remote manifest verification failed: {e}"))?;
    let manifest_hash = job
        .manifest_hash()
        .map_err(|e| format!("manifest hash: {e}"))?;
    if expected_job_id.is_some_and(|expected| expected != manifest_hash) {
        return Err("stream job_id does not match signed manifest hash".to_string());
    }

    let tier = authorize_inbound_submitter(context, &job, delivering_peer)?;
    context.providing_allowed(tier).map_err(str::to_string)?;
    if tier == PeerTier::PublicPool && !is_public_text_job(&job.payload) {
        return Err("public pool accepts whole-model text-only jobs".into());
    }
    let config = context.policy.config();

    if let JobSpec::Inference(spec) = &job.payload {
        // Never above MAX_REMOTE_MAX_TOKENS, even if the operator set more.
        let ceiling = config.remote_max_tokens_ceiling();
        if !matches!(spec.max_tokens, Some(1..=u32::MAX))
            || spec.max_tokens.is_some_and(|tokens| tokens > ceiling)
        {
            return Err(format!(
                "max_tokens must be present and within 1..={ceiling} for remote execution"
            ));
        }
    }
    let prompt_chars = match &job.payload {
        // Tool requests: the shared fail-closed bounds, including the
        // combined content + declarations + history byte cap, run before any
        // model lookup, concurrency permit or replay-cache admission.
        JobSpec::Inference(spec) if spec.uses_tools() => {
            let tool_bytes = tools::validate_tool_request(spec)?;
            let image_bytes = if spec.messages.iter().any(|m| !m.images.is_empty()) {
                crate::worker_llama::validate_message_images(&spec.messages)?
            } else {
                0
            };
            tool_bytes
                .checked_add(image_bytes)
                .ok_or_else(|| "prompt size overflow".to_string())?
        }
        JobSpec::Inference(spec) => {
            let text_bytes = spec.prompt.as_ref().map(|p| p.len()).unwrap_or(0)
                + spec.messages.iter().map(|m| m.content.len()).sum::<usize>();
            let image_bytes = if spec.messages.iter().any(|m| !m.images.is_empty()) {
                crate::worker_llama::validate_message_images(&spec.messages)?
            } else {
                0
            };
            text_bytes
                .checked_add(image_bytes)
                .ok_or_else(|| "prompt size overflow".to_string())?
        }
        JobSpec::Embedding(spec) => validate_remote_embedding_input(&spec.input)?,
        _ => return Err("job kind not supported over relay".to_string()),
    };
    if prompt_chars > MAX_PROMPT_CHARS {
        return Err(format!(
            "prompt too large: {prompt_chars} chars > {MAX_PROMPT_CHARS} cap"
        ));
    }
    let model_cid = match &job.payload {
        JobSpec::Inference(spec) => &spec.model_cid,
        JobSpec::Embedding(spec) => &spec.model_cid,
        _ => return Err("job kind not supported over relay".to_string()),
    };
    let requested_cid = ModelCid::from_hex(model_cid)
        .map_err(|error| format!("invalid remote model_cid '{model_cid}': {error}"))?;
    let local_models = context.registry.local_models_async().await;
    let local_model = local_models
        .iter()
        .find(|caps| caps.model_cid == requested_cid)
        .ok_or_else(|| format!("model CID '{model_cid}' not loaded on this peer"))?;
    if matches!(&job.payload, JobSpec::Inference(spec) if spec.uses_tools())
        && !tools::backend_supports_tool_calling(&local_model.backend)
    {
        return Err("tool calling is not supported by this peer's model backend".to_string());
    }
    if matches!(
        &job.payload,
        JobSpec::Inference(spec) if spec.messages.iter().any(|m| !m.images.is_empty())
    ) && !local_model.supports_vision()
    {
        return Err("image inputs are not supported by this peer's model".to_string());
    }
    context.providing_allowed(tier).map_err(str::to_string)?;
    if tier == PeerTier::PublicPool && !crate::registry::public_text_capabilities(local_model) {
        return Err("public donation requires a text-generation backend".into());
    }
    if tier == PeerTier::PublicPool
        && !public_model_approved(
            context,
            &local_model.model_id,
            &local_model.model_cid.to_hex(),
        )
    {
        return Err("model not approved for public donation".into());
    }
    inbound_policy_allows(context, tier, &local_model.model_id)?;
    // Checked after authorization and policy, and with no detail: the fixed
    // text gives a caller no file size and no memory figure.
    if context
        .registry
        .local_unfit_reason(&requested_cid)
        .await
        .is_some()
    {
        return Err(LOCAL_UNFIT_RELAY_REFUSAL.to_string());
    }

    let model_id = local_model.model_id.clone();
    let caller = match tier {
        PeerTier::Local => QueueCaller::Local,
        PeerTier::TrustedCircle => QueueCaller::TrustedCircle(delivering_peer),
        PeerTier::PublicPool => QueueCaller::PublicPool(delivering_peer),
    };
    let slot = admit_slot(&context.slots, caller)?;
    let replay_cache = if tier == PeerTier::PublicPool {
        &context.public_replay_cache
    } else {
        &context.replay_cache
    };
    replay_cache.admit(&job, manifest_hash).await?;

    Ok((slot, job, model_id, tier))
}

/// Attribution and authorization remain separate. The daemon never treats
/// the insecure legacy development flag as a public-pool opt-in.
fn authorize_inbound_submitter(
    context: &InboundRelayContext,
    job: &SignedManifest<JobSpec>,
    delivering_peer: PeerId,
) -> Result<PeerTier, String> {
    let peer_bound = signer_matches_peer(&job.signer_pubkey, delivering_peer);
    if peer_bound
        && context
            .policy
            .is_explicitly_enrolled_submitter(&job.signer_pubkey)
    {
        return Ok(PeerTier::TrustedCircle);
    }
    if peer_bound
        && context
            .public_config
            .as_ref()
            .is_some_and(|cfg| cfg.public_donate_enabled())
    {
        return Ok(PeerTier::PublicPool);
    }
    // Compatibility for existing library-only development handlers. The
    // daemon always attaches public_config and never takes this branch.
    if cfg!(test)
        && context.public_config.is_none()
        && context.policy.config().allow_unauthenticated_jobs
    {
        return Ok(PeerTier::TrustedCircle);
    }
    Err("submitter not authorized or signer does not match delivering PeerId".into())
}

fn public_model_placement(
    context: &InboundRelayContext,
    model_id: &str,
    cid: &str,
) -> PublicTextPlacement {
    let Some(cfg) = &context.public_config else {
        return PublicTextPlacement::Unavailable;
    };
    let cfg = cfg.snapshot();
    if !(cfg.is_public_model_approved(model_id) || cfg.is_public_model_approved(cid)) {
        return PublicTextPlacement::Unavailable;
    }
    context
        .registry
        .public_text_placement(&cfg, cid, context.sharded_route)
}

fn public_model_approved(context: &InboundRelayContext, model_id: &str, cid: &str) -> bool {
    public_model_placement(context, model_id, cid) != PublicTextPlacement::Unavailable
}

/// This retains the admitted placement across dispatch and live streaming;
/// a lost quorum, revoked opt-in or unenrolled helper fails closed.
struct PublicTextAdmission {
    cid: String,
    model_id: String,
    placement: PublicTextPlacement,
}

impl PublicTextAdmission {
    fn from_job(
        context: &InboundRelayContext,
        tier: PeerTier,
        model_id: &str,
        job: &JobSpec,
    ) -> Result<Option<Self>, String> {
        if tier != PeerTier::PublicPool {
            return Ok(None);
        }
        let JobSpec::Inference(spec) = job else {
            return Err("public text inference required".into());
        };
        let placement = public_model_placement(context, model_id, &spec.model_cid);
        if placement == PublicTextPlacement::Unavailable {
            return Err("policy: public model unavailable".into());
        }
        Ok(Some(Self {
            cid: spec.model_cid.clone(),
            model_id: model_id.to_string(),
            placement,
        }))
    }

    fn active(&self, context: &InboundRelayContext) -> bool {
        !context.policy.remote_compute_paused()
            && public_model_placement(context, &self.model_id, &self.cid) == self.placement
    }
}

async fn dispatch_inbound_text<F, Fut>(
    admission: Option<&PublicTextAdmission>,
    dispatch: F,
) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let public = admission.is_some();
    let cluster = admission
        .is_some_and(|admission| admission.placement == PublicTextPlacement::TrustedCluster);
    dispatch_with_public_pool(public, || {
        dispatch_with_local_only(public && !cluster, dispatch)
    })
    .await
}

fn inbound_policy_allows(
    context: &InboundRelayContext,
    tier: PeerTier,
    model_id: &str,
) -> Result<(), String> {
    if tier == PeerTier::PublicPool {
        // The public model allowlist is independent of the circle policy's
        // serve_models; power, thermal, time and manual pauses still apply.
        if context.policy.remote_compute_paused() {
            return Err("public compute is paused".into());
        }
    } else if let PolicyDecision::Pause { reason } = context.policy.should_serve(model_id, 0) {
        return Err(pause_reason_string(&reason));
    }
    Ok(())
}

/// Prefix for refusals decided by operator policy after a queue wait, so
/// the requester records them as policy refusals, not transport faults.
const POLICY_REFUSAL_PREFIX: &str = "policy: ";

/// Re-run the admission checks that can change while a remote job waits in
/// the slot queue: the manifest must not have expired, the submitter must
/// still be authorized (revocation), serving must not be paused, and — once
/// the job holds a slot — the remote ceiling must still cover it. Runs on
/// every queue heartbeat and once more right before dispatch.
async fn recheck_queued_inbound(
    context: &InboundRelayContext,
    job: &SignedManifest<JobSpec>,
    delivering_peer: PeerId,
    model_id: &str,
    tier: PeerTier,
    holding_slot: bool,
) -> Result<(), String> {
    if job
        .expires_at
        .is_none_or(|expires_at| expires_at <= chrono::Utc::now())
    {
        return Err(QUEUED_MANIFEST_EXPIRED_REASON.to_string());
    }
    let current_tier = authorize_inbound_submitter(context, job, delivering_peer)
        .map_err(|reason| format!("{POLICY_REFUSAL_PREFIX}{reason}"))?;
    if current_tier != tier {
        return Err("policy: peer authorization changed while queued".into());
    }
    if tier == PeerTier::PublicPool
        && !matches!(&job.payload, JobSpec::Inference(spec) if public_model_approved(context, model_id, &spec.model_cid))
    {
        return Err("policy: model not approved for public donation".into());
    }
    context
        .providing_allowed(tier)
        .map_err(|reason| format!("{POLICY_REFUSAL_PREFIX}{reason}"))?;
    inbound_policy_allows(context, tier, model_id)
        .map_err(|reason| format!("{POLICY_REFUSAL_PREFIX}{reason}"))?;
    let requested_cid = match &job.payload {
        JobSpec::Inference(spec) => Some(spec.model_cid.as_str()),
        JobSpec::Embedding(spec) => Some(spec.model_cid.as_str()),
        _ => None,
    };
    if let Some(cid_hex) = requested_cid {
        if let Ok(model_cid) = ModelCid::from_hex(cid_hex) {
            if context
                .registry
                .local_unfit_reason(&model_cid)
                .await
                .is_some()
            {
                return Err(format!(
                    "{POLICY_REFUSAL_PREFIX}this peer does not offer this model"
                ));
            }
        }
    }
    if matches!(&job.payload, JobSpec::Inference(spec) if spec.max_tokens.is_none_or(|n| n == 0 || n > context.policy.config().remote_max_tokens_ceiling()))
    {
        return Err("policy: remote max_tokens ceiling changed".into());
    }
    if holding_slot && !context.slots.remote_dispatch_allowed() {
        return Err(queue::REMOTE_CLOSED_REASON.to_string());
    }
    Ok(())
}

/// A queued remote job reached its signed manifest's expiry.
const QUEUED_MANIFEST_EXPIRED_REASON: &str = "busy: manifest expired while queued";
/// A queued remote job reached the requester's whole-job deadline.
const QUEUED_DEADLINE_REASON: &str = "busy: remote job deadline reached while queued";

/// v1 batch admission is immediate except when higher-tier work can reclaim
/// an active public lease. Only that bounded preemption wait is supported;
/// the batch protocol has no channel to report queue progress.
fn admit_batch_slot(slots: &Arc<SlotQueue>, caller: QueueCaller) -> Result<Admission, String> {
    slots
        .admit_batch(caller)
        .map_err(|rejection| rejection.to_string())
}

/// v2 live admission: a free slot or a bounded place in line.
fn admit_live_slot(slots: &Arc<SlotQueue>, caller: QueueCaller) -> Result<Admission, String> {
    slots
        .admit(caller)
        .map_err(|rejection| rejection.to_string())
}

/// Both inbound relay protocol handlers, backed by one remote-execution
/// semaphore. Installing this bundle prevents a peer from consuming the v1
/// and v2 limits independently and reaching twice the operator's cap.
pub struct InboundRelayHandlers {
    pub batch: phase_net::JobRelayHandler,
    pub stream: JobRelayStreamHandler,
}

/// Build v1 and v2 inbound relay handlers with one shared slot queue
/// (default bounds, remote ceiling from the live policy).
pub fn make_inbound_relay_handlers(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
) -> InboundRelayHandlers {
    inbound_relay_handlers(InboundRelayContext::new(worker, registry, policy))
}

/// Build v1 and v2 inbound relay handlers on `queue`, the same slot queue
/// the daemon's [`Router`] dispatches local work through
/// ([`Router::with_slot_queue`]), so local and remote jobs share one set of
/// execution slots and one tier-prioritized waiting line.
pub fn make_inbound_relay_handlers_with_queue(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    queue: Arc<SlotQueue>,
) -> InboundRelayHandlers {
    inbound_relay_handlers(InboundRelayContext::with_queue(
        worker, registry, policy, queue,
    ))
}

/// Build v1 and v2 inbound relay handlers sharing `queue` and metadata-only
/// Activity Monitor `telemetry` so inbound Trusted Circle inference animates
/// the host's Activity Monitor pathways without exposing prompts or PeerIds.
pub fn make_inbound_relay_handlers_with_queue_and_telemetry(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    queue: Arc<SlotQueue>,
    telemetry: Arc<crate::ollama::TelemetryTracker>,
    sharded_route: bool,
) -> InboundRelayHandlers {
    make_inbound_relay_handlers_with_providing_gate(
        worker,
        registry,
        policy,
        queue,
        telemetry,
        sharded_route,
        None,
    )
}

/// Build v1 and v2 inbound relay handlers sharing `queue`, Activity Monitor
/// `telemetry`, and an optional live `auto_providing_config` gate that fails
/// closed whenever `providing_enabled == false` in Auto mode.
pub fn make_inbound_relay_handlers_with_providing_gate(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    queue: Arc<SlotQueue>,
    telemetry: Arc<crate::ollama::TelemetryTracker>,
    sharded_route: bool,
    auto_providing_config: Option<Arc<crate::node_config::NodeConfigStore>>,
) -> InboundRelayHandlers {
    let mut context = InboundRelayContext::with_queue(worker, registry, policy, queue);
    context.telemetry = Some(telemetry);
    context.sharded_route = sharded_route;
    context.auto_providing_config = auto_providing_config;
    inbound_relay_handlers(context)
}

/// Production relay entry point: live public and circle consent are separate,
/// and signer-to-transport binding is mandatory for both tiers.
#[allow(clippy::too_many_arguments)]
pub fn make_inbound_relay_handlers_with_public_config(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
    queue: Arc<SlotQueue>,
    telemetry: Arc<crate::ollama::TelemetryTracker>,
    sharded_route: bool,
    auto_providing_config: Option<Arc<crate::node_config::NodeConfigStore>>,
    public_config: Arc<crate::node_config::NodeConfigStore>,
) -> InboundRelayHandlers {
    let mut context = InboundRelayContext::with_queue(worker, registry, policy, queue);
    context.telemetry = Some(telemetry);
    context.sharded_route = sharded_route;
    context.auto_providing_config = auto_providing_config;
    context.public_config = Some(public_config);
    inbound_relay_handlers(context)
}

fn sanitize_public_event(tier: PeerTier, event: &mut JobEvent) {
    if tier == PeerTier::PublicPool {
        match event {
            JobEvent::Final {
                error: Some(error), ..
            } => *error = "public inference failed".into(),
            JobEvent::Progress(progress) => progress.message = None,
            _ => {}
        }
    }
}

fn inbound_done_reason(completion: &Completion, error: Option<&String>) -> &'static str {
    if error.is_some() {
        return "error";
    }
    match completion {
        Completion::Stop | Completion::ToolCalls => "stop",
        Completion::Length => "length",
        Completion::Cancelled => "cancelled",
        Completion::Error => "error",
        _ => "stop",
    }
}

fn inbound_relay_handlers(context: InboundRelayContext) -> InboundRelayHandlers {
    InboundRelayHandlers {
        batch: make_inbound_relay_handler_with_context(context.clone()),
        stream: make_inbound_relay_stream_handler_with_context(context),
    }
}

/// Compatibility constructor for callers that install only v2. Daemons that
/// install both protocols must use [`make_inbound_relay_handlers`].
pub fn make_inbound_relay_stream_handler(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
) -> JobRelayStreamHandler {
    make_inbound_relay_stream_handler_with_context(InboundRelayContext::new(
        worker, registry, policy,
    ))
}

fn make_inbound_relay_stream_handler_with_context(
    context: InboundRelayContext,
) -> JobRelayStreamHandler {
    Arc::new(move |delivering_peer, open, mut controls, frames| {
        let context = context.clone();
        Box::pin(async move {
            let deadline_after =
                Duration::from_millis(open.deadline_unix_ms.saturating_sub(unix_time_ms()))
                    .min(INBOUND_RELAY_JOB_TIMEOUT);
            let deadline = TokioInstant::now() + deadline_after;
            let execution = match timeout_at(
                deadline,
                prepare_inbound_relay(
                    delivering_peer,
                    open.payload,
                    Some(open.job_id),
                    &context,
                    admit_live_slot,
                ),
            )
            .await
            {
                Ok(execution) => execution,
                Err(_) => Err("remote job deadline reached before acceptance".to_string()),
            };
            let (admission, job, model_id, tier) = match execution {
                Ok(execution) => execution,
                Err(reason) => {
                    let reason = bounded_reason(&reason);
                    tracing::warn!(reason = %reason, "inbound live relay job rejected");
                    let _ = send_live_handler_frame_before(
                        &frames,
                        JobRelayStreamFrame {
                            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                            job_id: open.job_id,
                            sequence: 0,
                            kind: JobRelayStreamFrameKind::Rejected { reason },
                        },
                        deadline,
                    )
                    .await;
                    return;
                }
            };

            let route_label = context.route_label(tier);
            let telemetry_guard = context.telemetry.as_ref().map(|tracker| {
                let guard = tracker.begin(
                    if tier == PeerTier::PublicPool {
                        "public"
                    } else {
                        "circle"
                    },
                    &model_id,
                );
                guard.set_routed(&model_id, Some(route_label), Some(route_label));
                guard
            });

            let frame = |sequence, kind| JobRelayStreamFrame {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id: open.job_id,
                sequence,
                kind,
            };
            let progress_frame = |sequence, progress: ProgressUpdate| {
                let payload = serde_json::to_vec(&JobEvent::Progress(progress)).ok()?;
                Some(frame(
                    sequence,
                    JobRelayStreamFrameKind::Event {
                        payload,
                        terminal: false,
                    },
                ))
            };
            // Every silent stretch is bounded by half the requester's idle
            // timeout, so neither a queued nor a prefilling job is ever
            // reaped by the libp2p idle deadline.
            let keepalive_every = Duration::from_millis((open.idle_timeout_ms / 2).max(1));
            let mut sequence = 0;

            // Hold the slot until the stream and its receipt are finished.
            let _permit = match admission {
                Admission::Ready(permit) => permit,
                Admission::Queued(mut ticket) => {
                    // Accept at once so the requester's acceptance timer
                    // stops, then report the position until a slot frees.
                    let accepted = send_pending_frame_before(
                        tier,
                        &frames,
                        frame(sequence, JobRelayStreamFrameKind::Accepted),
                        deadline,
                    )
                    .await;
                    if !accepted {
                        return;
                    }
                    sequence = 1;
                    // Give up at the first of: the queue's own wait limit,
                    // the requester's whole-job deadline, and the signed
                    // manifest's expiry.
                    let expiry = job.expires_at.map(|expires_at| {
                        TokioInstant::now()
                            + (expires_at - chrono::Utc::now())
                                .to_std()
                                .unwrap_or_default()
                    });
                    let job_deadline = expiry.map_or(deadline, |expiry| expiry.min(deadline));
                    let wait_deadline = ticket.wait_deadline(Some(job_deadline));
                    let queue_limited = wait_deadline < job_deadline;
                    let expiry_limited =
                        !queue_limited && expiry.is_some_and(|expiry| expiry <= deadline);
                    let mut heartbeat = tokio::time::interval_at(
                        TokioInstant::now() + keepalive_every,
                        keepalive_every,
                    );
                    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    let mut status = Some(ticket.status());
                    loop {
                        if let Some(status) = status.take() {
                            if let Some(guard) = telemetry_guard.as_ref() {
                                guard.set_queued(Some(status));
                            }
                            let Some(update) =
                                progress_frame(sequence, queue::queued_progress(status))
                            else {
                                return;
                            };
                            if !send_pending_frame_before(tier, &frames, update, deadline).await {
                                return;
                            }
                            sequence += 1;
                        }
                        tokio::select! {
                            biased;
                            _ = controls.recv() => return,
                            _ = frames.closed() => return,
                            update = ticket.next_update() => match update {
                                TicketUpdate::Granted(permit) => break permit,
                                TicketUpdate::Moved(changed) => status = Some(changed),
                                TicketUpdate::Closed => {
                                    if let Some(guard) = telemetry_guard {
                                        guard.fail("busy");
                                    }
                                    let _ = send_pending_frame_before(tier,
                                        &frames,
                                        frame(sequence, JobRelayStreamFrameKind::Failed {
                                            reason: "busy: slot queue closed".to_string(),
                                        }),
                                        deadline,
                                    )
                                    .await;
                                    return;
                                }
                            },
                            _ = heartbeat.tick() => {
                                // A waiter whose submitter was revoked, or
                                // whose node paused, leaves the line now.
                                if let Err(reason) = recheck_queued_inbound(
                                    &context,
                                    &job,
                                    delivering_peer,
                                    &model_id,
                                    tier,
                                    false,
                                )
                                .await
                                {
                                    if let Some(guard) = telemetry_guard {
                                        guard.fail("refused");
                                    }
                                    let _ = send_pending_frame_before(tier,
                                        &frames,
                                        frame(sequence, JobRelayStreamFrameKind::Failed {
                                            reason: bounded_reason(&reason),
                                        }),
                                        deadline,
                                    )
                                    .await;
                                    return;
                                }
                                ticket.refresh();
                                status = Some(ticket.status());
                            }
                            _ = tokio::time::sleep_until(wait_deadline) => {
                                if let Some(guard) = telemetry_guard {
                                    guard.fail("timeout");
                                }
                                let reason = if queue_limited {
                                    QUEUE_WAIT_TIMEOUT_REASON
                                } else if expiry_limited {
                                    QUEUED_MANIFEST_EXPIRED_REASON
                                } else {
                                    QUEUED_DEADLINE_REASON
                                };
                                let _ = send_pending_frame_before(tier,
                                    &frames,
                                    frame(sequence, JobRelayStreamFrameKind::Failed {
                                        reason: reason.to_string(),
                                    }),
                                    deadline,
                                )
                                .await;
                                return;
                            }
                        }
                    }
                }
            };
            if sequence > 0 {
                if let Some(guard) = telemetry_guard.as_ref() {
                    guard.clear_queued();
                }
                // The job waited: everything that can change meanwhile is
                // checked again before it reaches the worker. Returning
                // drops the slot permit, which passes the slot on.
                if let Err(reason) =
                    recheck_queued_inbound(&context, &job, delivering_peer, &model_id, tier, true)
                        .await
                {
                    if let Some(guard) = telemetry_guard {
                        guard.fail("refused");
                    }
                    let _ = send_pending_frame_before(
                        tier,
                        &frames,
                        frame(
                            sequence,
                            JobRelayStreamFrameKind::Failed {
                                reason: bounded_reason(&reason),
                            },
                        ),
                        deadline,
                    )
                    .await;
                    return;
                }
                // Tell the requester the wait is over before cold loading.
                let Some(update) = progress_frame(sequence, queue::dispatched_progress()) else {
                    return;
                };
                if !send_pending_frame_before(tier, &frames, update, deadline).await {
                    return;
                }
                sequence += 1;
            }

            if sequence == 0 {
                if let Err(reason) =
                    recheck_queued_inbound(&context, &job, delivering_peer, &model_id, tier, true)
                        .await
                {
                    let _ = send_pending_frame_before(
                        tier,
                        &frames,
                        frame(
                            sequence,
                            JobRelayStreamFrameKind::Rejected {
                                reason: bounded_reason(&reason),
                            },
                        ),
                        deadline,
                    )
                    .await;
                    return;
                }
            }

            // Keep the usual rejection behavior for fast dispatch failures.
            // If cold loading takes longer, accept once and then send progress
            // events until dispatch returns. The absolute deadline still applies.
            let mut loading =
                tokio::time::interval_at(TokioInstant::now() + keepalive_every, keepalive_every);
            loading.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let public = tier == PeerTier::PublicPool;
            let public_admission =
                match PublicTextAdmission::from_job(&context, tier, &model_id, &job.payload) {
                    Ok(admission) => admission,
                    Err(reason) => {
                        let kind = if sequence == 0 {
                            JobRelayStreamFrameKind::Rejected { reason }
                        } else {
                            JobRelayStreamFrameKind::Failed { reason }
                        };
                        let _ = send_pending_frame_before(
                            tier,
                            &frames,
                            frame(sequence, kind),
                            deadline,
                        )
                        .await;
                        return;
                    }
                };
            let preemption = _permit.preemption_signal();
            let dispatch = timeout_at(
                deadline,
                dispatch_inbound_text(public_admission.as_ref(), || {
                    context.worker.execute_boxed(job)
                }),
            );
            tokio::pin!(dispatch);
            let (handle, mut stream) = loop {
                let kind = tokio::select! {
                    biased;
                    _ = controls.recv() => return,
                    _ = frames.closed() => return,
                    _ = queue::wait_for_preemption(preemption.clone()) => {
                        let kind = if sequence == 0 {
                            JobRelayStreamFrameKind::Rejected { reason: "busy: public job preempted".into() }
                        } else {
                            JobRelayStreamFrameKind::Failed { reason: "busy: public job preempted".into() }
                        };
                        let _ = frames.try_send(frame(sequence, kind));
                        return;
                    }
                    result = &mut dispatch => {
                        let reason = match result {
                            Ok(Ok(execution)) => break execution,
                            Ok(Err(error)) => if public { "public inference dispatch failed".into() } else { bounded_reason(&format!("local worker dispatch failed: {error}")) },
                            Err(_) => "remote job deadline reached during dispatch".to_string(),
                        };
                        if let Some(guard) = telemetry_guard {
                            guard.fail("dispatch_error");
                        }
                        let kind = if sequence == 0 {
                            JobRelayStreamFrameKind::Rejected { reason }
                        } else {
                            JobRelayStreamFrameKind::Failed { reason }
                        };
                        let _ = send_pending_frame_before(tier, &frames, frame(sequence, kind), deadline).await;
                        return;
                    }
                    _ = loading.tick() => {
                        if public_admission.as_ref().is_some_and(|admission| !admission.active(&context)) {
                            let reason = "policy: public model unavailable".into();
                            let kind = if sequence == 0 { JobRelayStreamFrameKind::Rejected { reason } } else { JobRelayStreamFrameKind::Failed { reason } };
                            let _ = frames.try_send(frame(sequence, kind));
                            return;
                        }
                        if sequence == 0 {
                            JobRelayStreamFrameKind::Accepted
                        } else {
                            let progress = JobEvent::Progress(ProgressUpdate {
                                kind: "model_load".to_string(),
                                fraction: None,
                                message: None,
                            });
                            let Ok(payload) = serde_json::to_vec(&progress) else {
                                return;
                            };
                            JobRelayStreamFrameKind::Event { payload, terminal: false }
                        }
                    }
                };
                if !send_pending_frame_before(tier, &frames, frame(sequence, kind), deadline).await
                {
                    return;
                }
                sequence += 1;
            };
            if sequence == 0 {
                if !send_pending_frame_before(
                    tier,
                    &frames,
                    frame(sequence, JobRelayStreamFrameKind::Accepted),
                    deadline,
                )
                .await
                {
                    handle.cancel();
                    return;
                }
                sequence = 1;
            }

            let mut saw_terminal = false;
            let mut saw_output = false;
            let mut final_completion_tokens: Option<u64> = None;
            let mut final_done_reason: &'static str = "stop";
            let mut controls_open = true;
            let mut keepalive_at = TokioInstant::now() + keepalive_every;
            loop {
                tokio::select! {
                    biased;
                    _ = queue::wait_for_preemption(preemption.clone()) => {
                        handle.cancel();
                        let _ = frames.try_send(frame(sequence, JobRelayStreamFrameKind::Failed { reason: "busy: public job preempted".into() }));
                        // Dropping the worker stream closes the backend request
                        // before the shared permit is released.
                        drop(stream);
                        return;
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if let Some(guard) = telemetry_guard {
                            guard.fail("timeout");
                        }
                        handle.cancel();
                        let _ = frames.try_send(JobRelayStreamFrame {
                            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                            job_id: open.job_id,
                            sequence,
                            kind: JobRelayStreamFrameKind::Failed {
                                reason: "remote job deadline reached".to_string(),
                            },
                        });
                        return;
                    }
                    // A long prompt can take minutes to prefill before the
                    // first token. Keep the stream alive through that silence;
                    // the worker's own first-token and inter-token watchdogs
                    // still bound a hung backend.
                    _ = tokio::time::sleep_until(keepalive_at) => {
                        if public_admission.as_ref().is_some_and(|admission| !admission.active(&context)) {
                            handle.cancel();
                            let _ = frames.try_send(frame(sequence, JobRelayStreamFrameKind::Failed { reason: "policy: public compute paused".into() }));
                            return;
                        }
                        let progress = ProgressUpdate {
                            kind: if saw_output { "keepalive" } else { "prefill" }.to_string(),
                            fraction: None,
                            message: None,
                        };
                        let Some(update) = progress_frame(sequence, progress) else {
                            handle.cancel();
                            return;
                        };
                        if !tokio::select! {
                            biased;
                            _ = queue::wait_for_preemption(preemption.clone()) => false,
                            sent = send_live_handler_frame_before(&frames, update, deadline) => sent,
                        } {
                            handle.cancel();
                            return;
                        }
                        sequence = sequence.saturating_add(1);
                        keepalive_at = TokioInstant::now() + keepalive_every;
                    }
                    control = controls.recv(), if controls_open => {
                        match control.map(|control| control.kind) {
                            Some(JobRelayStreamControlKind::Cancel { .. }) => {
                                handle.cancel();
                                if public { return; }
                            }
                            None => {
                                controls_open = false;
                                handle.cancel();
                                if public { return; }
                            }
                            Some(JobRelayStreamControlKind::ReceiptAck) => {
                                handle.cancel();
                                return;
                            }
                        }
                    }
                    event = futures::StreamExt::next(&mut stream) => {
                        let Some(mut event) = event else {
                            break;
                        };
                        if public_admission.as_ref().is_some_and(|admission| !admission.active(&context)) {
                            handle.cancel();
                            let _ = frames.try_send(frame(sequence, JobRelayStreamFrameKind::Failed { reason: "policy: public compute paused".into() }));
                            drop(stream);
                            return;
                        }
                        sanitize_public_event(tier, &mut event);
                        if public && matches!(&event, JobEvent::Output(chunk) if chunk.kind != "token") {
                            handle.cancel();
                            let _ = frames.try_send(frame(sequence, JobRelayStreamFrameKind::Failed { reason: "public inference produced unsupported output".into() }));
                            drop(stream);
                            return;
                        }
                        let terminal = matches!(event, JobEvent::Final { .. });
                        if saw_terminal {
                            handle.cancel();
                            return;
                        }
                        saw_terminal = terminal;
                        match &event {
                            JobEvent::Output(_) => {
                                saw_output = true;
                                if let Some(guard) = telemetry_guard.as_ref() {
                                    guard.record_token();
                                }
                            }
                            JobEvent::Final { result, error } => {
                                if result.metrics.completion_tokens > 0 {
                                    final_completion_tokens =
                                        Some(result.metrics.completion_tokens);
                                }
                                final_done_reason =
                                    inbound_done_reason(&result.completion, error.as_ref());
                            }
                            _ => {}
                        }
                        let payload = match serde_json::to_vec(&event) {
                            Ok(payload) => payload,
                            Err(error) => {
                                if let Some(guard) = telemetry_guard {
                                    guard.fail("encode_error");
                                }
                                let _ = send_live_handler_frame_before(&frames, JobRelayStreamFrame {
                                    schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                                    job_id: open.job_id,
                                    sequence,
                                    kind: JobRelayStreamFrameKind::Failed {
                                        reason: bounded_reason(&format!("encode worker event: {error}")),
                                    },
                                }, deadline).await;
                                handle.cancel();
                                return;
                            }
                        };
                        if !tokio::select! {
                            biased;
                            _ = queue::wait_for_preemption(preemption.clone()) => false,
                            sent = send_live_handler_frame_before(&frames, JobRelayStreamFrame {
                                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                                job_id: open.job_id,
                                sequence,
                                kind: JobRelayStreamFrameKind::Event { payload, terminal },
                            }, deadline) => sent,
                        } {
                            handle.cancel();
                            return;
                        }
                        sequence = sequence.saturating_add(1);
                        keepalive_at = TokioInstant::now() + keepalive_every;
                        if terminal {
                            break;
                        }
                    }
                }
            }

            if !saw_terminal {
                if let Some(guard) = telemetry_guard {
                    guard.fail("execution_error");
                }
                let _ = send_live_handler_frame_before(
                    &frames,
                    JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence,
                        kind: JobRelayStreamFrameKind::Failed {
                            reason: "worker stream ended without terminal event".to_string(),
                        },
                    },
                    deadline,
                )
                .await;
                handle.cancel();
                return;
            }

            let receipt_result = tokio::select! {
                biased;
                _ = queue::wait_for_preemption(preemption.clone()) => return,
                receipt = timeout_at(deadline, handle.finish()) => receipt,
            };
            // Public inference is finished; do not reserve GPU slots while
            // a slow peer receives an already computed receipt.
            let _permit = if public {
                drop(stream);
                drop(_permit);
                None
            } else {
                Some(_permit)
            };
            match receipt_result {
                Err(_) => {
                    if let Some(guard) = telemetry_guard {
                        guard.fail("timeout");
                    }
                    let _ = frames.try_send(JobRelayStreamFrame {
                        schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                        job_id: open.job_id,
                        sequence,
                        kind: JobRelayStreamFrameKind::Failed {
                            reason: "remote job receipt deadline reached".to_string(),
                        },
                    });
                }
                Ok(Ok(receipt)) => match serde_json::to_vec(&receipt) {
                    Ok(payload) => {
                        if let Some(guard) = telemetry_guard {
                            guard.finish(
                                final_done_reason,
                                Some(route_label),
                                final_completion_tokens,
                            );
                        }
                        let _ = send_live_handler_frame_before(
                            &frames,
                            JobRelayStreamFrame {
                                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                                job_id: open.job_id,
                                sequence,
                                kind: JobRelayStreamFrameKind::Receipt { payload },
                            },
                            deadline,
                        )
                        .await;
                    }
                    Err(error) => {
                        if let Some(guard) = telemetry_guard {
                            guard.fail("encode_error");
                        }
                        let _ = send_live_handler_frame_before(
                            &frames,
                            JobRelayStreamFrame {
                                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                                job_id: open.job_id,
                                sequence,
                                kind: JobRelayStreamFrameKind::Failed {
                                    reason: bounded_reason(&format!("encode receipt: {error}")),
                                },
                            },
                            deadline,
                        )
                        .await;
                    }
                },
                Ok(Err(error)) => {
                    if let Some(guard) = telemetry_guard {
                        guard.fail("receipt_error");
                    }
                    let _ = send_live_handler_frame_before(
                        &frames,
                        JobRelayStreamFrame {
                            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                            job_id: open.job_id,
                            sequence,
                            kind: JobRelayStreamFrameKind::Failed {
                                reason: if public {
                                    "public inference receipt unavailable".into()
                                } else {
                                    bounded_reason(&format!("worker produced no receipt: {error}"))
                                },
                            },
                        },
                        deadline,
                    )
                    .await;
                }
            }
        })
    })
}

fn bounded_reason(reason: &str) -> String {
    const MAX: usize = 1024;
    if reason.len() <= MAX {
        return reason.to_string();
    }
    let mut end = MAX;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

// A public waiter may already own a newly granted permit in its ticket.
// Avoid holding that permit (or a cold-load lease) behind network backpressure.
async fn send_pending_frame_before(
    tier: PeerTier,
    frames: &tokio::sync::mpsc::Sender<JobRelayStreamFrame>,
    frame: JobRelayStreamFrame,
    deadline: TokioInstant,
) -> bool {
    if tier == PeerTier::PublicPool {
        TokioInstant::now() < deadline && frames.try_send(frame).is_ok()
    } else {
        send_live_handler_frame_before(frames, frame, deadline).await
    }
}

async fn send_live_handler_frame_before(
    frames: &tokio::sync::mpsc::Sender<JobRelayStreamFrame>,
    frame: JobRelayStreamFrame,
    deadline: TokioInstant,
) -> bool {
    matches!(timeout_at(deadline, frames.send(frame)).await, Ok(Ok(())))
}

/// Build the `JobRelayHandler` that `phase_net::Discovery` will invoke
/// when a peer asks us to run a job on its behalf.
///
/// The serving side:
/// 1. Decodes the JSON `SignedManifest<JobSpec>`.
/// 2. Re-runs the policy gate. (The router check at the requesting side
///    only governed the requester; the serving side is sovereign.)
/// 3. If the model isn't locally loaded → refuse.
/// 4. Dispatches via the local worker, drains the stream into a Vec,
///    and ships it back.
///
/// Errors are surfaced as `JobRelayResponse::Err` rather than dropped on
/// the floor — the requesting side maps that to an HTTP 503.
pub fn make_inbound_relay_handler(
    worker: Arc<dyn DynWorker>,
    registry: Arc<ModelRegistry>,
    policy: Arc<PolicyEngine>,
) -> phase_net::JobRelayHandler {
    make_inbound_relay_handler_with_context(InboundRelayContext::new(worker, registry, policy))
}

fn make_inbound_relay_handler_with_context(
    context: InboundRelayContext,
) -> phase_net::JobRelayHandler {
    make_inbound_relay_handler_with_context_and_timeout(context, INBOUND_RELAY_JOB_TIMEOUT)
}

fn make_inbound_relay_handler_with_context_and_timeout(
    context: InboundRelayContext,
    job_timeout: Duration,
) -> phase_net::JobRelayHandler {
    Arc::new(move |delivering_peer: PeerId, bytes: Vec<u8>| {
        let context = context.clone();
        Box::pin(async move {
            let deadline = TokioInstant::now() + job_timeout;
            let execution = timeout_at(deadline, async {
                let (admission, job, model_id, tier) =
                    prepare_inbound_relay(delivering_peer, bytes, None, &context, admit_batch_slot)
                        .await?;
                let permit = match admission {
                    Admission::Ready(permit) => permit,
                    Admission::Queued(mut ticket) => {
                        let expiry = job.expires_at.map(|expires_at| TokioInstant::now() + (expires_at - chrono::Utc::now()).to_std().unwrap_or_default());
                        let wait_deadline = ticket.wait_deadline(Some(expiry.map_or(deadline, |expiry| expiry.min(deadline))));
                        loop {
                            match timeout_at(wait_deadline, ticket.next_update()).await {
                                Ok(TicketUpdate::Granted(permit)) => break permit,
                                Ok(TicketUpdate::Moved(_)) => continue,
                                Ok(TicketUpdate::Closed) => return Err("busy: slot queue closed".into()),
                                Err(_) => return Err(QUEUE_WAIT_TIMEOUT_REASON.into()),
                            }
                        }
                    }
                };
                recheck_queued_inbound(&context, &job, delivering_peer, &model_id, tier, true)
                    .await?;
                let route_label = context.route_label(tier);
                let telemetry_guard = context.telemetry.as_ref().map(|tracker| {
                    let guard = tracker.begin(if tier == PeerTier::PublicPool { "public" } else { "circle" }, &model_id);
                    guard.set_routed(&model_id, Some(route_label), Some(route_label));
                    guard
                });
                let public_admission = PublicTextAdmission::from_job(&context, tier, &model_id, &job.payload)?;
                let dispatch = dispatch_inbound_text(public_admission.as_ref(), || context.worker.execute_boxed(job));
                let (handle, stream) = match tokio::select! {
                    biased;
                    _ = queue::wait_for_preemption(permit.preemption_signal()) => return Err("busy: public job preempted".into()),
                    result = dispatch => result,
                } {
                    Ok(exec) => exec,
                    Err(error) => {
                        if let Some(guard) = telemetry_guard {
                            guard.fail("dispatch_error");
                        }
                        return Err(if tier == PeerTier::PublicPool { "public inference dispatch failed".into() } else { format!("local worker dispatch failed: {error}") });
                    }
                };
                Ok((permit, handle, stream, telemetry_guard, tier, public_admission))
            })
            .await;
            let execution = match execution {
                Ok(execution) => execution,
                Err(_) => Err("remote batch job deadline reached before dispatch".to_string()),
            };
            // Keep the shared validator's permit alive through the entire v1
            // batch drain and receipt/response encoding, matching the legacy
            // handler's semaphore lifetime.
            let (permit, handle, mut stream, telemetry_guard, tier, public_admission) =
                match execution {
                    Ok(execution) => execution,
                    Err(reason) => {
                        warn!(%reason, "relay: rejecting inbound batch request");
                        return JobRelayResponse::Err { reason };
                    }
                };

            let mut events: Vec<JobEvent> = Vec::new();
            let mut final_completion_tokens: Option<u64> = None;
            let mut final_done_reason: &'static str = "stop";
            loop {
                match tokio::select! {
                    biased;
                    _ = queue::wait_for_preemption(permit.preemption_signal()) => {
                        handle.cancel();
                        // Dropping the worker stream closes the backend request
                        // before the shared permit is released.
                        drop(stream);
                        return JobRelayResponse::Err { reason: "busy: public job preempted".into() };
                    }
                    event = timeout_at(deadline, futures::StreamExt::next(&mut stream)) => event,
                } {
                    Ok(Some(mut event)) => {
                        if public_admission
                            .as_ref()
                            .is_some_and(|admission| !admission.active(&context))
                        {
                            handle.cancel();
                            drop(stream);
                            drop(handle);
                            return JobRelayResponse::Err {
                                reason: "policy: public compute paused".into(),
                            };
                        }
                        sanitize_public_event(tier, &mut event);
                        if tier == PeerTier::PublicPool
                            && matches!(&event, JobEvent::Output(chunk) if chunk.kind != "token")
                        {
                            handle.cancel();
                            drop(stream);
                            drop(handle);
                            return JobRelayResponse::Err {
                                reason: "public inference produced unsupported output".into(),
                            };
                        }
                        match &event {
                            JobEvent::Output(_) => {
                                if let Some(guard) = telemetry_guard.as_ref() {
                                    guard.record_token();
                                }
                            }
                            JobEvent::Final { result, error } => {
                                if result.metrics.completion_tokens > 0 {
                                    final_completion_tokens =
                                        Some(result.metrics.completion_tokens);
                                }
                                final_done_reason =
                                    inbound_done_reason(&result.completion, error.as_ref());
                            }
                            _ => {}
                        }
                        events.push(event);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        if let Some(guard) = telemetry_guard {
                            guard.fail("timeout");
                        }
                        handle.cancel();
                        return JobRelayResponse::Err {
                            reason: "remote batch job drain deadline reached".to_string(),
                        };
                    }
                }
            }
            // SEC-05: ship the worker's `SignedReceipt<JobResult>` back in the
            // relay response so the requesting side can verify + bind it. The
            // commitment also rides inside `JobEvent::Final`, but only the
            // signed receipt proves *which worker* produced *which job*.
            let receipt_bytes = match timeout_at(deadline, handle.finish()).await {
                Ok(Ok(receipt)) => match serde_json::to_vec(&receipt) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(error = %e, "relay: failed to encode receipt; returning unverifiable batch");
                        Vec::new()
                    }
                },
                Ok(Err(e)) => {
                    // No receipt available (worker dropped). Return the events
                    // anyway; the requester treats an empty receipt as
                    // unverifiable rather than a hard failure.
                    warn!(error = %e, "relay: worker produced no receipt");
                    Vec::new()
                }
                Err(_) => {
                    if let Some(guard) = telemetry_guard {
                        guard.fail("timeout");
                    }
                    return JobRelayResponse::Err {
                        reason: "remote batch receipt deadline reached".to_string(),
                    };
                }
            };

            if tier == PeerTier::PublicPool && receipt_bytes.is_empty() {
                return JobRelayResponse::Err {
                    reason: "public inference receipt unavailable".into(),
                };
            }
            let encoded = match serde_json::to_vec(&events) {
                Ok(b) => b,
                Err(e) => {
                    if let Some(guard) = telemetry_guard {
                        guard.fail("encode_error");
                    }
                    return JobRelayResponse::Err {
                        reason: format!("encode events: {e}"),
                    };
                }
            };
            if let Some(guard) = telemetry_guard {
                guard.finish(
                    final_done_reason,
                    Some(context.route_label(tier)),
                    final_completion_tokens,
                );
            }
            JobRelayResponse::Ok {
                events: encoded,
                receipt: receipt_bytes,
            }
        }) as _
    })
}

/// SEC-06 PeerID-bind: does the manifest's hex `signer_pubkey` derive to the
/// libp2p `PeerId` that delivered the request? Returns `false` on malformed
/// hex / invalid key (fail-closed). Reuses the same Ed25519→PeerId primitive
/// as receipt verification (`worker_pubkey_to_peer_id`).
fn signer_matches_peer(signer_pubkey_hex: &str, delivering_peer: PeerId) -> bool {
    worker_pubkey_to_peer_id(signer_pubkey_hex)
        .map(|derived| derived == delivering_peer)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;

#[cfg(test)]
mod public_pool_tests {
    use super::*;
    use crate::node_config::{NodeConfig, NodeConfigStore};
    use crate::policy::{PolicyConfig, PolicyState};
    use crate::registry::DhtTransport;
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{ChatMessage, ChatRole, InferenceJobSpec, SamplingParams};

    #[derive(Default)]
    struct TestTransport(std::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>);
    #[async_trait::async_trait]
    impl DhtTransport for TestTransport {
        async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(key, value);
            Ok(())
        }

        async fn get_record(&self, key: Vec<u8>) -> anyhow::Result<Vec<Vec<u8>>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .into_iter()
                .collect())
        }
    }

    fn text_job() -> JobSpec {
        JobSpec::Inference(InferenceJobSpec {
            model_cid: ModelCid([1; 32]).to_hex(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: "hello".into(),
                images: vec![],
                tool_calls: vec![],
                tool_call_id: None,
                name: None,
            }],
            prompt: None,
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(32),
            stream: true,
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
        })
    }

    fn sign(identity: &NodeIdentity, job: JobSpec) -> SignedManifest<JobSpec> {
        ManifestBuilder::new(job)
            .expires_at(chrono::Utc::now() + chrono::Duration::minutes(5))
            .sign_with(identity)
            .unwrap()
    }

    async fn context(donate: bool, policy: PolicyConfig) -> InboundRelayContext {
        let registry = Arc::new(ModelRegistry::new(
            NodeIdentity::generate(),
            Arc::new(TestTransport::default()),
        ));
        registry
            .advertise_loaded(ModelCapabilities::now(
                "test-model",
                ModelCid([1; 32]),
                "Q4_K_M",
                4096,
                1,
                "llama.cpp",
            ))
            .await
            .unwrap();
        let policy = Arc::new(PolicyEngine::new_for_tests(policy, PolicyState::default()));
        let mut context =
            InboundRelayContext::new(Arc::new(crate::echo::EchoWorker::new()), registry, policy);
        context.public_config = Some(NodeConfigStore::in_memory(NodeConfig {
            public_donate_enabled: donate,
            approved_provide_models: vec!["test-model".into()],
            ..NodeConfig::default()
        }));
        context.auto_providing_config = context.public_config.clone();
        context
    }

    #[tokio::test]
    async fn explicit_public_consent_is_independent_of_circle_sharing() {
        let client = NodeIdentity::generate();
        let manifest = sign(&client, text_job());
        let policy = PolicyConfig {
            serve_models: vec![],
            ..PolicyConfig::default()
        };
        let context = context(true, policy).await;
        assert!(
            !context
                .public_config
                .as_ref()
                .unwrap()
                .snapshot()
                .providing_enabled
        );
        let result = prepare_inbound_relay(
            node_identity_peer_id(&client),
            serde_json::to_vec(&manifest).unwrap(),
            None,
            &context,
            admit_live_slot,
        )
        .await;
        assert!(matches!(
            result,
            Ok((Admission::Ready(_), _, _, PeerTier::PublicPool))
        ));
        context
            .public_config
            .as_ref()
            .unwrap()
            .set_public_donate_enabled(false)
            .unwrap();
        assert!(
            authorize_inbound_submitter(&context, &manifest, node_identity_peer_id(&client))
                .is_err()
        );
    }

    #[tokio::test]
    async fn tier_assignment_respects_live_config_and_explicit_circle_enrollment() {
        let enrolled = NodeIdentity::generate();
        let stranger = NodeIdentity::generate();
        let circle_job = sign(&enrolled, text_job());
        let public_job = sign(&stranger, text_job());
        let policy = PolicyConfig {
            authorized_submitters: vec![circle_job.signer_pubkey.clone()],
            allow_unauthenticated_jobs: true, // must never expand production permissions
            ..PolicyConfig::default()
        };
        let context = context(false, policy).await;
        assert_eq!(
            authorize_inbound_submitter(&context, &circle_job, node_identity_peer_id(&enrolled)),
            Ok(PeerTier::TrustedCircle)
        );
        assert!(authorize_inbound_submitter(
            &context,
            &public_job,
            node_identity_peer_id(&stranger)
        )
        .is_err());
        context
            .public_config
            .as_ref()
            .unwrap()
            .set_public_donate_enabled(true)
            .unwrap();
        assert_eq!(
            authorize_inbound_submitter(&context, &public_job, node_identity_peer_id(&stranger)),
            Ok(PeerTier::PublicPool)
        );
        assert!(authorize_inbound_submitter(
            &context,
            &circle_job,
            node_identity_peer_id(&stranger)
        )
        .is_err());
        assert!(authorize_inbound_submitter(
            &context,
            &public_job,
            node_identity_peer_id(&enrolled)
        )
        .is_err());
    }

    #[test]
    fn public_text_contract_excludes_tool_history_and_nontext_jobs() {
        let mut job = text_job();
        assert!(is_public_text_job(&job));
        if let JobSpec::Inference(spec) = &mut job {
            spec.messages[0].role = ChatRole::Tool;
        }
        assert!(!is_public_text_job(&job));

        let mut job = text_job();
        if let JobSpec::Inference(spec) = &mut job {
            spec.tool_choice = Some(phase_protocol::ToolChoice::None);
        }
        assert!(!is_public_text_job(&job));
        let mut job = text_job();
        if let JobSpec::Inference(spec) = &mut job {
            spec.messages[0].images.push("image".into());
        }
        assert!(!is_public_text_job(&job));

        let mut job = text_job();
        if let JobSpec::Inference(spec) = &mut job {
            spec.messages[0].tool_calls.push(phase_protocol::ToolCall {
                id: "call".into(),
                r#type: "function".into(),
                function: phase_protocol::ToolFunctionCall {
                    name: "example".into(),
                    arguments_json: "{}".into(),
                },
            });
        }
        assert!(!is_public_text_job(&job));
        assert!(!is_public_text_job(&JobSpec::Embedding(
            phase_protocol::EmbeddingJobSpec {
                model_cid: ModelCid([1; 32]).to_hex(),
                input: vec!["hello".into()],
            }
        )));
        assert!(!is_public_text_job(&JobSpec::Wasm(
            phase_protocol::WasmJobSpec {
                module_cid: ModelCid([2; 32]).to_hex(),
                input: vec![],
                max_duration_ms: Some(100),
                max_memory_bytes: Some(1024),
            }
        )));
    }

    #[tokio::test]
    async fn public_sharded_or_paused_provider_refused_before_queueing() {
        let client = NodeIdentity::generate();
        let manifest = sign(&client, text_job());
        let mut context = context(true, PolicyConfig::default()).await;
        context.sharded_route = true;
        assert!(prepare_inbound_relay(
            node_identity_peer_id(&client),
            serde_json::to_vec(&manifest).unwrap(),
            None,
            &context,
            admit_live_slot
        )
        .await
        .is_err());
        context.sharded_route = false;
        context.policy.set_manual_pause(true).await;
        assert!(prepare_inbound_relay(
            node_identity_peer_id(&client),
            serde_json::to_vec(&manifest).unwrap(),
            None,
            &context,
            admit_live_slot
        )
        .await
        .is_err());
        assert_eq!(context.slots.stats().active_slots, 0);
    }

    /// A simulated coordinator worker makes the dispatch posture observable;
    /// receipt signing is still the real EchoWorker implementation.
    struct ClusterWitness(crate::echo::EchoWorker);
    impl phase_protocol::Worker for ClusterWitness {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            phase_protocol::Worker::supported_kinds(&self.0)
        }
        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            assert!(public_pool_dispatch());
            assert!(!local_only_dispatch());
            phase_protocol::Worker::execute(&self.0, job).await
        }
    }

    #[tokio::test]
    async fn opted_in_cluster_uses_only_coordinator_text_ingress_and_receipt() {
        let stranger = NodeIdentity::generate();
        let coordinator = NodeIdentity::generate();
        let mut context = context(true, PolicyConfig::default()).await;
        context.sharded_route = true;
        context
            .registry
            .set_public_text_placement_provider(Arc::new(|_| PublicTextPlacement::TrustedCluster));
        let config = context.public_config.clone().unwrap();
        config
            .update(|cfg| {
                cfg.cluster_enabled = true;
                Ok(())
            })
            .unwrap();
        let rejected = sign(&stranger, text_job());
        assert!(prepare_inbound_relay(
            node_identity_peer_id(&stranger),
            serde_json::to_vec(&rejected).unwrap(),
            None,
            &context,
            admit_live_slot
        )
        .await
        .is_err());
        assert_eq!(context.slots.stats().active_slots, 0);
        config
            .update(|cfg| {
                cfg.public_donate_cluster_models = true;
                Ok(())
            })
            .unwrap();
        let mut bad_job = text_job();
        if let JobSpec::Inference(spec) = &mut bad_job {
            spec.messages[0]
                .images
                .push("data:image/png;base64,abc".into());
        }
        let bad_manifest = sign(&stranger, bad_job);
        assert!(prepare_inbound_relay(
            node_identity_peer_id(&stranger),
            serde_json::to_vec(&bad_manifest).unwrap(),
            None,
            &context,
            admit_live_slot
        )
        .await
        .is_err());
        assert_eq!(context.slots.stats().active_slots, 0);
        context.worker = Arc::new(ClusterWitness(crate::echo::EchoWorker {
            identity: coordinator.clone(),
            token_delay: Duration::ZERO,
        }));
        let manifest = sign(&stranger, text_job());
        let admission = PublicTextAdmission::from_job(
            &context,
            PeerTier::PublicPool,
            "test-model",
            &manifest.payload,
        )
        .unwrap()
        .unwrap();
        assert!(admission.active(&context));
        let handler = make_inbound_relay_handler_with_context(context.clone());
        let response = handler(
            node_identity_peer_id(&stranger),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .await;
        let JobRelayResponse::Ok { receipt, .. } = response else {
            panic!("coordinator text relay did not complete");
        };
        let receipt: SignedReceipt<JobResult> = serde_json::from_slice(&receipt).unwrap();
        receipt.verify().unwrap();
        assert_eq!(
            receipt.worker_pubkey,
            hex::encode(coordinator.verifying_key().to_bytes())
        );
        config
            .update(|cfg| {
                cfg.public_donate_cluster_models = false;
                Ok(())
            })
            .unwrap();
        assert!(!admission.active(&context));
    }

    #[test]
    fn public_progress_and_errors_redacted_without_mutating_commitments() {
        let mut progress = JobEvent::Progress(ProgressUpdate {
            kind: "model_load".into(),
            fraction: None,
            message: Some("backend detail".into()),
        });
        sanitize_public_event(PeerTier::PublicPool, &mut progress);
        assert!(matches!(
            progress,
            JobEvent::Progress(ProgressUpdate { message: None, .. })
        ));
        let result = JobResult {
            job_spec_hash: [1; 32],
            output_commitment: [2; 32],
            output_chunk_count: 1,
            completion: Completion::Error,
            resumption: None,
            metrics: JobMetrics::default(),
        };
        let mut event = JobEvent::Final {
            result: result.clone(),
            error: Some("backend detail".into()),
        };
        sanitize_public_event(PeerTier::PublicPool, &mut event);
        assert!(
            matches!(event, JobEvent::Final { result: actual, error: Some(error) } if actual == result && error == "public inference failed")
        );
    }

    #[tokio::test]
    async fn public_route_requires_consent_and_never_has_stranger_fallbacks() {
        let transport = Arc::new(TestTransport::default());
        let own = NodeIdentity::generate();
        let registry = Arc::new(ModelRegistry::new(own.clone(), transport.clone()));
        let mut registrations = Vec::new();
        for _ in 0..2 {
            let identity = NodeIdentity::generate();
            let provider = ModelRegistry::new(identity.clone(), transport.clone());
            provider.set_dht_publish_enabled(false);
            provider
                .advertise_loaded(ModelCapabilities::now(
                    "test-model",
                    ModelCid([1; 32]),
                    "Q4_K_M",
                    4096,
                    1,
                    "llama.cpp",
                ))
                .await
                .unwrap();
            assert!(provider
                .publish_public_catalog(&NodeConfig {
                    public_donate_enabled: true,
                    approved_provide_models: vec!["test-model".into()],
                    ..Default::default()
                })
                .await
                .unwrap());
            registrations.push(phase_net::discovery::RendezvousPeer {
                namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                peer_id: node_identity_peer_id(&identity),
                addresses: vec!["/ip4/127.0.0.1/tcp/12345".parse().unwrap()],
                ttl_seconds: 600,
            });
        }
        registry
            .refresh_public_pool_peers(PeerId::random(), registrations)
            .await;
        let config = NodeConfigStore::in_memory(NodeConfig::default());
        let discovery = Arc::new(
            Discovery::new(phase_net::DiscoveryConfig {
                identity: Some(own.clone()),
                ..Default::default()
            })
            .unwrap(),
        );
        let policy = Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig::default(),
            PolicyState::default(),
        ));
        let public_transport = Arc::new(EphemeralPublicTransport::primary(
            discovery.clone(),
            own.clone(),
        ));
        public_transport.reconcile(true).await.unwrap();
        let router = Router::new(None, registry, policy, own, discovery)
            .with_remote_access(None, true) // legacy flag must NOT opt into public
            .with_public_config(config.clone())
            .with_public_transport(public_transport);
        assert!(matches!(
            router.route("test-model", false).await.via,
            RouteVia::Refused { .. }
        ));
        config.set_public_consume_enabled(true).unwrap();
        let decision = router.route("test-model", false).await;
        assert!(matches!(decision.via, RouteVia::PublicPool { .. }));
        assert!(decision.fallback_peers.is_empty());
        assert!(matches!(
            router.route("test-model", true).await.via,
            RouteVia::Refused { .. }
        ));
        assert!(matches!(
            router
                .route_with_capabilities("test-model", false, true, false)
                .await
                .0
                .via,
            RouteVia::Refused { .. }
        ));
        assert!(matches!(
            router
                .route_with_capabilities("test-model", false, false, true)
                .await
                .0
                .via,
            RouteVia::Refused { .. }
        ));
        let virtual_model = router.ready_chat_model("auto", false, false).await.unwrap();
        assert!(virtual_model.decision.fallback_peers.is_empty());
        // The switch for other apps went off after the request was routed.
        let send = |by_name| {
            dispatch_named_public(by_name, || {
                router.execute(&decision, sign(&NodeIdentity::generate(), text_job()))
            })
        };
        let apps_off = |result: Result<RoutedExecution, RouterError>| {
            matches!(result, Err(RouterError::Refused { reason })
                if reason == crate::ollama::PUBLIC_POOL_APPS_OFF)
        };
        assert!(apps_off(send(true).await));
        assert!(!apps_off(send(false).await));
        config
            .update(|cfg| {
                cfg.public_consume_apps_enabled = true;
                Ok(())
            })
            .unwrap();
        assert!(!apps_off(send(true).await));
        config.set_public_consume_enabled(false).unwrap();
        assert!(router
            .execute(&decision, sign(&NodeIdentity::generate(), text_job()))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn running_public_batch_yields_slot_to_local_job() {
        let client = NodeIdentity::generate();
        let manifest = sign(&client, text_job());
        let mut context = context(true, PolicyConfig::default()).await;
        context.worker = Arc::new(crate::echo::EchoWorker {
            token_delay: Duration::from_secs(5),
            ..Default::default()
        });
        let slots = context.slots.clone();
        let handler =
            make_inbound_relay_handler_with_context_and_timeout(context, Duration::from_secs(10));
        let running = tokio::spawn(async move {
            handler(
                node_identity_peer_id(&client),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .await
        });
        timeout(Duration::from_secs(2), async {
            while slots.stats().active_slots == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let Admission::Queued(mut ticket) = slots.admit(QueueCaller::Local).unwrap() else {
            panic!("local work waits for cooperative preemption");
        };
        let response = timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(response, JobRelayResponse::Err { reason } if reason.contains("preempted"))
        );
        let permit = timeout(Duration::from_secs(2), async {
            loop {
                if let TicketUpdate::Granted(permit) = ticket.next_update().await {
                    break permit;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(slots.stats().active_slots, 1);
        drop(permit);
        assert_eq!(slots.stats().active_slots, 0);
    }
    #[tokio::test]
    async fn running_public_cluster_live_relay_yields_slot_to_trusted_circle() {
        let client = NodeIdentity::generate();
        let manifest = sign(&client, text_job());
        let mut context = context(true, PolicyConfig::default()).await;
        context.sharded_route = true;
        context
            .registry
            .set_public_text_placement_provider(Arc::new(|_| PublicTextPlacement::TrustedCluster));
        context
            .public_config
            .as_ref()
            .unwrap()
            .update(|cfg| {
                cfg.cluster_enabled = true;
                cfg.public_donate_cluster_models = true;
                Ok(())
            })
            .unwrap();
        context.worker = Arc::new(ClusterWitness(crate::echo::EchoWorker {
            token_delay: Duration::from_secs(5),
            ..Default::default()
        }));
        let slots = context.slots.clone();
        let handler = make_inbound_relay_stream_handler_with_context(context);
        let (_control_tx, controls) = tokio::sync::mpsc::channel(4);
        let (frames, mut frame_rx) = tokio::sync::mpsc::channel(8);
        let open = JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: manifest.manifest_hash().unwrap(),
            payload: serde_json::to_vec(&manifest).unwrap(),
            deadline_unix_ms: unix_time_ms() + 10_000,
            idle_timeout_ms: 5_000,
        };
        let running = tokio::spawn(handler(
            node_identity_peer_id(&client),
            open,
            controls,
            frames,
        ));
        let accepted = timeout(Duration::from_secs(2), frame_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(accepted.kind, JobRelayStreamFrameKind::Accepted));
        let Admission::Queued(mut ticket) = slots
            .admit(QueueCaller::TrustedCircle(PeerId::random()))
            .unwrap()
        else {
            panic!("trusted work waits for public cancellation");
        };
        // A token may already be buffered before the trusted arrival.
        let terminal = timeout(Duration::from_secs(2), async {
            loop {
                let frame = frame_rx.recv().await.expect("preemption terminal frame");
                if !matches!(frame.kind, JobRelayStreamFrameKind::Event { .. }) {
                    break frame;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(terminal.kind, JobRelayStreamFrameKind::Failed { reason } if reason.contains("preempted"))
        );
        timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        let permit = timeout(Duration::from_secs(2), async {
            loop {
                if let TicketUpdate::Granted(permit) = ticket.next_update().await {
                    break permit;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(slots.stats().active_slots, 1);
        drop(permit);
        assert_eq!(slots.stats().active_slots, 0);
    }

    #[test]
    fn candidate_rank_key_elevates_speed_and_low_rtt_within_healthy_band_only() {
        use crate::reputation::{AssessmentClass, PeerAssessment};
        use phase_net::{PeerTransportMetrics, ReachabilityPath};

        let make_assessment = |peer_id: &str, class: AssessmentClass, score: i16| PeerAssessment {
            peer_id: peer_id.to_string(),
            class,
            score,
            confidence_permille: 1000,
            evidence_count: 5,
            explanation: String::new(),
            quarantined_until_unix_ms: None,
            integrity_strikes: 0,
            refusal_backoff_until_unix_ms: None,
            recent_refusals: 0,
            chronic_refuser: false,
        };

        let fast_direct = make_assessment("peer-a", AssessmentClass::Observed, 82);
        let slow_relayed = make_assessment("peer-b", AssessmentClass::Observed, 88);
        let pinned_slow = make_assessment("peer-c", AssessmentClass::Pinned, 80);
        let much_higher_integrity = make_assessment("peer-d", AssessmentClass::Observed, 95);
        let low_rtt_direct = PeerTransportMetrics {
            path: ReachabilityPath::Direct,
            rtt_ms: Some(18),
        };
        let high_rtt_relayed = PeerTransportMetrics {
            path: ReachabilityPath::Relayed,
            rtt_ms: Some(240),
        };
        let fast_perf = PeerPerfSample {
            ttft_ms: 90,
            tok_per_s_x10: 520,
            updated_at: std::time::Instant::now(),
        };
        let slow_perf = PeerPerfSample {
            ttft_ms: 420,
            tok_per_s_x10: 110,
            updated_at: std::time::Instant::now(),
        };

        let k_fast = candidate_rank_key(&fast_direct, 0, Some(&low_rtt_direct), Some(&fast_perf));
        let k_slow =
            candidate_rank_key(&slow_relayed, 0, Some(&high_rtt_relayed), Some(&slow_perf));
        let k_pinned =
            candidate_rank_key(&pinned_slow, 0, Some(&high_rtt_relayed), Some(&slow_perf));
        let k_higher = candidate_rank_key(
            &much_higher_integrity,
            0,
            Some(&high_rtt_relayed),
            Some(&slow_perf),
        );

        // Within the same 10-point healthy score band (80..89), Direct + low RTT + higher tok/s wins.
        assert!(k_fast < k_slow);
        // Trust class (Pinned) and a higher integrity score band (90..99 vs 80..89) always beat speed.
        assert!(k_pinned < k_fast);
        assert!(k_higher < k_fast);
        // Even when the higher-integrity peer already has an active in-flight job,
        // reputation score band still outranks an idle lower-band peer.
        let k_higher_busy = candidate_rank_key(
            &much_higher_integrity,
            1,
            Some(&high_rtt_relayed),
            Some(&slow_perf),
        );
        assert!(k_higher_busy < k_fast);
    }
}
