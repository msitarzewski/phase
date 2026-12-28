// SPDX-License-Identifier: AGPL-3.0-or-later

//! `LlamaCppWorker` — the GPU-inference [`Worker`] implementation for LUCID.
//!
//! Shells out to `llama-server` (from llama.cpp), keeps one subprocess per
//! loaded model, and translates the protocol's `JobSpec::Inference` into
//! HTTP streaming requests against that subprocess. Tokens come back as
//! Server-Sent Events on `POST /completion`; we re-emit them as
//! [`JobEvent::Output`] frames and fold them into a
//! [`CommitmentAccumulator`] so the receipt's `output_commitment` is a real
//! cryptographic hash of what we shipped.
//!
//! ## Subprocess lifecycle
//!
//! Each loaded model is a `(child_process, supervisor_task, port)` triple.
//! The supervisor task — one per model — runs three concurrent things:
//!
//! 1. **Liveness watch.** `child.wait()` so a clean (or dirty) exit is
//!    detected the instant it happens. Three crashes within 60 s evicts
//!    the model and surfaces as `WorkerError::Other` on the next request.
//! 2. **Periodic /health poll.** Every 30 s, GET `/health`. After five
//!    consecutive failures we treat the process as crashed even if the
//!    OS still thinks it's running (hung llama-server, jammed CUDA driver).
//! 3. **Restart on crash.** Re-spawn with exponential backoff (1s, 2s, 4s).
//!    Three failures within the rolling 60 s window stop the loop and emit
//!    a "failed" sentinel.
//!
//! Per-request hang detection lives in [`run_inference`]: until the first
//! SSE data frame arrives (prompt prefill, which takes minutes for a
//! 32K–256K-token prompt) the request gets `first_token_timeout` (180 s);
//! after that, a gap of 30 s between frames means the backend hung. Either
//! way the request is aborted and the model's supervisor is sent an
//! explicit kill signal, so the wedged `llama-server` is SIGKILLed, reaped,
//! and its port returned to the pool instead of silently pinning VRAM/RAM
//! until the host runs out of memory.
//!
//! Port reservations are RAII ([`PortGuard`]): whichever task currently
//! owns a spawned (or spawning) child also owns its port, so a failed or
//! cancelled cold load can never leak a port from `server_port_range`.
//! LRU eviction of a warm model is deferred until the replacement cold load
//! has passed its `/health` gate, so a failed or cancelled cold load never
//! evicts a healthy warm model.
//!
//! ## Loopback lockdown
//!
//! Loopback is not an authentication boundary: any local process — and any
//! web page via DNS rebinding or `fetch()` to `127.0.0.1` — can reach the
//! child's port. Every spawn therefore gets a fresh 256-bit API key passed
//! through the `LLAMA_API_KEY` environment variable (never argv, which is
//! world-readable through `ps`), every authenticated request carries
//! `Authorization: Bearer <key>`, and the web UI, `/slots`, and credentialed
//! CORS are disabled.
//!
//! ## Why `POST /completion` rather than `/v1/chat/completions`?
//!
//! Both stream; both work. The native `/completion` endpoint has a simpler
//! frame shape (`{"content": "...", "stop": bool}`) that we don't have to
//! reassemble from `delta.content` like the OpenAI flavour, and it doesn't
//! emit the `data: [DONE]` sentinel — easier to parse correctly with the
//! tiny SSE splitter below. Chat-template formatting is handled
//! by the owned server through `/apply-template`, using the loaded GGUF
//! metadata and `--jinja`, before the same native completion stream starts.
//!
//! Tool-calling jobs ([`InferenceJobSpec::uses_tools`]) are the exception:
//! only `/v1/chat/completions` renders tool declarations and parses the
//! model's tool-call syntax back into structured `delta.tool_calls`. Both
//! endpoints share one transport loop; only the frame decoder differs.
//!
//! ## What this file deliberately does NOT do
//!
//! - Eviction policy beyond crash handling (LUCID M6 — model registry +
//!   DHT-aware eviction).
//! - Model downloads (artifact-server's job; we expect GGUFs to already be
//!   in `model_dir`).
//! - Quantization or backend-selection logic — those are flag-string
//!   knobs on [`LlamaCppConfig`] that callers populate.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_stream::stream;
use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use futures::StreamExt;
use phase_identity::NodeIdentity;
use phase_protocol::{
    ChatRole, CommitmentAccumulator, Completion, EmbeddingJobSpec, InferenceJobSpec, JobEvent,
    JobHandle, JobHandleProducer, JobId, JobMetrics, JobResult, JobSpec, JobSpecKind, JobStream,
    OutputChunk, SamplingParams, SignedManifest, ToolCall, ToolChoice, ToolDefinition,
    ToolFunctionCall, Worker, WorkerError, OUTPUT_CHUNK_KIND_TOOL_CALL,
};
use phase_receipt::ReceiptBuilder;

use crate::cluster::quorum::{GenerationGuard, QuorumHandle, SpawnPlan, QUORUM_REFUSAL_PREFIX};
use crate::router::tools::ToolCallPolicy;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex, Notify};
use tokio::time::timeout;

/// Environment variable `llama-server` reads its API key(s) from. Passing the
/// key through the environment rather than `--api-key` keeps it out of the
/// world-readable process argument list.
const LLAMA_API_KEY_ENV: &str = "LLAMA_API_KEY";

/// Hardening flags passed to every `llama-server` spawn (verified against the
/// pinned `b12651` CLI). `--cors-origins localhost` is not a valid browser
/// origin (`scheme://host[:port]`), so no page origin can read responses;
/// credentialed CORS, the bundled web UI, and the `/slots` monitoring
/// endpoint are disabled outright.
const LLAMA_SERVER_HARDENING_ARGS: [&str; 5] = [
    "--cors-origins",
    "localhost",
    "--no-cors-credentials",
    "--no-webui",
    "--no-slots",
];

/// Draft-free speculative decoding for chat models split over RPC. Every
/// decode step pays network round trips there, so verifying a run of tokens
/// copied from earlier in the same request in one step saves most of them.
///
/// Only `ngram-simple` is safe here: it searches the current request's own
/// tokens. `ngram-mod` (also what `--spec-default` selects) keeps one pool for
/// the life of the server, so a repeated prompt generates measurably faster
/// for a second user: the timing side channel that `--no-cache-prompt` closes.
///
/// A draft starts only after 24 matching tokens (upstream default 12). With
/// 12, output that repeats a shape but not its values (JSON records) drafts
/// mostly wrong tokens, and hybrid models then pay to restore state.
const RPC_NGRAM_DRAFT_ARGS: [&str; 6] = [
    "--spec-type",
    "ngram-simple",
    "--spec-ngram-simple-size-n",
    "24",
    "--spec-ngram-simple-size-m",
    "48",
];

/// Bounded wait for a killed supervisor to reap its child and release the
/// port before the slot is reused. Kill + reap is normally milliseconds.
const SUPERVISOR_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Defense-in-depth ceiling enforced by the worker even when a caller bypasses
/// the HTTP and router bounds. It matches the local HTTP bound (16384); jobs
/// from network peers are refused above `policy::MAX_REMOTE_MAX_TOKENS` (8192)
/// or a lower operator `max_tokens_ceiling` before they reach the worker.
const MAX_N_PREDICT: u32 = 16384;

/// A missing client limit must never inherit llama.cpp's backend default,
/// which may be unlimited. Default to 4096 tokens (matching LUCID Desktop)
/// while still allowing explicit requests up to [`MAX_N_PREDICT`].
const DEFAULT_N_PREDICT: u32 = 4096;

const MAX_TOP_K: u64 = 1_000;
const MAX_SEED: u64 = i32::MAX as u64;
const MAX_STOP_SEQUENCES: usize = 16;
const MAX_STOP_SEQUENCE_CHARS: usize = 256;

use crate::backend_io::{
    append_sse_chunk, read_limited_body, take_next_sse_frame, BackendBodyReadError,
};
#[cfg(test)]
use crate::backend_io::{extend_limited_body, SseFrameTooLarge, MAX_SSE_FRAME_BYTES};

/// Native llama.cpp responses cross a process boundary and are untrusted even
/// though the HTTP socket is loopback-only.
const SSE_INGEST_SLICE_BYTES: usize = 4 * 1024;
const MAX_BACKEND_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_BACKEND_ERROR_TEXT_CHARS: usize = 1_024;
const MAX_EMBEDDING_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHAT_TEMPLATE_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_EMBEDDING_INPUTS: usize = 128;
const MAX_EMBEDDING_ENTRY_CHARS: usize = 64 * 1024;
const MAX_EMBEDDING_TOTAL_CHARS: usize = 256 * 1024;
const MAX_CHILD_LOG_LINE_BYTES: usize = 4 * 1024;
const MAX_CHILD_LOG_TEXT_CHARS: usize = 4 * 1024;
const CHILD_LOG_READ_BUFFER_BYTES: usize = 1_024;

/// Configuration for [`LlamaCppWorker`].
///
/// Carriers (CLI flags, env vars, config files) populate this; the worker
/// itself is config-agnostic.
#[derive(Debug, Clone)]
pub struct LlamaCppConfig {
    /// Filesystem path to the `llama-server` binary. Resolved on every
    /// model load (so swapping binaries between loads is allowed).
    pub server_binary_path: PathBuf,

    /// Directory containing GGUF files. `model_id` is appended verbatim
    /// (with `.gguf` if not already present) — no fancy CID resolution
    /// yet; LUCID M6 handles that.
    pub model_dir: PathBuf,

    /// Default `--n-gpu-layers` value. `0` = CPU only, `i32::MAX` = "all"
    /// per llama-server's CLI semantics (we render `--n-gpu-layers all`
    /// when this is `i32::MAX`).
    pub default_n_gpu_layers: i32,

    /// Default context window. Per-request `max_tokens` is enforced
    /// server-side via `n_predict`.
    pub default_context_size: usize,

    /// Port pool the worker draws from when spawning subprocesses. The
    /// caller decides the policy (small dev pool, large multi-tenant pool,
    /// etc.); the worker just allocates the next free port from this range.
    ///
    /// Because warm-model eviction is deferred until a replacement cold load
    /// is healthy, a full worker briefly holds `max_loaded_models + 1`
    /// children; the range must contain at least that many ports or a cold
    /// load at cap returns [`WorkerError::Capacity`].
    pub server_port_range: Range<u16>,

    /// Maximum number of `llama-server` subprocesses (loaded models) kept
    /// resident at once. Each model is ~GB of RAM; without a cap a caller
    /// (or a relay peer) can pin every on-disk model into memory and
    /// exhaust the host (SEC-07). When at cap, [`LlamaCppWorker::ensure_loaded`]
    /// evicts the least-recently-used model before spawning a new one.
    pub max_loaded_models: usize,

    /// Maximum wall-clock wait for `/health` to return 200 after spawn.
    /// 60 s default; big models on slow disks legitimately take longer.
    pub model_load_timeout: Duration,

    /// Inter-token hang threshold once tokens are streaming. If no SSE
    /// frame arrives within this window after the first one, the in-flight
    /// request is aborted and the model marked suspect. 30 s default matches
    /// the research brief's hang guidance.
    pub per_request_idle_timeout: Duration,

    /// Budget for the first SSE data frame of a generation, measured from
    /// sending the request: covers prompt prefill, which for 32K–256K-token
    /// prompts legitimately takes far longer than the inter-token
    /// threshold. 180 s default. A value below `per_request_idle_timeout`
    /// is raised to it.
    pub first_token_timeout: Duration,

    /// Unload warm `llama-server` subprocesses that have had no active
    /// requests for this long, freeing both local GPU memory and remote
    /// `ggml-rpc-server` slice buffers on cluster helpers. `None` disables
    /// idle unloading. Default: 10 minutes.
    pub idle_unload_timeout: Option<Duration>,

    /// Extra environment variables to set on the `llama-server` child.
    /// Production callers typically leave this empty; the test fixture
    /// uses it to configure the in-tree `fake-llama-server` per-spawn
    /// rather than mutating the parent process env (which races across
    /// concurrent tokio tests).
    #[doc(hidden)]
    pub extra_env: Vec<(String, String)>,

    /// Optional loopback-only (`127.0.0.1:<PORT>` / `[::1]:<PORT>`) `ggml-rpc-server`
    /// tunnel endpoints for Tier-1 Trusted-Circle layer slicing (`--rpc`).
    /// Non-loopback addresses are rejected defense-in-depth because `ggml-rpc`
    /// has no native auth/TLS and must always traverse an encrypted tunnel.
    pub rpc_servers: Vec<String>,

    /// Optional layer offload to enrolled peers over the Noise-encrypted
    /// `/phase/shard-rpc/1.0.0` tunnel. Every spawn binds its own loopback
    /// proxy per peer and appends those endpoints to `--rpc` after
    /// `rpc_servers`; see [`rpc_peers`].
    pub rpc_peer_offload: Option<rpc_peers::RpcPeerOffload>,

    /// Optional comma-separated GPU layer split ratios (`--tensor-split`, e.g. `"30,70"`).
    /// Only meaningful together with `rpc_servers`.
    pub tensor_split: Option<String>,

    /// Runtime opt-in check for Tier-1 Trusted-Circle RPC layer offload.
    /// Consulted on every job (and before every supervisor respawn) whenever
    /// `rpc_servers` is non-empty. `None` fails closed: an RPC-configured
    /// worker without a gate refuses every job.
    pub rpc_cluster_gate: Option<RpcClusterGate>,

    /// Separate live opt-in for coordinator-owned public cluster dispatch.
    /// Absent gates always refuse, even with an authorized private RPC route.
    pub public_cluster_gate: Option<RpcClusterGate>,

    /// Store the KV cache as `q8_0` (`--cache-type-k q8_0 --cache-type-v
    /// q8_0`): about half the memory per token of context, so roughly twice
    /// the context fits in the same memory, at a small quality cost. Off by
    /// default. Flash attention, which a quantized V cache needs, is on
    /// `auto` in the pinned llama-server.
    pub kv_cache_q8: bool,

    /// Slice-quorum plans, when this coordinator splits models across
    /// trusted-circle helpers automatically. Every generation load then uses
    /// the model's active plan: only the plan's helpers are bound (in plan
    /// order), the plan's split is passed, and a model whose quorum is not
    /// ready is not loaded. A loaded instance whose plan changes is retired.
    pub cluster_quorum: Option<QuorumHandle>,

    /// Coordinator context for zero-push trusted-source slice hydration
    /// (`/phase/shard-hydrate/1.0.0` + `/phase/shard-rpc/2.0.0`).
    pub slice_hydration: Option<SliceHydrationContext>,

    /// Operator keep-warm pins (`pinned_cluster_models`). Loaded instances of
    /// pinned models are exempt from `idle_unload_timeout` and from implicit
    /// unloads on a model switch, are evicted last at the resident cap, and
    /// are re-warmed by [`LlamaCppWorker::watch_pinned_cluster_models`].
    /// `None` keeps every model on ordinary idle unload.
    pub keep_warm: Option<keep_warm::KeepWarmPins>,
}

/// Coordinator-side inputs for zero-push trusted-source slice hydration.
#[derive(Clone)]
pub struct SliceHydrationContext {
    pub cache_dir: PathBuf,
    pub node_config: Arc<crate::node_config::NodeConfigStore>,
    pub tor_mode: bool,
}

impl std::fmt::Debug for SliceHydrationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SliceHydrationContext")
            .field("cache_dir", &self.cache_dir)
            .field("tor_mode", &self.tor_mode)
            .finish()
    }
}

/// Stable error message emitted when a cold model load or activation is
/// explicitly cancelled by the operator or superseded by a model switch.
pub const MODEL_LOAD_CANCELLED_MSG: &str = "model load cancelled";

/// Persist a verified HTTPS download URL for `model_cid_hex` into
/// `<cache_dir>/model-sources/<model_cid>.json` so future sharded loads can
/// instruct helpers to pull their slices directly from the trusted source.
pub fn record_verified_model_source_url(cache_dir: &Path, model_cid_hex: &str, url: &str) {
    if crate::shard_plan::validate_trusted_hydration_url(url).is_err() {
        return;
    }
    let dir = cache_dir.join("model-sources");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{}.json", model_cid_hex.to_ascii_lowercase()));
    let payload = serde_json::json!({
        "model_cid_hex": model_cid_hex.to_ascii_lowercase(),
        "source_url": url,
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Runtime gate for Tier-1 Trusted-Circle `ggml-rpc` layer offload. Layer
/// offload ships activations — derived from the prompt — to other machines,
/// so it must stay behind the operator's explicit `cluster_enabled = true`
/// opt-in, which can be toggled at runtime from `node.toml` / the settings
/// API.
#[derive(Clone)]
pub struct RpcClusterGate(Arc<dyn Fn() -> bool + Send + Sync>);

impl RpcClusterGate {
    /// Gate backed by an arbitrary predicate (tests, embedders).
    pub fn new(is_open: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(is_open))
    }

    /// Gate backed by the live `cluster_enabled` flag of `node.toml`.
    pub fn from_node_config(store: Arc<crate::node_config::NodeConfigStore>) -> Self {
        Self::new(move || store.snapshot().cluster_enabled)
    }

    fn is_open(&self) -> bool {
        (self.0)()
    }
}

impl std::fmt::Debug for RpcClusterGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpcClusterGate(..)")
    }
}

/// Backend label reported for models held by [`LlamaCppWorker`]; matches the
/// `backend` of the `ModelCapabilities` this node advertises for them.
pub const LLAMA_CPP_BACKEND: &str = "llama.cpp";

/// What a resident backend instance serves. One `model_id` can be resident
/// twice: llama.cpp needs a separate `--embeddings` process for embeddings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResidentModelKind {
    /// Text generation (completion and chat).
    Generation,
    /// Embedding vectors (`llama-server --embeddings`).
    Embedding,
}

/// One model a worker currently holds in a running backend process that has
/// passed its readiness check. Every field is observed by the worker's own
/// process supervision; nothing is estimated. In particular there are no
/// memory or VRAM figures: no backend here reports them reliably, and a
/// guess would be fabricated telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentModelInfo {
    /// Identifier the model was loaded under: the job's `model_cid`, which in
    /// production is the lowercase-hex content address of the verified model.
    pub model_id: String,
    /// Backend holding the model ([`LLAMA_CPP_BACKEND`] or
    /// [`crate::worker_mlx::MLX_BACKEND`]).
    pub backend: &'static str,
    pub kind: ResidentModelKind,
    /// `true` when the process runs with Tier-1 trusted-circle `ggml-rpc`
    /// devices (`--rpc`), so prompt-derived activations may leave this host.
    /// Enrolled-peer devices (`--llama-rpc-peers`) are verified attached: a
    /// load or respawn that fails to attach one is refused. Operator loopback
    /// `--llama-rpc-servers` cannot be observed from here, and the pinned
    /// `llama-server` drops an unreachable one and runs its layers locally,
    /// so for those `true` can overstate where layers ran but never
    /// understate it.
    pub trusted_circle_sharded: bool,
    /// Wall-clock time the backend process now serving the model passed its
    /// readiness check. A crashed process that was respawned reports the
    /// respawn's time.
    pub loaded_since: SystemTime,
}

/// Cloneable, backend-neutral source of a worker's [`ResidentModelInfo`]
/// list, for `/api/ps`. Worker-backed sources hold only a weak reference, so
/// they never keep a dropped worker, or its child processes, alive.
#[derive(Clone)]
pub struct ResidentModels(Arc<dyn Fn() -> Vec<ResidentModelInfo> + Send + Sync>);

impl ResidentModels {
    pub fn new(source: impl Fn() -> Vec<ResidentModelInfo> + Send + Sync + 'static) -> Self {
        Self(Arc::new(source))
    }

    /// Source for a node whose worker holds no model processes (echo,
    /// consume-only): always empty, which is the truthful answer there.
    pub fn none() -> Self {
        Self::new(Vec::new)
    }

    /// Models resident right now, ordered by `(model_id, kind)`.
    pub fn snapshot(&self) -> Vec<ResidentModelInfo> {
        (self.0)()
    }
}

impl Default for ResidentModels {
    fn default() -> Self {
        Self::none()
    }
}

impl std::fmt::Debug for ResidentModels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResidentModels(..)")
    }
}

impl Default for LlamaCppConfig {
    fn default() -> Self {
        Self {
            server_binary_path: PathBuf::from("llama-server"),
            model_dir: PathBuf::from("./models"),
            default_n_gpu_layers: i32::MAX, // "all"
            default_context_size: 8192,
            server_port_range: 18080..18200,
            max_loaded_models: 3,
            model_load_timeout: Duration::from_secs(60),
            per_request_idle_timeout: Duration::from_secs(30),
            first_token_timeout: Duration::from_secs(180),
            idle_unload_timeout: Some(Duration::from_secs(10 * 60)),
            extra_env: Vec::new(),
            rpc_servers: Vec::new(),
            rpc_peer_offload: None,
            tensor_split: None,
            rpc_cluster_gate: None,
            public_cluster_gate: None,
            kv_cache_q8: false,
            cluster_quorum: None,
            slice_hydration: None,
            keep_warm: None,
        }
    }
}

/// Upper bound on `--rpc` endpoints (explicit loopback servers plus enrolled
/// peer proxies) handed to one `llama-server`.
pub const MAX_RPC_ENDPOINTS: usize = 16;

/// Enrolled peers whose RPC device the current `llama-server` child did not
/// attach (empty without peer offload). The pinned `b12651` build does not
/// fail a load on an unreachable `--rpc` device: it drops the device and
/// runs those layers locally, which must not pass as trusted-circle work.
fn unattached_rpc_peers(proxies: Option<&rpc_peers::RpcPeerProxySet>) -> Vec<String> {
    proxies
        .map(|proxies| {
            proxies
                .unattached_peers()
                .iter()
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whole-model local placement (required by public jobs and
/// `X-Lucid-Local-Only`) holds against the actual instance that would serve:
/// one whose layers run on RPC helpers is refused.
fn require_local_instance(model: &LoadedModel, local_only: bool) -> Result<(), WorkerError> {
    if local_only && (model.residency.rpc_layer_offload || model.uses_rpc_offload) {
        return Err(local_only_offload_refused(&model.residency.model_id));
    }
    Ok(())
}

fn local_only_offload_refused(model_id: &str) -> WorkerError {
    WorkerError::Other(crate::router::local_only_offload_refusal(model_id))
}

fn slice_plan_changed_while_loading() -> WorkerError {
    WorkerError::Other(format!(
        "{QUORUM_REFUSAL_PREFIX}: this model's slice plan changed while it was loading"
    ))
}

/// A load stopped because another computer's model is loaded on a helper.
pub(crate) const HELPER_IN_USE_REFUSAL: &str =
    "a helper this model needs is in use by another computer; try again when it is free";
/// A load stopped because a helper did not attach for any other reason.
pub(crate) const HELPER_NOT_CONNECTED_REFUSAL: &str =
    "a helper this model needs did not connect (offline, refused, or not answering), so the load was stopped; its share is never moved onto this computer instead";

/// Caller-facing refusal for a load whose peer devices did not all attach.
/// Peer ids go to the log only: the caller may be a remote requester, and
/// circle membership is not theirs to learn.
fn rpc_peers_not_attached(proxies: Option<&rpc_peers::RpcPeerProxySet>) -> WorkerError {
    let in_use = proxies.is_some_and(|proxies| !proxies.in_use_peers().is_empty());
    WorkerError::Other(
        if in_use {
            HELPER_IN_USE_REFUSAL
        } else {
            HELPER_NOT_CONNECTED_REFUSAL
        }
        .to_string(),
    )
}

fn rpc_offload_refused() -> WorkerError {
    WorkerError::Other(
        "trusted-circle RPC layer offload is configured but cluster_enabled is off; refusing to ship model activations to RPC peers"
            .into(),
    )
}

/// Validate the complete Tier-1 RPC offload flag set: every RPC endpoint is
/// strictly loopback, `tensor_split` is well formed, and `tensor_split` is
/// never supplied without `rpc_servers` (it would otherwise be silently
/// ignored and the operator would believe layers are being split).
pub fn validate_rpc_offload_flags(
    rpc_servers: &[String],
    tensor_split: Option<&str>,
) -> std::io::Result<()> {
    if tensor_split.is_some() && rpc_servers.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--llama-tensor-split requires --llama-rpc-servers or --llama-rpc-peers",
        ));
    }
    validate_loopback_rpc_servers(rpc_servers)?;
    if let Some(split) = tensor_split {
        validate_tensor_split(split)?;
    }
    Ok(())
}

/// Validate that every configured `ggml-rpc` server address is strictly loopback
/// (`127.0.0.1:<port>` or `[::1]:<port>`, non-zero port, at most 16 endpoints).
pub fn validate_loopback_rpc_servers(servers: &[String]) -> std::io::Result<()> {
    if servers.len() > MAX_RPC_ENDPOINTS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("at most {MAX_RPC_ENDPOINTS} loopback ggml-rpc servers are supported"),
        ));
    }
    for raw in servers {
        let addr: std::net::SocketAddr = raw.trim().parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid ggml-rpc server socket address: {raw:?}"),
            )
        })?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "ggml-rpc server address must be a non-zero loopback endpoint (127.0.0.1:PORT or [::1]:PORT), got {raw:?}"
                ),
            ));
        }
    }
    Ok(())
}

/// Validate `--tensor-split` syntax: 1..=16 comma-separated finite non-negative
/// weights with at least one positive weight.
pub fn validate_tensor_split(spec: &str) -> std::io::Result<()> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    if parts.is_empty() || parts.len() > 16 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tensor_split must contain 1..=16 comma-separated weights",
        ));
    }
    let mut sum = 0.0f64;
    for part in parts {
        let v: f64 = part.parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid tensor_split weight: {part:?}"),
            )
        })?;
        if !v.is_finite() || v < 0.0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("tensor_split weight must be finite and >= 0, got {part:?}"),
            ));
        }
        sum += v;
    }
    if sum <= 0.0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tensor_split must have at least one positive weight",
        ));
    }
    Ok(())
}

/// Per-load `llama-server` API key: 256 bits from the OS CSPRNG, hex
/// encoded. Never logged — `Debug` is redacted.
#[derive(Clone)]
struct LlamaApiKey(Arc<str>);

impl LlamaApiKey {
    fn generate() -> Result<Self, WorkerError> {
        use ring::rand::SecureRandom as _;
        let mut bytes = [0u8; 32];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| {
                WorkerError::Other("OS CSPRNG unavailable for llama-server API key".into())
            })?;
        Ok(Self(Arc::from(hex::encode(bytes))))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for LlamaApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LlamaApiKey(<redacted>)")
    }
}

/// RAII reservation of one port from the worker's `llama-server` pool.
/// Dropping the guard returns the port. The guard always travels with the
/// child bound to that port — first the cold-load future, then the
/// supervisor task — so every exit path (error, cancellation, kill, abort)
/// releases it exactly once.
struct PortGuard {
    port: u16,
    pool: Arc<std::sync::Mutex<std::collections::HashSet<u16>>>,
}

impl PortGuard {
    fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PortGuard {
    fn drop(&mut self) {
        // A poisoned pool only means another thread panicked mid-update; the
        // set itself is still a valid `HashSet`, and leaking the port would
        // be strictly worse.
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.remove(&self.port);
    }
}

/// State of a single loaded model. Held inside the worker's `DashMap`
/// keyed by `model_id`. The supervisor task owns the `llama-server` child
/// and its [`PortGuard`]; this handle owns the kill switch.
struct LoadedModel {
    /// Bound port — used to construct `http://127.0.0.1:{port}/completion`.
    port: u16,
    /// API key the child was spawned with; attached as a bearer token to
    /// every authenticated request (everything except `/health`).
    api_key: LlamaApiKey,
    /// Updated on every successful inference for the current LRU eviction
    /// policy.
    last_used: Mutex<Instant>,
    /// Signalled when the supervisor task has given up (3 crashes in 60s,
    /// or unload requested). All in-flight requests should bail.
    failed: Arc<Notify>,
    /// Set to true once the model is declared dead. Reads under
    /// acquire/release ordering; a stale `false` just means one extra
    /// request that the killed child refuses.
    failed_flag: Arc<std::sync::atomic::AtomicBool>,
    /// Kill switch into the supervisor task. Sending `true` — or dropping
    /// this handle — makes the supervisor SIGKILL and reap the child, then
    /// release its port.
    kill: watch::Sender<bool>,
    /// Flips to `true` (or closes) once the supervisor has finished: the
    /// child is reaped and the port is back in the pool.
    stopped: watch::Receiver<bool>,
    /// Join handle for the supervisor task. Held so `Drop` of the worker can
    /// abort it (`kill_on_drop(true)` then terminates the child).
    supervisor: tokio::task::JoinHandle<()>,
    /// What this instance is and whether its child is healthy right now;
    /// shared with the supervisor, which keeps it current.
    residency: Arc<Residency>,
    /// Fingerprint of the slice plan this instance was spawned with, when
    /// slice planning manages it.
    plan_fingerprint: Option<[u8; 32]>,
    /// Unique per spawned instance, so retiring one never removes a newer
    /// replacement stored under the same key.
    instance: u64,
    /// True when this instance holds active cluster `--rpc` tunnels to helpers.
    uses_rpc_offload: bool,
    /// Read-only attachment state for this exact spawn generation. Present
    /// only for authenticated peer proxies, never arbitrary raw RPC servers.
    rpc_attachment_probe: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Clears a model's "loading" quorum state however the load ends.
struct QuorumLoadReport {
    quorum: QuorumHandle,
    model_cid: String,
    fingerprint: [u8; 32],
}

impl Drop for QuorumLoadReport {
    fn drop(&mut self) {
        self.quorum.report_loaded(&self.model_cid, self.fingerprint);
    }
}

/// Retire loaded instances whose slice plan is no longer the active one
/// (a helper dropped, the model is repacked, or its quorum is lost), so the
/// next request reloads with the current plan or is refused.
fn retire_stale_slice_plans(inner: &Inner, quorum: &QuorumHandle) {
    let stale: Vec<(String, u64)> = inner
        .loaded_models
        .iter()
        .filter(|entry| {
            // Embedding instances are never split across helpers.
            !entry.key().contains('\u{0}')
                && entry.value().plan_fingerprint
                    != match quorum.spawn_plan(entry.key()) {
                        SpawnPlan::Ready(plan) => Some(plan.fingerprint()),
                        SpawnPlan::Unmanaged | SpawnPlan::NotReady(_) => None,
                    }
        })
        .map(|entry| (entry.key().clone(), entry.value().instance))
        .collect();
    for (key, instance) in stale {
        if retire_instance(inner, &key, instance) {
            tracing::info!(model = %key, "retired a model whose slice plan changed");
        }
    }
}

/// Retire any other loaded slice-planned cluster RPC model before spawning a
/// replacement slice-planned RPC model. Under `cluster_quorum`, helper
/// `rpc-server` processes dedicate their shared VRAM budget and single active
/// RPC session to the active slice-planned model, so overlapping two
/// slice-planned RPC loads causes the incoming model to stall at the 5s helper
/// attachment deadline. Unmanaged static `rpc_peer_offload` models
/// (`plan_fingerprint.is_none()`) remain governed by `max_loaded_models`.
fn retire_conflicting_rpc_models(inner: &Inner, incoming_key: &str, incoming_model: &str) -> usize {
    let conflicting: Vec<(String, u64)> = inner
        .loaded_models
        .iter()
        .filter(|entry| {
            entry.key() != incoming_key
                && entry.value().uses_rpc_offload
                && entry.value().plan_fingerprint.is_some()
        })
        .map(|entry| (entry.key().clone(), entry.value().instance))
        .collect();
    let mut retired = 0usize;
    for (key, instance) in conflicting {
        if retire_instance(inner, &key, instance) {
            retired += 1;
            tracing::info!(
                retired_model = %key,
                incoming_model = %incoming_model,
                "retiring previous slice-planned cluster RPC model before loading replacement"
            );
        }
    }
    retired
}

/// Remove and shut down the instance `instance` stored under `key`, if that
/// exact instance is still there (a newer replacement is left alone). Its
/// teardown is awaited by the next load before that spawns.
fn retire_instance(inner: &Inner, key: &str, instance: u64) -> bool {
    let Some((_, model)) = inner
        .loaded_models
        .remove_if(key, |_, model| model.instance == instance)
    else {
        return false;
    };
    model.shutdown();
    inner
        .retiring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(model);
    true
}

/// Unload loaded models that have no active requests (`Arc::strong_count == 1`)
/// and have been idle for at least `timeout`. Reaping the subprocess closes its
/// loopback `--rpc` proxies too, immediately releasing Metal/CUDA buffers on
/// cluster helpers. Pinned keep-warm models stay loaded.
async fn retire_idle_models(inner: &Inner, timeout: Duration) {
    let now = Instant::now();
    let candidates: Vec<(String, u64)> = inner
        .loaded_models
        .iter()
        .filter(|entry| {
            let model = entry.value();
            !keep_warm::is_keep_warm(inner, entry.key())
                && Arc::strong_count(model) == 1
                && model
                    .last_used
                    .try_lock()
                    .is_ok_and(|used| now.saturating_duration_since(*used) >= timeout)
        })
        .map(|entry| (entry.key().clone(), entry.value().instance))
        .collect();
    for (key, instance) in candidates {
        let Some((_, model)) = inner.loaded_models.remove_if(&key, |key, model| {
            model.instance == instance
                && !keep_warm::is_keep_warm(inner, key)
                && Arc::strong_count(model) == 1
                && model
                    .last_used
                    .try_lock()
                    .is_ok_and(|used| now.saturating_duration_since(*used) >= timeout)
        }) else {
            continue;
        };
        tracing::info!(
            model = %key,
            idle_secs = timeout.as_secs(),
            "unloading idle llama-server model to free local and helper GPU memory"
        );
        model.shutdown();
        if !model.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
            tracing::warn!(
                model = %key,
                "idle llama-server supervisor did not stop in time"
            );
        }
    }
}

/// Holds `guard` until `stream` finishes or is dropped.
fn stream_holding_generation(stream: JobStream, guard: Option<GenerationGuard>) -> JobStream {
    let Some(guard) = guard else {
        return stream;
    };
    Box::pin(async_stream::stream! {
        let _guard = guard;
        let mut stream = stream;
        while let Some(event) = futures::StreamExt::next(&mut stream).await {
            yield event;
        }
    })
}

/// Residency record of one loaded `llama-server` instance: fixed facts about
/// the instance plus the health state its supervisor observes.
#[derive(Debug)]
struct Residency {
    /// Bare model id (the job's `model_cid`), without the embedding suffix of
    /// the `loaded_models` key.
    model_id: String,
    kind: ResidentModelKind,
    /// Spawned with at least one `--rpc` endpoint (see
    /// [`ResidentModelInfo::trusted_circle_sharded`]).
    rpc_layer_offload: bool,
    state: std::sync::Mutex<ResidencyState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResidencyState {
    /// The current child passed `/health` at `since` and has passed every
    /// periodic probe since.
    Healthy { since: SystemTime },
    /// The current child is still running, but its latest periodic `/health`
    /// probe failed.
    Degraded { since: SystemTime },
    /// No healthy child: it exited, is being respawned, or was stopped.
    Down,
}

impl Residency {
    /// Record for a child that passed its `/health` gate at `since`.
    fn healthy(
        model_id: &str,
        embeddings: bool,
        rpc_layer_offload: bool,
        since: SystemTime,
    ) -> Self {
        Self {
            model_id: model_id.to_string(),
            kind: if embeddings {
                ResidentModelKind::Embedding
            } else {
                ResidentModelKind::Generation
            },
            rpc_layer_offload,
            state: std::sync::Mutex::new(ResidencyState::Healthy { since }),
        }
    }

    fn update(&self, next: impl FnOnce(ResidencyState) -> ResidencyState) {
        // A poisoned lock only means a panic elsewhere mid-update; the state
        // is a plain `Copy` value and stays meaningful.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *state = next(*state);
    }

    /// A (re)spawned child passed its `/health` gate.
    fn mark_healthy_now(&self) {
        self.update(|_| ResidencyState::Healthy {
            since: SystemTime::now(),
        });
    }

    fn record_probe(&self, ok: bool) {
        self.update(|state| match (state, ok) {
            (ResidencyState::Degraded { since }, true) => ResidencyState::Healthy { since },
            (ResidencyState::Healthy { since }, false) => ResidencyState::Degraded { since },
            (unchanged, _) => unchanged,
        });
    }

    fn mark_down(&self) {
        self.update(|_| ResidencyState::Down);
    }

    /// `Some(since)` only while the current child is healthy.
    fn healthy_since(&self) -> Option<SystemTime> {
        match *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            ResidencyState::Healthy { since } => Some(since),
            ResidencyState::Degraded { .. } | ResidencyState::Down => None,
        }
    }
}

impl LoadedModel {
    /// Tear this model down: mark it failed (so any in-flight request
    /// bails and a concurrent `ensure_loaded` won't hand it out), then
    /// signal the supervisor to SIGKILL + reap the `llama-server` child and
    /// release its port. Idempotent.
    fn shutdown(&self) {
        self.failed_flag
            .store(true, std::sync::atomic::Ordering::Release);
        self.failed.notify_waiters();
        self.kill.send_replace(true);
    }

    /// Wait (bounded) until the supervisor has reaped the child and released
    /// the port. Returns `false` on timeout.
    async fn wait_stopped(&self, deadline: Duration) -> bool {
        let mut stopped = self.stopped.clone();
        // `wait_for` errs once the supervisor's sender is gone, which also
        // means it has stopped (finished or aborted).
        let finished = timeout(deadline, stopped.wait_for(|done| *done))
            .await
            .is_ok();
        finished
    }

    fn is_failed(&self) -> bool {
        self.failed_flag.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// The GPU-inference worker. Cheaply cloneable — internal state is behind
/// an `Arc` so handing copies to per-request handlers is fine.
#[derive(Clone)]
pub struct LlamaCppWorker {
    inner: Arc<Inner>,
}

struct Inner {
    identity: NodeIdentity,
    loaded_models: DashMap<String, Arc<LoadedModel>>,
    config: LlamaCppConfig,
    client: reqwest::Client,
    /// Serializes the check/evict/port-reserve/spawn/insert transaction.
    /// Model loads are rare and expensive, so this global single-flight gate
    /// is preferable to allowing concurrent cold starts to bypass the
    /// resident-model cap or replace one another in `loaded_models`.
    load_gate: Mutex<()>,
    /// Set of ports currently reserved for live or loading `llama-server`
    /// children. A port is inserted by [`LlamaCppWorker::allocate_port`] and
    /// removed only when its [`PortGuard`] drops, so the range can't wrap
    /// onto a live port (SEC-07) and an aborted load can't leak one.
    /// Guarded by a synchronous `Mutex` (never held across `.await`) so
    /// allocate + "is the range full?" is one atomic decision and
    /// `PortGuard::drop` can release without a runtime.
    ports_in_use: Arc<std::sync::Mutex<std::collections::HashSet<u16>>>,
    /// Instances retired because their slice plan changed, until a load
    /// has seen their children stop (so a reload never overlaps them).
    retiring: std::sync::Mutex<Vec<Arc<LoadedModel>>>,
    /// Source of [`LoadedModel::instance`].
    next_instance: std::sync::atomic::AtomicU64,
    /// Active cold-load cancellation handle (`(model_id, cancel_tx)`), cleared
    /// automatically when the cold load exits.
    active_load_cancel: std::sync::Mutex<Option<(String, watch::Sender<bool>)>>,
    /// Model CIDs currently held warm by operator pins (see
    /// [`LlamaCppConfig::keep_warm`]); refreshed by the idle and keep-warm
    /// watchers. Empty without pins.
    keep_warm_cids: std::sync::RwLock<std::collections::HashSet<String>>,
}

fn resident_models_of(inner: &Inner) -> Vec<ResidentModelInfo> {
    let mut resident: Vec<ResidentModelInfo> = inner
        .loaded_models
        .iter()
        .filter_map(|entry| {
            let model = entry.value();
            if model.is_failed() {
                return None;
            }
            let residency = &model.residency;
            Some(ResidentModelInfo {
                model_id: residency.model_id.clone(),
                backend: LLAMA_CPP_BACKEND,
                kind: residency.kind,
                trusted_circle_sharded: residency.rpc_layer_offload,
                loaded_since: residency.healthy_since()?,
            })
        })
        .collect();
    resident.sort_by(|a, b| (&a.model_id, a.kind).cmp(&(&b.model_id, b.kind)));
    resident
}

impl LlamaCppWorker {
    /// Construct a fresh worker. No subprocesses are spawned until the
    /// first inference request for a given model.
    pub fn new(identity: NodeIdentity, config: LlamaCppConfig) -> Self {
        let span = usize::from(
            config
                .server_port_range
                .end
                .saturating_sub(config.server_port_range.start),
        );
        if span <= config.max_loaded_models.max(1) {
            tracing::warn!(
                ports = span,
                max_loaded_models = config.max_loaded_models,
                "llama-server port range cannot hold max_loaded_models + 1 children; cold loads at the resident cap will be refused"
            );
        }
        let client = reqwest::Client::builder()
            // Loopback subprocess traffic must never inherit HTTP(S)_PROXY.
            // A hostile local proxy could impersonate `/health` or exfiltrate
            // prompt bodies. Likewise, no llama endpoint is allowed to turn a
            // loopback request into a redirect to another origin.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // The default 30s connection timeout would surface on first
            // load; we manage our own timeout via `model_load_timeout`.
            // Per-request response read timeout is unbounded — streaming
            // bodies legitimately stay open for minutes — and we enforce
            // idleness inside `stream_completion`.
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            .build()
            .expect("reqwest client (rustls-tls) builds with default config");
        Self {
            inner: Arc::new(Inner {
                identity,
                loaded_models: DashMap::new(),
                config,
                client,
                load_gate: Mutex::new(()),
                ports_in_use: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
                retiring: std::sync::Mutex::new(Vec::new()),
                next_instance: std::sync::atomic::AtomicU64::new(1),
                active_load_cancel: std::sync::Mutex::new(None),
                keep_warm_cids: std::sync::RwLock::new(std::collections::HashSet::new()),
            }),
        }
    }

    /// `true` when this worker offloads layers to `ggml-rpc` peers. All of
    /// its models then execute on the Tier-1 trusted circle, not only on this
    /// host — routing and privacy decisions must treat it accordingly.
    pub fn uses_rpc_layer_offload(&self) -> bool {
        !self.inner.config.rpc_servers.is_empty() || self.inner.config.rpc_peer_offload.is_some()
    }

    /// Describe the effective whole-model route, never a merely configured
    /// cluster. Public work needs current signed helper consent and a warm
    /// instance of that exact plan, with all actual attachments healthy.
    pub fn public_text_placement(&self, model_cid: &str) -> crate::registry::PublicTextPlacement {
        use crate::registry::PublicTextPlacement;
        let config = &self.inner.config;
        if !config.rpc_servers.is_empty() {
            return PublicTextPlacement::Unavailable;
        }
        let Some(quorum) = &config.cluster_quorum else {
            // Manual RPC placement has no verified capacity offers: warm
            // attachment alone cannot establish helpers' public consent.
            return if config.rpc_peer_offload.is_some() {
                PublicTextPlacement::Unavailable
            } else {
                PublicTextPlacement::Local
            };
        };
        match quorum.spawn_plan(model_cid) {
            SpawnPlan::Ready(plan) if !plan.uses_helpers() => PublicTextPlacement::Local,
            SpawnPlan::Ready(plan)
                if self.rpc_gate().is_open()
                    && config.rpc_peer_offload.as_ref().is_some_and(|offload| {
                        plan.helpers
                            .iter()
                            .all(|peer| offload.peer_is_enrolled(peer))
                    })
                    && quorum.helpers_consent_to_public_work(&plan)
                    && self
                        .inner
                        .loaded_models
                        .get(model_cid)
                        .is_some_and(|model| {
                            Self::is_warm_cluster_instance(&model, plan.fingerprint())
                        }) =>
            {
                PublicTextPlacement::TrustedCluster
            }
            _ => PublicTextPlacement::Unavailable,
        }
    }

    fn is_warm_cluster_instance(model: &LoadedModel, fingerprint: [u8; 32]) -> bool {
        !model.is_failed()
            && model.uses_rpc_offload
            && model.plan_fingerprint == Some(fingerprint)
            && model.residency.healthy_since().is_some()
            && model
                .rpc_attachment_probe
                .as_ref()
                .is_some_and(|ready| ready())
    }

    /// Public cluster dispatch may only borrow an already warm instance. It
    /// never enters the cold-load path, retires a stale instance, changes the
    /// plan or waits behind another model's load.
    async fn ensure_public_cluster_warm(
        &self,
        model_cid: &str,
    ) -> Result<Arc<LoadedModel>, WorkerError> {
        let unavailable = || WorkerError::Other("public cluster placement unavailable".into());
        let Some(quorum) = &self.inner.config.cluster_quorum else {
            return Err(unavailable());
        };
        if self.public_text_placement(model_cid)
            != crate::registry::PublicTextPlacement::TrustedCluster
        {
            return Err(unavailable());
        }
        let SpawnPlan::Ready(plan) = quorum.spawn_plan(model_cid) else {
            return Err(unavailable());
        };
        let Some(model) = self
            .inner
            .loaded_models
            .get(model_cid)
            .filter(|model| Self::is_warm_cluster_instance(model, plan.fingerprint()))
            .map(|model| model.clone())
        else {
            return Err(unavailable());
        };
        *model.last_used.lock().await = Instant::now();
        if !Self::is_warm_cluster_instance(&model, plan.fingerprint())
            || !quorum.helpers_consent_to_public_work(&plan)
            || !self
                .inner
                .loaded_models
                .get(model_cid)
                .is_some_and(|current| current.instance == model.instance)
        {
            return Err(unavailable());
        }
        Ok(model)
    }

    /// Models resident right now: every loaded instance whose current
    /// `llama-server` child has passed `/health` and every periodic probe
    /// since, and has not been retired. Instances that are loading,
    /// crashed, respawning, failing probes, or shutting down are omitted.
    pub fn resident_models(&self) -> Vec<ResidentModelInfo> {
        resident_models_of(&self.inner)
    }

    /// Follow slice-quorum plan changes: whenever the active plan of a
    /// loaded model changes (or its quorum is lost), retire that instance.
    /// Returns `None` without slice planning. The task holds the worker
    /// weakly and ends with it.
    pub fn watch_cluster_plans(&self) -> Option<tokio::task::JoinHandle<()>> {
        let quorum = self.inner.config.cluster_quorum.clone()?;
        let inner = Arc::downgrade(&self.inner);
        let mut updates = quorum.subscribe();
        Some(tokio::spawn(async move {
            while updates.changed().await.is_ok() {
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                retire_stale_slice_plans(&inner, &quorum);
            }
        }))
    }

    /// Periodically unload idle `llama-server` instances once they have had no
    /// active requests for `idle_unload_timeout`, releasing both local GPU
    /// memory and remote helper RPC buffers. Models pinned through
    /// [`LlamaCppConfig::keep_warm`] stay loaded while pinned; a settings
    /// change re-checks at once, so an unpinned model follows idle unload
    /// again right away. Returns `None` if idle unloading is disabled (`None`
    /// or zero duration). Holds the worker weakly.
    pub fn watch_idle_models(&self) -> Option<tokio::task::JoinHandle<()>> {
        let timeout = self
            .inner
            .config
            .idle_unload_timeout
            .filter(|d| !d.is_zero())?;
        let inner = Arc::downgrade(&self.inner);
        let pins = self.inner.config.keep_warm.clone();
        let mut changes = pins.as_ref().and_then(keep_warm::KeepWarmPins::changes);
        let poll = (timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(30));
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(poll);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate tick at t=0.
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = keep_warm::changed_or_pending(&mut changes) => {}
                }
                let targets = match &pins {
                    Some(pins) => Some(pins.targets().await),
                    None => None,
                };
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                if let Some(targets) = targets {
                    keep_warm::record_keep_warm_cids(&inner, &targets.model_cids);
                }
                retire_idle_models(&inner, timeout).await;
            }
        }))
    }

    /// [`ResidentModels`] source for this worker that does not keep it alive.
    pub fn resident_models_handle(&self) -> ResidentModels {
        let inner = Arc::downgrade(&self.inner);
        ResidentModels::new(move || {
            inner
                .upgrade()
                .map(|inner| resident_models_of(&inner))
                .unwrap_or_default()
        })
    }

    /// Honest execution label for jobs served by this worker:
    /// `"trusted-circle-sharded"` when RPC layer offload is configured,
    /// otherwise `"local"`.
    pub fn execution_trust_label(&self) -> &'static str {
        if self.uses_rpc_layer_offload() {
            crate::shard_plan::ShardTrustTier::TrustedCircle.trust_label()
        } else {
            "local"
        }
    }

    /// Fail closed unless RPC layer offload is currently opted in. When the
    /// operator has turned `cluster_enabled` off, RPC-backed children are
    /// torn down too, so remote layer links do not outlive the opt-in.
    fn require_rpc_offload_allowed(&self) -> Result<(), WorkerError> {
        if self.rpc_offload_permitted() {
            return Ok(());
        }
        let resident: Vec<String> = self
            .inner
            .loaded_models
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for key in resident {
            if let Some((_, model)) = self.inner.loaded_models.remove(&key) {
                model.shutdown();
            }
        }
        Err(rpc_offload_refused())
    }

    /// The configured trusted-circle gate, or a permanently closed one when
    /// none was wired (fail closed).
    fn rpc_gate(&self) -> RpcClusterGate {
        self.inner
            .config
            .rpc_cluster_gate
            .clone()
            .unwrap_or_else(|| RpcClusterGate::new(|| false))
    }

    /// `true` unless RPC layer offload is configured and the trusted-circle
    /// opt-in is currently off (or no gate was wired, which fails closed).
    fn rpc_offload_permitted(&self) -> bool {
        !self.uses_rpc_layer_offload()
            || self
                .inner
                .config
                .rpc_cluster_gate
                .as_ref()
                .is_some_and(RpcClusterGate::is_open)
    }

    /// Ensure a model is loaded. Idempotent — if the model is already
    /// loaded, returns the existing entry. If not, spawns a new
    /// `llama-server` subprocess and waits for `/health` to go green
    /// before returning.
    ///
    /// `embeddings` selects which *flavour* of the model to load. A chat
    /// model and an embedding model are spun up differently in llama-server
    /// (`--embeddings` enables the `/embedding` endpoint and switches the
    /// pooling mode), so the two cannot share one subprocess even for the
    /// same `model_id`. To let both coexist we key the embedding instance
    /// under a distinct composite id (`"{model_id}\u{0}emb"`); the NUL byte
    /// is never valid in a caller-supplied id (rejected by
    /// [`resolve_model_path`]), so the namespaces can't collide. Path
    /// resolution always uses the BARE `model_id` — the same GGUF backs both
    /// flavours.
    async fn ensure_loaded(
        &self,
        model_id: &str,
        embeddings: bool,
        local_only: bool,
    ) -> Result<Arc<LoadedModel>, WorkerError> {
        self.ensure_loaded_inner(model_id, embeddings, local_only, None)
            .await
    }

    async fn ensure_loaded_inner(
        &self,
        model_id: &str,
        embeddings: bool,
        local_only: bool,
        keep_warm_cancel: Option<watch::Receiver<bool>>,
    ) -> Result<Arc<LoadedModel>, WorkerError> {
        // The DashMap key distinguishes chat vs embedding instances; the
        // path resolved below strips the suffix back off.
        let load_key = if embeddings {
            format!("{model_id}\u{0}emb")
        } else {
            model_id.to_string()
        };
        // Slice planning manages generation loads; embedding instances then
        // run on this device alone.
        let managed = self.inner.config.cluster_quorum.is_some();
        let spawn_plan = match (&self.inner.config.cluster_quorum, embeddings) {
            (Some(quorum), false) => {
                quorum.report_used(model_id);
                quorum.spawn_plan(model_id)
            }
            _ => SpawnPlan::Unmanaged,
        };
        let wanted_plan = match &spawn_plan {
            SpawnPlan::Ready(plan) => Some(plan.fingerprint()),
            SpawnPlan::Unmanaged => None,
            SpawnPlan::NotReady(reason) => {
                // An instance of a plan that is no longer ready must not
                // keep serving.
                let stale = self
                    .inner
                    .loaded_models
                    .get(&load_key)
                    .map(|existing| existing.instance);
                if let Some(instance) = stale {
                    retire_instance(&self.inner, &load_key, instance);
                }
                return Err(WorkerError::Other(reason.clone()));
            }
        };
        // Whole-model local execution: never load a plan (or a configured offload)
        // that ships activations to helpers; the instance is checked again
        // by the caller.
        let offloads = match &spawn_plan {
            SpawnPlan::Ready(plan) => plan.uses_helpers(),
            SpawnPlan::Unmanaged => !managed && self.uses_rpc_layer_offload(),
            SpawnPlan::NotReady(_) => false,
        };
        if local_only && offloads {
            return Err(local_only_offload_refused(model_id));
        }
        if let (true, Some(offload)) = (offloads, &self.inner.config.rpc_peer_offload) {
            let peers = match &spawn_plan {
                SpawnPlan::Ready(plan) => &plan.helpers,
                _ => offload.peers(),
            };
            if !peers.iter().all(|peer| offload.peer_is_enrolled(peer)) {
                return Err(WorkerError::Other("RPC peer is not enrolled".into()));
            }
        }

        // Fast path: warm hits avoid serializing behind an unrelated cold
        // model load (which can hold `load_gate` for up to `model_load_timeout`).
        if let Some(existing) = self.inner.loaded_models.get(&load_key) {
            if !existing.is_failed() && existing.plan_fingerprint == wanted_plan {
                let model = existing.clone();
                drop(existing);
                *model.last_used.lock().await = Instant::now();
                return Ok(model);
            }
        }

        // Slow path: serialize every mutation involved in a cold load or dead-
        // model replacement. A waiter re-checks the map after the winner
        // inserts and returns that exact process instead of spawning a
        // duplicate. Loading is serialized intentionally because each cold
        // start can consume gigabytes of RAM.
        let _load_guard = self.inner.load_gate.lock().await;

        if let Some(cancel) = &keep_warm_cancel {
            if *cancel.borrow() {
                return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
            }
            // Re-validate non-displacement under `load_gate`: background
            // keep-warm must never retire another RPC model or evict a warm
            // model at the resident cap.
            if offloads
                && wanted_plan.is_some()
                && self.inner.loaded_models.iter().any(|entry| {
                    entry.key() != &load_key
                        && entry.value().uses_rpc_offload
                        && entry.value().plan_fingerprint.is_some()
                })
            {
                return Err(WorkerError::Other(
                    "keep-warm skipped: conflicting RPC model loaded".into(),
                ));
            }
            let others = self
                .inner
                .loaded_models
                .iter()
                .filter(|entry| entry.key() != &load_key)
                .count();
            if others >= self.inner.config.max_loaded_models.max(1) {
                return Err(WorkerError::Other(
                    "keep-warm skipped: resident model cap reached".into(),
                ));
            }
        }

        let stale = match self.inner.loaded_models.get(&load_key) {
            Some(existing) if !existing.is_failed() && existing.plan_fingerprint == wanted_plan => {
                let model = existing.clone();
                drop(existing);
                *model.last_used.lock().await = Instant::now();
                return Ok(model);
            }
            // Dead, or spawned with a slice plan that is no longer active.
            Some(existing) => Some(existing.clone()),
            None => None,
        };
        if let Some(stale) = stale {
            // The previous instance was declared dead (crash budget spent,
            // hang detected, or protocol violation), or was spawned with a
            // slice plan that is no longer active. Make sure its child is
            // killed and reaped and its port is back in the pool before the
            // replacement allocates one.
            self.inner
                .loaded_models
                .remove_if(&load_key, |_, model| model.instance == stale.instance);
            stale.shutdown();
            if !stale.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
                tracing::warn!(
                    model = %model_id,
                    "stale llama-server supervisor did not stop in time; its port stays reserved until it does"
                );
            }
        }
        // Instances retired for a changed slice plan still hold device (and
        // helper) memory until their children stop: never overlap them.
        if offloads && wanted_plan.is_some() {
            retire_conflicting_rpc_models(&self.inner, &load_key, model_id);
        }
        self.await_retired_teardown().await;

        // SEC-04: confine the resolved path to `model_dir`. Any traversal
        // / absolute / leading-dash / nul id is rejected here, before the
        // path ever reaches the spawn. Not-found and an invalid id collapse
        // to the SAME generic client error (oracle closed); the specific
        // reason is logged server-side only. Resolution uses the BARE
        // `model_id`, never the composite key, so the embedding flavour
        // loads the same GGUF as the chat flavour.
        let model_path = match resolve_model_path(&self.inner.config.model_dir, model_id) {
            Ok(p) => p,
            Err(detail) => {
                tracing::warn!(
                    model = %model_id,
                    reason = %detail,
                    "model path resolution rejected"
                );
                return Err(WorkerError::ArtifactUnavailable("model unavailable".into()));
            }
        };

        // Everything from here to the map insert owns the child and its port
        // through RAII: an error return, or the caller dropping this future
        // mid-load (client disconnect), kills the child (`kill_on_drop`) and
        // releases the port (`PortGuard`). No warm model has been touched
        // yet — eviction is deferred until the new model is healthy.
        let (load_cancel_tx, load_cancel_rx) = watch::channel(false);
        struct CancelForwarderGuard(Option<tokio::task::JoinHandle<()>>);
        impl Drop for CancelForwarderGuard {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }
        let _cancel_forwarder = CancelForwarderGuard(keep_warm_cancel.clone().map(|mut rx| {
            let tx = load_cancel_tx.clone();
            if *rx.borrow() {
                let _ = tx.send(true);
            }
            tokio::spawn(async move {
                if rx.wait_for(|cancelled| *cancelled).await.is_ok() {
                    let _ = tx.send(true);
                }
            })
        }));
        struct ActiveLoadCancelGuard<'a> {
            slot: &'a std::sync::Mutex<Option<(String, watch::Sender<bool>)>>,
        }
        impl Drop for ActiveLoadCancelGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.slot.lock() {
                    *guard = None;
                }
            }
        }
        if let Ok(mut guard) = self.inner.active_load_cancel.lock() {
            *guard = Some((model_id.to_string(), load_cancel_tx));
        }
        let _active_load_guard = ActiveLoadCancelGuard {
            slot: &self.inner.active_load_cancel,
        };

        let port_guard = self.allocate_port()?;
        let port = port_guard.port();
        let api_key = LlamaApiKey::generate()?;
        // Enrolled-peer offload: this spawn's own loopback proxies, owned (like
        // the port) by whoever owns the child, so a lost tunnel retires only
        // the model that used it.
        // A slice plan binds only its own helpers, in plan order, and needs
        // every layer on a GPU device (full offload) for its split to hold.
        let mut spawn_config = self.inner.config.clone();
        let mut load_report = None;
        let rpc_peer_proxies = match &spawn_plan {
            // Under slice planning, anything not loaded from a plan (the
            // embedding instances) stays on this device.
            SpawnPlan::Unmanaged if managed => {
                spawn_config.rpc_servers.clear();
                spawn_config.tensor_split = None;
                None
            }
            SpawnPlan::Ready(plan) => {
                spawn_config.tensor_split = plan.launch_tensor_split();
                spawn_config.rpc_servers.clear();
                if let Some(quorum) = &self.inner.config.cluster_quorum {
                    quorum.report_loading(model_id, plan.fingerprint());
                    load_report = Some(QuorumLoadReport {
                        quorum: quorum.clone(),
                        model_cid: model_id.to_string(),
                        fingerprint: plan.fingerprint(),
                    });
                }
                if plan.uses_helpers() {
                    spawn_config.default_n_gpu_layers = i32::MAX;
                    let offload = self.inner.config.rpc_peer_offload.as_ref().ok_or_else(|| {
                        WorkerError::Other(
                            "slice plan needs trusted-circle helpers, but none are configured"
                                .to_string(),
                        )
                    })?;
                    let hydrated_hashes =
                        if let Some(hydration_ctx) = self.inner.config.slice_hydration.as_ref() {
                            hydrate_plan_helpers(
                                hydration_ctx,
                                &self.inner.identity,
                                offload,
                                &model_path,
                                model_id,
                                plan,
                                load_cancel_rx.clone(),
                            )
                            .await?
                        } else {
                            std::collections::HashMap::new()
                        };
                    if *load_cancel_rx.borrow() {
                        return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
                    }
                    Some(
                        offload
                            .bind_subset_with_hydration(
                                self.rpc_gate(),
                                &plan.helpers,
                                hydrated_hashes,
                            )
                            .await
                            .map_err(|error| {
                                WorkerError::Other(format!(
                                    "bind trusted-circle RPC peer proxies: {error}"
                                ))
                            })?,
                    )
                } else {
                    None
                }
            }
            SpawnPlan::Unmanaged | SpawnPlan::NotReady(_) => {
                match &self.inner.config.rpc_peer_offload {
                    Some(offload) => {
                        Some(offload.bind(self.rpc_gate()).await.map_err(|error| {
                            WorkerError::Other(format!(
                                "bind trusted-circle RPC peer proxies: {error}"
                            ))
                        })?)
                    }
                    None => None,
                }
            }
        };
        let mut rpc_endpoints = spawn_config.rpc_servers.clone();
        if let Some(proxies) = &rpc_peer_proxies {
            rpc_endpoints.extend(proxies.rpc_endpoints());
        }
        // Recheck the final launch parameters before starting a subprocess.
        // A public job must never send activations to a helper, even if a
        // future placement path adds RPC endpoints without marking its plan.
        if local_only && !rpc_endpoints.is_empty() {
            return Err(local_only_offload_refused(model_id));
        }
        // Tells the quorum which helpers' own tunnels failed (only those are
        // excluded) and which are in use elsewhere (they only stop counting);
        // with nobody to blame the plan backs off briefly instead.
        let report_attach_failure = |proxies: Option<&rpc_peers::RpcPeerProxySet>| {
            if let (SpawnPlan::Ready(plan), Some(quorum)) =
                (&spawn_plan, &self.inner.config.cluster_quorum)
            {
                let failed = proxies
                    .map(rpc_peers::RpcPeerProxySet::attach_failed_peers)
                    .unwrap_or_default();
                let in_use = proxies
                    .map(rpc_peers::RpcPeerProxySet::in_use_peers)
                    .unwrap_or_default();
                quorum.report_load_failed(model_id, plan.fingerprint(), &failed, &in_use);
            }
        };
        let plan_still_active = || match (&spawn_plan, &self.inner.config.cluster_quorum) {
            (SpawnPlan::Ready(plan), Some(quorum)) => matches!(
                quorum.spawn_plan(model_id),
                SpawnPlan::Ready(current) if current.fingerprint() == plan.fingerprint()
            ),
            _ => true,
        };
        // Subscribe *before* spawning so even an immediate RPC dial refusal is
        // observed by `wait_for_health` and aborts startup before llama-server
        // shifts `--tensor-split` onto surviving helpers.
        let attach_failures = rpc_peer_proxies
            .as_ref()
            .map(rpc_peers::RpcPeerProxySet::attach_failures);
        let mut child = llama_server_command(
            &spawn_config.server_binary_path,
            &model_path,
            port,
            &api_key,
            spawn_config.default_n_gpu_layers,
            spawn_config.default_context_size,
            &spawn_config.extra_env,
            embeddings,
            &rpc_endpoints,
            spawn_config.tensor_split.as_deref(),
            spawn_config.kv_cache_q8,
        )
        .and_then(spawn_llama_child)
        .map_err(|e| WorkerError::Other(format!("spawn llama-server: {e}")))?;
        // Drain stdout/stderr immediately so a verbose cold load cannot fill
        // the OS pipe buffer and deadlock before `/health` goes 200.
        child.drain_pipes();

        // Wait for /health to go 200 before declaring the model loaded.
        if let Err(err) = wait_for_health(
            &self.inner.client,
            port,
            self.inner.config.model_load_timeout,
            &mut child,
            attach_failures,
            Some(load_cancel_rx),
        )
        .await
        {
            let _ = child.kill().await;
            if let Some(offload) = self.inner.config.rpc_peer_offload.as_ref() {
                offload.traffic_tracker().clear_all_hydration();
            }
            return match err {
                HealthWaitError::Cancelled => {
                    tracing::info!(model = %model_id, "cold model load cancelled by operator");
                    Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()))
                }
                HealthWaitError::RpcPeerAttachFailed => {
                    tracing::warn!(
                        model = %model_id,
                        "trusted-circle RPC peer failed to attach during llama-server startup; aborting load early"
                    );
                    report_attach_failure(rpc_peer_proxies.as_ref());
                    Err(rpc_peers_not_attached(rpc_peer_proxies.as_ref()))
                }
                HealthWaitError::Failed(e) => Err(WorkerError::Other(format!(
                    "llama-server health check: {e}"
                ))),
            };
        }
        if let Some(offload) = self.inner.config.rpc_peer_offload.as_ref() {
            offload.traffic_tracker().clear_all_hydration();
        }
        let healthy_since = SystemTime::now();

        // An RPC cold load can take minutes; if the operator withdrew the
        // trusted-circle opt-in meanwhile, refuse admission (kill & reap
        // `child` before `port_guard` drops).
        if !rpc_endpoints.is_empty() && !self.rpc_offload_permitted() {
            let _ = child.kill().await;
            return Err(rpc_offload_refused());
        }
        let unattached = unattached_rpc_peers(rpc_peer_proxies.as_ref());
        if !unattached.is_empty() {
            tracing::warn!(
                model = %model_id,
                peers = ?unattached,
                "llama-server passed /health without attaching every trusted-circle RPC peer; refusing the load"
            );
            report_attach_failure(rpc_peer_proxies.as_ref());
            let _ = child.kill().await;
            return Err(rpc_peers_not_attached(rpc_peer_proxies.as_ref()));
        }
        // Re-validated under the load lock before anything is published: a
        // plan replaced during a long cold load must not start serving.
        if !plan_still_active() {
            let _ = child.kill().await;
            return Err(slice_plan_changed_while_loading());
        }
        if let Some(cancel) = &keep_warm_cancel {
            let others = self
                .inner
                .loaded_models
                .iter()
                .filter(|entry| entry.key() != &load_key)
                .count();
            let rpc_conflict = offloads
                && wanted_plan.is_some()
                && self.inner.loaded_models.iter().any(|entry| {
                    entry.key() != &load_key
                        && entry.value().uses_rpc_offload
                        && entry.value().plan_fingerprint.is_some()
                });
            if *cancel.borrow()
                || rpc_conflict
                || others >= self.inner.config.max_loaded_models.max(1)
            {
                let _ = child.kill().await;
                return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
            }
        }

        // Admission is committed: the replacement is spawned and healthy.
        // Only now enforce the resident-model cap (SEC-07) by evicting the
        // least-recently-used *other* model, so a failed or cancelled cold
        // load can never cost a healthy warm model. The incoming candidate is
        // the composite key so a chat instance of the same model isn't
        // mistaken for "already the incoming one".
        self.evict_lru_if_at_cap(&load_key).await;

        let failed = Arc::new(Notify::new());
        let failed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (kill_tx, kill_rx) = watch::channel(false);
        let (stopped_tx, stopped_rx) = watch::channel(false);
        let residency = Arc::new(Residency::healthy(
            model_id,
            embeddings,
            !rpc_endpoints.is_empty(),
            healthy_since,
        ));

        // The map entry is keyed by the composite `load_key`, but the
        // `model_id` carried into telemetry stays the bare alias so logs
        // read naturally. The supervisor re-spawns with the same
        // `embeddings` flag so a crashed embedding instance comes back as an
        // embedding instance, and with the same API key so in-flight handles
        // stay valid across a restart.
        let rpc_attachment_probe = rpc_peer_proxies
            .as_ref()
            .map(rpc_peers::RpcPeerProxySet::attachment_probe);
        let supervisor_input = SupervisorInput {
            model_id: model_id.to_string(),
            port_guard,
            api_key: api_key.clone(),
            failed: failed.clone(),
            failed_flag: failed_flag.clone(),
            kill: kill_rx,
            stopped: stopped_tx,
            client: self.inner.client.clone(),
            config: spawn_config,
            model_path,
            embeddings,
            rpc_endpoints,
            rpc_peer_proxies,
            residency: residency.clone(),
            quorum: match &spawn_plan {
                SpawnPlan::Ready(_) => self.inner.config.cluster_quorum.clone(),
                SpawnPlan::Unmanaged | SpawnPlan::NotReady(_) => None,
            },
        };

        // The supervisor task owns the child and its port for the model's
        // lifetime (including respawned children); `LoadedModel` keeps only
        // the kill switch.
        let supervisor = tokio::spawn(run_supervisor(supervisor_input, child));

        let loaded = Arc::new(LoadedModel {
            port,
            api_key,
            last_used: Mutex::new(Instant::now()),
            failed,
            failed_flag,
            kill: kill_tx,
            stopped: stopped_rx,
            supervisor,
            residency,
            plan_fingerprint: wanted_plan,
            instance: self
                .inner
                .next_instance
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            uses_rpc_offload: offloads,
            rpc_attachment_probe,
        });
        drop(load_report);
        // `load_gate` makes this insert a single-flight commit. Keep the
        // replacement guard as defense in depth if the synchronization model
        // changes later.
        if let Some(prev) = self
            .inner
            .loaded_models
            .insert(load_key.clone(), loaded.clone())
        {
            if prev.port != port {
                prev.shutdown();
            }
        }
        // A plan change that raced the insert (the plan watcher may have
        // looked before this instance existed) retires it right away.
        if !plan_still_active() {
            retire_instance(&self.inner, &load_key, loaded.instance);
            return Err(slice_plan_changed_while_loading());
        }
        Ok(loaded)
    }

    /// Wait (bounded per instance) for every retired instance's child to
    /// stop, releasing its memory and port.
    async fn await_retired_teardown(&self) {
        let retiring = std::mem::take(
            &mut *self
                .inner
                .retiring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for model in retiring {
            if !model.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
                tracing::warn!(
                    model = %model.residency.model_id,
                    "a retired llama-server did not stop in time; loading anyway"
                );
            }
        }
    }

    /// SEC-07: reserve a port not currently bound by a live child. Scans
    /// the configured range for the first free slot and reserves it behind
    /// a [`PortGuard`]. When every port in the range is in use, returns
    /// [`WorkerError::Capacity`] rather than wrapping onto a live port (the
    /// old `fetch_add % span` behaviour, which silently collided and churned
    /// spawn/fail).
    fn allocate_port(&self) -> Result<PortGuard, WorkerError> {
        let range = self.inner.config.server_port_range.clone();
        let mut in_use = self
            .inner
            .ports_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for port in range.clone() {
            if in_use.contains(&port) {
                continue;
            }
            // Prove that the OS currently considers the loopback address
            // bindable, not merely that this process has not recorded it.
            // llama-server cannot inherit this listener, so a narrow
            // close-to-child-bind race remains; child liveness checks around
            // `/health` below prevent a normally failing child from accepting
            // an unrelated listener as healthy, and the per-spawn API key
            // means an impostor cannot answer authenticated requests.
            if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                in_use.insert(port);
                return Ok(PortGuard {
                    port,
                    pool: Arc::clone(&self.inner.ports_in_use),
                });
            }
        }
        tracing::warn!(
            range_start = range.start,
            range_end = range.end,
            "llama-server port range exhausted; refusing load"
        );
        Err(WorkerError::Capacity)
    }

    /// SEC-07: if the worker is already at `max_loaded_models`, evict the
    /// least-recently-used model (by `last_used`) to make room for a new
    /// one, taking unpinned models before pinned keep-warm ones. The model
    /// currently being (re)loaded — `incoming` — is never a candidate. The
    /// evicted model's subprocess is killed and reaped via
    /// [`LoadedModel::shutdown`], which also releases its port.
    async fn evict_lru_if_at_cap(&self, incoming: &str) {
        let cap = self.inner.config.max_loaded_models.max(1);
        // Evict in a loop in case we're over cap (e.g. cap was lowered or
        // a prior failure left an extra entry). Bounded by the map size.
        loop {
            if self.inner.loaded_models.len() < cap {
                return;
            }
            // Find the LRU victim. `last_used` is a `Mutex<Instant>`; read
            // each under its lock. We hold no DashMap shard lock across the
            // await by collecting candidates first.
            let mut victim: Option<(String, (bool, Instant))> = None;
            let candidates: Vec<(String, Arc<LoadedModel>)> = self
                .inner
                .loaded_models
                .iter()
                .filter(|e| e.key() != incoming)
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect();
            for (id, model) in &candidates {
                // Unpinned (`false`) sorts first, then least recently used.
                let rank = (
                    keep_warm::is_keep_warm(&self.inner, id),
                    *model.last_used.lock().await,
                );
                match &victim {
                    Some((_, best)) if *best <= rank => {}
                    _ => victim = Some((id.clone(), rank)),
                }
            }
            let Some((victim_id, _)) = victim else {
                // Nothing evictable (only the incoming model present, or
                // map empty under a racing remove). Let the load proceed;
                // worst case we momentarily exceed cap by one.
                return;
            };
            if let Some((_, model)) = self.inner.loaded_models.remove(&victim_id) {
                tracing::info!(model = %victim_id, "evicting LRU model to honour max_loaded_models");
                model.shutdown();
                // Wait for the reap so the victim's memory and port are
                // actually free before the next cold load can count on them.
                if !model.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
                    tracing::warn!(
                        model = %victim_id,
                        "evicted llama-server supervisor did not stop in time"
                    );
                }
            }
            // Re-check the cap; another concurrent loader may have changed
            // the map. The loop terminates because each iteration either
            // returns or removes one entry.
        }
    }

    /// Unload warm generation models other than `keep_model_id` that currently
    /// have no active requests (`Arc::strong_count == 1`). Reaping their
    /// subprocesses closes loopback `--rpc` proxies and immediately releases
    /// GPU memory on this machine and any trusted-circle cluster helpers.
    /// Pinned keep-warm models stay: the keep-warm watcher would otherwise
    /// load them straight back.
    pub async fn unload_idle_other_models(&self, keep_model_id: Option<&str>) -> usize {
        let _load_guard = self.inner.load_gate.lock().await;
        let candidates: Vec<(String, u64)> = self
            .inner
            .loaded_models
            .iter()
            .filter(|entry| {
                let key = entry.key();
                // Leave embedding instances and the requested target untouched.
                if key.contains('\u{0}') {
                    return false;
                }
                if keep_model_id.is_some_and(|keep| keep == key) {
                    return false;
                }
                !keep_warm::is_keep_warm(&self.inner, key) && Arc::strong_count(entry.value()) == 1
            })
            .map(|entry| (entry.key().clone(), entry.value().instance))
            .collect();
        let mut unloaded = 0usize;
        for (key, instance) in candidates {
            let Some((_, model)) = self.inner.loaded_models.remove_if(&key, |_, model| {
                model.instance == instance && Arc::strong_count(model) == 1
            }) else {
                continue;
            };
            tracing::info!(
                model = %key,
                "unloading idle llama-server model for explicit model switch"
            );
            model.shutdown();
            if !model.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
                tracing::warn!(
                    model = %key,
                    "switched-out llama-server supervisor did not stop in time"
                );
            }
            unloaded += 1;
        }
        unloaded
    }

    /// Release every resident model, including embedding workers, before
    /// transferring the exclusive GPU lease to a different workload.
    /// A failed supervisor stop must leave the entry visible and fail closed.
    pub async fn unload_for_image(&self) -> Result<(), WorkerError> {
        let _load_guard = self.inner.load_gate.lock().await;
        if self
            .inner
            .loaded_models
            .iter()
            .any(|entry| Arc::strong_count(entry.value()) != 1)
        {
            return Err(WorkerError::Capacity);
        }
        let candidates: Vec<_> = self
            .inner
            .loaded_models
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (key, model) in candidates {
            model.shutdown();
            if !model.wait_stopped(SUPERVISOR_STOP_TIMEOUT).await {
                return Err(WorkerError::Other(
                    "text model has not released its GPU allocation".into(),
                ));
            }
            self.inner
                .loaded_models
                .remove_if(&key, |_, current| current.instance == model.instance);
        }
        Ok(())
    }

    /// Pre-warm a local generation model on demand (for example when switching
    /// models in the desktop chat picker). Validates that the target model is
    /// available and permitted before unloading other idle models so a failed
    /// or refused switch never evicts a healthy warm model.
    pub async fn activate_model(
        &self,
        model_id: &str,
        local_only: bool,
        unload_others: bool,
    ) -> Result<(), WorkerError> {
        self.require_rpc_offload_allowed()?;
        if let Err(detail) = resolve_model_path(&self.inner.config.model_dir, model_id) {
            tracing::warn!(
                model = %model_id,
                reason = %detail,
                "model activation path resolution rejected"
            );
            return Err(WorkerError::ArtifactUnavailable("model unavailable".into()));
        }
        if let Some(quorum) = &self.inner.config.cluster_quorum {
            match quorum.spawn_plan(model_id) {
                SpawnPlan::Ready(plan) => {
                    if local_only && plan.uses_helpers() {
                        return Err(local_only_offload_refused(model_id));
                    }
                }
                SpawnPlan::NotReady(reason) => return Err(WorkerError::Other(reason)),
                SpawnPlan::Unmanaged => {}
            }
        } else if local_only && self.uses_rpc_layer_offload() {
            return Err(local_only_offload_refused(model_id));
        }

        if unload_others {
            self.unload_idle_other_models(Some(model_id)).await;
        }
        let model = self.ensure_loaded(model_id, false, local_only).await?;
        require_local_instance(&model, local_only)?;
        Ok(())
    }

    /// Background keep-warm hydration: never displaces loaded models, never
    /// retires conflicting RPC models, and aborts immediately when `cancel_rx`
    /// flips to `true` (unpin, pause, opt-out, or foreground GPU demand).
    pub(crate) async fn activate_model_keep_warm(
        &self,
        model_id: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<(), WorkerError> {
        if *cancel_rx.borrow() {
            return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
        }
        self.require_rpc_offload_allowed()?;
        if let Err(detail) = resolve_model_path(&self.inner.config.model_dir, model_id) {
            tracing::warn!(
                model = %model_id,
                reason = %detail,
                "keep-warm model path resolution rejected"
            );
            return Err(WorkerError::ArtifactUnavailable("model unavailable".into()));
        }
        if let Some(quorum) = &self.inner.config.cluster_quorum {
            if let SpawnPlan::NotReady(reason) = quorum.spawn_plan(model_id) {
                return Err(WorkerError::Other(reason));
            }
        }
        let _ = self
            .ensure_loaded_inner(model_id, false, false, Some(cancel_rx))
            .await?;
        Ok(())
    }

    /// Cancel any in-flight cold model load (helper hydration or `llama-server`
    /// startup). Returns the cancelled model ID if a load was in flight.
    pub fn cancel_current_load(&self) -> Option<String> {
        let guard = self.inner.active_load_cancel.lock().ok()?;
        let (model_id, tx) = guard.as_ref()?;
        let _ = tx.send(true);
        Some(model_id.clone())
    }

    /// The model ID currently cold-loading, if any.
    pub fn loading_model_id(&self) -> Option<String> {
        let guard = self.inner.active_load_cancel.lock().ok()?;
        guard.as_ref().map(|(id, _)| id.clone())
    }
}

/// How long a helper may go without receiving anything before the load stops
/// waiting for it. A transfer that keeps moving is never cut off.
const HYDRATION_STALL_TIMEOUT: Duration = Duration::from_secs(180);

/// Coordinator-side helper slice hydration before launching `llama-server`.
/// Returns per-helper confirmed hydrated SHA-256 sets for `/phase/shard-rpc/2.0.0`.
async fn hydrate_plan_helpers(
    ctx: &SliceHydrationContext,
    identity: &NodeIdentity,
    offload: &rpc_peers::RpcPeerOffload,
    model_path: &Path,
    model_cid_hex: &str,
    plan: &crate::cluster::quorum::ActiveSlicePlan,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<
    std::collections::HashMap<phase_net::PeerId, Arc<std::collections::HashSet<[u8; 32]>>>,
    WorkerError,
> {
    let mut hydrated_map = std::collections::HashMap::new();
    let remote_assignments: Vec<crate::shard_plan::DeviceSliceAssignment> = plan
        .plan
        .assignments
        .iter()
        .filter(|a| a.peer_id.is_some() && a.layer_count > 0)
        .cloned()
        .collect();
    if remote_assignments.is_empty() {
        return Ok(hydrated_map);
    }

    let path_owned = model_path.to_path_buf();
    let cid_owned = model_cid_hex.to_ascii_lowercase();
    let cache_dir_owned = ctx.cache_dir.clone();
    let index = match tokio::select! {
        _ = cancel_rx.wait_for(|c| *c) => {
            return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
        }
        res = tokio::task::spawn_blocking(move || {
            crate::shard_plan::build_or_load_tensor_index(
                &path_owned,
                &cid_owned,
                Some(&cache_dir_owned),
            )
        }) => res,
    } {
        Ok(Ok(idx)) => Arc::new(idx),
        Ok(Err(err)) => {
            tracing::warn!(model = %model_cid_hex, error = %err, "slice tensor index build failed; proceeding without pre-hydration");
            return Ok(hydrated_map);
        }
        Err(join_err) => {
            tracing::warn!(model = %model_cid_hex, error = %join_err, "slice tensor index task failed");
            return Ok(hydrated_map);
        }
    };

    let discovery = offload.discovery();
    // Helpers on this network fetch their slices from here. An internet source
    // is looked up, which itself contacts the model host, only for the rest.
    let local_peers: std::collections::HashSet<phase_net::PeerId> =
        match tokio::time::timeout(Duration::from_secs(5), discovery.reachability_snapshot()).await
        {
            Ok(Ok(snapshot)) => snapshot.local_network_peers.into_iter().collect(),
            _ => std::collections::HashSet::new(),
        };
    let all_local = remote_assignments.iter().all(|assignment| {
        assignment
            .peer_id
            .as_deref()
            .and_then(|peer| peer.parse().ok())
            .is_some_and(|peer| local_peers.contains(&peer))
    });
    let internet_source = if all_local {
        None
    } else {
        resolve_model_hydration_source_url(ctx, model_cid_hex).await
    };
    let model_cid_bytes: Option<[u8; 32]> = hex::decode(model_cid_hex)
        .ok()
        .and_then(|bytes| bytes.try_into().ok());
    let coord_peer_str = discovery.local_peer_id().to_string();
    let tracker = offload.traffic_tracker();
    let now_ms = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);

    let mut tasks = tokio::task::JoinSet::new();
    for assignment in remote_assignments {
        let Some(peer_str) = assignment.peer_id.clone() else {
            continue;
        };
        let Ok(peer) = peer_str.parse::<phase_net::PeerId>() else {
            continue;
        };
        let nearby = local_peers.contains(&peer);
        let manifest = match crate::shard_plan::build_slice_hydration_manifest(
            &index,
            &coord_peer_str,
            &peer_str,
            assignment.layer_start,
            assignment.layer_end,
            internet_source.clone().filter(|_| !nearby),
            now_ms,
        ) {
            Ok(m) => m,
            Err(err) => {
                tracing::debug!(%peer, error = %err, "skipping hydration manifest for helper");
                continue;
            }
        };
        // Only over this network: these transfers have no size limit.
        let share = model_cid_bytes.filter(|_| nearby).map(|model| {
            let offload = offload.clone();
            let node_config = ctx.node_config.clone();
            offload.clone().share_slices(
                peer,
                model,
                model_path.to_path_buf(),
                &manifest.tensors,
                move || offload.peer_is_enrolled(&peer) && node_config.snapshot().cluster_enabled,
            )
        });
        let discovery = discovery.clone();
        let tracker = tracker.clone();
        let mut peer_cancel = cancel_rx.clone();
        let offload = offload.clone();
        let identity = identity.clone();
        let ctx = ctx.clone();
        tasks.spawn(async move {
            let _share = share;
            if !offload.peer_is_enrolled(&peer) {
                return (peer, None);
            }
            let mut status = hydrate_helper(
                &discovery,
                &tracker,
                &identity,
                peer,
                manifest.clone(),
                &mut peer_cancel,
            )
            .await;
            // A helper that cannot fetch from here downloads its slices instead.
            let cannot_fetch = status
                .as_ref()
                .is_some_and(|s| s.error.as_deref() == Some(crate::shard_worker::NO_SLICE_SOURCE));
            if nearby && cannot_fetch {
                let source =
                    resolve_model_hydration_source_url(&ctx, &manifest.model_cid_hex).await;
                if source.is_some() {
                    let download = crate::shard_plan::SliceHydrationManifest {
                        source_url: source,
                        ..manifest
                    };
                    status = hydrate_helper(
                        &discovery,
                        &tracker,
                        &identity,
                        peer,
                        download,
                        &mut peer_cancel,
                    )
                    .await
                    .or(status);
                }
            }
            let Some(status) = status else {
                return (peer, None);
            };
            (peer, Some(Arc::new(ready_digests(&status))))
        });
    }

    while let Some(res) = tokio::select! {
        _ = cancel_rx.wait_for(|c| *c) => {
            tasks.abort_all();
            tracker.clear_all_hydration();
            return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
        }
        next = tasks.join_next() => next,
    } {
        if let Ok((peer, Some(digests))) = res {
            if !digests.is_empty() {
                hydrated_map.insert(peer, digests);
            }
        }
    }

    // The last helper may have finished long after the first. Ask each once more
    // what it still has: that also makes it keep the slices until its tunnel
    // opens. Without an answer, the tunnel sends everything.
    let still_ready = futures_util::future::join_all(hydrated_map.keys().map(|peer| async {
        let status = poll_hydration(&discovery, *peer, model_cid_hex).await;
        (*peer, status.map(|status| ready_digests(&status)))
    }));
    let still_ready = tokio::select! {
        _ = cancel_rx.wait_for(|c| *c) => {
            tracker.clear_all_hydration();
            return Err(WorkerError::Other(MODEL_LOAD_CANCELLED_MSG.to_string()));
        }
        still_ready = still_ready => still_ready,
    };
    Ok(still_ready
        .into_iter()
        .filter_map(|(peer, digests)| {
            let digests = digests.filter(|digests| !digests.is_empty())?;
            Some((peer, Arc::new(digests)))
        })
        .collect())
}

/// The slices a helper says it can replay.
fn ready_digests(
    status: &crate::shard_worker::ShardHydrateControlResponse,
) -> std::collections::HashSet<[u8; 32]> {
    status
        .ready_sha256s
        .iter()
        .filter_map(|digest| hex::decode(digest).ok()?.try_into().ok())
        .collect()
}

async fn poll_hydration(
    discovery: &phase_net::Discovery,
    peer: phase_net::PeerId,
    model_cid_hex: &str,
) -> Option<crate::shard_worker::ShardHydrateControlResponse> {
    let request = crate::shard_worker::ShardHydrateControlRequest::Poll {
        model_cid_hex: model_cid_hex.to_ascii_lowercase(),
    };
    let request = serde_json::to_vec(&request).ok()?;
    match discovery.request_shard_hydrate(peer, request).await {
        Ok(phase_net::ShardHydrateReply::Ok(bytes)) => serde_json::from_slice(&bytes).ok(),
        _ => None,
    }
}

/// Ask one helper to prepare the slices in `manifest`, and wait until it is done
/// or stops making progress. `None` when it has nothing ready to use.
async fn hydrate_helper(
    discovery: &phase_net::Discovery,
    tracker: &rpc_peers::RpcTrafficTracker,
    identity: &NodeIdentity,
    peer: phase_net::PeerId,
    manifest: crate::shard_plan::SliceHydrationManifest,
    cancel: &mut watch::Receiver<bool>,
) -> Option<crate::shard_worker::ShardHydrateControlResponse> {
    let cid = manifest.model_cid_hex.to_ascii_lowercase();
    let signed = match crate::shard_plan::sign_slice_hydration_manifest(identity, manifest) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(%peer, error = %err, "failed to sign slice hydration manifest");
            return None;
        }
    };
    let start_req = crate::shard_worker::ShardHydrateControlRequest::Start {
        signed_manifest: signed,
    };
    let Ok(start_bytes) = serde_json::to_vec(&start_req) else {
        return None;
    };
    let reply = tokio::select! {
        () = async { let _ = cancel.wait_for(|c| *c).await; } => return None,
        res = discovery.request_shard_hydrate(peer, start_bytes) => res,
    };
    let mut status = match reply {
        Ok(phase_net::ShardHydrateReply::Ok(bytes)) => {
            match serde_json::from_slice::<crate::shard_worker::ShardHydrateControlResponse>(&bytes)
            {
                Ok(s) => s,
                Err(_) => return None,
            }
        }
        Ok(phase_net::ShardHydrateReply::Refused(reason)) => {
            tracing::debug!(%peer, %reason, "helper refused slice hydration");
            return None;
        }
        Err(err) => {
            tracing::debug!(%peer, error = %err, "helper does not support /phase/shard-hydrate/1.0.0; using raw RPC");
            return None;
        }
    };
    tracker.set_hydration(
        peer,
        Some(rpc_peers::HelperHydrationSnapshot {
            state: status.state.clone(),
            ready_tensors: status.ready_tensors,
            total_tensors: status.total_tensors,
            ready_bytes: status.ready_bytes,
            total_bytes: status.total_bytes,
            bytes_per_sec: status.bytes_per_sec,
            error: status.error.clone(),
        }),
    );
    let progress = |status: &crate::shard_worker::ShardHydrateControlResponse| {
        (status.ready_bytes, status.received_bytes)
    };
    let mut last_progress = (progress(&status), Instant::now());
    while status.state == "hydrating" {
        let cancelled = tokio::select! {
            () = async { let _ = cancel.wait_for(|c| *c).await; } => true,
            () = tokio::time::sleep(Duration::from_millis(400)) => false,
        };
        if progress(&status) != last_progress.0 {
            last_progress = (progress(&status), Instant::now());
        }
        let stalled = last_progress.1.elapsed() >= HYDRATION_STALL_TIMEOUT;
        if cancelled || stalled {
            let cancel_req = crate::shard_worker::ShardHydrateControlRequest::Cancel {
                model_cid_hex: cid.clone(),
            };
            if let Ok(bytes) = serde_json::to_vec(&cancel_req) {
                let _ = discovery.request_shard_hydrate(peer, bytes).await;
            }
            if stalled && !cancelled {
                // Keep what arrived; the RPC tunnel sends the rest.
                tracing::warn!(%peer, "helper slice hydration stopped making progress");
                break;
            }
            tracker.set_hydration(peer, None);
            return None;
        }
        let Some(next) = poll_hydration(discovery, peer, &cid).await else {
            break;
        };
        status = next;
        tracker.set_hydration(
            peer,
            Some(rpc_peers::HelperHydrationSnapshot {
                state: status.state.clone(),
                ready_tensors: status.ready_tensors,
                total_tensors: status.total_tensors,
                ready_bytes: status.ready_bytes,
                total_bytes: status.total_bytes,
                bytes_per_sec: status.bytes_per_sec,
                error: status.error.clone(),
            }),
        );
    }
    tracing::info!(
        %peer,
        state = %status.state,
        ready_tensors = status.ready_tensors,
        total_tensors = status.total_tensors,
        ready_mb = status.ready_bytes / (1024 * 1024),
        "helper slice hydration phase finished"
    );
    Some(status)
}

async fn resolve_model_hydration_source_url(
    ctx: &SliceHydrationContext,
    model_cid_hex: &str,
) -> Option<String> {
    let cid = model_cid_hex.to_ascii_lowercase();
    let cached_path = ctx
        .cache_dir
        .join("model-sources")
        .join(format!("{cid}.json"));
    if let Ok(raw) = std::fs::read(&cached_path) {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) {
            if let Some(url) = val.get("source_url").and_then(|v| v.as_str()) {
                if crate::shard_plan::validate_trusted_hydration_url(url).is_ok() {
                    return Some(url.to_string());
                }
            }
        }
    }
    if ctx.tor_mode {
        return None;
    }
    // Check approved_model_sources for an LM Studio path (`.../<org>/<repo>/<file>.gguf`)
    // and confirm via Hugging Face HEAD `x-linked-etag` == `model_cid` before trusting it!
    let cfg = ctx.node_config.snapshot();
    for src in &cfg.approved_model_sources {
        let p = Path::new(&src.path);
        let Some(file_name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(repo) = p
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
        else {
            continue;
        };
        let Some(org) = p
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
        else {
            continue;
        };
        if !file_name.ends_with(".gguf") || org.is_empty() || repo.is_empty() || org.contains('.') {
            continue;
        }
        let candidate = format!("https://huggingface.co/{org}/{repo}/resolve/main/{file_name}");
        if crate::shard_plan::validate_trusted_hydration_url(&candidate).is_err() {
            continue;
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(6))
            .build()
            .ok()?;
        if let Ok(resp) = client.head(&candidate).send().await {
            let etag = resp
                .headers()
                .get("x-linked-etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim_matches('"').to_ascii_lowercase());
            if etag.as_deref() == Some(cid.as_str()) {
                let commit = resp
                    .headers()
                    .get("x-repo-commit")
                    .and_then(|v| v.to_str().ok())
                    .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()));
                let pinned = match commit {
                    Some(sha) => {
                        format!("https://huggingface.co/{org}/{repo}/resolve/{sha}/{file_name}")
                    }
                    None => candidate,
                };
                record_verified_model_source_url(&ctx.cache_dir, &cid, &pinned);
                return Some(pinned);
            }
        }
    }
    None
}

impl Worker for LlamaCppWorker {
    fn supported_kinds(&self) -> &[JobSpecKind] {
        &[JobSpecKind::Inference, JobSpecKind::Embedding]
    }

    async fn execute(
        &self,
        job: SignedManifest<JobSpec>,
    ) -> Result<(JobHandle, JobStream), WorkerError> {
        let public_pool = crate::router::public_pool_dispatch();
        if public_pool && !crate::router::is_public_text_job(&job.payload) {
            return Err(WorkerError::BadManifest(
                "public pool supports whole-model text inference only".into(),
            ));
        }
        let manifest_hash = job
            .manifest_hash()
            .map_err(|e| WorkerError::BadManifest(e.to_string()))?;
        let job_id = JobId(manifest_hash);

        match &job.payload {
            JobSpec::Inference(spec) => {
                let inference = spec.clone();

                let uses_images = inference
                    .messages
                    .iter()
                    .any(|message| !message.images.is_empty());
                if uses_images {
                    let resolved =
                        resolve_model_path(&self.inner.config.model_dir, &inference.model_cid)
                            .map_err(|reason| {
                                tracing::warn!(
                                    model_cid = %inference.model_cid,
                                    reason = %reason,
                                    "multimodal model path resolution failed"
                                );
                                WorkerError::BadManifest(
                                    "multimodal images require a vision-capable model with an mmproj projector"
                                        .to_string(),
                                )
                            })?;
                    if companion_mmproj_path(&resolved).is_none() {
                        return Err(WorkerError::BadManifest(
                            "multimodal images require a vision-capable model with an mmproj projector"
                                .to_string(),
                        ));
                    }
                    validate_message_images(&inference.messages).map_err(|e| {
                        WorkerError::BadManifest(format!("invalid multimodal image: {e}"))
                    })?;
                }

                // Validate and freeze the exact backend request before model
                // loading. Sampling fields cross a trust boundary here: they
                // must not overwrite server-owned fields or rely on
                // llama.cpp-specific permissive defaults. Tool-calling and
                // multimodal vision jobs take the OpenAI-compatible chat path
                // (`llama-server --jinja` + `--mmproj`); every other job stays
                // on the native template + `/completion` path unchanged.
                let uses_tools = inference.uses_tools();
                let uses_chat_completions = uses_tools || uses_images;
                let mut request = if uses_chat_completions {
                    build_chat_completions_request(&inference).map_err(|e| {
                        let label = if uses_tools {
                            "invalid tool request"
                        } else {
                            "invalid multimodal request"
                        };
                        WorkerError::BadManifest(format!("{label}: {e}"))
                    })?
                } else {
                    build_completion_request(&inference)
                        .map_err(|e| WorkerError::BadManifest(format!("invalid sampling: {e}")))?
                };
                // The hardened ingress alone may authorize virtual-cluster
                // execution. Recheck actual worker readiness here; requests
                // themselves cannot select helpers or escape local-only.
                let local_only = crate::router::local_only_dispatch();
                if public_pool && !local_only {
                    if !self
                        .inner
                        .config
                        .public_cluster_gate
                        .as_ref()
                        .is_some_and(RpcClusterGate::is_open)
                    {
                        return Err(WorkerError::Other(
                            "public cluster donation disabled".into(),
                        ));
                    }
                    if self.public_text_placement(&inference.model_cid)
                        != crate::registry::PublicTextPlacement::TrustedCluster
                    {
                        return Err(WorkerError::Other(
                            "public cluster placement unavailable".into(),
                        ));
                    }
                }
                if !public_pool {
                    self.require_rpc_offload_allowed()?;
                }

                // Load the model up front so dispatch-time errors are
                // returned through `WorkerError` rather than as a single
                // `Final::Error` event with no chunks. Once we get past
                // this point the only failure mode is in-stream. The chat
                // path always loads the non-embedding flavour.
                // Counted as in use until the response stream ends, so the
                // slice quorum never repacks it mid-stream.
                let generation = self
                    .inner
                    .config
                    .cluster_quorum
                    .as_ref()
                    .map(|quorum| quorum.begin_generation(&inference.model_cid));
                let model = if public_pool && !local_only {
                    self.ensure_public_cluster_warm(&inference.model_cid)
                        .await?
                } else {
                    self.ensure_loaded(&inference.model_cid, false, local_only)
                        .await?
                };
                require_local_instance(&model, local_only)?;
                if public_pool
                    && !local_only
                    && (!model.uses_rpc_offload
                        || !self
                            .inner
                            .config
                            .public_cluster_gate
                            .as_ref()
                            .is_some_and(RpcClusterGate::is_open)
                        || self.public_text_placement(&inference.model_cid)
                            != crate::registry::PublicTextPlacement::TrustedCluster
                        || !self
                            .inner
                            .loaded_models
                            .get(&inference.model_cid)
                            .is_some_and(|current| current.instance == model.instance))
                {
                    return Err(WorkerError::Other(
                        "public cluster placement unavailable".into(),
                    ));
                }
                if !uses_chat_completions && !inference.messages.is_empty() {
                    apply_chat_template(
                        &self.inner.client,
                        &model,
                        &inference,
                        &mut request,
                        self.inner.config.per_request_idle_timeout,
                    )
                    .await?;
                }

                let (handle, producer) = JobHandle::new(job_id);
                let identity = self.inner.identity.clone();
                let client = self.inner.client.clone();
                let first_token = if model.residency.rpc_layer_offload {
                    self.inner
                        .config
                        .first_token_timeout
                        .max(Duration::from_secs(600))
                } else {
                    self.inner.config.first_token_timeout
                };
                let timeouts = InferenceTimeouts {
                    first_token,
                    idle: self.inner.config.per_request_idle_timeout,
                };

                let stream: JobStream = if uses_chat_completions {
                    Box::pin(run_inference(
                        client,
                        model,
                        request,
                        manifest_hash,
                        producer,
                        identity,
                        timeouts,
                        ChatCompletionsDecoder::new(
                            &manifest_hash,
                            ToolCallPolicy::for_spec(&inference),
                        ),
                    ))
                } else {
                    Box::pin(run_inference(
                        client,
                        model,
                        request,
                        manifest_hash,
                        producer,
                        identity,
                        timeouts,
                        NativeCompletionDecoder::default(),
                    ))
                };
                Ok((handle, stream_holding_generation(stream, generation)))
            }
            JobSpec::Embedding(spec) => {
                let embedding = spec.clone();
                validate_embedding_spec(&embedding).map_err(WorkerError::BadManifest)?;
                self.require_rpc_offload_allowed()?;

                // Embedding loads spin up a *separate* llama-server with
                // `--embeddings`, keyed apart from any chat instance of the
                // same model (see `ensure_loaded`). Same up-front-load
                // contract as the inference path.
                let local_only = crate::router::local_only_dispatch();
                let model = self
                    .ensure_loaded(&embedding.model_cid, true, local_only)
                    .await?;
                require_local_instance(&model, local_only)?;

                let (handle, producer) = JobHandle::new(job_id);
                let identity = self.inner.identity.clone();
                let client = self.inner.client.clone();
                let request_timeout = self.inner.config.per_request_idle_timeout;

                let stream: JobStream = Box::pin(run_embedding(
                    client,
                    model,
                    embedding,
                    manifest_hash,
                    producer,
                    identity,
                    request_timeout,
                ));
                Ok((handle, stream))
            }
            other => Err(WorkerError::Unsupported { kind: other.kind() }),
        }
    }
}

fn validate_embedding_spec(spec: &EmbeddingJobSpec) -> Result<(), String> {
    if spec.input.is_empty() {
        return Err("embedding input must contain at least one non-empty entry".to_string());
    }
    if spec.input.len() > MAX_EMBEDDING_INPUTS {
        return Err(format!(
            "embedding input count {} exceeds {MAX_EMBEDDING_INPUTS}",
            spec.input.len()
        ));
    }
    let mut total_chars = 0_usize;
    for (index, entry) in spec.input.iter().enumerate() {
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
        if total_chars > MAX_EMBEDDING_TOTAL_CHARS {
            return Err(format!(
                "embedding input exceeds {MAX_EMBEDDING_TOTAL_CHARS} aggregate characters"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subprocess management
// ---------------------------------------------------------------------------

/// SEC-04: resolve a caller-supplied `model_id` into a GGUF path that is
/// **provably inside** `model_dir`, or reject it.
///
/// The `model_id` arrives from the local Ollama HTTP API (and, gated by a
/// model-loaded check, from relay peers) and is therefore untrusted. A
/// naive `model_dir.join(model_id)` lets `"../../etc/passwd"` escape the
/// directory (`Path::join` does not normalise `..`) and lets an absolute
/// id replace the base entirely — feeding arbitrary files into
/// llama.cpp's C++ GGUF parser (a memory-unsafe mmap/parse surface with
/// CVE history) and turning the existence check into a filesystem oracle.
///
/// We confine in two layers:
///
/// 1. **Reject hostile shapes outright.** Empty, NUL, any path separator
///    (`/` or `\`), a `..` component, or a leading `-` (which would also
///    let the id masquerade as a `--flag` to `llama-server` — arg
///    injection) are refused before touching the filesystem.
/// 2. **Canonicalize-and-confine.** Join `model_dir/<id>.gguf`,
///    `canonicalize()` both it and `model_dir`, and require the resolved
///    path to start with the resolved base. This closes symlink-escape
///    even for ids that pass the shape check.
///
/// On any violation returns `Err(reason)`; the caller maps every reason
/// to the same generic client-facing error (oracle closed) and logs the
/// detail server-side.
fn resolve_model_path(model_dir: &Path, model_id: &str) -> Result<PathBuf, String> {
    if model_id.is_empty()
        || model_id.contains('\0')
        || model_id.contains('/')
        || model_id.contains('\\')
        || model_id.contains("..")
        || model_id.starts_with('-')
    {
        return Err(format!("invalid model id: {model_id:?}"));
    }

    let candidate = model_dir.join(format!("{model_id}.gguf"));
    let canon = candidate
        .canonicalize()
        .map_err(|e| format!("model not found ({}): {e}", candidate.display()))?;
    let base = model_dir
        .canonicalize()
        .map_err(|e| format!("bad model_dir ({}): {e}", model_dir.display()))?;
    if !canon.starts_with(&base) {
        return Err(format!(
            "resolved path {} escapes model_dir {}",
            canon.display(),
            base.display()
        ));
    }
    Ok(canon)
}

/// Build the fully configured `llama-server` command for one spawn. Kept
/// separate from spawning so the exact argv/env contract is unit-testable.
/// Callers spawn it immediately and wait on `/health` separately.
#[allow(clippy::too_many_arguments)]
fn llama_server_command(
    binary: &Path,
    model: &Path,
    port: u16,
    api_key: &LlamaApiKey,
    n_gpu_layers: i32,
    ctx_size: usize,
    extra_env: &[(String, String)],
    embeddings: bool,
    rpc_servers: &[String],
    tensor_split: Option<&str>,
    kv_cache_q8: bool,
) -> std::io::Result<Command> {
    // SEC-04 (L8): require an absolute binary path. Resolving `llama-server`
    // via the inherited `$PATH` is a binary-hijack vector (an attacker who
    // can prepend a dir to PATH gets code execution as lucidd). The startup
    // path canonicalizes + existence-checks the configured binary; reject
    // anything relative here as defence-in-depth.
    if !binary.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "llama-server binary path must be absolute, got {}",
                binary.display()
            ),
        ));
    }

    let mut cmd = Command::new(binary);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    // SEC-04 (L8): do not leak lucidd's entire environment (which may hold
    // identity-key paths, tokens, etc.) into the subprocess, and don't let
    // an inherited PATH influence anything the child shells out to. Start
    // from an empty environment and add back only a minimal, known PATH
    // plus any explicitly-configured `extra_env`.
    cmd.env_clear();
    #[cfg(unix)]
    {
        cmd.env("PATH", "/usr/bin:/bin:/usr/local/bin");
        cmd.env("XDG_CACHE_HOME", std::env::temp_dir());
    }
    // Winsock cannot initialise without `SystemRoot`, so a fully cleared
    // environment would leave llama-server.exe unable to bind its port.
    #[cfg(windows)]
    for (key, value) in windows_child_env(
        std::env::var_os("SystemRoot"),
        std::env::var_os("TEMP"),
        std::env::var_os("TMP"),
    ) {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null());

    cmd.arg("--model").arg(model);
    cmd.arg("--host").arg("127.0.0.1");
    cmd.arg("--port").arg(port.to_string());
    cmd.arg("--ctx-size").arg(ctx_size.to_string());
    // Pin a single server slot so `llama-server` grants 100% of `--ctx-size` to
    // the active request instead of dividing context across auto-sized slots
    // (e.g. 8192 / 4 = 2048 tokens/slot).
    cmd.arg("--parallel").arg("1");
    if n_gpu_layers == i32::MAX {
        cmd.arg("--n-gpu-layers").arg("all");
    } else {
        cmd.arg("--n-gpu-layers").arg(n_gpu_layers.to_string());
    }
    // Embedding loads are a different beast: `--embeddings` turns on the
    // `/embedding` endpoint, and `--pooling mean` makes the server return
    // one fixed-width vector per input rather than per-token states. We
    // never set these on the chat path — they'd disable generation.
    if embeddings {
        cmd.arg("--embeddings");
        cmd.arg("--pooling").arg("mean");
    } else if let Some(mmproj) = companion_mmproj_path(model) {
        // Attach the verified local multimodal projector when present.
        cmd.arg("--mmproj").arg(mmproj);
    } else {
        // Never let llama-server attempt unverified auto-downloads of mmproj.
        cmd.arg("--no-mmproj-auto");
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    // Set after `extra_env` so no configured variable can replace or clear
    // the per-spawn key. Environment, not argv: argv is world-readable.
    cmd.env(LLAMA_API_KEY_ENV, api_key.as_str());
    cmd.args(LLAMA_SERVER_HARDENING_ARGS);
    // `--jinja` enables modern chat templates + tool calling.
    // Cross-tenant KV-cache isolation: one `llama-server` instance serves all
    // callers for a model. On pinned `b12651`, `--cache-reuse` and the default
    // 8 GiB `--cache-ram` prompt cache create a ~15 ms vs ~800 ms prompt-
    // confirmation timing side channel visible in `total_duration_ms`, and a
    // per-request `cache_prompt: false` alone does not prevent reuse unless
    // every request sets `cache_prompt: false` alongside `--no-cache-prompt`,
    // `--cache-ram 0`, and `--cache-reuse 0`.
    cmd.arg("--jinja");
    cmd.arg("--no-cache-prompt");
    cmd.arg("--cache-ram").arg("0");
    cmd.arg("--cache-reuse").arg("0");
    if kv_cache_q8 {
        cmd.arg("--cache-type-k").arg("q8_0");
        cmd.arg("--cache-type-v").arg("q8_0");
    }
    validate_rpc_offload_flags(rpc_servers, tensor_split)?;
    if !rpc_servers.is_empty() {
        let normalized: Vec<String> = rpc_servers.iter().map(|s| s.trim().to_string()).collect();
        cmd.arg("--rpc").arg(normalized.join(","));
        cmd.arg("--split-mode").arg("layer");
        if let Some(split) = tensor_split {
            cmd.arg("--tensor-split").arg(split.trim());
        }
        if !embeddings {
            cmd.args(RPC_NGRAM_DRAFT_ARGS);
        }
    }
    // Capture stdout/stderr so the supervisor can drain them (otherwise
    // a chatty child fills its pipe and blocks).
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Process-group isolation (`setsid` on Unix) would be nice so a
    // signal targeted at lucidd doesn't propagate willy-nilly through
    // the subprocess tree, but adding the `libc` dependency just for
    // that is overkill — `kill_on_drop(true)` plus an explicit
    // `child.kill()` in the supervisor stops it while lucidd runs, and
    // `spawn_llama_child` ties it to lucidd's own exit.
    cmd.kill_on_drop(true);
    Ok(cmd)
}

/// The minimal environment a Windows child (`llama-server.exe`,
/// `ggml-rpc-server.exe`) needs after
/// `env_clear()`: `SystemRoot`/`WINDIR` (Winsock and system DLL lookup), the
/// temp directories, and a `PATH` limited to the system directories.
/// `SystemRoot` falls back to `C:\Windows` when unset or relative.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_child_env(
    system_root: Option<std::ffi::OsString>,
    temp: Option<std::ffi::OsString>,
    tmp: Option<std::ffi::OsString>,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let root = system_root
        .map(PathBuf::from)
        .filter(|root| root.is_absolute() || root.to_string_lossy().contains(":\\"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let root_text = root.to_string_lossy().trim_end_matches('\\').to_string();
    let mut env = vec![
        ("SystemRoot", std::ffi::OsString::from(&root_text)),
        ("WINDIR", std::ffi::OsString::from(&root_text)),
        (
            "PATH",
            std::ffi::OsString::from(format!("{root_text}\\System32;{root_text}")),
        ),
    ];
    if let Some(temp) = temp {
        env.push(("TEMP", temp));
    }
    if let Some(tmp) = tmp {
        env.push(("TMP", tmp));
    }
    env
}

/// `/bin/sh` parent-death lifeline guard matching `shard_worker`'s pattern:
/// holds fd 3 open on `lucidd`'s stdin pipe so if `lucidd` dies (SIGKILL
/// included) or closes stdin during shutdown, the watcher immediately sends
/// SIGKILL to `llama-server` instead of orphaning VRAM and ports.
#[cfg(unix)]
const LLAMA_SERVER_LIFELINE_GUARD: &str = r#"exec 3<&0
server=$1
shift
"$server" "$@" </dev/null 3<&- &
child=$!
{
    while read -r _; do :; done
    kill -KILL "$child" 2>/dev/null
} <&3 &
watcher=$!
exec 3<&-
wait "$child"
status=$?
kill "$watcher" 2>/dev/null
exit "$status"
"#;

const MAX_RECENT_STDERR_LINES: usize = 16;

type StderrRing = Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

/// Owned `llama-server` child paired with what ends it when lucidd does: the
/// Unix lifeline pipe write end, or the Windows kill-on-close job.
/// Holding `lifeline` separately from `Child` is essential because Tokio's
/// `Child::wait()` drops `Child::stdin` before waiting; keeping it here keeps
/// the lifeline alive across supervision while guaranteeing immediate SIGKILL
/// of `llama-server` on drop, `kill()`, or `lucidd` SIGKILL.
struct ManagedLlamaChild {
    child: Child,
    lifeline: Option<tokio::process::ChildStdin>,
    /// Never read, only held: Windows closes the handle however lucidd ends
    /// (the desktop app force-stops it when a reply is still streaming at
    /// quit), and closing it terminates `llama-server`.
    #[cfg(windows)]
    _job: Option<crate::shard_worker::win_job::KillOnCloseJob>,
    recent_stderr: StderrRing,
}

impl ManagedLlamaChild {
    #[cfg(all(test, unix))]
    fn unmanaged(child: Child) -> Self {
        Self {
            child,
            lifeline: None,
            recent_stderr: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        }
    }

    fn drain_pipes(&mut self) {
        drain_child_pipes(&mut self.child, Arc::clone(&self.recent_stderr));
    }

    fn recent_stderr_lines(&self) -> Vec<String> {
        self.recent_stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    async fn kill(&mut self) -> std::io::Result<()> {
        let had_lifeline = self.lifeline.take().is_some();
        #[cfg(unix)]
        if had_lifeline {
            if let Ok(wait_res) =
                tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await
            {
                let _ = wait_res?;
                return Ok(());
            }
        }
        let _ = had_lifeline;
        self.child.kill().await
    }
}

/// Put a freshly spawned `llama-server` in its own kill-on-close job. A failure
/// is logged rather than returned: a child that already exited cannot join a
/// job, and the caller then reports its stderr, which says why it exited.
#[cfg(windows)]
fn hold_in_kill_on_close_job(
    child: &Child,
) -> Option<crate::shard_worker::win_job::KillOnCloseJob> {
    use crate::shard_worker::win_job;
    let held = win_job::create_kill_on_close_job()
        .and_then(|job| win_job::assign_to_job(&job, child).map(|()| job));
    match held {
        Ok(job) => Some(job),
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "llama-server is not tied to lucidd and may keep running if lucidd is force-stopped"
            );
            None
        }
    }
}

/// Spawn a configured `llama-server` command so that it cannot outlive lucidd:
/// under the Unix parent-death lifeline guard (preserving its program,
/// arguments, and environment), or in a Windows kill-on-close job.
#[allow(unused_mut)]
fn spawn_llama_child(mut cmd: Command) -> std::io::Result<ManagedLlamaChild> {
    #[cfg(unix)]
    {
        let std_cmd = cmd.as_std();
        let mut wrapped = Command::new("/bin/sh");
        // SEC-04 (L8): preserve llama_server_command's cleared environment so
        // lucidd's own env vars/tokens never leak into the shell guard or child.
        wrapped.env_clear();
        wrapped.env("PATH", "/usr/bin:/bin");
        wrapped
            .arg("-c")
            .arg(LLAMA_SERVER_LIFELINE_GUARD)
            .arg("llama-server-guard")
            .arg(std_cmd.get_program());
        for arg in std_cmd.get_args() {
            wrapped.arg(arg);
        }
        for (key, value) in std_cmd.get_envs() {
            match value {
                Some(val) => {
                    wrapped.env(key, val);
                }
                None => {
                    wrapped.env_remove(key);
                }
            }
        }
        if let Some(dir) = std_cmd.get_current_dir() {
            wrapped.current_dir(dir);
        }
        wrapped.stdin(Stdio::piped());
        wrapped.stdout(Stdio::piped());
        wrapped.stderr(Stdio::piped());
        wrapped.kill_on_drop(true);
        let mut child = wrapped.spawn()?;
        let lifeline = child.stdin.take();
        Ok(ManagedLlamaChild {
            child,
            lifeline,
            recent_stderr: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        })
    }
    #[cfg(not(unix))]
    {
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let job = hold_in_kill_on_close_job(&child);
        Ok(ManagedLlamaChild {
            child,
            lifeline: None,
            #[cfg(windows)]
            _job: job,
            recent_stderr: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        })
    }
}

enum HealthWaitError {
    Cancelled,
    RpcPeerAttachFailed,
    Failed(String),
}

async fn load_cancelled(cancel: &mut Option<watch::Receiver<bool>>) {
    if let Some(rx) = cancel {
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|c| *c).await;
        return;
    }
    std::future::pending().await
}

/// Resolves when a post-HELLO RPC tunnel fails to establish during startup;
/// never without enrolled-peer offload.
async fn rpc_attach_failed(failures: &mut Option<watch::Receiver<u64>>) {
    if let Some(failures) = failures {
        if failures.changed().await.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

/// Block (asynchronously) until `GET /health` returns 200, an enrolled RPC peer
/// fails to attach during startup, cancellation fires, or `deadline` elapses.
async fn wait_for_health(
    client: &reqwest::Client,
    port: u16,
    deadline: Duration,
    child: &mut ManagedLlamaChild,
    mut attach_failures: Option<watch::Receiver<u64>>,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<(), HealthWaitError> {
    tokio::select! {
        biased;
        () = load_cancelled(&mut cancel_rx) => Err(HealthWaitError::Cancelled),
        () = rpc_attach_failed(&mut attach_failures) => Err(HealthWaitError::RpcPeerAttachFailed),
        res = wait_for_health_loop(client, port, deadline, child) => res.map_err(HealthWaitError::Failed),
    }
}

async fn wait_for_health_loop(
    client: &reqwest::Client,
    port: u16,
    deadline: Duration,
    child: &mut ManagedLlamaChild,
) -> Result<(), String> {
    let url = format!("http://127.0.0.1:{port}/health");
    let started = Instant::now();
    let poll_interval = Duration::from_millis(200);
    let mut last_err = String::from("never responded");
    while started.elapsed() < deadline {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("check child liveness: {error}"))?
        {
            return Err(format_child_early_exit(
                "llama-server exited before health check completed",
                status,
                child,
            )
            .await);
        }
        match client
            .get(&url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                // Re-check after receiving the response. This closes the
                // practical impostor case where llama-server lost its bind
                // race and exited while another loopback process answered.
                // A short settlement window gives the spawned process time
                // to report an asynchronous bind failure before we trust the
                // health response. Direct socket-owner attestation is not
                // portable, so the close→bind race remains a narrow,
                // explicitly documented residual.
                tokio::time::sleep(Duration::from_millis(50)).await;
                if let Some(status) = child
                    .try_wait()
                    .map_err(|error| format!("check child liveness: {error}"))?
                {
                    return Err(format_child_early_exit(
                        "llama-server exited while health endpoint responded",
                        status,
                        child,
                    )
                    .await);
                }
                return Ok(());
            }
            Ok(resp) => {
                // 503 = still loading; anything else = real failure.
                last_err = format!("status {}", resp.status());
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        tokio::time::sleep(poll_interval).await;
    }
    Err(format!("did not become healthy in time ({last_err})"))
}

/// Inputs the supervisor task needs to do its work.
struct SupervisorInput {
    model_id: String,
    /// Owned for the supervisor's lifetime: the port returns to the pool
    /// only after the last child bound to it has been reaped.
    port_guard: PortGuard,
    api_key: LlamaApiKey,
    failed: Arc<Notify>,
    failed_flag: Arc<std::sync::atomic::AtomicBool>,
    /// Kill switch from [`LoadedModel`]: `true`, or the sender being
    /// dropped, ends supervision with a SIGKILL + reap.
    kill: watch::Receiver<bool>,
    /// Dropped (closing the channel) or set when supervision has ended.
    stopped: watch::Sender<bool>,
    client: reqwest::Client,
    config: LlamaCppConfig,
    model_path: PathBuf,
    /// Whether this instance was spawned with `--embeddings`. Re-spawns on
    /// crash must reuse the same flavour or the endpoint shape would flip.
    embeddings: bool,
    /// The complete `--rpc` list of this model (explicit servers plus its own
    /// peer proxies); respawns reuse it.
    rpc_endpoints: Vec<String>,
    /// This model's enrolled-peer proxies, if any. Dropped only after the
    /// last child is reaped, which closes every tunnel it carried.
    rpc_peer_proxies: Option<rpc_peers::RpcPeerProxySet>,
    /// Kept current with what supervision observes about the child.
    residency: Arc<Residency>,
    /// The slice quorum to tell when a helper tunnel of this plan is lost.
    quorum: Option<QuorumHandle>,
}

/// Long-running task: watch the child, restart on crash up to 3 times in
/// 60 s, periodically poll `/health`, and obey the kill switch. Owns the
/// `Child` and its [`PortGuard`] for the lifetime of the loaded model.
///
/// The child lives in `slot` *outside* the supervision future, so when the
/// kill switch wins the race the child is still reachable here and can be
/// SIGKILLed **and reaped** before the port is released — the next owner of
/// the port never races a dying process for it.
async fn run_supervisor(input: SupervisorInput, initial_child: ManagedLlamaChild) {
    let SupervisorInput {
        model_id,
        port_guard,
        api_key,
        failed,
        failed_flag,
        mut kill,
        stopped,
        client,
        config,
        model_path,
        embeddings,
        rpc_endpoints,
        rpc_peer_proxies,
        residency,
        quorum,
    } = input;
    let port = port_guard.port();
    let mut slot = Some(initial_child);
    drain_child_io(&mut slot);
    let mut tunnel_losses = rpc_peer_proxies
        .as_ref()
        .map(rpc_peers::RpcPeerProxySet::remote_losses);

    let killed = tokio::select! {
        biased;
        // `Err` means the `LoadedModel` handle was dropped: nobody can reach
        // this child any more, so it must not outlive the handle.
        _ = kill.wait_for(|requested| *requested) => true,
        // One of this model's trusted-circle tunnels ended outside
        // llama-server's control: its next use of that ggml-rpc socket would
        // abort it, possibly mid-request. Retire it now; the next request
        // cold-loads over fresh tunnels.
        () = rpc_tunnel_lost(&mut tunnel_losses) => {
            tracing::warn!(model = %model_id, port, "trusted-circle RPC tunnel lost; retiring model");
            if let (Some(quorum), Some(proxies)) = (&quorum, rpc_peer_proxies.as_ref()) {
                quorum.report_helpers_lost(&proxies.unattached_peers());
            }
            true
        }
        () = supervise(
            &mut slot,
            &model_id,
            port,
            &api_key,
            &client,
            &config,
            &model_path,
            embeddings,
            &rpc_endpoints,
            rpc_peer_proxies.as_ref(),
            &residency,
        ) => false,
    };
    residency.mark_down();

    if let Some(mut child) = slot.take() {
        if killed {
            tracing::info!(model = %model_id, port, "killing llama-server on request");
        }
        // Close the lifeline pipe and reap the child so its listener and VRAM
        // are released before `port_guard` drops below.
        if let Err(error) = child.kill().await {
            tracing::warn!(model = %model_id, %error, "failed to kill llama-server child");
        }
    }
    drop(rpc_peer_proxies);
    failed_flag.store(true, std::sync::atomic::Ordering::Release);
    failed.notify_waiters();
    drop(port_guard);
    stopped.send_replace(true);
}

/// Resolves when one of this model's peer tunnels is lost; never without
/// enrolled-peer offload.
async fn rpc_tunnel_lost(losses: &mut Option<watch::Receiver<u64>>) {
    if let Some(losses) = losses {
        if losses.changed().await.is_ok() {
            return;
        }
    }
    std::future::pending().await
}

/// The supervision loop proper. Returns once the model is terminally dead
/// (clean exit, crash budget exhausted, failed respawn, or the cluster gate
/// closed). On return `slot` holds no live child, or a child the caller
/// must kill.
#[allow(clippy::too_many_arguments)]
async fn supervise(
    slot: &mut Option<ManagedLlamaChild>,
    model_id: &str,
    port: u16,
    api_key: &LlamaApiKey,
    client: &reqwest::Client,
    config: &LlamaCppConfig,
    model_path: &Path,
    embeddings: bool,
    rpc_endpoints: &[String],
    rpc_peer_proxies: Option<&rpc_peers::RpcPeerProxySet>,
    residency: &Residency,
) {
    // Sliding window of recent crash timestamps. If we accumulate three
    // entries inside a 60 s window, give up.
    let mut crash_times: Vec<Instant> = Vec::new();
    let crash_window = Duration::from_secs(60);
    let health_url = format!("http://127.0.0.1:{port}/health");

    loop {
        let Some(child) = slot.as_mut() else {
            return;
        };

        let mut consecutive_health_fail: u32 = 0;
        let health_interval = Duration::from_secs(30);
        let mut health_timer = tokio::time::interval(health_interval);
        // Tick once immediately to clear the "first tick is now" behaviour.
        health_timer.tick().await;

        // Two concurrent things: wait for the child to exit, and run
        // periodic /health checks. Whichever fires first decides what
        // happens next.
        let exit_kind: ChildExit = loop {
            tokio::select! {
                biased;
                wait_res = child.wait() => {
                    match wait_res {
                        Ok(status) if status.success() => {
                            break ChildExit::CleanExit;
                        }
                        Ok(status) => {
                            tracing::warn!(model = %model_id, ?status, "llama-server exited non-zero");
                            break ChildExit::Crash;
                        }
                        Err(e) => {
                            tracing::warn!(model = %model_id, error = %e, "child.wait() failed");
                            break ChildExit::Crash;
                        }
                    }
                }
                _ = health_timer.tick() => {
                    match client.get(&health_url).timeout(Duration::from_secs(5)).send().await {
                        Ok(r) if r.status().is_success() => {
                            consecutive_health_fail = 0;
                            residency.record_probe(true);
                        }
                        _ => {
                            residency.record_probe(false);
                            consecutive_health_fail += 1;
                            if consecutive_health_fail >= 5 {
                                tracing::warn!(
                                    model = %model_id,
                                    "5 consecutive /health failures; killing child"
                                );
                                let _ = child.kill().await;
                                break ChildExit::HealthDead;
                            }
                        }
                    }
                }
            }
        };
        // The child has exited (or was killed and reaped) either way.
        *slot = None;
        residency.mark_down();

        match exit_kind {
            ChildExit::CleanExit => {
                // Nothing in Phase asks llama-server to exit cleanly, so a
                // zero exit is treated as terminal rather than restarted.
                tracing::info!(model = %model_id, "llama-server exited cleanly");
                return;
            }
            ChildExit::Crash | ChildExit::HealthDead => {
                let now = Instant::now();
                crash_times.retain(|t| now.duration_since(*t) < crash_window);
                crash_times.push(now);
                if crash_times.len() >= 3 {
                    tracing::error!(
                        model = %model_id,
                        crashes = crash_times.len(),
                        "model crashed 3 times in 60s; giving up"
                    );
                    return;
                }
                // Exponential backoff: 1s, 2s, 4s.
                let backoff_secs = 1u64 << crash_times.len().saturating_sub(1);
                let backoff = Duration::from_secs(backoff_secs).min(Duration::from_secs(8));
                tracing::info!(model = %model_id, backoff_ms = backoff.as_millis() as u64, "restarting llama-server");
                tokio::time::sleep(backoff).await;
                // A crash must not silently re-establish remote layer links
                // after the operator has withdrawn the trusted-circle opt-in.
                if !rpc_endpoints.is_empty()
                    && !config
                        .rpc_cluster_gate
                        .as_ref()
                        .is_some_and(RpcClusterGate::is_open)
                {
                    tracing::warn!(
                        model = %model_id,
                        "cluster_enabled is off; not respawning RPC-backed llama-server"
                    );
                    return;
                }
                // Tunnels of the crashed child may linger while closing; only
                // the respawn's own count as attached.
                if let Some(proxies) = rpc_peer_proxies {
                    proxies.begin_respawn();
                }
                let attach_failures =
                    rpc_peer_proxies.map(rpc_peers::RpcPeerProxySet::attach_failures);
                match llama_server_command(
                    &config.server_binary_path,
                    model_path,
                    port,
                    api_key,
                    config.default_n_gpu_layers,
                    config.default_context_size,
                    &config.extra_env,
                    embeddings,
                    rpc_endpoints,
                    config.tensor_split.as_deref(),
                    config.kv_cache_q8,
                )
                .and_then(spawn_llama_child)
                {
                    Ok(respawned) => {
                        *slot = Some(respawned);
                        drain_child_io(slot);
                        let Some(respawned) = slot.as_mut() else {
                            return;
                        };
                        if let Err(err) = wait_for_health(
                            client,
                            port,
                            config.model_load_timeout,
                            respawned,
                            attach_failures,
                            None,
                        )
                        .await
                        {
                            match err {
                                HealthWaitError::Cancelled => {}
                                HealthWaitError::RpcPeerAttachFailed => {
                                    tracing::warn!(
                                        model = %model_id,
                                        "respawned llama-server failed to attach trusted-circle RPC peer; retiring it early"
                                    );
                                }
                                HealthWaitError::Failed(e) => {
                                    tracing::warn!(
                                        model = %model_id,
                                        error = %e,
                                        "respawned llama-server failed health check"
                                    );
                                }
                            }
                            // The caller kills and reaps the child still in
                            // `slot`.
                            return;
                        }
                        let unattached = unattached_rpc_peers(rpc_peer_proxies);
                        if !unattached.is_empty() {
                            tracing::warn!(
                                model = %model_id,
                                peers = ?unattached,
                                "respawned llama-server did not attach every trusted-circle RPC peer; retiring it"
                            );
                            return;
                        }
                        residency.mark_healthy_now();
                    }
                    Err(e) => {
                        tracing::error!(model = %model_id, error = %e, "failed to respawn");
                        return;
                    }
                }
            }
        }
    }
}

enum ChildExit {
    CleanExit,
    Crash,
    HealthDead,
}

async fn format_child_early_exit(
    headline: &str,
    status: std::process::ExitStatus,
    child: &ManagedLlamaChild,
) -> String {
    // Allow the async stderr drain task a brief beat to flush the final lines
    // written just before the process exited.
    tokio::time::sleep(Duration::from_millis(25)).await;
    let lines = child.recent_stderr_lines();
    if lines.is_empty() {
        return format!("{headline} ({status})");
    }
    tracing::warn!(
        target: "lucidd::llama_server",
        %status,
        stderr_tail = %lines.join(" | "),
        "{headline}"
    );
    let highlight = lines
        .iter()
        .rev()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("failed to allocate")
                || lower.contains("unable to allocate")
                || lower.contains("out of memory")
                || lower.contains("key not found")
                || lower.contains("unknown model architecture")
        })
        .or_else(|| {
            lines.iter().rev().find(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("error") || lower.contains("failed")
            })
        })
        .or_else(|| lines.last())
        .map(String::as_str)
        .unwrap_or("");
    if highlight.is_empty() {
        format!("{headline} ({status})")
    } else {
        format!("{headline} ({status}): {highlight}")
    }
}

/// Drain a child's stdout/stderr in the background so a chatty subprocess
/// can't block on a full pipe. Logs lines at TRACE so they're visible
/// under `RUST_LOG=lucidd::worker_llama=trace` without polluting INFO, while
/// keeping a small bounded ring of recent stderr lines for startup diagnostics.
fn drain_child_pipes(child: &mut Child, recent_stderr: StderrRing) {
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(drain_child_reader(stdout, "stdout", None));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(drain_child_reader(stderr, "stderr", Some(recent_stderr)));
    }
}

fn drain_child_io(child: &mut Option<ManagedLlamaChild>) {
    if let Some(child) = child.as_mut() {
        child.drain_pipes();
    }
}

/// Drain a child pipe without `AsyncBufReadExt::lines()`: that convenience API
/// grows its internal `String` until a newline and therefore lets a malformed
/// subprocess allocate unbounded memory. This loop keeps at most one bounded
/// line and discards overflow until the next newline.
async fn drain_child_reader<R>(
    mut reader: R,
    child_stream: &'static str,
    recent_stderr: Option<StderrRing>,
) where
    R: AsyncRead + Unpin,
{
    let mut read_buf = [0u8; CHILD_LOG_READ_BUFFER_BYTES];
    let mut line = Vec::with_capacity(MAX_CHILD_LOG_LINE_BYTES.min(1_024));
    let mut truncated = false;

    loop {
        let read = match reader.read(&mut read_buf).await {
            Ok(0) => {
                if !line.is_empty() || truncated {
                    log_child_line(child_stream, &line, truncated, recent_stderr.as_ref());
                }
                return;
            }
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(
                    target: "lucidd::llama_server",
                    stream = child_stream,
                    error = %error,
                    "failed reading bounded child output"
                );
                return;
            }
        };

        for byte in &read_buf[..read] {
            if *byte == b'\n' {
                log_child_line(child_stream, &line, truncated, recent_stderr.as_ref());
                line.clear();
                truncated = false;
            } else if line.len() < MAX_CHILD_LOG_LINE_BYTES {
                line.push(*byte);
            } else {
                truncated = true;
            }
        }
    }
}

fn log_child_line(
    child_stream: &'static str,
    line: &[u8],
    truncated: bool,
    recent_stderr: Option<&StderrRing>,
) {
    let sanitized = sanitize_bounded_log_text(line, MAX_CHILD_LOG_TEXT_CHARS, truncated);
    if let Some(ring) = recent_stderr {
        let trimmed = sanitized.trim();
        if !trimmed.is_empty() {
            let mut guard = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.len() >= MAX_RECENT_STDERR_LINES {
                guard.pop_front();
            }
            guard.push_back(trimmed.to_owned());
        }
    }
    tracing::trace!(
        target: "lucidd::llama_server",
        stream = child_stream,
        line = %sanitized,
        truncated,
        "llama-server output"
    );
}

fn sanitize_bounded_log_text(input: &[u8], max_chars: usize, truncated: bool) -> String {
    const TRUNCATED_SUFFIX: &str = "...[truncated]";
    let suffix_chars = TRUNCATED_SUFFIX.chars().count();
    let content_limit = if truncated {
        max_chars.saturating_sub(suffix_chars)
    } else {
        max_chars
    };
    let decoded = String::from_utf8_lossy(input);
    let mut sanitized = String::with_capacity(input.len().min(max_chars));
    let mut source_chars = decoded.chars();

    for character in source_chars.by_ref().take(content_limit) {
        if character.is_control() {
            sanitized.push('\u{fffd}');
        } else {
            sanitized.push(character);
        }
    }

    let was_truncated = truncated || source_chars.next().is_some();
    if was_truncated && max_chars >= suffix_chars {
        // If the character cap, rather than the byte reader, caused
        // truncation, reserve room for the visible marker.
        while sanitized.chars().count() > max_chars - suffix_chars {
            sanitized.pop();
        }
        sanitized.push_str(TRUNCATED_SUFFIX);
    }
    sanitized
}

// ---------------------------------------------------------------------------
// Inference path
// ---------------------------------------------------------------------------

/// Build the native llama.cpp completion request from a validated allowlist.
///
/// `SamplingParams` is intentionally extensible at the protocol layer, but the
/// backend boundary must be closed: an unknown key could become meaningful in
/// a future llama.cpp release, and a reserved key could overwrite prompt or
/// resource controls. Server-owned fields are therefore inserted only after
/// every client field has been validated.
#[derive(Debug)]
struct CompletionRequest {
    body: serde_json::Value,
    /// `llama-server` path the body is posted to.
    endpoint: &'static str,
}

const NATIVE_COMPLETION_ENDPOINT: &str = "/completion";
const CHAT_COMPLETIONS_ENDPOINT: &str = "/v1/chat/completions";

/// Body fields the tool path owns on `/v1/chat/completions`. They are
/// inserted after client sampling keys, so a signed request can never
/// override them.
const CHAT_COMPLETIONS_SERVER_OWNED: [&str; 6] = [
    "max_tokens",
    "tools",
    "tool_choice",
    "chat_template_kwargs",
    "parallel_tool_calls",
    "stream_options",
];

fn build_completion_request(inference: &InferenceJobSpec) -> Result<CompletionRequest, String> {
    let prompt = if inference.messages.is_empty() {
        inference.prompt.clone().unwrap_or_default()
    } else {
        String::new() // Replaced by the loaded model's template before dispatch.
    };
    let mut body = validated_sampling_params(&inference.sampling)?;

    body.insert("prompt".to_string(), serde_json::Value::String(prompt));
    body.insert("stream".to_string(), serde_json::Value::Bool(true));
    // Server-owned cross-tenant KV-cache isolation: callers cannot re-enable
    // prompt caching on a shared `llama-server` instance.
    body.insert("cache_prompt".to_string(), serde_json::Value::Bool(false));

    // Never omit `n_predict`: llama.cpp may interpret omission as unlimited.
    // Clamp here as defense in depth for callers that invoke the worker
    // directly without passing through the router's operator policy.
    let n_predict = inference
        .max_tokens
        .unwrap_or(DEFAULT_N_PREDICT)
        .clamp(1, MAX_N_PREDICT);
    body.insert("n_predict".to_string(), serde_json::json!(n_predict));

    Ok(CompletionRequest {
        body: serde_json::Value::Object(body),
        endpoint: NATIVE_COMPLETION_ENDPOINT,
    })
}

/// Build the OpenAI-compatible `/v1/chat/completions` request for a
/// tool-calling job. `llama-server --jinja` renders `tools` and the tool-call
/// history through the model's own chat template and parses the model's
/// tool-call syntax back into structured `delta.tool_calls`.
///
/// Same closed-boundary discipline as [`build_completion_request`]: the
/// shared tool bounds and the sampling allowlist run first, and server-owned
/// fields are inserted last.
fn build_chat_completions_request(
    inference: &InferenceJobSpec,
) -> Result<CompletionRequest, String> {
    // Local execution boundary: jobs from peers were already held to the
    // 256 KiB relay bound when they were admitted.
    crate::router::tools::validate_tool_request_within(
        inference,
        crate::router::tools::MAX_LOCAL_COMBINED_INPUT_BYTES,
    )?;
    if let Some(key) = CHAT_COMPLETIONS_SERVER_OWNED
        .iter()
        .find(|key| inference.sampling.params.contains_key(**key))
    {
        return Err(format!("sampling parameter '{key}' is server-owned"));
    }
    let mut body = validated_sampling_params(&inference.sampling)?;

    let messages = inference
        .messages
        .iter()
        .map(openai_chat_message)
        .collect::<Result<Vec<_>, _>>()?;
    body.insert("messages".to_string(), serde_json::Value::Array(messages));

    // A forced function is expressed as "required" over exactly that one
    // tool: identical semantics, and portable across llama-server builds that
    // only accept the string forms of `tool_choice`.
    let (tools, tool_choice) = match &inference.tool_choice {
        Some(ToolChoice::Function { name }) => (
            inference
                .tools
                .iter()
                .filter(|tool| tool.function.name == *name)
                .collect::<Vec<_>>(),
            Some("required"),
        ),
        Some(ToolChoice::Required) => (inference.tools.iter().collect(), Some("required")),
        Some(ToolChoice::None) => (inference.tools.iter().collect(), Some("none")),
        Some(ToolChoice::Auto) | None => (inference.tools.iter().collect(), Some("auto")),
    };
    if !tools.is_empty() {
        let tools = tools
            .into_iter()
            .map(openai_tool_definition)
            .collect::<Result<Vec<_>, _>>()?;
        body.insert("tools".to_string(), serde_json::Value::Array(tools));
        if let Some(choice) = tool_choice {
            body.insert("tool_choice".to_string(), serde_json::json!(choice));
        }
        body.insert(
            "parallel_tool_calls".to_string(),
            serde_json::Value::Bool(inference.parallel_tool_calls.unwrap_or(true)),
        );
    }

    body.insert("stream".to_string(), serde_json::Value::Bool(true));
    body.insert(
        "stream_options".to_string(),
        serde_json::json!({"include_usage": true}),
    );
    body.insert("cache_prompt".to_string(), serde_json::Value::Bool(false));
    let n_predict = inference
        .max_tokens
        .unwrap_or(DEFAULT_N_PREDICT)
        .clamp(1, MAX_N_PREDICT);
    body.insert("max_tokens".to_string(), serde_json::json!(n_predict));
    // No reasoning-channel parser on this path either (see
    // `apply_chat_template`): ask for the template's non-thinking mode.
    body.insert(
        "chat_template_kwargs".to_string(),
        serde_json::json!({"enable_thinking": false}),
    );

    Ok(CompletionRequest {
        body: serde_json::Value::Object(body),
        endpoint: CHAT_COMPLETIONS_ENDPOINT,
    })
}

pub(crate) const MAX_IMAGES_PER_MESSAGE: usize = 4;
pub(crate) const MAX_TOTAL_IMAGES_PER_REQUEST: usize = 8;
pub(crate) const MAX_TOTAL_IMAGE_BASE64_BYTES: usize = 3 * 1024 * 1024;

/// Resolve a verified local companion multimodal projector (`mmproj`) for a
/// loaded GGUF model path. Checks `<stem>.mmproj.gguf` (content-addressed
/// verified staging path) first, then a sibling `mmproj*.gguf` in the same
/// directory. Symlinks and non-GGUF files fail closed to `None`.
pub(crate) fn companion_mmproj_path(model: &Path) -> Option<PathBuf> {
    if let (Some(parent), Some(stem)) = (model.parent(), model.file_stem().and_then(|s| s.to_str()))
    {
        let staged = parent.join(format!("{stem}.mmproj.gguf"));
        if std::fs::symlink_metadata(&staged)
            .ok()
            .is_some_and(|meta| meta.file_type().is_file() && meta.len() > 0)
            && crate::runtime_manager::has_gguf_magic(&staged)
        {
            return Some(staged);
        }
    }
    crate::runtime_manager::find_sibling_mmproj(model)
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_b64_prefix(b64: &str, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    let bytes = b64.as_bytes();
    if bytes.len() < 16 || !bytes.len().is_multiple_of(4) {
        return Err("image payload is not valid base64");
    }
    // Validate every byte in the entire payload so malformed or injected bytes
    // are rejected before reaching llama-server.
    let pad_start = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
    if bytes.len() - pad_start > 2 {
        return Err("image payload has invalid base64 padding");
    }
    for &b in &bytes[..pad_start] {
        if b64_val(b).is_none() {
            return Err("image payload contains non-base64 characters");
        }
    }
    for &b in &bytes[pad_start..] {
        if b != b'=' {
            return Err("image payload contains trailing data after base64 padding");
        }
    }

    let mut out = Vec::with_capacity(max_bytes);
    for chunk in bytes.as_chunks::<4>().0 {
        let v0 = b64_val(chunk[0]).ok_or("invalid base64")?;
        let v1 = b64_val(chunk[1]).ok_or("invalid base64")?;
        out.push((v0 << 2) | (v1 >> 4));
        if out.len() >= max_bytes {
            break;
        }
        if chunk[2] != b'=' {
            let v2 = b64_val(chunk[2]).ok_or("invalid base64")?;
            out.push((v1 << 4) | (v2 >> 2));
            if out.len() >= max_bytes {
                break;
            }
            if chunk[3] != b'=' {
                let v3 = b64_val(chunk[3]).ok_or("invalid base64")?;
                out.push((v2 << 6) | v3);
                if out.len() >= max_bytes {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Validate a base64 image (raw base64 or `data:image/...;base64,...`) against
/// strict PNG, JPEG, or GIF magic bytes and return a normalized data URL.
/// WebP is rejected explicitly because `llama-server`'s `stb_image` decoder
/// does not support WebP and fails at inference time.
pub(crate) fn image_data_url_from_base64(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    let (declared_mime, payload) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((header, data)) = rest.split_once(',') else {
            return Err("malformed image data URL");
        };
        let Some(mime) = header.strip_suffix(";base64") else {
            return Err("image data URL must be base64-encoded");
        };
        let normalized_mime = match mime.to_ascii_lowercase().as_str() {
            "image/png" => "image/png",
            "image/jpeg" | "image/jpg" => "image/jpeg",
            "image/gif" => "image/gif",
            "image/webp" => {
                return Err(
                    "WebP images are not supported by the llama.cpp vision backend; convert to PNG, JPEG, or GIF",
                );
            }
            _ => return Err("unsupported image type; allowed types are PNG, JPEG, and GIF"),
        };
        (Some(normalized_mime), data)
    } else {
        (None, trimmed)
    };

    if payload.len() > MAX_TOTAL_IMAGE_BASE64_BYTES {
        return Err("image exceeds maximum size limit");
    }

    let header = decode_b64_prefix(payload, 12)?;
    let sniffed_mime = if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Err(
            "WebP images are not supported by the llama.cpp vision backend; convert to PNG, JPEG, or GIF",
        );
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        return Err("unsupported image format; allowed types are PNG, JPEG, and GIF");
    };

    if let Some(declared) = declared_mime {
        if declared != sniffed_mime {
            return Err("image MIME header does not match image magic bytes");
        }
    }

    Ok(format!("data:{sniffed_mime};base64,{payload}"))
}

/// Validate all image attachments across chat messages and return total base64
/// payload bytes.
pub(crate) fn validate_message_images(
    messages: &[phase_protocol::ChatMessage],
) -> Result<usize, String> {
    let mut total_images = 0usize;
    let mut total_bytes = 0usize;
    for message in messages {
        if message.images.len() > MAX_IMAGES_PER_MESSAGE {
            return Err(format!(
                "at most {MAX_IMAGES_PER_MESSAGE} images per message are allowed"
            ));
        }
        for image in &message.images {
            total_images += 1;
            if total_images > MAX_TOTAL_IMAGES_PER_REQUEST {
                return Err(format!(
                    "at most {MAX_TOTAL_IMAGES_PER_REQUEST} images per request are allowed"
                ));
            }
            let normalized = image_data_url_from_base64(image).map_err(str::to_string)?;
            total_bytes = total_bytes
                .checked_add(normalized.len())
                .ok_or_else(|| "image payload size overflow".to_string())?;
            if total_bytes > MAX_TOTAL_IMAGE_BASE64_BYTES {
                return Err("attached images exceed the maximum request payload limit".to_string());
            }
        }
    }
    Ok(total_bytes)
}

fn openai_chat_message(message: &phase_protocol::ChatMessage) -> Result<serde_json::Value, String> {
    let role = match message.role {
        ChatRole::System => "system",
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::Tool => "tool",
    };
    let mut object = serde_json::Map::new();
    object.insert("role".to_string(), serde_json::json!(role));
    if message.images.is_empty() {
        object.insert("content".to_string(), serde_json::json!(message.content));
    } else {
        let mut parts = Vec::with_capacity(message.images.len() + 1);
        if !message.content.is_empty() {
            parts.push(serde_json::json!({
                "type": "text",
                "text": message.content,
            }));
        }
        for image in &message.images {
            let url = image_data_url_from_base64(image).map_err(str::to_string)?;
            parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": { "url": url },
            }));
        }
        object.insert("content".to_string(), serde_json::Value::Array(parts));
    }
    if !message.tool_calls.is_empty() {
        let calls = message
            .tool_calls
            .iter()
            .map(|call| {
                let mut entry = serde_json::Map::new();
                if !call.id.is_empty() {
                    entry.insert("id".to_string(), serde_json::json!(call.id));
                }
                entry.insert("type".to_string(), serde_json::json!(call.r#type));
                entry.insert(
                    "function".to_string(),
                    serde_json::json!({
                        "name": call.function.name,
                        // OpenAI wire format: arguments travel as a JSON string.
                        "arguments": call.function.arguments_json,
                    }),
                );
                serde_json::Value::Object(entry)
            })
            .collect();
        object.insert("tool_calls".to_string(), serde_json::Value::Array(calls));
    }
    if let Some(id) = &message.tool_call_id {
        object.insert("tool_call_id".to_string(), serde_json::json!(id));
    }
    if let Some(name) = &message.name {
        object.insert("name".to_string(), serde_json::json!(name));
    }
    Ok(serde_json::Value::Object(object))
}

fn openai_tool_definition(tool: &ToolDefinition) -> Result<serde_json::Value, String> {
    let parameters = match &tool.function.parameters_json {
        Some(schema) => serde_json::from_str::<serde_json::Value>(schema)
            .map_err(|_| "tool parameter schema is not valid JSON".to_string())?,
        // A parameterless function is an empty object schema; spelling it out
        // keeps templates that dereference `parameters` from failing.
        None => serde_json::json!({"type": "object", "properties": {}}),
    };
    let mut function = serde_json::Map::new();
    function.insert("name".to_string(), serde_json::json!(tool.function.name));
    if let Some(description) = &tool.function.description {
        function.insert("description".to_string(), serde_json::json!(description));
    }
    function.insert("parameters".to_string(), parameters);
    Ok(serde_json::json!({"type": tool.r#type, "function": function}))
}

fn validated_sampling_params(
    sampling: &SamplingParams,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let mut validated = serde_json::Map::new();

    for (key, raw) in &sampling.params {
        if matches!(
            key.as_str(),
            "n_predict" | "prompt" | "messages" | "stream" | "cache_prompt"
        ) {
            return Err(format!("sampling parameter '{key}' is server-owned"));
        }
        if !matches!(
            key.as_str(),
            "temperature"
                | "top_p"
                | "top_k"
                | "min_p"
                | "repetition_penalty"
                | "presence_penalty"
                | "frequency_penalty"
                | "seed"
                | "stop"
        ) {
            // Do not reflect an attacker-controlled unknown key into API
            // errors or logs. Known keys below are fixed safe literals.
            return Err("unsupported sampling parameter".to_string());
        }

        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|_| format!("sampling parameter '{key}' is not valid JSON"))?;

        match key.as_str() {
            "temperature" => validate_number_range(key, &value, 0.0, 2.0, true)?,
            "top_p" | "min_p" => validate_number_range(key, &value, 0.0, 1.0, true)?,
            "repetition_penalty" => validate_number_range(key, &value, 0.0, 2.0, false)?,
            // OpenAI-range additive penalties, native to llama-server.
            "presence_penalty" | "frequency_penalty" => {
                validate_number_range(key, &value, -2.0, 2.0, true)?
            }
            "top_k" => validate_unsigned_integer(key, &value, MAX_TOP_K)?,
            "seed" => validate_unsigned_integer(key, &value, MAX_SEED)?,
            "stop" => validate_stop_sequences(&value)?,
            _ => return Err("unsupported sampling parameter".to_string()),
        }

        validated.insert(key.clone(), value);
    }

    Ok(validated)
}

fn validate_number_range(
    key: &str,
    value: &serde_json::Value,
    min: f64,
    max: f64,
    include_min: bool,
) -> Result<(), String> {
    let Some(number) = value.as_f64() else {
        return Err(format!("sampling parameter '{key}' must be a number"));
    };
    let above_min = if include_min {
        number >= min
    } else {
        number > min
    };
    if !number.is_finite() || !above_min || number > max {
        let lower = if include_min {
            "inclusive"
        } else {
            "exclusive"
        };
        return Err(format!(
            "sampling parameter '{key}' must be between {min} ({lower}) and {max} (inclusive)"
        ));
    }
    Ok(())
}

fn validate_unsigned_integer(key: &str, value: &serde_json::Value, max: u64) -> Result<(), String> {
    match value.as_u64() {
        Some(number) if number <= max => Ok(()),
        _ => Err(format!(
            "sampling parameter '{key}' must be an integer between 0 and {max}"
        )),
    }
}

fn validate_stop_sequences(value: &serde_json::Value) -> Result<(), String> {
    let Some(sequences) = value.as_array() else {
        return Err("sampling parameter 'stop' must be an array of strings".to_string());
    };
    if sequences.len() > MAX_STOP_SEQUENCES {
        return Err(format!(
            "sampling parameter 'stop' exceeds {MAX_STOP_SEQUENCES} sequences"
        ));
    }
    if sequences.iter().any(|sequence| {
        sequence
            .as_str()
            .is_none_or(|text| text.chars().count() > MAX_STOP_SEQUENCE_CHARS)
    }) {
        return Err(format!(
            "sampling parameter 'stop' entries must be strings of at most {MAX_STOP_SEQUENCE_CHARS} characters"
        ));
    }
    Ok(())
}

/// Hang thresholds for one generation (see [`LlamaCppConfig`]).
#[derive(Debug, Clone, Copy)]
struct InferenceTimeouts {
    /// From sending the request until the first SSE data frame (prefill).
    first_token: Duration,
    /// Between SSE frames once the first one arrived.
    idle: Duration,
}

impl InferenceTimeouts {
    /// The prefill budget, never shorter than the inter-token threshold.
    fn first_token_budget(self) -> Duration {
        self.first_token.max(self.idle)
    }
}

/// Extract a safe, bounded structured `error.type` identifier (ASCII
/// alphanumeric / `_` / `-`, up to 64 bytes) from a llama-server JSON error
/// payload for local diagnostic logging. Never returns raw `error.message`
/// text, which may echo prompt fragments or internal paths.
fn extract_llama_error_type(body: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    let raw = parsed.get("error")?.get("type")?.as_str()?;
    if !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(raw.to_string())
    } else {
        None
    }
}

/// Drive a single inference: render the prompt, fire `POST /completion`
/// with `stream: true`, decode SSE frames into [`JobEvent::Output`], and
/// produce a signed receipt at the end.
///
/// The transport discipline (bounded frames, first-token and idle hang
/// detection, fail-closed EOF, kill-on-violation) is shared by both
/// endpoints; `decoder` interprets each `data:` payload for its endpoint.
#[allow(clippy::too_many_arguments)]
fn run_inference<D: SseFrameDecoder>(
    client: reqwest::Client,
    model: Arc<LoadedModel>,
    request: CompletionRequest,
    manifest_hash: [u8; 32],
    mut producer: JobHandleProducer,
    identity: NodeIdentity,
    timeouts: InferenceTimeouts,
    mut decoder: D,
) -> impl futures::Stream<Item = JobEvent> + Send + 'static {
    stream! {
        let started_at = Instant::now();
        let CompletionRequest { body, endpoint } = request;
        let url = format!("http://127.0.0.1:{}{endpoint}", model.port);
        let idle_timeout = timeouts.idle;
        // llama-server may hold the response headers until the first result
        // is ready, so the prefill budget covers the request itself too.
        let first_token_deadline = tokio::time::Instant::now() + timeouts.first_token_budget();

        let response = tokio::time::timeout_at(
            first_token_deadline,
            client
                .post(&url)
                .bearer_auth(model.api_key.as_str())
                .json(&body)
                .send(),
        )
        .await;
        let response = match response {
            Ok(response) => response,
            Err(_elapsed) => {
                tracing::warn!(
                    port = model.port,
                    first_token_timeout_ms = timeouts.first_token_budget().as_millis() as u64,
                    "llama-server did not answer within the first-token budget; killing child"
                );
                model.shutdown();
                yield emit_final_error(
                    &mut producer,
                    &identity,
                    manifest_hash,
                    0,
                    0,
                    started_at,
                    format!(
                        "no first token within {:?} (prefill timeout)",
                        timeouts.first_token_budget()
                    ),
                );
                return;
            }
        };
        let resp = match response {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let status = r.status();
                let structured_error_type =
                    match read_limited_body(r, MAX_BACKEND_ERROR_BODY_BYTES).await {
                        Err(error) => {
                            if matches!(error, BackendBodyReadError::TooLarge { .. }) {
                                // A backend that violates its response envelope is
                                // not safe to reuse. Dropping the response cancels
                                // the request; shutdown also terminates the child.
                                model.shutdown();
                            }
                            tracing::warn!(
                                port = model.port,
                                endpoint,
                                status = %status,
                                error = %error,
                                "llama-server returned non-success status with unreadable error body"
                            );
                            yield emit_final_error(
                                &mut producer,
                                &identity,
                                manifest_hash,
                                0,
                                0,
                                started_at,
                                format!("llama-server returned {status}; {error}"),
                            );
                            return;
                        }
                        Ok(body_bytes) => {
                            let error_type = extract_llama_error_type(&body_bytes);
                            tracing::warn!(
                                port = model.port,
                                endpoint,
                                status = %status,
                                error_type = error_type.as_deref().unwrap_or("unknown"),
                                body_bytes = body_bytes.len(),
                                "llama-server returned non-success status"
                            );
                            error_type
                        }
                    };
                // Do not echo raw backend error text into signed receipts or
                // remote error responses: backend messages may quote prompt
                // fragments or internal paths. Only fixed static reason codes
                // (such as `exceed_context_size_error`) are surfaced.
                let final_reason =
                    if structured_error_type.as_deref() == Some("exceed_context_size_error") {
                        "context window exceeded (exceed_context_size_error)".to_string()
                    } else {
                        format!("llama-server returned {status}")
                    };
                yield emit_final_error(
                    &mut producer,
                    &identity,
                    manifest_hash,
                    0,
                    0,
                    started_at,
                    final_reason,
                );
                return;
            }
            Err(e) => {
                yield emit_final_error(
                    &mut producer,
                    &identity,
                    manifest_hash,
                    0,
                    0,
                    started_at,
                    format!("request to llama-server failed: {e}"),
                );
                return;
            }
        };

        // The streaming body. We treat it as raw bytes and split on the
        // `\n\n` SSE record boundary ourselves — the body may legitimately
        // contain mid-line JSON that confuses a `lines()`-style splitter.
        let mut bytes = resp.bytes_stream();
        let mut buf = BytesMut::with_capacity(4096);
        let mut acc = CommitmentAccumulator::new();
        let mut seq: u64 = 0;
        let mut metrics = JobMetrics::default();
        let mut cancelled = false;
        // One absolute deadline bounds every wait. It starts as the prefill
        // budget and moves to `now + idle_timeout` only when a decoded frame
        // carries real generation progress (text, a tool-call delta, or the
        // terminal frame). Raw bytes, SSE comments, partial frames and empty
        // role-only/content-less frames never extend it, so a backend that
        // trickles keepalive bytes cannot outlive the watchdog.
        let mut progress_deadline = first_token_deadline;
        let mut generating = false;

        'outer: loop {
            if producer.is_cancelled() {
                cancelled = true;
                break;
            }
            // Bound the wait so a wedged llama-server doesn't keep us
            // here forever. The combination of `producer.is_cancelled()`
            // and this timeout is what makes hang detection cooperative.
            let next = tokio::time::timeout_at(progress_deadline, bytes.next()).await;
            let chunk = match next {
                Ok(Some(Ok(c))) => c,
                Ok(Some(Err(e))) => {
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        metrics.prompt_tokens,
                        metrics.completion_tokens,
                        started_at,
                        format!("SSE stream broke: {e}"),
                        acc.peek(),
                    );
                    return;
                }
                Ok(None) => {
                    let reason = match decoder.validate_eof(&buf) {
                        Ok(()) => break,
                        Err(reason) => reason,
                    };
                    model.shutdown();
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        metrics.prompt_tokens,
                        metrics.completion_tokens,
                        started_at,
                        reason,
                        acc.peek(),
                    );
                    return;
                }
                Err(_elapsed) => {
                    // A wedged llama-server keeps its VRAM/RAM and port
                    // forever if merely flagged. Kill it now: the supervisor
                    // SIGKILLs and reaps the child and releases the port, and
                    // the next request cold-loads a fresh instance. This must
                    // happen BEFORE the terminal yield — consumers stop
                    // polling at `Final`, so code after it may never run.
                    let reason = if generating {
                        tracing::warn!(
                            port = model.port,
                            idle_timeout_ms = idle_timeout.as_millis() as u64,
                            "llama-server stream hung; killing child"
                        );
                        format!("no token within {:?} (hang detected)", idle_timeout)
                    } else {
                        tracing::warn!(
                            port = model.port,
                            first_token_timeout_ms = timeouts.first_token_budget().as_millis() as u64,
                            "llama-server produced no first token within the prefill budget; killing child"
                        );
                        format!(
                            "no first token within {:?} (prefill timeout)",
                            timeouts.first_token_budget()
                        )
                    };
                    model.shutdown();
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        metrics.prompt_tokens,
                        metrics.completion_tokens,
                        started_at,
                        reason,
                        acc.peek(),
                    );
                    return;
                }
            };
            // A transport chunk may coalesce many SSE frames. Feed it through
            // bounded slices so the accumulation buffer never duplicates an
            // arbitrarily large reqwest chunk even when early delimiters are
            // present.
            for segment in chunk.chunks(SSE_INGEST_SLICE_BYTES) {
                if let Err(error) = append_sse_chunk(&mut buf, segment) {
                    model.shutdown();
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        metrics.prompt_tokens,
                        metrics.completion_tokens,
                        started_at,
                        error.to_string(),
                        acc.peek(),
                    );
                    return;
                }
                loop {
                    let frame = match take_next_sse_frame(&mut buf) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break,
                        Err(error) => {
                            model.shutdown();
                            yield emit_final_error_with_output(
                                &mut producer,
                                &identity,
                                manifest_hash,
                                metrics.prompt_tokens,
                                metrics.completion_tokens,
                                started_at,
                                error.to_string(),
                                acc.peek(),
                            );
                            return;
                        }
                    };
                    if let Some(json_part) = strip_sse_data_prefix(&frame) {
                        match decoder.decode(json_part) {
                            Ok(decoded) => {
                                if let Some(usage) = decoded.usage {
                                    // JobMetrics uses zero for an unreported count.
                                    if let Some(prompt_tokens) = usage.prompt_tokens {
                                        metrics.prompt_tokens = prompt_tokens;
                                    }
                                    if let Some(completion_tokens) = usage.completion_tokens {
                                        metrics.completion_tokens = completion_tokens;
                                    }
                                }
                                if decoded.progress {
                                    generating = true;
                                    progress_deadline = tokio::time::Instant::now() + idle_timeout;
                                }
                                if let Some(text) = decoded.text {
                                    let chunk = OutputChunk {
                                        kind: "token".to_string(),
                                        data: Bytes::from(text.into_bytes()),
                                        seq,
                                    };
                                    acc.update(&chunk);
                                    seq += 1;
                                    yield JobEvent::Output(chunk);
                                }
                                if decoded.terminal {
                                    break 'outer;
                                }
                            }
                            Err(e) => {
                                // A backend that breaks its wire contract is
                                // not safe to reuse; a model that merely
                                // exceeds an output bound is stopped by
                                // dropping the response.
                                if e.poisons_backend {
                                    model.shutdown();
                                }
                                yield emit_final_error_with_output(
                                    &mut producer,
                                    &identity,
                                    manifest_hash,
                                    metrics.prompt_tokens,
                                    metrics.completion_tokens,
                                    started_at,
                                    e.message,
                                    acc.peek(),
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }

        {
            let mut last = model.last_used.lock().await;
            *last = Instant::now();
        }

        // On cancellation nothing buffered by the decoder (e.g. a partially
        // streamed tool call) is emitted: the receipt covers exactly the
        // chunks already committed.
        let completion = if cancelled {
            Completion::Cancelled
        } else {
            match decoder.finish() {
                Ok(finished) => {
                    for (kind, data) in finished.trailing_chunks {
                        let chunk = OutputChunk {
                            kind: kind.to_string(),
                            data,
                            seq,
                        };
                        acc.update(&chunk);
                        seq += 1;
                        yield JobEvent::Output(chunk);
                    }
                    finished.completion
                }
                Err(reason) => {
                    // Keep the success receipt boundary fail-closed: a stream
                    // without a valid terminal (or with invalid buffered tool
                    // calls) is signed as an error over what was committed.
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        metrics.prompt_tokens,
                        metrics.completion_tokens,
                        started_at,
                        reason,
                        acc.peek(),
                    );
                    return;
                }
            }
        };
        let (commitment, count) = acc.finalize();
        metrics.total_duration_ms = started_at.elapsed().as_millis() as u64;

        let result = JobResult {
            job_spec_hash: manifest_hash,
            output_commitment: commitment,
            output_chunk_count: count,
            completion,
            resumption: None,
            metrics,
        };

        let receipt = ReceiptBuilder::new(result.clone(), manifest_hash)
            .sign_with(&identity)
            .expect("sign receipt (Serialize impls are infallible)");
        producer.deliver_receipt(receipt);

        yield JobEvent::Final { result, error: None };
    }
}

// ---------------------------------------------------------------------------
// Embedding path
// ---------------------------------------------------------------------------

/// Drive an embedding job: for each input string, `POST /embedding` against
/// the model's (embedding-flavoured) llama-server subprocess, decode the
/// returned vector, and emit it as one `OutputChunk { kind: "embedding" }`
/// per the shared embedding wire convention. The chunk `seq` is the input's
/// index so the HTTP collector can re-order; `data` is the JSON encoding of
/// `Vec<f32>`. Folds every chunk into a `CommitmentAccumulator` so the
/// receipt's `output_commitment` covers exactly what we shipped — the same
/// machinery `run_inference` uses for token streaming.
///
/// `/embedding` is request/response (no SSE), so we cap each call with the
/// per-request timeout rather than the inter-token idle watchdog. On any
/// per-input failure we emit a terminal `Final` with `Completion::Error`
/// rather than panicking, mirroring `run_inference`'s error discipline.
fn run_embedding(
    client: reqwest::Client,
    model: Arc<LoadedModel>,
    embedding: EmbeddingJobSpec,
    manifest_hash: [u8; 32],
    mut producer: JobHandleProducer,
    identity: NodeIdentity,
    request_timeout: Duration,
) -> impl futures::Stream<Item = JobEvent> + Send + 'static {
    stream! {
        let started_at = Instant::now();
        let url = format!("http://127.0.0.1:{}/embedding", model.port);
        // Sum of input lengths stands in for "prompt tokens" — embeddings
        // have no completion side, so `completion_tokens` stays 0 while the
        // emitted chunk count (one per input) lives in `output_chunk_count`.
        let prompt_chars: u64 = embedding
            .input
            .iter()
            .map(|s| s.chars().count() as u64)
            .sum();

        let mut acc = CommitmentAccumulator::new();
        let mut cancelled = false;

        for (i, text) in embedding.input.iter().enumerate() {
            if producer.is_cancelled() {
                cancelled = true;
                break;
            }

            // llama-server's `/embedding` takes a `content` field. Bound the
            // call with the per-request timeout so a wedged server can't pin
            // the job forever.
            let body = serde_json::json!({ "content": text });
            let response = client
                .post(&url)
                .bearer_auth(model.api_key.as_str())
                .json(&body)
                .timeout(request_timeout)
                .send()
                .await;
            let resp = match response {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    let status = r.status();
                    let body = match read_limited_body(r, MAX_BACKEND_ERROR_BODY_BYTES).await {
                        Ok(body) => sanitize_bounded_log_text(
                            &body,
                            MAX_BACKEND_ERROR_TEXT_CHARS,
                            false,
                        ),
                        Err(error) => {
                            if matches!(error, BackendBodyReadError::TooLarge { .. }) {
                                model.shutdown();
                            }
                            yield emit_final_error_with_output(
                                &mut producer,
                                &identity,
                                manifest_hash,
                                prompt_chars,
                                0,
                                started_at,
                                format!(
                                    "llama-server /embedding returned {status} for input {i}; {error}"
                                ),
                                acc.peek(),
                            );
                            return;
                        }
                    };
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        prompt_chars,
                        0,
                        started_at,
                        format!("llama-server /embedding returned {status} for input {i}: {body}"),
                        acc.peek(),
                    );
                    return;
                }
                Err(e) => {
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        prompt_chars,
                        0,
                        started_at,
                        format!("request to llama-server /embedding failed for input {i}: {e}"),
                        acc.peek(),
                    );
                    return;
                }
            };

            let raw = match read_limited_body(resp, MAX_EMBEDDING_BODY_BYTES).await {
                Ok(body) => body,
                Err(error) => {
                    if matches!(error, BackendBodyReadError::TooLarge { .. }) {
                        model.shutdown();
                    }
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        prompt_chars,
                        0,
                        started_at,
                        format!("reading /embedding body for input {i} failed: {error}"),
                        acc.peek(),
                    );
                    return;
                }
            };

            let vector = match parse_embedding_response(&raw) {
                Some(v) => v,
                None => {
                    yield emit_final_error_with_output(
                        &mut producer,
                        &identity,
                        manifest_hash,
                        prompt_chars,
                        0,
                        started_at,
                        format!("could not parse embedding from /embedding response for input {i}"),
                        acc.peek(),
                    );
                    return;
                }
            };

            // Encode the vector exactly as the wire convention requires:
            // `serde_json::to_vec(&Vec<f32>)`. The HTTP collector decodes
            // each chunk with the symmetric `from_slice::<Vec<f32>>`.
            let data = serde_json::to_vec(&vector)
                .expect("Vec<f32> serializes to JSON infallibly");
            let chunk = OutputChunk {
                kind: "embedding".to_string(),
                data: Bytes::from(data),
                seq: i as u64,
            };
            acc.update(&chunk);
            yield JobEvent::Output(chunk);
        }

        {
            let mut last = model.last_used.lock().await;
            *last = Instant::now();
        }

        let (commitment, count) = acc.finalize();
        let completion = if cancelled {
            Completion::Cancelled
        } else {
            Completion::Stop
        };

        let result = JobResult {
            job_spec_hash: manifest_hash,
            output_commitment: commitment,
            output_chunk_count: count,
            completion,
            resumption: None,
            metrics: JobMetrics {
                total_duration_ms: started_at.elapsed().as_millis() as u64,
                prompt_tokens: prompt_chars,
                completion_tokens: 0,
                ..Default::default()
            },
        };

        let receipt = ReceiptBuilder::new(result.clone(), manifest_hash)
            .sign_with(&identity)
            .expect("sign receipt (Serialize impls are infallible)");
        producer.deliver_receipt(receipt);

        yield JobEvent::Final { result, error: None };
    }
}

/// Extract a single embedding vector from a `/embedding` response body.
///
/// The endpoint's JSON shape varies across llama-server versions, so we
/// accept the three we've observed in the wild and pick the first vector:
///
/// 1. A top-level object: `{"embedding": [..]}`.
/// 2. An array of per-input objects: `[{"embedding": [..], "index": 0}, ..]`
///    (what newer servers return even for a single `content`).
/// 3. An OpenAI-flavoured wrapper: `{"data": [{"embedding": [..]}, ..]}`.
///
/// Returns `None` if none of these yield a numeric array — the caller turns
/// that into a `Completion::Error` rather than guessing.
fn parse_embedding_response(raw: &[u8]) -> Option<Vec<f32>> {
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    // Shape 1: {"embedding": [...]}.
    if let Some(v) = value.get("embedding").and_then(json_to_vec_f32) {
        return Some(v);
    }
    // Shape 3: {"data": [{"embedding": [...]}, ...]} — take the first entry.
    if let Some(first) = value
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
    {
        if let Some(v) = first.get("embedding").and_then(json_to_vec_f32) {
            return Some(v);
        }
    }
    // Shape 2: [{"embedding": [...], "index": 0}, ...] — take the first entry.
    if let Some(first) = value.as_array().and_then(|a| a.first()) {
        if let Some(v) = first.get("embedding").and_then(json_to_vec_f32) {
            return Some(v);
        }
    }
    None
}

/// Decode a JSON value that should be an embedding vector into `Vec<f32>`.
///
/// Handles both shapes llama.cpp emits: the OpenAI `/v1/embeddings` form is a
/// flat `[f, f, ...]`, while the native `/embedding` endpoint wraps the
/// (mean-pooled) vector in an OUTER array — `[[f, f, ...]]` — even for a single
/// `content`. We descend one level when the first element is itself an array
/// (taking row 0, the pooled vector). Returns `None` for an empty or
/// non-numeric array.
fn json_to_vec_f32(value: &serde_json::Value) -> Option<Vec<f32>> {
    let arr = value.as_array()?;
    let row: &[serde_json::Value] = match arr.first() {
        // Native /embedding: `[[...]]` — descend into the first (pooled) row.
        Some(v) if v.is_array() => v.as_array()?,
        // Flat `[...]` — already a vector.
        Some(_) => arr,
        // Empty array carries no vector.
        None => return None,
    };
    row.iter()
        .map(|n| n.as_f64().map(|f| f as f32))
        .collect::<Option<Vec<f32>>>()
}

/// Build the terminal `JobEvent::Final` for an error path and deliver the
/// signed receipt out-of-band. Pure side-effecting helper so the happy
/// and sad paths in `run_inference` look the same.
fn emit_final_error(
    producer: &mut JobHandleProducer,
    identity: &NodeIdentity,
    manifest_hash: [u8; 32],
    prompt_tokens: u64,
    completion_tokens: u64,
    started_at: Instant,
    error: String,
) -> JobEvent {
    emit_final_error_with_output(
        producer,
        identity,
        manifest_hash,
        prompt_tokens,
        completion_tokens,
        started_at,
        error,
        CommitmentAccumulator::new().finalize(),
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_final_error_with_output(
    producer: &mut JobHandleProducer,
    identity: &NodeIdentity,
    manifest_hash: [u8; 32],
    prompt_tokens: u64,
    completion_tokens: u64,
    started_at: Instant,
    error: String,
    (commitment, count): ([u8; 32], u64),
) -> JobEvent {
    let result = JobResult {
        job_spec_hash: manifest_hash,
        output_commitment: commitment,
        output_chunk_count: count,
        completion: Completion::Error,
        resumption: None,
        metrics: JobMetrics {
            total_duration_ms: started_at.elapsed().as_millis() as u64,
            prompt_tokens,
            completion_tokens,
            ..Default::default()
        },
    };
    if let Ok(receipt) = ReceiptBuilder::new(result.clone(), manifest_hash).sign_with(identity) {
        producer.deliver_receipt(receipt);
    }
    JobEvent::Final {
        result,
        error: Some(error),
    }
}

/// One streamed frame on `POST /completion`. Usage fields are best-effort
/// metadata and only used from the terminal frame.
#[derive(Debug, Deserialize)]
struct CompletionFrame {
    #[serde(default)]
    content: String,
    #[serde(default)]
    stop: bool,
    #[serde(default)]
    stop_type: Option<String>,
    #[serde(default)]
    tokens_evaluated: serde_json::Value,
    #[serde(default)]
    tokens_predicted: serde_json::Value,
    #[serde(default)]
    timings: serde_json::Value,
}

fn decode_completion_frame(json: &[u8]) -> Result<CompletionFrame, String> {
    serde_json::from_slice(json)
        .map_err(|error| format!("malformed llama-server SSE data frame: {error}"))
}

fn validate_completion_eof(saw_terminal_stop: bool, buffered: &[u8]) -> Result<(), String> {
    if saw_terminal_stop {
        return Ok(());
    }
    if buffered.is_empty() {
        Err("llama-server SSE stream ended without explicit stop:true terminal frame".to_string())
    } else {
        Err(format!(
            "llama-server SSE stream ended with {} unterminated byte(s) and no stop:true terminal frame",
            buffered.len()
        ))
    }
}

// ---------------------------------------------------------------------------
// SSE frame decoders
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct TokenUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

/// What one SSE `data:` payload contributed to the job stream.
#[derive(Debug, Default, PartialEq, Eq)]
struct DecodedFrame {
    /// Text to emit immediately as a `"token"` chunk. Never `Some("")`.
    text: Option<String>,
    /// The backend's terminal frame: stop reading the transport.
    terminal: bool,
    /// The frame carried real generation progress: non-empty text, a
    /// tool-call delta, or a stop/finish signal. Only progress moves the
    /// hang watchdog's deadline; empty role-only or content-less frames
    /// (which llama-server may send before prefill finishes) do not.
    progress: bool,
    usage: Option<TokenUsage>,
}

/// A frame the decoder refused. Error text is fixed or numeric — never
/// backend, prompt or tool-argument content (SEC-10).
#[derive(Debug, PartialEq, Eq)]
struct DecodeError {
    message: String,
    /// The backend broke its wire contract and must not be reused.
    poisons_backend: bool,
}

impl DecodeError {
    fn protocol(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            poisons_backend: true,
        }
    }

    fn bound(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            poisons_backend: false,
        }
    }
}

/// How a cleanly terminated stream ends: chunks the decoder buffered (to be
/// committed after the streamed text) and the terminal completion.
#[derive(Debug)]
struct FinishedStream {
    trailing_chunks: Vec<(&'static str, Bytes)>,
    completion: Completion,
}

/// Endpoint-specific interpretation of `llama-server` SSE `data:` payloads
/// for the shared transport loop in [`run_inference`].
trait SseFrameDecoder: Send + 'static {
    fn decode(&mut self, data: &[u8]) -> Result<DecodedFrame, DecodeError>;
    /// `Ok(())` when the transport may legitimately end here.
    fn validate_eof(&self, buffered: &[u8]) -> Result<(), String>;
    /// Called once after a clean (non-cancelled) end of stream.
    fn finish(self) -> Result<FinishedStream, String>;
}

/// Native `POST /completion` frames: `{"content", "stop", "stop_type"}`.
#[derive(Debug, Default)]
struct NativeCompletionDecoder {
    saw_terminal_stop: bool,
    final_stop_type: Option<String>,
}

impl SseFrameDecoder for NativeCompletionDecoder {
    fn decode(&mut self, data: &[u8]) -> Result<DecodedFrame, DecodeError> {
        let frame = decode_completion_frame(data).map_err(DecodeError::protocol)?;
        if frame.stop {
            self.saw_terminal_stop = true;
            if let Some(stop_type) = frame.stop_type {
                self.final_stop_type = Some(stop_type);
            }
        }
        Ok(DecodedFrame {
            progress: !frame.content.is_empty() || frame.stop,
            text: (!frame.content.is_empty()).then_some(frame.content),
            terminal: frame.stop,
            usage: frame.stop.then(|| TokenUsage {
                prompt_tokens: frame
                    .tokens_evaluated
                    .as_u64()
                    .or_else(|| frame.timings["prompt_n"].as_u64()),
                completion_tokens: frame
                    .tokens_predicted
                    .as_u64()
                    .or_else(|| frame.timings["predicted_n"].as_u64()),
            }),
        })
    }

    fn validate_eof(&self, buffered: &[u8]) -> Result<(), String> {
        validate_completion_eof(self.saw_terminal_stop, buffered)
    }

    fn finish(self) -> Result<FinishedStream, String> {
        if !self.saw_terminal_stop {
            // Unreachable through the transport loop, which only ends cleanly
            // after a terminal frame; kept fail-closed if that loop changes.
            return Err(
                "llama-server stream ended without explicit stop:true terminal frame".to_string(),
            );
        }
        let completion = match self.final_stop_type.as_deref() {
            Some("limit") | Some("length") => Completion::Length,
            _ => Completion::Stop,
        };
        Ok(FinishedStream {
            trailing_chunks: Vec::new(),
            completion,
        })
    }
}

/// One OpenAI-style streamed chunk from `POST /v1/chat/completions`.
/// Only choices, errors, and best-effort token usage are read.
#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    #[serde(default)]
    choices: Vec<ChatCompletionChoice>,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    usage: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    #[serde(default)]
    delta: Option<ChatCompletionDelta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ChatCompletionDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    function: Option<ToolFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct ToolFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// A tool call being reassembled from `delta.tool_calls` fragments.
#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// OpenAI streaming chat frames with `delta.content` text and
/// `delta.tool_calls` fragments, terminated by `finish_reason` then
/// `data: [DONE]`. Tool calls are buffered (bounded) and emitted only after a
/// clean terminal, in ascending `index` order, so a cancelled or broken
/// stream never commits a partial call.
#[derive(Debug)]
struct ChatCompletionsDecoder {
    /// Deterministic id prefix for calls the backend left unnamed.
    call_id_prefix: String,
    /// The signed request's tool contract, checked before anything is
    /// committed as a `ToolCalls` result.
    policy: ToolCallPolicy,
    pending: std::collections::BTreeMap<usize, PendingToolCall>,
    argument_bytes: usize,
    finish_reason: Option<String>,
    saw_done: bool,
}

impl ChatCompletionsDecoder {
    fn new(manifest_hash: &[u8; 32], policy: ToolCallPolicy) -> Self {
        let call_id_prefix = manifest_hash[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            call_id_prefix,
            policy,
            pending: std::collections::BTreeMap::new(),
            argument_bytes: 0,
            finish_reason: None,
            saw_done: false,
        }
    }

    fn absorb_tool_call(&mut self, delta: ToolCallDelta) -> Result<(), DecodeError> {
        use crate::router::tools::{
            MAX_TOOL_CALLS_PER_TURN, MAX_TOOL_CALL_ARGS_BYTES, MAX_TOOL_CALL_ID_BYTES,
            MAX_TOOL_NAME_BYTES, MAX_TOTAL_TOOL_CALL_ARGS_BYTES,
        };
        let index = delta
            .index
            .ok_or_else(|| DecodeError::protocol("llama-server tool call delta has no index"))?;
        if index >= MAX_TOOL_CALLS_PER_TURN {
            return Err(DecodeError::bound(format!(
                "model emitted more than {MAX_TOOL_CALLS_PER_TURN} tool calls"
            )));
        }
        if delta.kind.as_deref().is_some_and(|kind| kind != "function") {
            return Err(DecodeError::protocol(
                "llama-server emitted a non-function tool call",
            ));
        }
        let pending = self.pending.entry(index).or_default();
        if let Some(id) = delta.id.filter(|id| !id.is_empty()) {
            if pending.id.is_empty() {
                if id.len() > MAX_TOOL_CALL_ID_BYTES {
                    return Err(DecodeError::bound(format!(
                        "tool call id exceeds {MAX_TOOL_CALL_ID_BYTES} bytes"
                    )));
                }
                pending.id = id;
            } else if pending.id != id {
                return Err(DecodeError::protocol(
                    "llama-server changed a tool call id mid-stream",
                ));
            }
        }
        let Some(function) = delta.function else {
            return Ok(());
        };
        if let Some(name) = function.name.filter(|name| !name.is_empty()) {
            // llama.cpp b12651 re-sends the *whole* name parsed so far on each
            // delta, so it can grow ("get" -> "get_weather"). Accept a repeat
            // or a longer prefix-extension; anything else is divergence. The
            // final name is checked against the declared tools at finish.
            if name.len() > MAX_TOOL_NAME_BYTES {
                return Err(DecodeError::bound(format!(
                    "tool call name exceeds {MAX_TOOL_NAME_BYTES} bytes"
                )));
            }
            if name.starts_with(pending.name.as_str()) {
                pending.name = name;
            } else {
                return Err(DecodeError::protocol(
                    "llama-server changed a tool call name mid-stream",
                ));
            }
        }
        if let Some(fragment) = function.arguments {
            if pending.arguments.len().saturating_add(fragment.len()) > MAX_TOOL_CALL_ARGS_BYTES {
                return Err(DecodeError::bound(format!(
                    "tool call arguments exceed {MAX_TOOL_CALL_ARGS_BYTES} bytes"
                )));
            }
            self.argument_bytes = self.argument_bytes.saturating_add(fragment.len());
            if self.argument_bytes > MAX_TOTAL_TOOL_CALL_ARGS_BYTES {
                return Err(DecodeError::bound(format!(
                    "tool call arguments exceed {MAX_TOTAL_TOOL_CALL_ARGS_BYTES} bytes per turn"
                )));
            }
            pending.arguments.push_str(&fragment);
        }
        Ok(())
    }
}

impl SseFrameDecoder for ChatCompletionsDecoder {
    fn decode(&mut self, data: &[u8]) -> Result<DecodedFrame, DecodeError> {
        if self.saw_done {
            return Err(DecodeError::protocol("llama-server sent data after [DONE]"));
        }
        if data.trim_ascii() == b"[DONE]" {
            if self.finish_reason.is_none() {
                return Err(DecodeError::protocol(
                    "llama-server chat stream reached [DONE] without a finish_reason",
                ));
            }
            self.saw_done = true;
            return Ok(DecodedFrame {
                text: None,
                terminal: true,
                progress: true,
                usage: None,
            });
        }
        let chunk: ChatCompletionChunk = serde_json::from_slice(data).map_err(|_| {
            DecodeError::protocol("malformed llama-server chat completion SSE frame")
        })?;
        if chunk.error.is_some() {
            return Err(DecodeError::protocol(
                "llama-server reported an error mid-stream",
            ));
        }
        let usage = chunk.usage.is_object().then(|| TokenUsage {
            prompt_tokens: chunk.usage["prompt_tokens"].as_u64(),
            completion_tokens: chunk.usage["completion_tokens"].as_u64(),
        });
        let mut choices = chunk.choices.into_iter();
        let Some(choice) = choices.next() else {
            // A usage-only frame carries no output and cannot move the watchdog.
            return Ok(DecodedFrame {
                usage,
                ..Default::default()
            });
        };
        if choices.next().is_some() {
            return Err(DecodeError::protocol(
                "llama-server returned more than one chat choice",
            ));
        }
        let delta = choice.delta.unwrap_or_default();
        let has_output = delta
            .content
            .as_deref()
            .is_some_and(|text| !text.is_empty())
            || delta
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty());
        if self.finish_reason.is_some() && (has_output || choice.finish_reason.is_some()) {
            return Err(DecodeError::protocol(
                "llama-server emitted chat output after finish_reason",
            ));
        }
        for call in delta.tool_calls.unwrap_or_default() {
            self.absorb_tool_call(call)?;
        }
        // Tool-call deltas were accepted above, so they count as progress
        // alongside text and the finish signal.
        let progress = has_output || choice.finish_reason.is_some();
        if let Some(reason) = choice.finish_reason {
            self.finish_reason = Some(reason);
        }
        Ok(DecodedFrame {
            text: delta.content.filter(|text| !text.is_empty()),
            terminal: false,
            progress,
            usage,
        })
    }

    fn validate_eof(&self, _buffered: &[u8]) -> Result<(), String> {
        if self.saw_done {
            Ok(())
        } else {
            Err("llama-server chat stream ended without data: [DONE]".to_string())
        }
    }

    fn finish(self) -> Result<FinishedStream, String> {
        if !self.saw_done {
            return Err("llama-server chat stream ended without data: [DONE]".to_string());
        }
        let finish_reason = self.finish_reason.unwrap_or_default();
        let completion = match finish_reason.as_str() {
            "tool_calls" if self.pending.is_empty() => {
                return Err("llama-server finished with tool_calls but emitted none".to_string());
            }
            "tool_calls" => Completion::ToolCalls,
            "stop" if !self.pending.is_empty() => {
                return Err(
                    "llama-server emitted tool calls but finished without tool_calls".to_string(),
                );
            }
            "stop" => Completion::Stop,
            // A length cut can truncate a call mid-arguments: the buffered
            // calls are unconfirmed, so none of them is committed.
            "length" => Completion::Length,
            _ => return Err("llama-server returned an unknown finish_reason".to_string()),
        };
        if completion != Completion::ToolCalls {
            self.policy
                .check_outcome(&completion, &[])
                .map_err(|reason| format!("model result violates the request: {reason}"))?;
            return Ok(FinishedStream {
                trailing_chunks: Vec::new(),
                completion,
            });
        }
        let mut calls = Vec::with_capacity(self.pending.len());
        for (index, pending) in self.pending {
            let id = if pending.id.is_empty() {
                format!("call_{}_{index}", self.call_id_prefix)
            } else {
                pending.id
            };
            let arguments_json = if pending.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                pending.arguments
            };
            let call = ToolCall {
                id,
                r#type: "function".to_string(),
                function: ToolFunctionCall {
                    name: pending.name,
                    arguments_json,
                },
            };
            crate::router::tools::validate_tool_call(&call)
                .map_err(|reason| format!("model emitted an invalid tool call: {reason}"))?;
            calls.push(call);
        }
        // Names declared, ids unique, tool_choice and parallel limits — the
        // same contract the requester re-checks before releasing calls.
        self.policy
            .check_outcome(&completion, &calls)
            .map_err(|reason| format!("model emitted an invalid tool call: {reason}"))?;
        let trailing_chunks = calls
            .iter()
            .map(|call| {
                serde_json::to_vec(call)
                    .map(|data| (OUTPUT_CHUNK_KIND_TOOL_CALL, Bytes::from(data)))
                    .map_err(|_| "tool call could not be encoded".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FinishedStream {
            trailing_chunks,
            completion,
        })
    }
}

/// Strip the `data: ` SSE prefix. Returns `None` for non-data frames
/// (comments, retries, named events) — we don't care about any of them.
fn strip_sse_data_prefix(frame: &[u8]) -> Option<&[u8]> {
    // Skip leading whitespace / stray CR.
    let mut start = 0;
    while start < frame.len() && (frame[start] == b'\r' || frame[start] == b'\n') {
        start += 1;
    }
    let body = &frame[start..];
    let prefix = b"data: ";
    if body.starts_with(prefix) {
        Some(&body[prefix.len()..])
    } else if body.starts_with(b"data:") {
        // Some servers omit the space after the colon.
        Some(&body[b"data:".len()..])
    } else {
        None
    }
}

/// Use the loaded model's own chat template without changing the native
/// completion stream or its receipt commitment. Never fall back to generic
/// role markers when the backend cannot format this conversation.
async fn apply_chat_template(
    client: &reqwest::Client,
    model: &LoadedModel,
    inference: &InferenceJobSpec,
    request: &mut CompletionRequest,
    deadline: Duration,
) -> Result<(), WorkerError> {
    #[derive(Deserialize)]
    struct TemplateResponse {
        prompt: String,
    }
    let port = model.port;
    let formatted = timeout(deadline, async {
        let response = client
            .post(format!("http://127.0.0.1:{port}/apply-template"))
            .bearer_auth(model.api_key.as_str())
            // This backend exports plain text, without a reasoning-channel
            // parser. Ask the model template for its supported non-thinking
            // path rather than leaking raw reasoning control tokens.
            .json(&serde_json::json!({
                "messages": inference.messages,
                "add_generation_prompt": true,
                "chat_template_kwargs": {"enable_thinking": false},
            }))
            .send()
            .await
            .map_err(|error| {
                WorkerError::Other(format!("chat template request failed: {error}"))
            })?;
        if !response.status().is_success() {
            return Err(WorkerError::Other(format!(
                "chat template request returned {}",
                response.status()
            )));
        }
        let bytes = read_limited_body(response, MAX_CHAT_TEMPLATE_BODY_BYTES)
            .await
            .map_err(|error| {
                WorkerError::Other(format!("chat template response failed: {error}"))
            })?;
        let response: TemplateResponse = serde_json::from_slice(&bytes)
            .map_err(|_| WorkerError::Other("invalid chat template response".into()))?;
        if response.prompt.is_empty() {
            return Err(WorkerError::Other("empty chat template response".into()));
        }
        Ok(response.prompt)
    })
    .await
    .map_err(|_| WorkerError::Other("chat template request timed out".into()))??;
    request.body["prompt"] = serde_json::Value::String(formatted);
    Ok(())
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

impl Drop for Inner {
    fn drop(&mut self) {
        // Cancel all supervisors. `kill_on_drop(true)` on the child
        // commands handles the actual subprocess termination, but
        // aborting the supervisor task suppresses log noise from the
        // about-to-be-killed children.
        for entry in self.loaded_models.iter() {
            entry.value().supervisor.abort();
            entry
                .value()
                .failed_flag
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

// We never let `ChatMessage`'s images field bleed into the prompt — text
// only for the native `/completion` path. Multimodal would route through
// `/v1/chat/completions` with explicit `multimodal_data` once we wire
// vision models in a later milestone.

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

pub mod keep_warm;
pub mod rpc_peers;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod public_pool_tests {
    use super::*;
    use phase_manifest::ManifestBuilder;

    #[tokio::test]
    async fn a_gpu_order_never_relaxes_the_public_rules_for_helpers() {
        use crate::cluster::quorum::test_support::cluster;
        use crate::node_config::THIS_DEVICE;
        use crate::registry::PublicTextPlacement::*;
        let cid = "6464646464646464646464646464646464646464646464646464646464646464";
        // The whole model fits on this device; one helper is online as well.
        let fixture = cluster(cid, 64, &[4]);
        fixture.poll().await;
        fixture.poll().await;
        let worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                cluster_quorum: Some(fixture.handle.clone()),
                ..Default::default()
            },
        );
        let helper = fixture.helpers[0].to_string();
        let place = |order: &[&str]| {
            let order = order.iter().map(|id| id.to_string()).collect();
            fixture.handle.set_gpu_order(order);
            worker.public_text_placement(cid)
        };
        assert_eq!(worker.public_text_placement(cid), Local);
        assert_eq!(place(&[THIS_DEVICE, &helper]), Local);
        // Ahead of this device, the helper runs part of the model: strangers
        // need its consent and a loaded instance, as for any split model.
        assert_eq!(place(&[&helper, THIS_DEVICE]), Unavailable);
        assert_eq!(place(&[]), Local);
    }

    #[tokio::test]
    async fn public_cluster_placement_requires_ready_enrolled_rpc_plan() {
        use crate::cluster::quorum::test_support::cluster;
        use crate::registry::PublicTextPlacement::*;
        use std::sync::atomic::{AtomicBool, Ordering};
        let cid = "6262626262626262626262626262626262626262626262626262626262626262";
        let fixture = cluster(cid, 3, &[4, 4]);
        let identity = NodeIdentity::generate();
        let discovery = Arc::new(
            phase_net::Discovery::new(phase_net::DiscoveryConfig {
                identity: Some(identity.clone()),
                ..Default::default()
            })
            .unwrap(),
        );
        let offload = rpc_peers::RpcPeerOffload::new(
            discovery,
            fixture.helpers.clone(),
            rpc_peers::RpcPeerTunnelConfig::default(),
        )
        .unwrap();
        let enrolled = Arc::new(AtomicBool::new(true));
        let gate = enrolled.clone();
        let worker = LlamaCppWorker::new(
            identity,
            LlamaCppConfig {
                rpc_peer_offload: Some(offload),
                rpc_cluster_gate: Some(RpcClusterGate::new(move || gate.load(Ordering::Acquire))),
                cluster_quorum: Some(fixture.handle.clone()),
                ..Default::default()
            },
        );
        assert_eq!(worker.public_text_placement(cid), Unavailable);
        fixture.poll().await;
        fixture.poll().await;
        assert_eq!(
            worker.public_text_placement(cid),
            Unavailable,
            "legacy offers are not consent"
        );
        for peer in &fixture.helpers {
            fixture.transport.set(
                *peer,
                crate::cluster::quorum::test_support::Behavior::PublicOffer { slices: 4 },
            );
        }
        fixture.poll().await;
        let SpawnPlan::Ready(plan) = fixture.handle.spawn_plan(cid) else {
            panic!("ready");
        };
        assert_eq!(
            worker.public_text_placement(cid),
            Unavailable,
            "cold placement must not advertise"
        );
        assert!(worker.ensure_public_cluster_warm(cid).await.is_err());
        assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
        let (model, _stopped) = tests::fake_instance(Some(plan.fingerprint()), 1, true);
        let mut model = Arc::into_inner(model).unwrap();
        let attached = Arc::new(AtomicBool::new(false));
        let probe = attached.clone();
        model.rpc_attachment_probe = Some(Arc::new(move || probe.load(Ordering::Acquire)));
        let model = Arc::new(model);
        worker.inner.loaded_models.insert(cid.into(), model.clone());
        assert_eq!(worker.public_text_placement(cid), Unavailable);
        attached.store(true, Ordering::Release);
        assert_eq!(worker.public_text_placement(cid), TrustedCluster);
        assert!(Arc::ptr_eq(
            &model,
            &worker.ensure_public_cluster_warm(cid).await.unwrap()
        ));

        fixture.transport.set(
            plan.helpers[0],
            crate::cluster::quorum::test_support::Behavior::Offer {
                slices: 4,
                serving: true,
            },
        );
        fixture.poll().await;
        assert_eq!(
            worker.public_text_placement(cid),
            Unavailable,
            "one unsigned consent refuses the entire plan"
        );
        assert!(worker.ensure_public_cluster_warm(cid).await.is_err());
        assert!(
            worker.inner.loaded_models.contains_key(cid),
            "public refusal may not retire the model"
        );
        fixture.transport.set(
            plan.helpers[0],
            crate::cluster::quorum::test_support::Behavior::PublicOffer { slices: 4 },
        );
        fixture.poll().await;
        assert_eq!(worker.public_text_placement(cid), TrustedCluster);
        enrolled.store(false, Ordering::Release);
        assert_eq!(worker.public_text_placement(cid), Unavailable);
        enrolled.store(true, Ordering::Release);
        fixture.skew_wall_clock(Duration::from_secs(600));
        assert_eq!(worker.public_text_placement(cid), Unavailable);
        let raw_worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                rpc_servers: vec!["127.0.0.1:50052".into()],
                rpc_cluster_gate: Some(RpcClusterGate::new(|| true)),
                ..Default::default()
            },
        );
        assert_eq!(raw_worker.public_text_placement(cid), Unavailable);
    }

    #[tokio::test]
    async fn public_execution_refuses_non_text_workloads_before_model_load() {
        let job = ManifestBuilder::new(JobSpec::Embedding(EmbeddingJobSpec {
            model_cid: "missing-model".into(),
            input: vec!["text".into()],
        }))
        .sign_with(&NodeIdentity::generate())
        .unwrap();
        let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
        let result = crate::router::dispatch_with_public_pool(true, || worker.execute(job)).await;
        assert!(matches!(
            result,
            Err(WorkerError::BadManifest(message)) if message.contains("whole-model text")
        ));
        assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn public_cluster_dispatch_still_requires_live_worker_consent() {
        let cid = "6262626262626262626262626262626262626262626262626262626262626262";
        let fixture = crate::cluster::quorum::test_support::cluster(cid, 3, &[4, 4]);
        fixture.poll().await;
        fixture.poll().await;
        let identity = NodeIdentity::generate();
        let discovery = Arc::new(
            phase_net::Discovery::new(phase_net::DiscoveryConfig {
                identity: Some(identity.clone()),
                ..Default::default()
            })
            .unwrap(),
        );
        let worker = LlamaCppWorker::new(
            identity,
            LlamaCppConfig {
                rpc_peer_offload: Some(
                    rpc_peers::RpcPeerOffload::new(
                        discovery,
                        fixture.helpers.clone(),
                        rpc_peers::RpcPeerTunnelConfig::default(),
                    )
                    .unwrap(),
                ),
                rpc_cluster_gate: Some(RpcClusterGate::new(|| true)),
                public_cluster_gate: Some(RpcClusterGate::new(|| false)),
                cluster_quorum: Some(fixture.handle.clone()),
                ..Default::default()
            },
        );
        let job = ManifestBuilder::new(JobSpec::Inference(InferenceJobSpec {
            model_cid: cid.into(),
            messages: Vec::new(),
            prompt: Some("Hello".into()),
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(8),
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
        }))
        .sign_with(&NodeIdentity::generate())
        .unwrap();
        // Simulate a coordinator dispatch whose opt-in was revoked after ingress.
        let result = crate::router::dispatch_with_public_pool(true, || {
            crate::router::dispatch_with_local_only(false, || worker.execute(job))
        })
        .await;
        assert!(
            matches!(result, Err(WorkerError::Other(message)) if message == "public cluster donation disabled")
        );
        assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn public_execution_refuses_rpc_placement_even_with_cluster_opt_in() {
        let worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                rpc_servers: vec!["127.0.0.1:50052".into()],
                rpc_cluster_gate: Some(RpcClusterGate::new(|| true)),
                ..LlamaCppConfig::default()
            },
        );
        let job = ManifestBuilder::new(JobSpec::Inference(InferenceJobSpec {
            model_cid: "missing-model".into(),
            messages: Vec::new(),
            prompt: Some("Hello".into()),
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(8),
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
        }))
        .sign_with(&NodeIdentity::generate())
        .unwrap();
        let result = crate::router::dispatch_with_public_pool(true, || worker.execute(job)).await;
        assert!(matches!(
            result,
            Err(WorkerError::Other(message)) if message.contains("RPC layer offload")
        ));
        assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
    }
}
