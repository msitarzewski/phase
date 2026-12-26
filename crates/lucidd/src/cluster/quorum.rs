// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coordinator-side slice-quorum engine.
//!
//! The engine asks each configured trusted-circle helper for a signed
//! capacity offer ([`super::offer`]), keeps a stable view of which helpers
//! can be relied on, and plans every local llama.cpp model with
//! [`plan_slice_quorum`]. A model is available only while its plan is
//! ready: every slice it needs is held by this node or a counted helper.
//!
//! ## Helper stability
//!
//! - A helper counts after [`STABLE_OFFERS_TO_COUNT`] consecutive valid
//!   offers with its RPC server serving.
//! - It stops counting after [`MISSED_POLLS_TO_DROP`] missed polls, at once
//!   when it refuses (cluster off, paused, not enrolled), when it runs a
//!   different runtime build, or when a live tunnel to it is lost.
//! - A helper whose capacity a load could not use (it failed to attach) is
//!   excluded for [`LOAD_FAILURE_EXCLUSION`]. A failed load that no helper
//!   can be blamed for holds the model back for [`LOAD_RETRY_BACKOFF`].
//! - An offer counts only until it expires, and an active plan holds only
//!   while every helper's latest offer still covers its assigned bytes.
//! - Every participant of a sliced plan has exactly one GPU: a plan's
//!   `--tensor-split` has one weight per RPC endpoint plus one for this
//!   node, so CPU-only or multi-GPU helpers are not planned with, and a
//!   coordinator without exactly one GPU serves only what fits locally.
//!
//! ## Repacking
//!
//! - A helper of the active plan drops: the plan is replaced by the best
//!   plan without it, or the model waits. The worker unloads the old plan.
//! - A helper joins while the model waits: replan, the model becomes ready.
//! - A helper joins while the model is ready: nothing moves mid-session.
//!   The model is repacked only once it is not loading or generating, it has
//!   been idle for [`IDLE_REPACK_AFTER`] and the new plan needs fewer
//!   helpers or uses a GPU the operator ordered ahead, or when the operator
//!   asks (`POST /api/lucid/cluster/rebalance`).
//! - The operator changes the GPU order: a model follows once it is not
//!   loading or generating.
//!
//! Public views carry labels (`Helper 1`), slice counts and backend names
//! only: never PeerIds or addresses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use phase_net::{
    CapacityOfferReply, Discovery, PeerId, ReachabilityPath, CAPACITY_OFFER_MIN_INTERVAL,
    CAPACITY_OFFER_RATE_LIMITED_REASON,
};
use serde::Serialize;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::offer::{
    verify_capacity_offer, CapacityOfferRequest, HelperCapacity, VerifiedCapacityOffer,
};
use crate::node_config::{ClusterSpreadMode, NodeConfigStore, THIS_DEVICE};
use crate::shard_plan::{
    gpu_order_rank, inspect_gguf_shard_spec, plan_slice_quorum_with_options, GgufModelShardSpec,
    HelperSliceOffer, QuorumState, SliceQuorumPlan,
};

/// Poll interval for helpers that already count.
pub const QUORUM_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Poll interval for helpers that do not count yet, so a helper that comes
/// online is noticed quickly. Above the helper-side 5 s rate limit.
pub const PENDING_POLL_INTERVAL: Duration = Duration::from_secs(6);
/// Consecutive valid offers before a helper counts.
pub const STABLE_OFFERS_TO_COUNT: u32 = 2;
/// Consecutive missed polls before a counted helper stops counting.
pub const MISSED_POLLS_TO_DROP: u32 = 3;
/// How long a helper that failed a load stays excluded.
pub const LOAD_FAILURE_EXCLUSION: Duration = Duration::from_secs(10 * 60);
/// How long a model waits after a failed load no helper can be blamed for.
pub const LOAD_RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// Idle time after which a ready model may be repacked onto fewer helpers.
pub const IDLE_REPACK_AFTER: Duration = Duration::from_secs(10 * 60);
/// Prefix of every refusal for a model whose quorum is not ready. HTTP maps
/// it to `503` + `Retry-After`.
pub const QUORUM_REFUSAL_PREFIX: &str = "cluster quorum not met";
/// Helpers one coordinator plans with (16 RPC devices minus itself).
pub const MAX_QUORUM_HELPERS: usize = 15;
/// Round-trip time ceiling (ms) considered LAN-fast for opportunistic `Spread`
/// sharding and remote home-cluster delegation. Home Ethernet (1-5ms) and home
/// Wi-Fi with capacity-offer signing (8-30ms) stay under this ceiling; coffee-
/// shop / cellular WAN links (60-200ms+) sit well above it:
/// - Locally-fitting models stay local instead of spilling onto WAN links.
/// - Sharded models prefer delegating to an enrolled home coordinator over
///   `/phase/job-relay/2.0.0` when available.
pub const WAN_RTT_THRESHOLD_MS: u32 = 35;
/// How often the engine wakes to check which helpers are due.
const ENGINE_TICK: Duration = Duration::from_secs(2);
/// How often connected authorized non-helper circle candidates are probed for
/// display metadata (`device_name`, `hardware_summary`, `usable_bytes`).
const CANDIDATE_POLL_INTERVAL: Duration = Duration::from_secs(30);
const MAX_PEER_METADATA: usize = 64;
const MAX_CANDIDATE_PROBES_PER_TICK: usize = 4;
const MAX_CONCURRENT_OFFER_REQUESTS: usize = phase_net::MAX_OUTBOUND_CAPACITY_OFFERS;

/// Peer-reported display and capacity metadata learned from trusted-circle
/// capacity offers (strictly point-to-point, never published on DHT).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeerClusterMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub usable_bytes: u64,
    pub serving: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal_reason: Option<String>,
}

/// What a helper looks like from the coordinator, for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperStatus {
    /// Counts toward quorums.
    Online,
    /// Not (or no longer) answering reliably, not serving, or excluded.
    Stale,
    /// Answered, but refused (cluster mode off, paused, not enrolled).
    Refused,
    /// Working, but another computer's model is loaded on it.
    InUse,
    /// Runs a LUCID or runtime version this coordinator cannot plan with.
    UpdateRequired,
}

/// A model's quorum state as the HTTP surfaces report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicQuorumState {
    Waiting,
    Ready,
    Loading,
    Blocked,
}

/// One helper row of a model's quorum view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelperQuorumView {
    pub label: String,
    /// Slices held in the active plan, or what the helper could hold while
    /// the model waits.
    pub slices: u32,
    pub backend: Option<String>,
    pub status: HelperStatus,
    /// Usable memory (bytes) advertised by the helper's latest capacity offer.
    pub usable_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_summary: Option<String>,
}

/// The `/api/lucid/cluster` `quorum[]` entry for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelQuorumView {
    pub model: String,
    pub model_cid: String,
    pub ctx_size: u32,
    pub required_slices: u32,
    pub online_slices: u32,
    pub state: PublicQuorumState,
    pub reason: Option<String>,
    pub slice_bytes: u64,
    pub local_slices: u32,
    pub helpers: Vec<HelperQuorumView>,
}

/// Participation state of a helper in [`PoolSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolHelperState {
    /// Counted toward slice quorums and included in `total_pool_bytes`.
    Counted,
    /// Answered with a valid serving offer and warming up to quorum stability.
    Warming,
    /// Not answering reliably, expired, excluded, refused, or not serving.
    Stale,
    /// Excluded automatically because its transport path is `"relayed"` while
    /// `pause_on_relayed` is active.
    PausedRelayed,
}

/// One helper entry in [`PoolSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolHelperSummary {
    pub label: String,
    pub peer_id: String,
    pub usable_bytes: u64,
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_summary: Option<String>,
    pub path: String,
    pub state: PoolHelperState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
}

/// Live cluster memory pool snapshot returned by [`QuorumHandle::pool_summary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolSummary {
    pub local_usable_bytes: u64,
    pub local_backend: String,
    pub local_excluded: bool,
    pub total_pool_bytes: u64,
    pub spread_mode: ClusterSpreadMode,
    pub pause_on_relayed: bool,
    pub online_helpers: Vec<PoolHelperSummary>,
}

/// The ready plan a model is (or will be) loaded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSlicePlan {
    pub model_cid: String,
    pub plan: SliceQuorumPlan,
    /// Helpers in `--rpc` / tensor-split order (the coordinator follows).
    pub helpers: Vec<PeerId>,
}

impl ActiveSlicePlan {
    pub fn fingerprint(&self) -> [u8; 32] {
        self.plan.plan_fingerprint
    }

    pub fn uses_helpers(&self) -> bool {
        !self.helpers.is_empty()
    }

    /// The `--tensor-split` for the pinned llama.cpp (b12651) with full
    /// offload, or `None` when no helper takes part.
    ///
    /// llama.cpp divides layer positions by `n_layer + 1` under full offload:
    /// the output layer is an extra slot, placed on the last device. Plain
    /// layer counts would therefore shift layers between devices. Adding the
    /// output slot to the coordinator's weight makes the cumulative split
    /// points land exactly on the planned layer boundaries, so each device
    /// gets exactly its planned layers and the coordinator also keeps the
    /// output head.
    pub fn launch_tensor_split(&self) -> Option<String> {
        if !self.uses_helpers() {
            return None;
        }
        let mut weights = self.plan.tensor_split_weights.clone();
        let last = weights.last_mut()?;
        *last = last.checked_add(1)?;
        Some(
            weights
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

/// How the worker should spawn a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnPlan {
    /// Slice planning does not manage this node (manual split, cluster off).
    Unmanaged,
    Ready(ActiveSlicePlan),
    NotReady(String),
}

/// What the router should do with a local model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteQuorum {
    Unmanaged,
    Ready {
        uses_helpers: bool,
        /// Highest measured round-trip latency (ms) among the helpers assigned
        /// in this plan (`None` when local-only or before first RTT sample).
        max_helper_rtt_ms: Option<u32>,
    },
    NotReady {
        reason: String,
    },
}

/// Aggregate, metadata-only telemetry for the Activity Monitor.
/// Per-helper slice/layer/backend/RTT metadata carried inside [`QuorumTelemetry`]
/// for `/api/lucid/telemetry` (matched by `PeerId` in the HTTP layer and never
/// serialized with PeerIds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperTelemetryMeta {
    pub slices: u32,
    pub layers: Option<u32>,
    pub backend: Option<String>,
    pub rtt_ms: Option<u32>,
}

/// Compact quorum snapshot for `/api/lucid/telemetry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuorumTelemetry {
    pub required: u32,
    pub online: u32,
    pub state: PublicQuorumState,
    pub local_slices: u32,
    pub total_layers: Option<u32>,
    pub local_layers: Option<u32>,
    /// Slices per configured helper. Never serialized: the HTTP layer
    /// matches its own traffic rows by peer and shows only the count.
    #[serde(skip)]
    pub helper_slices: Vec<(PeerId, u32)>,
    #[serde(skip)]
    pub helper_meta: Vec<(PeerId, HelperTelemetryMeta)>,
}

impl QuorumTelemetry {
    /// Slices `peer` holds (or would hold) in this model's plan.
    pub fn slices_for(&self, peer: &PeerId) -> Option<u32> {
        self.helper_slices
            .iter()
            .find(|(helper, _)| helper == peer)
            .map(|(_, slices)| *slices)
    }

    /// Exact transformer layer count assigned to `peer` in the active plan.
    pub fn layers_for(&self, peer: &PeerId) -> Option<u32> {
        self.helper_meta
            .iter()
            .find(|(helper, _)| helper == peer)
            .and_then(|(_, meta)| meta.layers)
    }

    /// GPU backend reported by `peer` (e.g. `"cuda"`, `"metal"`).
    pub fn backend_for(&self, peer: &PeerId) -> Option<&str> {
        self.helper_meta
            .iter()
            .find(|(helper, _)| helper == peer)
            .and_then(|(_, meta)| meta.backend.as_deref())
    }

    /// Measured round-trip latency (ms) to `peer` from capacity-offer probes.
    pub fn rtt_ms_for(&self, peer: &PeerId) -> Option<u32> {
        self.helper_meta
            .iter()
            .find(|(helper, _)| helper == peer)
            .and_then(|(_, meta)| meta.rtt_ms)
    }
}

/// Fixed inputs of the engine.
#[derive(Debug, Clone)]
pub struct QuorumSettings {
    /// This coordinator.
    pub local_peer: PeerId,
    /// Helpers to plan with, in operator order (the worker's RPC peer set).
    pub helpers: Vec<PeerId>,
    pub ctx_size: u32,
    pub kv_cache_q8: bool,
}

/// Shared quorum state. Cheap to clone; consulted by the worker, the router
/// and the HTTP layer, and driven by [`QuorumEngine`].
#[derive(Clone)]
pub struct QuorumHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for QuorumHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuorumHandle")
            .field("helpers", &self.shared.settings.helpers.len())
            .finish_non_exhaustive()
    }
}

struct Shared {
    settings: QuorumSettings,
    state: Mutex<EngineState>,
    updates: watch::Sender<u64>,
    rebalance: Notify,
    /// Unix milliseconds, for offer validity windows.
    wall_clock: WallClock,
}

/// Source of Unix milliseconds (tests move it to expire offers).
pub(crate) type WallClock = Arc<dyn Fn() -> u64 + Send + Sync>;

struct EngineState {
    helpers: Vec<HelperRecord>,
    models: BTreeMap<String, ModelEntry>,
    /// The coordinator's own measured capacity; `None` until probed.
    local: Option<HelperCapacity>,
    /// Optional operator memory cap (from the Memory slider / `node.toml`)
    /// applied to this machine both as helper and as coordinator.
    local_budget: Option<u64>,
    /// Live slice distribution mode (`local_first` or `spread`).
    spread_mode: ClusterSpreadMode,
    /// When true, helpers currently reachable only via `"relayed"` paths are
    /// excluded so roaming onto cellular falls back cleanly to local-only.
    pause_on_relayed: bool,
    /// When true, this coordinator's GPU holds zero transformer slices
    /// (`local_slices = 0`, output head only) so all layers run on helpers.
    exclude_local: bool,
    /// Operator's GPU fill order (`NodeConfig::cluster_gpu_order`).
    gpu_order: Vec<String>,
    /// Operator-assigned friendly names per helper PeerId.
    peer_labels: BTreeMap<String, String>,
    /// Peer-reported display/hardware metadata learned from circle capacity
    /// offers (both selected helpers and connected authorized candidates).
    peer_metadata: BTreeMap<String, PeerClusterMetadata>,
    /// Last lazy probe timestamp for connected non-helper circle candidates.
    candidate_probed_at: HashMap<PeerId, Instant>,
    /// Peers known to only speak schema v1 (e.g. `rc42` helpers), with a
    /// bounded TTL so upgraded helpers re-probe v2 automatically.
    prefer_v1: HashMap<PeerId, Instant>,
    /// Operator rebalances asked for, and the last one carried out.
    rebalance_requested: u64,
    rebalance_completed: u64,
    /// Generations running per model (see [`QuorumHandle::begin_generation`]).
    in_flight: HashMap<String, usize>,
}

struct HelperRecord {
    peer: PeerId,
    consecutive_ok: u32,
    missed: u32,
    counted: bool,
    offer: Option<VerifiedCapacityOffer>,
    status: HelperStatus,
    /// Latest observed live transport path (`"direct"`, `"dcutr"`, `"relayed"`, `"unknown"`).
    path: Option<String>,
    /// Windowed minimum round-trip time (ms) across the last 3 capacity-offer
    /// polls (BBR-style RTprop filter: rejects transient Wi-Fi wake / QUIC
    /// reconnect spikes while snapping down immediately upon returning to LAN).
    rtt_ms: Option<u32>,
    rtt_samples: std::collections::VecDeque<u32>,
    excluded_until: Option<Instant>,
    last_polled: Option<Instant>,
}

impl HelperRecord {
    fn new(peer: PeerId) -> Self {
        Self {
            peer,
            consecutive_ok: 0,
            missed: 0,
            counted: false,
            offer: None,
            status: HelperStatus::Stale,
            path: None,
            rtt_ms: None,
            rtt_samples: std::collections::VecDeque::with_capacity(3),
            excluded_until: None,
            last_polled: None,
        }
    }

    fn record_rtt(&mut self, sample_rtt_ms: u32) {
        if self.rtt_samples.len() >= 3 {
            self.rtt_samples.pop_front();
        }
        self.rtt_samples.push_back(sample_rtt_ms);
        self.rtt_ms = self.rtt_samples.iter().copied().min();
    }

    fn clear_rtt(&mut self) {
        self.rtt_samples.clear();
        self.rtt_ms = None;
    }

    fn excluded(&self, now: Instant) -> bool {
        self.excluded_until.is_some_and(|until| now < until)
    }

    fn usable(&self, now: Instant) -> bool {
        self.counted && !self.excluded(now)
    }

    fn is_paused_relayed(&self, pause_on_relayed: bool) -> bool {
        pause_on_relayed && self.path.as_deref() == Some("relayed")
    }

    fn is_warming(&self, now: Instant, now_ms: u64) -> bool {
        !self.counted
            && self.consecutive_ok > 0
            && !self.excluded(now)
            && self
                .offer
                .as_ref()
                .is_some_and(|offer| offer.offer().serving && now_ms <= offer.expires_at_ms())
    }

    /// The offer this helper is planned with: it counts, is not excluded,
    /// is not paused due to a relayed path, and its offer has not expired.
    fn live_offer(
        &self,
        now: Instant,
        now_ms: u64,
        pause_on_relayed: bool,
    ) -> Option<&VerifiedCapacityOffer> {
        if self.is_paused_relayed(pause_on_relayed) {
            return None;
        }
        self.offer
            .as_ref()
            .filter(|offer| self.usable(now) && now_ms <= offer.expires_at_ms())
    }

    fn drop_now(&mut self, status: HelperStatus) {
        self.counted = false;
        self.consecutive_ok = 0;
        self.missed = MISSED_POLLS_TO_DROP;
        self.status = status;
    }

    fn due(&self, now: Instant) -> bool {
        let interval = if self.counted {
            QUORUM_POLL_INTERVAL
        } else {
            PENDING_POLL_INTERVAL
        };
        self.last_polled
            .is_none_or(|last| now.duration_since(last) >= interval)
    }
}

struct ModelEntry {
    alias: String,
    spec: Result<GgufModelShardSpec, String>,
    override_slices: Option<u32>,
    candidate: Result<SliceQuorumPlan, String>,
    active: Option<ActiveSlicePlan>,
    loading: Option<[u8; 32]>,
    last_used: Instant,
    /// True once this model has actually been loaded or generated against since
    /// startup; unused models can repack onto newly-online Spread LAN helpers or
    /// GPUs ordered ahead immediately instead of sitting on a boot-time local
    /// plan for 10 minutes.
    used: bool,
    /// The GPU order changed while this model was loading or answering; its
    /// plan follows once it is done.
    reorder: bool,
    advertised: Option<bool>,
    /// A failed load no helper could be blamed for holds the model back.
    retry_after: Option<Instant>,
}

/// One poll result for one helper.
enum PollOutcome {
    Offer(Box<VerifiedCapacityOffer>, u32),
    Refused(String),
    UpdateRequired,
    /// Peer only speaks capacity-offer schema v1; retry on next poll with v1.
    SchemaFallback,
    /// Asked again inside the helper's rate-limit interval: no news.
    RateLimited,
    Missed,
}

/// Counts one running generation of a model (held until its response stream
/// finishes or is dropped), so the model is never considered idle mid-stream.
pub struct GenerationGuard {
    handle: QuorumHandle,
    model_cid: String,
}

impl Drop for GenerationGuard {
    fn drop(&mut self) {
        let mut state = self.handle.lock();
        if let Some(count) = state.in_flight.get_mut(&self.model_cid) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.in_flight.remove(&self.model_cid);
            }
        }
        if let Some(entry) = state.models.get_mut(&self.model_cid) {
            entry.last_used = Instant::now();
            entry.used = true;
        }
    }
}

impl QuorumHandle {
    pub fn new(settings: QuorumSettings) -> Self {
        Self::with_wall_clock(settings, Arc::new(unix_time_ms))
    }

    pub(crate) fn with_wall_clock(mut settings: QuorumSettings, wall_clock: WallClock) -> Self {
        settings.helpers.truncate(MAX_QUORUM_HELPERS);
        let helpers = settings
            .helpers
            .iter()
            .copied()
            .map(HelperRecord::new)
            .collect();
        let (updates, _) = watch::channel(0);
        Self {
            shared: Arc::new(Shared {
                settings,
                state: Mutex::new(EngineState {
                    helpers,
                    models: BTreeMap::new(),
                    local: None,
                    local_budget: None,
                    spread_mode: ClusterSpreadMode::LocalFirst,
                    pause_on_relayed: false,
                    exclude_local: false,
                    gpu_order: Vec::new(),
                    peer_labels: BTreeMap::new(),
                    peer_metadata: BTreeMap::new(),
                    candidate_probed_at: HashMap::new(),
                    prefer_v1: HashMap::new(),
                    rebalance_requested: 0,
                    rebalance_completed: 0,
                    in_flight: HashMap::new(),
                }),
                updates,
                rebalance: Notify::new(),
                wall_clock,
            }),
        }
    }

    pub fn settings(&self) -> &QuorumSettings {
        &self.shared.settings
    }

    fn now_ms(&self) -> u64 {
        (self.shared.wall_clock)()
    }

    fn lock(&self) -> MutexGuard<'_, EngineState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Notified after every evaluation.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.updates.subscribe()
    }

    fn publish(&self) {
        self.shared
            .updates
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// The plan to spawn `model_cid` with. Every model is managed while the
    /// engine runs: one it has not evaluated yet is not ready.
    pub fn spawn_plan(&self, model_cid: &str) -> SpawnPlan {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let state = self.lock();
        match state.models.get(model_cid) {
            Some(entry) if entry.retry_after.is_some_and(|until| now < until) => {
                SpawnPlan::NotReady(format!(
                    "{QUORUM_REFUSAL_PREFIX}: the last load of this model's slice plan failed; retrying shortly"
                ))
            }
            Some(entry) => match &entry.active {
                // Re-checked at use: an offer may have expired, a helper may
                // have switched to a relayed path, or a budget shrunk since
                // the last evaluation.
                Some(active)
                    if active_plan_holds(
                        &state.helpers,
                        active,
                        now,
                        now_ms,
                        state.pause_on_relayed,
                    ) =>
                {
                    SpawnPlan::Ready(active.clone())
                }
                Some(_) => SpawnPlan::NotReady(format!(
                    "{QUORUM_REFUSAL_PREFIX}: this model's slice plan is being replaced"
                )),
                None => SpawnPlan::NotReady(refusal_reason(entry, &state.helpers)),
            },
            None => SpawnPlan::NotReady(format!(
                "{QUORUM_REFUSAL_PREFIX}: this model's slice quorum is still being evaluated"
            )),
        }
    }

    /// Every selected helper must have a current verified offer explicitly
    /// consenting to public work. A missing, expired or legacy offer refuses.
    pub fn helpers_consent_to_public_work(&self, plan: &ActiveSlicePlan) -> bool {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let state = self.lock();
        plan.uses_helpers()
            && plan.helpers.iter().all(|peer| {
                state
                    .helpers
                    .iter()
                    .find(|helper| &helper.peer == peer)
                    .and_then(|helper| helper.live_offer(now, now_ms, state.pause_on_relayed))
                    .is_some_and(|offer| offer.offer().public_cluster_work)
            })
    }

    /// What the router should do with local model `model_cid`.
    pub fn route_quorum(&self, model_cid: &str) -> RouteQuorum {
        match self.spawn_plan(model_cid) {
            SpawnPlan::Unmanaged => RouteQuorum::Unmanaged,
            SpawnPlan::Ready(plan) => {
                let max_helper_rtt_ms = if plan.uses_helpers() {
                    let state = self.lock();
                    plan.helpers
                        .iter()
                        .filter_map(|peer| {
                            state
                                .helpers
                                .iter()
                                .find(|h| &h.peer == peer)
                                .and_then(|h| h.rtt_ms)
                        })
                        .max()
                } else {
                    None
                };
                RouteQuorum::Ready {
                    uses_helpers: plan.uses_helpers(),
                    max_helper_rtt_ms,
                }
            }
            SpawnPlan::NotReady(reason) => RouteQuorum::NotReady { reason },
        }
    }

    /// Whether `/api/tags` must leave `model_cid` out: the engine plans it
    /// and its quorum is not ready. Models the engine does not plan (for
    /// example content installed only for sharing) are never hidden.
    pub fn hides(&self, model_cid: &str) -> bool {
        self.lock()
            .models
            .get(model_cid)
            .is_some_and(|entry| entry.active.is_none())
    }

    /// The `quorum[]` array of `/api/lucid/cluster`.
    pub fn snapshot(&self) -> Vec<ModelQuorumView> {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let state = self.lock();
        state
            .models
            .iter()
            .map(|(cid, entry)| model_view(&self.shared.settings, &state, cid, entry, now, now_ms))
            .collect()
    }

    /// Current live slice spread mode.
    pub fn spread_mode(&self) -> ClusterSpreadMode {
        self.lock().spread_mode
    }

    /// Current live relayed/cellular roaming guard state.
    pub fn pause_on_relayed(&self) -> bool {
        self.lock().pause_on_relayed
    }

    /// Whether this coordinator's GPU is excluded from cluster slice placement.
    pub fn exclude_local(&self) -> bool {
        self.lock().exclude_local
    }

    /// Peer-reported display/hardware metadata for connected circle devices.
    pub fn peer_metadata(&self) -> BTreeMap<String, PeerClusterMetadata> {
        self.lock().peer_metadata.clone()
    }

    /// Resolve a human-readable display name for `peer_id`:
    /// local operator override (`peer_labels`) -> peer's reported system name
    /// (`peer_metadata.device_name`) -> `fallback`.
    pub fn resolve_peer_label(&self, peer_id: &str, fallback: &str) -> String {
        let state = self.lock();
        resolve_label_from_state(&state, peer_id, fallback)
    }

    /// Update the live slice spread mode without restarting the daemon,
    /// immediately re-evaluating every model's slice plan.
    pub fn set_spread_mode(&self, mode: ClusterSpreadMode) {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let changed = {
            let mut state = self.lock();
            if state.spread_mode == mode {
                false
            } else {
                state.spread_mode = mode;
                let settings = self.shared.settings.clone();
                reevaluate(&settings, &mut state, now, now_ms, true);
                true
            }
        };
        if changed {
            self.publish();
            self.shared.rebalance.notify_one();
        }
    }

    /// Update the live relayed/cellular roaming guard without restarting the
    /// daemon, immediately re-evaluating every model's slice plan.
    pub fn set_pause_on_relayed(&self, pause: bool) {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let changed = {
            let mut state = self.lock();
            if state.pause_on_relayed == pause {
                false
            } else {
                state.pause_on_relayed = pause;
                let settings = self.shared.settings.clone();
                reevaluate(&settings, &mut state, now, now_ms, true);
                true
            }
        };
        if changed {
            self.publish();
            self.shared.rebalance.notify_one();
        }
    }

    /// Exclude or include this coordinator's GPU in cluster slice placement
    /// without restarting the daemon, immediately replanning all models.
    pub fn set_exclude_local(&self, exclude: bool) {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let changed = {
            let mut state = self.lock();
            if state.exclude_local == exclude {
                false
            } else {
                state.exclude_local = exclude;
                let settings = self.shared.settings.clone();
                reevaluate(&settings, &mut state, now, now_ms, true);
                true
            }
        };
        if changed {
            self.publish();
            self.shared.rebalance.notify_one();
        }
    }

    /// Change the order GPUs are filled in without restarting the daemon.
    /// Idle models are replanned immediately, busy ones when they finish.
    pub fn set_gpu_order(&self, order: Vec<String>) {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let changed = {
            let mut state = self.lock();
            if state.gpu_order == order {
                false
            } else {
                state.gpu_order = order;
                for entry in state.models.values_mut() {
                    entry.reorder = true;
                }
                let settings = self.shared.settings.clone();
                reevaluate(&settings, &mut state, now, now_ms, false);
                true
            }
        };
        if changed {
            self.publish();
            self.shared.rebalance.notify_one();
        }
    }

    /// Live memory pool summary across the coordinator and configured helpers.
    pub fn pool_summary(&self) -> PoolSummary {
        let now = Instant::now();
        let now_ms = self.now_ms();
        let state = self.lock();
        let local_usable_bytes = if state.exclude_local {
            0
        } else {
            state
                .local
                .as_ref()
                .map(|cap| cap.effective_budget(state.local_budget))
                .unwrap_or(0)
        };
        let local_backend = state
            .local
            .as_ref()
            .map(|cap| cap.backend.clone())
            .unwrap_or_else(|| "local".to_string());
        let can_slice = state.local.as_ref().is_none_or(HelperCapacity::single_gpu);
        let mut total_pool_bytes = local_usable_bytes;
        let online_helpers = state
            .helpers
            .iter()
            .enumerate()
            .map(|(index, helper)| {
                let peer_id = helper.peer.to_string();
                let fallback = format!("Helper {}", index + 1);
                let label = resolve_label_from_state(&state, &peer_id, &fallback);
                let backend = helper
                    .offer
                    .as_ref()
                    .map(|offer| offer.offer().backend.clone());
                let hardware_summary = helper
                    .offer
                    .as_ref()
                    .and_then(|offer| offer.offer().hardware_summary.clone())
                    .or_else(|| {
                        state
                            .peer_metadata
                            .get(&peer_id)
                            .and_then(|meta| meta.hardware_summary.clone())
                    });
                let usable_bytes = helper
                    .offer
                    .as_ref()
                    .map_or(0, |offer| offer.usable_bytes());
                let path = helper.path.clone().unwrap_or_else(|| {
                    if helper.offer.is_some() {
                        "unknown".to_string()
                    } else {
                        "offline".to_string()
                    }
                });
                let helper_state = if helper.is_paused_relayed(state.pause_on_relayed) {
                    PoolHelperState::PausedRelayed
                } else if helper
                    .live_offer(now, now_ms, state.pause_on_relayed)
                    .is_some()
                {
                    if can_slice {
                        total_pool_bytes = total_pool_bytes.saturating_add(usable_bytes);
                    }
                    PoolHelperState::Counted
                } else if helper.is_warming(now, now_ms) {
                    PoolHelperState::Warming
                } else {
                    PoolHelperState::Stale
                };
                PoolHelperSummary {
                    label,
                    peer_id,
                    usable_bytes,
                    backend,
                    hardware_summary,
                    path,
                    state: helper_state,
                    rtt_ms: helper.rtt_ms,
                }
            })
            .collect();
        PoolSummary {
            local_usable_bytes,
            local_backend,
            local_excluded: state.exclude_local,
            total_pool_bytes,
            spread_mode: state.spread_mode,
            pause_on_relayed: state.pause_on_relayed,
            online_helpers,
        }
    }

    /// Metadata-only telemetry for one model: the one currently loaded when
    /// `resident` names a planned model (by alias or CID), otherwise the
    /// first planned model.
    pub fn telemetry(&self, preferred: &[String]) -> Option<QuorumTelemetry> {
        let views = self.snapshot();
        let view = preferred
            .iter()
            .find_map(|wanted| {
                views.iter().find(|view| {
                    view.model_cid.eq_ignore_ascii_case(wanted)
                        || view.model.eq_ignore_ascii_case(wanted)
                })
            })
            .or_else(|| {
                views
                    .iter()
                    .find(|view| matches!(view.state, PublicQuorumState::Loading))
            })
            .or_else(|| views.first())?;
        // Views list helpers in `state.helpers` order.
        let state = self.lock();
        let peers: Vec<PeerId> = state.helpers.iter().map(|h| h.peer).collect();
        let entry = state.models.get(&view.model_cid);
        let total_layers = entry
            .and_then(|m| m.spec.as_ref().ok())
            .map(|spec| spec.model.total_layers);
        let plan = entry.and_then(|m| {
            m.active
                .as_ref()
                .map(|active| &active.plan)
                .or_else(|| m.candidate.as_ref().ok())
        });
        let local_layers = plan.and_then(|p| {
            p.assignments
                .iter()
                .find(|a| a.peer_id.is_none())
                .map(|a| a.layer_count)
        });
        let helper_meta = peers
            .iter()
            .zip(view.helpers.iter())
            .map(|(peer, helper)| {
                let peer_str = peer.to_string();
                let layers = plan.and_then(|p| {
                    p.assignments
                        .iter()
                        .find(|a| a.peer_id.as_deref() == Some(peer_str.as_str()))
                        .map(|a| a.layer_count)
                });
                let rtt_ms = state
                    .helpers
                    .iter()
                    .find(|h| &h.peer == peer)
                    .and_then(|h| h.rtt_ms);
                (
                    *peer,
                    HelperTelemetryMeta {
                        slices: helper.slices,
                        layers,
                        backend: helper.backend.clone(),
                        rtt_ms,
                    },
                )
            })
            .collect();
        let helper_slices = peers
            .into_iter()
            .zip(view.helpers.iter().map(|helper| helper.slices))
            .collect();
        Some(QuorumTelemetry {
            required: view.required_slices,
            online: view.online_slices,
            state: view.state,
            local_slices: view.local_slices,
            total_layers,
            local_layers,
            helper_slices,
            helper_meta,
        })
    }

    /// Ask for an immediate poll and repack, and wait (bounded) until that
    /// repack has been carried out.
    pub async fn rebalance(&self, wait: Duration) {
        let mut updates = self.subscribe();
        let target = {
            let mut state = self.lock();
            state.rebalance_requested += 1;
            state.rebalance_requested
        };
        self.shared.rebalance.notify_one();
        let _ = tokio::time::timeout(wait, async {
            while self.lock().rebalance_completed < target {
                if updates.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    /// A generation of `model_cid` starts; the model counts as in use (and
    /// is never repacked as idle) until the guard drops.
    pub fn begin_generation(&self, model_cid: &str) -> GenerationGuard {
        let mut state = self.lock();
        *state.in_flight.entry(model_cid.to_string()).or_insert(0) += 1;
        if let Some(entry) = state.models.get_mut(model_cid) {
            entry.last_used = Instant::now();
            entry.used = true;
        }
        drop(state);
        GenerationGuard {
            handle: self.clone(),
            model_cid: model_cid.to_string(),
        }
    }

    /// Generations of `model_cid` currently running.
    #[cfg(test)]
    pub(crate) fn generations_in_flight(&self, model_cid: &str) -> usize {
        self.lock().in_flight.get(model_cid).copied().unwrap_or(0)
    }

    /// A request is about to use `model_cid` (keeps it from being repacked).
    pub fn report_used(&self, model_cid: &str) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            entry.last_used = Instant::now();
            entry.used = true;
        }
    }

    /// The worker started loading `model_cid` with plan `fingerprint`.
    pub fn report_loading(&self, model_cid: &str, fingerprint: [u8; 32]) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            entry.loading = Some(fingerprint);
            entry.last_used = Instant::now();
            entry.used = true;
        }
        self.publish();
    }

    /// The load of plan `fingerprint` finished (successfully or not).
    pub fn report_loaded(&self, model_cid: &str, fingerprint: [u8; 32]) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            if entry.loading == Some(fingerprint) {
                entry.loading = None;
                // A long load must not count as idle time.
                entry.last_used = Instant::now();
            }
        }
        self.publish();
    }

    /// A load with plan `fingerprint` failed because helpers did not attach
    /// after offering capacity. `failed` are the helpers whose own tunnels
    /// failed: they are excluded and the model is replanned without them.
    /// `in_use` are helpers that turned out to be busy with another
    /// computer's model: they stop counting until they offer capacity again.
    /// With neither, the model instead waits [`LOAD_RETRY_BACKOFF`] before its
    /// plan is tried again.
    pub fn report_load_failed(
        &self,
        model_cid: &str,
        fingerprint: [u8; 32],
        failed: &[PeerId],
        in_use: &[PeerId],
    ) {
        let now = Instant::now();
        let now_ms = self.now_ms();
        {
            let mut state = self.lock();
            for helper in state.helpers.iter_mut() {
                if failed.contains(&helper.peer) {
                    helper.excluded_until = Some(now + LOAD_FAILURE_EXCLUSION);
                    helper.drop_now(HelperStatus::Stale);
                } else if in_use.contains(&helper.peer) {
                    helper.offer = None;
                    helper.drop_now(HelperStatus::InUse);
                }
            }
            if let Some(entry) = state.models.get_mut(model_cid) {
                if entry.loading == Some(fingerprint) {
                    entry.loading = None;
                }
                if failed.is_empty() && in_use.is_empty() {
                    entry.retry_after = Some(now + LOAD_RETRY_BACKOFF);
                }
            }
            let settings = self.shared.settings.clone();
            reevaluate(&settings, &mut state, now, now_ms, false);
        }
        self.publish();
    }

    /// Live tunnels to `lost` helpers ended outside llama-server's control:
    /// they stop counting at once, and affected plans are replaced.
    pub fn report_helpers_lost(&self, lost: &[PeerId]) {
        if lost.is_empty() {
            return;
        }
        let now = Instant::now();
        let now_ms = self.now_ms();
        {
            let mut state = self.lock();
            for helper in state.helpers.iter_mut() {
                if lost.contains(&helper.peer) {
                    helper.drop_now(HelperStatus::Stale);
                }
            }
            let settings = self.shared.settings.clone();
            reevaluate(&settings, &mut state, now, now_ms, false);
        }
        self.publish();
    }
}

/// Whether every helper of `active` still counts, is not paused due to a
/// relayed transport path, and has an unexpired offer covering its bytes.
fn active_plan_holds(
    helpers: &[HelperRecord],
    active: &ActiveSlicePlan,
    now: Instant,
    now_ms: u64,
    pause_on_relayed: bool,
) -> bool {
    let assigned: Vec<_> = active
        .plan
        .assignments
        .iter()
        .filter(|device| device.peer_id.is_some())
        .collect();
    active.helpers.len() == assigned.len()
        && active.helpers.iter().zip(assigned).all(|(peer, device)| {
            helpers
                .iter()
                .find(|helper| helper.peer == *peer)
                .and_then(|helper| helper.live_offer(now, now_ms, pause_on_relayed))
                .is_some_and(|offer| offer.usable_bytes() >= device.estimated_bytes)
        })
}

/// Why `entry` cannot load. May reach a remote requester, so it never names a
/// helper.
fn refusal_reason(entry: &ModelEntry, helpers: &[HelperRecord]) -> String {
    match &entry.candidate {
        Ok(plan) => match &plan.state {
            QuorumState::Ready => {
                format!("{QUORUM_REFUSAL_PREFIX}: this model's slice plan is being replaced")
            }
            QuorumState::Waiting { .. } => {
                let in_use = helpers
                    .iter()
                    .any(|helper| helper.status == HelperStatus::InUse);
                format!(
                    "{QUORUM_REFUSAL_PREFIX}: {}/{} slices online{}",
                    plan.online_slices.min(plan.required_slices),
                    plan.required_slices,
                    if in_use {
                        "; a helper is in use by another computer"
                    } else {
                        ""
                    }
                )
            }
            QuorumState::Blocked { reason } => format!("{QUORUM_REFUSAL_PREFIX}: {reason}"),
        },
        Err(reason) => format!("{QUORUM_REFUSAL_PREFIX}: {reason}"),
    }
}

fn resolve_label_from_state(state: &EngineState, peer_id: &str, fallback: &str) -> String {
    if let Some(custom) = state.peer_labels.get(peer_id) {
        return custom.clone();
    }
    if let Some(remote_name) = state
        .peer_metadata
        .get(peer_id)
        .and_then(|meta| meta.device_name.as_ref())
    {
        return remote_name.clone();
    }
    if let Some(remote_name) = state
        .helpers
        .iter()
        .find(|helper| helper.peer.to_string() == peer_id)
        .and_then(|helper| helper.offer.as_ref())
        .and_then(|offer| offer.offer().device_name.as_ref())
    {
        return remote_name.clone();
    }
    fallback.to_string()
}

fn model_view(
    settings: &QuorumSettings,
    state: &EngineState,
    cid: &str,
    entry: &ModelEntry,
    now: Instant,
    now_ms: u64,
) -> ModelQuorumView {
    // Every count comes from one plan: the active plan when there is one
    // (all of its slices are held), otherwise the latest candidate.
    let snapshot = entry
        .active
        .as_ref()
        .map(|active| &active.plan)
        .or(entry.candidate.as_ref().ok());
    let (required, slice_bytes, local_slices) = snapshot.map_or((0, 0, 0), |plan| {
        (
            plan.required_slices,
            plan.slice_bytes,
            plan.local_slices.min(plan.required_slices),
        )
    });
    let online = match (&entry.active, snapshot) {
        (Some(active), _) => active.plan.required_slices,
        (None, Some(plan)) => plan.online_slices.min(plan.required_slices),
        (None, None) => 0,
    };
    let helpers: Vec<HelperQuorumView> = state
        .helpers
        .iter()
        .enumerate()
        .map(|(index, helper)| {
            let peer = helper.peer.to_string();
            let live = helper.live_offer(now, now_ms, state.pause_on_relayed);
            let slices = match snapshot {
                // A plan with assignments: what this helper holds in it.
                Some(plan) if !plan.assignments.is_empty() => plan
                    .assignments
                    .iter()
                    .find(|device| device.peer_id.as_deref() == Some(peer.as_str()))
                    .map_or(0, |device| device.slices),
                // A waiting plan counted each live offer's whole capacity.
                Some(_) if slice_bytes > 0 => live.map_or(0, |offer| {
                    (offer.usable_bytes() / slice_bytes).min(u64::from(required)) as u32
                }),
                _ => 0,
            };
            let status = match helper.status {
                // Counted, but excluded or with an expired offer.
                HelperStatus::Online if live.is_none() => HelperStatus::Stale,
                status => status,
            };
            let fallback = format!("Helper {}", index + 1);
            let label = resolve_label_from_state(state, &peer, &fallback);
            let hardware_summary = helper
                .offer
                .as_ref()
                .and_then(|offer| offer.offer().hardware_summary.clone())
                .or_else(|| {
                    state
                        .peer_metadata
                        .get(&peer)
                        .and_then(|meta| meta.hardware_summary.clone())
                });
            HelperQuorumView {
                label,
                slices,
                backend: helper
                    .offer
                    .as_ref()
                    .map(|offer| offer.offer().backend.clone()),
                status,
                usable_bytes: helper
                    .offer
                    .as_ref()
                    .map_or(0, |offer| offer.usable_bytes()),
                hardware_summary,
            }
        })
        .collect();
    let (state_label, reason) = match (&entry.active, &entry.candidate) {
        (Some(active), _) if entry.loading == Some(active.fingerprint()) => {
            (PublicQuorumState::Loading, None)
        }
        (Some(_), _) => (PublicQuorumState::Ready, None),
        (None, Ok(plan)) => match &plan.state {
            QuorumState::Blocked { reason } => (PublicQuorumState::Blocked, Some(reason.clone())),
            QuorumState::Waiting { missing_slices } => {
                let in_use = helpers
                    .iter()
                    .filter(|helper| helper.status == HelperStatus::InUse)
                    .map(|helper| helper.label.as_str())
                    .collect::<Vec<_>>();
                let mut reason = format!("waiting for {missing_slices} more slices");
                if !in_use.is_empty() {
                    reason.push_str(&format!(
                        "; in use by another computer: {}",
                        in_use.join(", ")
                    ));
                }
                (PublicQuorumState::Waiting, Some(reason))
            }
            QuorumState::Ready => (PublicQuorumState::Waiting, None),
        },
        (None, Err(reason)) => (PublicQuorumState::Blocked, Some(reason.clone())),
    };
    ModelQuorumView {
        model: entry.alias.clone(),
        model_cid: cid.to_string(),
        ctx_size: settings.ctx_size,
        required_slices: required,
        online_slices: online,
        state: state_label,
        reason,
        slice_bytes,
        local_slices,
        helpers,
    }
}

/// Replan every model from the current helper view and apply the repacking
/// policy. Returns `(model_cid, available)` for every model whose network
/// advertisement must change.
fn reevaluate(
    settings: &QuorumSettings,
    state: &mut EngineState,
    now: Instant,
    now_ms: u64,
    force: bool,
) -> Vec<(String, bool)> {
    let EngineState {
        helpers,
        models,
        local,
        local_budget,
        spread_mode,
        pause_on_relayed,
        exclude_local,
        gpu_order,
        in_flight,
        ..
    } = state;
    let spread_mode = *spread_mode;
    let pause_on_relayed = *pause_on_relayed;
    let exclude_local = *exclude_local;
    let local_usable = local
        .as_ref()
        .map(|cap| cap.effective_budget(*local_budget))
        .unwrap_or(0);
    let mut changes = Vec::new();
    for (cid, entry) in models.iter_mut() {
        if entry.retry_after.is_some_and(|until| now >= until) {
            entry.retry_after = None;
        }
        entry.candidate = plan_model(
            settings,
            helpers,
            local.as_ref(),
            *local_budget,
            spread_mode,
            pause_on_relayed,
            exclude_local,
            gpu_order,
            entry,
            now,
            now_ms,
        );
        let next = match (&entry.active, entry.candidate.as_ref()) {
            (_, Err(_)) => None,
            (None, Ok(plan)) => {
                entry.reorder = false;
                ready_plan(cid, plan)
            }
            (Some(active), Ok(plan)) => {
                // Every helper still counts, its offer is live (and not paused
                // on a relayed path), and it still offers at least the bytes
                // the plan gave it.
                let helpers_ok = active_plan_holds(helpers, active, now, now_ms, pause_on_relayed);
                let local_fits_active = active
                    .plan
                    .assignments
                    .iter()
                    .find(|device| device.peer_id.is_none())
                    .is_none_or(|device| local_usable >= device.estimated_bytes);
                let reshaped = active.plan.required_slices != plan.required_slices
                    || active.plan.slice_bytes != plan.slice_bytes
                    || (active.plan.local_slices == 0) != exclude_local
                    || !local_fits_active;
                // A better plan waits for a load or an answer to finish: the
                // worker drops both when the plan changes under them.
                let busy = in_flight.contains_key(cid) || entry.loading.is_some();
                let idle = !busy && now.duration_since(entry.last_used) >= IDLE_REPACK_AFTER;
                let unused = !busy && !entry.used;
                let candidate = ready_plan(cid, plan);
                let fewer = candidate
                    .as_ref()
                    .is_some_and(|next| next.helpers.len() < active.helpers.len());
                let spread_gained_helpers = spread_mode == ClusterSpreadMode::Spread
                    && candidate
                        .as_ref()
                        .is_some_and(|next| next.helpers.len() > active.helpers.len());
                let prefers_another = candidate
                    .as_ref()
                    .is_some_and(|next| uses_a_preferred_gpu(gpu_order, active, next));
                let reorder = entry.reorder && !busy && candidate.is_some();
                if !helpers_ok
                    || reshaped
                    || force
                    || reorder
                    || (idle && (fewer || spread_gained_helpers || prefers_another))
                    || (unused && (spread_gained_helpers || prefers_another))
                {
                    entry.reorder = false;
                    candidate
                } else {
                    Some(active.clone())
                }
            }
        };
        if entry.active.as_ref().map(ActiveSlicePlan::fingerprint)
            != next.as_ref().map(ActiveSlicePlan::fingerprint)
        {
            entry.loading = None;
        }
        let available = next.is_some();
        entry.active = next;
        if entry.advertised != Some(available) {
            changes.push((cid.clone(), available));
        }
    }
    changes
}

/// Whether `next` adds a helper the operator ordered ahead of a GPU that
/// `active` fills. This device's last slice does not count: it always stays.
fn uses_a_preferred_gpu(
    gpu_order: &[String],
    active: &ActiveSlicePlan,
    next: &ActiveSlicePlan,
) -> bool {
    let rank = |peer: &PeerId| gpu_order_rank(gpu_order, &peer.to_string());
    let last_filled = active
        .helpers
        .iter()
        .map(rank)
        .chain((active.plan.local_slices > 1).then(|| gpu_order_rank(gpu_order, THIS_DEVICE)))
        .max();
    last_filled.is_some_and(|last| {
        next.helpers
            .iter()
            .any(|peer| !active.helpers.contains(peer) && rank(peer) < last)
    })
}

fn ready_plan(cid: &str, plan: &SliceQuorumPlan) -> Option<ActiveSlicePlan> {
    if plan.state != QuorumState::Ready {
        return None;
    }
    let helpers = plan
        .assignments
        .iter()
        .filter_map(|device| device.peer_id.as_deref()?.parse().ok())
        .collect();
    Some(ActiveSlicePlan {
        model_cid: cid.to_string(),
        plan: plan.clone(),
        helpers,
    })
}

/// A local llama.cpp model the engine plans.
#[derive(Debug, Clone)]
pub struct SliceableModel {
    pub cid: String,
    pub alias: String,
    pub spec: Result<GgufModelShardSpec, String>,
}

fn reachability_path_priority(path: ReachabilityPath) -> u8 {
    match path {
        ReachabilityPath::Direct => 3,
        ReachabilityPath::Dcutr => 2,
        ReachabilityPath::Relayed => 1,
        ReachabilityPath::Unknown => 0,
    }
}

/// Where capacity offers and live transport paths come from.
#[async_trait]
pub trait OfferTransport: Send + Sync {
    async fn request_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> anyhow::Result<CapacityOfferReply>;

    /// Best live transport path per connected peer (`"direct"`, `"dcutr"`,
    /// `"relayed"`, `"unknown"`), or `None` if unavailable.
    async fn peer_transport_paths(&self) -> Option<HashMap<PeerId, String>> {
        None
    }
}

#[async_trait]
impl OfferTransport for Discovery {
    async fn request_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> anyhow::Result<CapacityOfferReply> {
        self.request_capacity_offer(peer, request).await
    }

    async fn peer_transport_paths(&self) -> Option<HashMap<PeerId, String>> {
        let snap = tokio::time::timeout(Duration::from_millis(500), self.reachability_snapshot())
            .await
            .ok()?
            .ok()?;
        let mut best: HashMap<PeerId, ReachabilityPath> = HashMap::new();
        for conn in snap.connections {
            best.entry(conn.peer_id)
                .and_modify(|existing| {
                    if reachability_path_priority(conn.path) > reachability_path_priority(*existing)
                    {
                        *existing = conn.path;
                    }
                })
                .or_insert(conn.path);
        }
        Some(
            best.into_iter()
                .map(|(peer, path)| (peer, format!("{path:?}").to_ascii_lowercase()))
                .collect(),
        )
    }
}

/// The models to plan, and the network advertisement switch for them.
#[async_trait]
pub trait ModelSource: Send + Sync {
    async fn sliceable_models(&self) -> Vec<SliceableModel>;
    /// Start or stop advertising `model_cid` to the network.
    async fn set_advertised(&self, model_cid: &str, advertised: bool);
}

/// [`ModelSource`] over the local registry and verified model directory.
pub struct RegistryModels {
    registry: Arc<crate::registry::ModelRegistry>,
    verified_model_dir: PathBuf,
    specs: tokio::sync::Mutex<HashMap<String, Result<GgufModelShardSpec, String>>>,
}

impl RegistryModels {
    pub fn new(registry: Arc<crate::registry::ModelRegistry>, verified_model_dir: PathBuf) -> Self {
        Self {
            registry,
            verified_model_dir,
            specs: tokio::sync::Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ModelSource for RegistryModels {
    async fn sliceable_models(&self) -> Vec<SliceableModel> {
        let mut models = Vec::new();
        for caps in self.registry.local_models_async().await {
            if !crate::router::tools::backend_supports_tool_calling(&caps.backend) {
                // Only llama.cpp models are split across RPC helpers.
                continue;
            }
            let cid = caps.model_cid.to_hex();
            let mut specs = self.specs.lock().await;
            if !specs.contains_key(&cid) {
                let path = self.verified_model_dir.join(format!("{cid}.gguf"));
                let (cid_arg, alias) = (cid.clone(), caps.model_id.clone());
                let spec = tokio::task::spawn_blocking(move || {
                    inspect_gguf_shard_spec(&path, cid_arg, alias).map_err(|error| {
                        tracing::warn!(%error, "could not read a model's layer layout for slicing");
                        "this model's layer layout could not be read".to_string()
                    })
                })
                .await
                .unwrap_or_else(|_| Err("layer layout inspection failed".to_string()));
                specs.insert(cid.clone(), spec);
            }
            models.push(SliceableModel {
                spec: specs[&cid].clone(),
                cid,
                alias: caps.model_id.clone(),
            });
        }
        models
    }

    async fn set_advertised(&self, model_cid: &str, advertised: bool) {
        let Ok(cid) = crate::registry::ModelCid::from_hex(model_cid) else {
            return;
        };
        if let Err(error) = self
            .registry
            .set_network_advertisement(&cid, advertised)
            .await
        {
            tracing::warn!(%error, advertised, "could not change a model's network advertisement");
        }
    }
}

/// Drives a [`QuorumHandle`]: polls helpers and replans.
pub struct QuorumEngine {
    handle: QuorumHandle,
    transport: Arc<dyn OfferTransport>,
    models: Arc<dyn ModelSource>,
    local: Arc<dyn Fn() -> Option<HelperCapacity> + Send + Sync>,
    node_config: Arc<NodeConfigStore>,
    /// SHA-256 of this node's pinned RPC server binary, when known. Helpers
    /// reporting a different build are not planned with.
    runtime_sha256: Option<String>,
    /// Optional provider of authorized trusted-circle PeerIds so connected
    /// non-helper peers can also be lazily probed for display metadata.
    candidate_peers: Arc<dyn Fn() -> Vec<PeerId> + Send + Sync>,
}

impl QuorumEngine {
    pub fn new(
        handle: QuorumHandle,
        transport: Arc<dyn OfferTransport>,
        models: Arc<dyn ModelSource>,
        local: Arc<dyn Fn() -> Option<HelperCapacity> + Send + Sync>,
        node_config: Arc<NodeConfigStore>,
        runtime_sha256: Option<String>,
    ) -> Self {
        {
            let cfg = node_config.snapshot();
            let mut state = handle.lock();
            state.spread_mode = cfg.cluster_spread_mode;
            state.pause_on_relayed = cfg.cluster_pause_on_relayed;
            state.exclude_local = cfg.cluster_exclude_local;
            state.gpu_order = cfg.cluster_gpu_order;
            state.peer_labels = cfg.peer_labels;
        }
        Self {
            handle,
            transport,
            models,
            local,
            node_config,
            runtime_sha256,
            candidate_peers: Arc::new(Vec::new),
        }
    }

    /// Attach a source of enrolled trusted-circle peers so connected
    /// candidates outside `cluster_rpc_peers` are lazily probed for human
    /// display names and hardware summaries.
    pub fn with_candidate_peers(
        mut self,
        candidate_peers: Arc<dyn Fn() -> Vec<PeerId> + Send + Sync>,
    ) -> Self {
        self.candidate_peers = candidate_peers;
        self
    }

    /// Run until the process exits.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let (requested, rebalance) = {
                    let state = self.handle.lock();
                    let requested = state.rebalance_requested;
                    (requested, requested != state.rebalance_completed)
                };
                self.poll_once(rebalance, rebalance).await;
                if rebalance {
                    self.handle.lock().rebalance_completed = requested;
                    self.handle.publish();
                }
                tokio::select! {
                    () = tokio::time::sleep(ENGINE_TICK) => {}
                    () = self.handle.shared.rebalance.notified() => {}
                }
            }
        })
    }

    /// One evaluation: poll the helpers that are due (with `poll_all`, every
    /// helper not already asked within its rate-limit interval, which would
    /// only answer "too soon"), refresh the local capacity and model list,
    /// replan, and publish. `repack` moves ready models onto the best
    /// current plan even mid-session (an operator rebalance).
    pub async fn poll_once(&self, poll_all: bool, repack: bool) {
        let now = Instant::now();
        self.poll_selected(
            |helper| {
                let recently = helper
                    .last_polled
                    .is_some_and(|last| now.duration_since(last) < CAPACITY_OFFER_MIN_INTERVAL);
                helper.due(now) || (poll_all && !recently)
            },
            repack,
        )
        .await;
    }

    /// [`Self::poll_once`] asking every helper, however recently (test fakes
    /// have no rate limit and run on a paused clock).
    #[cfg(test)]
    pub(crate) async fn poll_everyone(&self, repack: bool) {
        self.poll_selected(|_| true, repack).await;
    }

    async fn poll_selected(&self, select: impl Fn(&HelperRecord) -> bool, repack: bool) {
        let peer_paths = self.transport.peer_transport_paths().await;
        let now = Instant::now();
        let (due, candidate_due, prefer_v1_snapshot): (Vec<PeerId>, Vec<PeerId>, HashSet<PeerId>) = {
            let state = self.handle.lock();
            let due: Vec<PeerId> = state
                .helpers
                .iter()
                .filter(|helper| select(helper))
                .map(|helper| helper.peer)
                .collect();
            let helper_set: HashSet<PeerId> = state.helpers.iter().map(|h| h.peer).collect();
            let candidate_due = if let Some(paths) = peer_paths.as_ref() {
                (self.candidate_peers)()
                    .into_iter()
                    .filter(|peer| {
                        !helper_set.contains(peer)
                            && paths.contains_key(peer)
                            && state.candidate_probed_at.get(peer).is_none_or(|last| {
                                now.duration_since(*last) >= CANDIDATE_POLL_INTERVAL
                            })
                    })
                    .take(MAX_CANDIDATE_PROBES_PER_TICK)
                    .collect()
            } else {
                Vec::new()
            };
            let prefer_v1_snapshot: HashSet<PeerId> = state
                .prefer_v1
                .iter()
                .filter(|(_, recorded_at)| {
                    now.duration_since(**recorded_at) < Duration::from_secs(5 * 60)
                })
                .map(|(peer, _)| *peer)
                .collect();
            (due, candidate_due, prefer_v1_snapshot)
        };
        let settings = self.handle.settings().clone();
        let outcomes: Vec<(PeerId, PollOutcome)> = futures::stream::iter(due)
            .map(|peer| {
                let settings = &settings;
                let use_v1 = prefer_v1_snapshot.contains(&peer);
                async move { (peer, self.poll_helper(settings, peer, use_v1).await) }
            })
            .buffer_unordered(MAX_CONCURRENT_OFFER_REQUESTS)
            .collect()
            .await;
        let candidate_outcomes: Vec<(PeerId, PollOutcome)> = futures::stream::iter(candidate_due)
            .map(|peer| {
                let settings = &settings;
                let use_v1 = prefer_v1_snapshot.contains(&peer);
                async move { (peer, self.poll_helper(settings, peer, use_v1).await) }
            })
            .buffer_unordered(MAX_CONCURRENT_OFFER_REQUESTS)
            .collect()
            .await;
        let node_snapshot = self.node_config.snapshot();
        let overrides = node_snapshot.cluster_slice_overrides;
        let local_budget = node_snapshot.cluster_helper_budget_bytes;
        let exclude_local = node_snapshot.cluster_exclude_local;
        let peer_labels = node_snapshot.peer_labels;
        let models = self.models.sliceable_models().await;
        let local = (self.local)();

        let (changes, withheld) = {
            let mut state = self.handle.lock();
            let polled_at = Instant::now();
            if let Some(paths) = peer_paths {
                for helper in state.helpers.iter_mut() {
                    helper.path = paths.get(&helper.peer).cloned();
                }
            }
            for (peer, outcome) in outcomes {
                match &outcome {
                    PollOutcome::SchemaFallback => {
                        state.prefer_v1.insert(peer, polled_at);
                    }
                    PollOutcome::Offer(_, _) | PollOutcome::RateLimited => {}
                    PollOutcome::Missed | PollOutcome::Refused(_) | PollOutcome::UpdateRequired => {
                        // Helper went offline, refused, or timed out: clear sticky
                        // v1 fallback so a rolling upgrade probes v2 on reconnect.
                        state.prefer_v1.remove(&peer);
                    }
                }
                record_peer_metadata(&mut state.peer_metadata, peer, &outcome);
                let status = state
                    .helpers
                    .iter_mut()
                    .find(|h| h.peer == peer)
                    .map(|helper| {
                        helper.last_polled = Some(polled_at);
                        apply_outcome(helper, outcome);
                        helper.status
                    });
                if status == Some(HelperStatus::Stale) {
                    forget_in_use(&mut state.peer_metadata, &peer);
                }
            }
            for (peer, outcome) in candidate_outcomes {
                if matches!(outcome, PollOutcome::SchemaFallback) {
                    state.prefer_v1.insert(peer, polled_at);
                    // Let the next tick retry immediately once the 5s rate limit expires.
                    state.candidate_probed_at.insert(
                        peer,
                        polled_at
                            .checked_sub(CANDIDATE_POLL_INTERVAL - CAPACITY_OFFER_MIN_INTERVAL)
                            .unwrap_or(polled_at),
                    );
                } else {
                    if matches!(
                        outcome,
                        PollOutcome::Missed | PollOutcome::Refused(_) | PollOutcome::UpdateRequired
                    ) {
                        state.prefer_v1.remove(&peer);
                    }
                    state.candidate_probed_at.insert(peer, polled_at);
                    record_peer_metadata(&mut state.peer_metadata, peer, &outcome);
                }
            }
            // A probe that is momentarily locked (or being refreshed) keeps
            // the last measurement rather than unplanning every model.
            if local.is_some() {
                state.local = local;
            }
            state.local_budget = local_budget;
            state.exclude_local = exclude_local;
            state.peer_labels = peer_labels;
            let mut next_models = BTreeMap::new();
            for model in models {
                let override_slices = overrides.get(&model.cid).copied();
                let entry = match state.models.remove(&model.cid) {
                    Some(mut entry) => {
                        entry.alias = model.alias;
                        entry.spec = model.spec;
                        entry.override_slices = override_slices;
                        entry
                    }
                    None => ModelEntry {
                        alias: model.alias,
                        spec: model.spec,
                        override_slices,
                        candidate: Err("not evaluated yet".to_string()),
                        active: None,
                        loading: None,
                        last_used: polled_at,
                        used: false,
                        reorder: false,
                        advertised: None,
                        retry_after: None,
                    },
                };
                next_models.insert(model.cid, entry);
            }
            state.models = next_models;
            let changes = reevaluate(
                &settings,
                &mut state,
                polled_at,
                self.handle.now_ms(),
                repack,
            );
            // Content activation re-advertises a model on its own, so the
            // withdrawal of a model that is not ready is re-asserted.
            let withheld: Vec<String> = state
                .models
                .iter()
                .filter(|(_, entry)| entry.active.is_none() && entry.advertised == Some(false))
                .map(|(cid, _)| cid.clone())
                .collect();
            (changes, withheld)
        };
        for cid in withheld {
            self.models.set_advertised(&cid, false).await;
        }
        for (cid, advertised) in changes {
            self.models.set_advertised(&cid, advertised).await;
            if let Some(entry) = self.handle.lock().models.get_mut(&cid) {
                entry.advertised = Some(advertised);
            }
        }
        self.handle.publish();
    }

    async fn poll_helper(
        &self,
        settings: &QuorumSettings,
        peer: PeerId,
        use_v1: bool,
    ) -> PollOutcome {
        let request = if use_v1 {
            CapacityOfferRequest::random()
        } else {
            CapacityOfferRequest::random_v2()
        };
        let Ok(request) = request else {
            return PollOutcome::Missed;
        };
        let Ok(bytes) = request.encode() else {
            return PollOutcome::Missed;
        };
        let started = Instant::now();
        match self.transport.request_offer(peer, bytes).await {
            Ok(CapacityOfferReply::Offer(payload)) => {
                let rtt_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                match verify_capacity_offer(
                    &payload,
                    &peer,
                    &settings.local_peer,
                    &request,
                    self.handle.now_ms(),
                ) {
                    Ok(offer) => {
                        let runtime_matches = match (
                            self.runtime_sha256.as_deref(),
                            offer.offer().rpc_runtime_sha256.as_deref(),
                        ) {
                            (Some(ours), Some(theirs)) => {
                                crate::runtime_manager::rpc_runtimes_compatible(ours, theirs)
                            }
                            _ => true,
                        };
                        if runtime_matches {
                            PollOutcome::Offer(Box::new(offer), rtt_ms)
                        } else {
                            PollOutcome::UpdateRequired
                        }
                    }
                    Err(super::offer::CapacityOfferError::VersionMismatch { .. }) if !use_v1 => {
                        PollOutcome::SchemaFallback
                    }
                    Err(super::offer::CapacityOfferError::VersionMismatch { .. }) => {
                        PollOutcome::UpdateRequired
                    }
                    Err(error) => {
                        tracing::warn!(peer = %peer, %error, "rejecting an invalid capacity offer");
                        PollOutcome::Missed
                    }
                }
            }
            Ok(CapacityOfferReply::Refused(reason))
                if reason == CAPACITY_OFFER_RATE_LIMITED_REASON =>
            {
                PollOutcome::RateLimited
            }
            Ok(CapacityOfferReply::Refused(reason))
                if !use_v1
                    && (reason.contains("schema 2")
                        || reason.contains("not the supported schema")) =>
            {
                PollOutcome::SchemaFallback
            }
            Ok(CapacityOfferReply::Refused(reason)) => PollOutcome::Refused(reason),
            Err(error) => {
                let text = error.to_string().to_ascii_lowercase();
                if text.contains("unsupported") || text.contains("not support") {
                    // A v0.2.0 helper: no capacity-offer protocol.
                    PollOutcome::UpdateRequired
                } else {
                    PollOutcome::Missed
                }
            }
        }
    }
}

fn record_peer_metadata(
    table: &mut BTreeMap<String, PeerClusterMetadata>,
    peer: PeerId,
    outcome: &PollOutcome,
) {
    let key = peer.to_string();
    let entry = match outcome {
        PollOutcome::Offer(offer, _) => {
            let inner = offer.offer();
            Some(PeerClusterMetadata {
                device_name: inner.device_name.clone(),
                hardware_summary: inner.hardware_summary.clone(),
                backend: Some(inner.backend.clone()),
                usable_bytes: inner.usable_bytes,
                serving: inner.serving,
                status: if inner.serving {
                    "ready".to_string()
                } else {
                    "stale".to_string()
                },
                refusal_reason: None,
            })
        }
        PollOutcome::Refused(reason) => {
            let existing = table.get(&key);
            Some(PeerClusterMetadata {
                device_name: existing.and_then(|e| e.device_name.clone()),
                hardware_summary: existing.and_then(|e| e.hardware_summary.clone()),
                backend: existing.and_then(|e| e.backend.clone()),
                usable_bytes: 0,
                serving: false,
                status: "refused".to_string(),
                refusal_reason: Some(reason.chars().take(160).collect()),
            })
        }
        PollOutcome::UpdateRequired => {
            let existing = table.get(&key);
            Some(PeerClusterMetadata {
                device_name: existing.and_then(|e| e.device_name.clone()),
                hardware_summary: existing.and_then(|e| e.hardware_summary.clone()),
                backend: existing.and_then(|e| e.backend.clone()),
                usable_bytes: 0,
                serving: false,
                status: "update_required".to_string(),
                refusal_reason: None,
            })
        }
        PollOutcome::SchemaFallback | PollOutcome::RateLimited | PollOutcome::Missed => None,
    };
    if let Some(meta) = entry {
        if table.len() >= MAX_PEER_METADATA && !table.contains_key(&key) {
            if let Some(oldest) = table.keys().next().cloned() {
                table.remove(&oldest);
            }
        }
        table.insert(key, meta);
    }
}

/// A helper that stopped answering may be free by now: drop what it said about
/// being in use, and keep its name and hardware.
fn forget_in_use(table: &mut BTreeMap<String, PeerClusterMetadata>, peer: &PeerId) {
    if let Some(meta) = table.get_mut(&peer.to_string()) {
        if meta.refusal_reason.as_deref() == Some(crate::shard_worker::SHARD_RPC_IN_USE) {
            meta.status = "stale".to_string();
            meta.refusal_reason = None;
        }
    }
}

fn apply_outcome(helper: &mut HelperRecord, outcome: PollOutcome) {
    match outcome {
        PollOutcome::Offer(offer, _) if !single_gpu_offer(&offer) => {
            // A sliced plan gives each RPC endpoint one `--tensor-split`
            // weight: a CPU-only or multi-GPU helper would shift layers.
            tracing::warn!(
                peer = %helper.peer,
                backend = %offer.offer().backend,
                devices = offer.offer().devices,
                "not slicing onto a helper without exactly one GPU"
            );
            helper.offer = None;
            helper.drop_now(HelperStatus::Refused);
        }
        PollOutcome::Offer(offer, sample_rtt_ms) if offer.offer().serving => {
            helper.missed = 0;
            helper.consecutive_ok = helper.consecutive_ok.saturating_add(1);
            helper.record_rtt(sample_rtt_ms);
            helper.offer = Some(*offer);
            if helper.consecutive_ok >= STABLE_OFFERS_TO_COUNT {
                helper.counted = true;
            }
            helper.status = if helper.counted {
                HelperStatus::Online
            } else {
                HelperStatus::Stale
            };
        }
        PollOutcome::Offer(offer, sample_rtt_ms) => {
            // The helper answers but its RPC server is down: it cannot hold
            // slices right now.
            helper.record_rtt(sample_rtt_ms);
            helper.offer = Some(*offer);
            helper.drop_now(HelperStatus::Stale);
        }
        PollOutcome::Refused(reason) => {
            helper.offer = None;
            helper.clear_rtt();
            helper.drop_now(if reason == crate::shard_worker::SHARD_RPC_IN_USE {
                HelperStatus::InUse
            } else {
                HelperStatus::Refused
            });
        }
        PollOutcome::UpdateRequired => {
            helper.offer = None;
            helper.clear_rtt();
            helper.drop_now(HelperStatus::UpdateRequired);
        }
        PollOutcome::SchemaFallback | PollOutcome::RateLimited => {}
        PollOutcome::Missed => {
            helper.consecutive_ok = 0;
            helper.missed = helper.missed.saturating_add(1);
            if helper.missed >= MISSED_POLLS_TO_DROP {
                helper.counted = false;
                helper.offer = None;
                helper.clear_rtt();
                helper.status = HelperStatus::Stale;
            }
        }
    }
}

/// One GPU behind the helper's RPC server (see [`HelperCapacity::single_gpu`]).
fn single_gpu_offer(offer: &VerifiedCapacityOffer) -> bool {
    offer.offer().devices == 1 && !offer.offer().backend.eq_ignore_ascii_case("cpu")
}

#[allow(clippy::too_many_arguments)]
fn plan_model(
    settings: &QuorumSettings,
    helpers: &[HelperRecord],
    local: Option<&HelperCapacity>,
    local_budget: Option<u64>,
    spread_mode: ClusterSpreadMode,
    pause_on_relayed: bool,
    exclude_local: bool,
    gpu_order: &[String],
    entry: &ModelEntry,
    now: Instant,
    now_ms: u64,
) -> Result<SliceQuorumPlan, String> {
    let spec = entry.spec.as_ref().map_err(Clone::clone)?;
    let local =
        local.ok_or_else(|| "this device's memory has not been measured yet".to_string())?;
    // A sliced plan gives this node exactly one `--tensor-split` weight, so
    // without exactly one GPU here only what fits locally is served.
    let can_slice = local.single_gpu();
    let all_offers: Vec<(Option<u32>, HelperSliceOffer)> = helpers
        .iter()
        .filter(|_| can_slice)
        .filter_map(|helper| {
            let offer = helper.live_offer(now, now_ms, pause_on_relayed)?;
            Some((
                helper.rtt_ms,
                HelperSliceOffer {
                    peer_id: helper.peer.to_string(),
                    usable_bytes: offer.usable_bytes(),
                    backend: offer.offer().backend.clone(),
                },
            ))
        })
        .collect();
    let local_usable = local.effective_budget(local_budget);

    // RTT-aware Spread: when a model already fits on local + LAN-fast helpers
    // (`rtt_ms <= WAN_RTT_THRESHOLD_MS`), never opportunistically spill layers
    // onto high-latency WAN helpers (e.g. coffee-shop Wi-Fi <-> home). Models
    // that genuinely need WAN VRAM still fall back to the full helper pool.
    let has_wan_helpers = all_offers
        .iter()
        .any(|(rtt, _)| rtt.is_some_and(|ms| ms > WAN_RTT_THRESHOLD_MS));
    let mut plan = if spread_mode == ClusterSpreadMode::Spread && has_wan_helpers {
        let lan_offers: Vec<HelperSliceOffer> = all_offers
            .iter()
            .filter(|(rtt, _)| rtt.is_none_or(|ms| ms <= WAN_RTT_THRESHOLD_MS))
            .map(|(_, offer)| offer.clone())
            .collect();
        let lan_plan = plan_slice_quorum_with_options(
            spec,
            settings.ctx_size,
            settings.kv_cache_q8,
            entry.override_slices,
            local_usable,
            &local.backend,
            &lan_offers,
            spread_mode,
            exclude_local,
            gpu_order,
        )
        .map_err(|error| error.to_string())?;
        if lan_plan.state == QuorumState::Ready {
            lan_plan
        } else {
            let offers: Vec<HelperSliceOffer> =
                all_offers.into_iter().map(|(_, offer)| offer).collect();
            plan_slice_quorum_with_options(
                spec,
                settings.ctx_size,
                settings.kv_cache_q8,
                entry.override_slices,
                local_usable,
                &local.backend,
                &offers,
                spread_mode,
                exclude_local,
                gpu_order,
            )
            .map_err(|error| error.to_string())?
        }
    } else {
        let offers: Vec<HelperSliceOffer> =
            all_offers.into_iter().map(|(_, offer)| offer).collect();
        plan_slice_quorum_with_options(
            spec,
            settings.ctx_size,
            settings.kv_cache_q8,
            entry.override_slices,
            local_usable,
            &local.backend,
            &offers,
            spread_mode,
            exclude_local,
            gpu_order,
        )
        .map_err(|error| error.to_string())?
    };
    if !can_slice && matches!(plan.state, QuorumState::Waiting { .. }) {
        plan.state = QuorumState::Blocked {
            reason: format!(
                "splitting a model across helpers needs exactly one GPU on this device (found {} on {})",
                local.devices, local.backend
            ),
        };
    }
    Ok(plan)
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
