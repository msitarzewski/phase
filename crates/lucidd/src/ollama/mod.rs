// SPDX-License-Identifier: AGPL-3.0-or-later

//! Ollama-compatible HTTP surface for the supported LUCID API contract.
//!
//! Implements just enough of the Ollama native API for a real client (the
//! `ollama` CLI, `curl`, Open WebUI) to stream tokens off our worker:
//!
//! - `POST /api/chat` — full NDJSON streaming, the load-bearing path.
//! - `GET /api/tags` — list the registry's verified local models.
//! - `GET /api/version` — clients capability-sniff here on startup.
//! - `POST /api/show` — registry-backed metadata for a requested alias/CID.
//! - `GET /api/ps` — worker-reported residency, or an empty list without telemetry.
//! - `POST /api/embed` / `POST /api/embeddings` — embedding vectors over the
//!   same router/manifest/receipt pipeline as `/api/chat` (the legacy
//!   `/api/embeddings` is the singular-`prompt` shape Ollama shipped first).
//! - `POST /api/pull` — imports a local GGUF when present, otherwise resolves
//!   signed alias/provider records and performs a resumable verified pull.
//! - Anything else under `/api/*` returns 404 rather than claiming support.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use async_stream::stream;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Extension, Query, Request, State},
    http::{header, uri::Authority, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use hyper::body::Frame;
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_net::{PeerId, ReachabilityConnection, ReachabilityPath};
use phase_protocol::{
    ChatMessage as PhaseChatMessage, ChatRole as PhaseChatRole, Completion, InferenceJobSpec,
    JobEvent, JobHandle, JobSpec, OutputChunk, SamplingParams, ToolCall, ToolChoice,
    ToolDefinition, ToolFunctionCall, ToolFunctionDefinition, WorkerError,
    OUTPUT_CHUNK_KIND_TOOL_CALL,
};
use serde::{Deserialize, Serialize};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::content::{ContentError, PullProgress, PullSelection};
use crate::router::queue::{
    parse_queued_progress, queued_message, QueueStatus, SlotQueue, QUEUED_PROGRESS_KIND,
    QUEUE_WAIT_TIMEOUT_REASON,
};
use crate::router::{
    find_local_model_by_alias, is_busy_dispatch_error, ReceiptVerification, RedundantCheckResult,
    RouteDecision, RouteVia, Router as LucidRouter, RouterError, SpotCheckResult,
};

/// Explicit caller-signed generation bound for Ollama/OpenAI requests that omit
/// `options.num_predict` / `max_tokens`. Remote executors reject unbounded
/// manifests, while `llama.cpp` and `policy.toml` keep independent ceilings.
const DEFAULT_MAX_TOKENS: u32 = 4096;
/// Largest generation a local HTTP request may ask for. It applies in full
/// only when this node executes the job (local or Trusted Circle sharded);
/// see [`MAX_REMOTE_MAX_TOKENS`].
const MAX_HTTP_MAX_TOKENS: u32 = 16384;
// Bound for a manifest signed for a network peer. Peers refuse manifests
// above it, so a longer local request is capped before signing instead of
// being sent only to be refused. Also the `max_output_tokens` advertised to
// OpenAI-compatible clients.
use crate::policy::MAX_REMOTE_MAX_TOKENS;
/// Local HTTP input bound in bytes (UTF-8), sized for 128K–256K-token
/// contexts on this node's own worker; tool requests share it. Peer relays
/// keep their own 256 KiB bound (`router::MAX_PROMPT_CHARS`,
/// `JOB_RELAY_STREAM_MAX_OPEN_BYTES`); the router refuses a larger job for a
/// peer before contacting one.
const MAX_HTTP_INPUT_BYTES: usize = crate::router::tools::MAX_LOCAL_COMBINED_INPUT_BYTES;
const MAX_EMBED_INPUTS: usize = 128;
const MAX_EMBED_DIMENSIONS: usize = 65_536;
/// Request body bound: the input cap plus JSON escaping and message framing.
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_CAPABILITY_HTTP_BODY_BYTES: usize =
    (phase_protocol::MAX_CAPABILITY_INPUT_BYTES as usize).div_ceil(3) * 4 + 128 * 1024;
const MAX_ROUTE_EXPLANATION_BYTES: usize = 192;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    pub model: String,
    #[serde(default)]
    pub messages: Vec<WireMessage>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub keep_alive: Option<serde_json::Value>,
    #[serde(default)]
    pub options: Option<serde_json::Value>,
    #[serde(default)]
    pub format: Option<serde_json::Value>,
    /// Function tools (OpenAI/Ollama `{"type":"function","function":{...}}`
    /// shape). `null` and `[]` both mean "no tools".
    #[serde(default)]
    pub tools: Option<serde_json::Value>,
    /// `"auto" | "none" | "required" | {"type":"function","function":{"name"}}`.
    #[serde(default)]
    pub tool_choice: Option<serde_json::Value>,
    /// Ollama reasoning switch: `true`/`false` or an effort level. Open WebUI
    /// forwards it verbatim. LUCID workers always render chat templates in
    /// non-thinking mode, so it is validated and otherwise has no effect.
    #[serde(default)]
    pub think: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WireMessage {
    pub role: String,
    /// Clients send `null` (or omit it) on assistant tool-call turns.
    #[serde(default, deserialize_with = "nullable_string")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<WireToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Ollama's name for the function a `role: "tool"` result answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Reasoning text of an earlier assistant turn (Ollama/Open WebUI). It is
    /// not part of the conversation the model sees, so it is not forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

/// A tool call in conversation history. Ollama clients send `arguments` as a
/// JSON object; OpenAI clients send it as a JSON-encoded string. Both are
/// accepted and normalized to the protocol's JSON object string.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WireToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    pub function: WireToolCallFunction,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WireToolCallFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
}

/// A declared tool: `{"type":"function","function":{"name","description","parameters"}}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTool {
    #[serde(rename = "type")]
    kind: String,
    function: WireToolFunction,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireToolFunction {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<serde_json::Value>,
    /// OpenAI structured-output strictness. llama.cpp cannot guarantee it,
    /// so only `false`/absent is accepted.
    #[serde(default)]
    strict: Option<bool>,
}

fn nullable_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Serialize)]
struct ChatChunkResponse<'a> {
    model: &'a str,
    created_at: String,
    message: ChatChunkMessage<'a>,
    done: bool,
}

#[derive(Debug, Serialize)]
struct ChatFinalResponse<'a> {
    model: &'a str,
    created_at: String,
    message: ChatChunkMessage<'a>,
    done: bool,
    done_reason: &'a str,
    total_duration: u64,
    load_duration: u64,
    prompt_eval_count: u64,
    prompt_eval_duration: u64,
    eval_count: u64,
    eval_duration: u64,
}

#[derive(Debug, Serialize)]
struct ChatChunkMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Serialize)]
struct VersionResponse {
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct TagsResponse {
    models: Vec<TagModel>,
}

#[derive(Debug, Serialize)]
struct TagModel {
    name: String,
    model: String,
    modified_at: String,
    // Ollama clients require an integer. Zero means size is unavailable.
    size: u64,
    digest: String,
    details: TagModelDetails,
    #[serde(skip_serializing_if = "Option::is_none")]
    x_lucid_access: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct TagModelDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    family: String,
    families: Vec<String>,
    // Neither installed nor advertised metadata records parameter counts.
    parameter_size: String,
    quantization_level: String,
}

#[derive(Debug, Deserialize)]
struct ShowRequest {
    model: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct ShowResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    details: TagModelDetails,
    capabilities: Vec<&'static str>,
    model_info: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A model the worker currently holds in memory. Report optional values
/// only when the worker can measure them or knows its actual eviction deadline.
#[derive(Debug, Serialize)]
pub struct ResidentModel {
    pub name: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_vram: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
struct PsResponse {
    models: Vec<ResidentModel>,
}

/// Obtain a fresh snapshot of local worker residency for each `GET /api/ps`.
pub type ResidentModelsProvider =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, Vec<ResidentModel>> + Send + Sync>;

/// On-demand model switching action performed by the local worker when the
/// user selects a different model in Chat.
#[derive(Debug, Clone)]
pub enum ModelActivationOp {
    /// Ensure `model_cid` is warm on the local worker (optionally unloading
    /// other idle warm generation models first so GPU memory on this device
    /// and cluster helpers is freed before spawning the replacement).
    Activate {
        model_cid: String,
        local_only: bool,
        unload_others: bool,
    },
    /// Unload idle warm generation models (used when switching Chat to a
    /// remote peer's model so local/helper GPU memory is released).
    UnloadIdle,
    /// Release all GPU allocations under an exclusive image-workload lease.
    UnloadForImage,
    /// Abort any in-flight cold model load or helper slice hydration cleanly.
    Cancel,
}

/// Hook backed by the local GPU worker (when present) to pre-warm or switch
/// resident models on demand from `POST /api/lucid/models/activate`.
pub type ModelActivator = Arc<
    dyn Fn(ModelActivationOp) -> futures::future::BoxFuture<'static, Result<(), WorkerError>>
        + Send
        + Sync,
>;

/// `/api/embed` request. Ollama accepts `input` as either a single string or
/// an array of strings. Controls that the signed embedding job cannot yet
/// represent are parsed so the handler can reject them explicitly.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbedRequest {
    model: String,
    #[serde(default)]
    input: Option<EmbedInput>,
    #[serde(default)]
    truncate: Option<bool>,
    #[serde(default)]
    dimensions: Option<usize>,
    #[serde(default)]
    keep_alive: Option<serde_json::Value>,
    #[serde(default)]
    options: Option<serde_json::Value>,
}

/// The two shapes Ollama allows for `input`. `untagged` tries `One` (a bare
/// string) first, then `Many` (an array), so `"x"` and `["x","y"]` both
/// deserialize without the caller declaring which.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EmbedInput {
    One(String),
    Many(Vec<String>),
}

impl EmbedInput {
    /// Normalize either shape to the worker's `Vec<String>` input.
    fn into_vec(self) -> Vec<String> {
        match self {
            EmbedInput::One(s) => vec![s],
            EmbedInput::Many(v) => v,
        }
    }
}

/// Legacy `/api/embeddings` request — the singular-`prompt` shape Ollama
/// shipped before `/api/embed`. Exactly one input, returned as a single
/// `embedding` field rather than an `embeddings` array.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingsRequest {
    model: String,
    #[serde(default)]
    prompt: String,
}

/// `/api/pull` request. Ollama clients send the model name under either
/// `model` or `name` depending on version; `stream` defaults to true.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PullRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    stream: Option<bool>,
    /// Optional exact 64-hex model CID pin. This is a LUCID extension; normal
    /// Ollama clients omit it.
    #[serde(default)]
    cid: Option<String>,
    /// Optional alias-publisher PeerId pin. This constrains who asserted the
    /// name mapping, not which peer may transfer the already pinned bytes.
    #[serde(default)]
    publisher: Option<String>,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AppState {
    /// LUCID M5 router. Replaces the direct-worker dispatch the M4 spike
    /// shipped — the router decides per-request whether to serve locally
    /// or relay to a peer over `/phase/job-relay/1.0.0`.
    pub router: Arc<LucidRouter>,
    /// Identity used to sign job manifests submitted to the worker. Per
    /// `phase-core M5`, manifests are real `SignedManifest<JobSpec>` values
    /// rather than the previous unsigned placeholders.
    pub client_identity: NodeIdentity,
    /// M6 registry — resolves aliases to exact immutable model CIDs.
    pub registry: std::sync::Arc<crate::registry::ModelRegistry>,
    /// Operator-managed source model directory. None in echo/consume-only mode.
    pub model_dir: Option<std::path::PathBuf>,
    /// Verified content-addressed store used by `/api/pull`.
    pub artifact_store: Option<std::sync::Arc<phase_artifact_server::ArtifactStore>>,
    /// Worker-visible directory containing immutable `<cid>.gguf` hard links.
    pub verified_model_dir: Option<std::path::PathBuf>,
    /// Verified peer-to-peer content transfer coordinator. Present on real
    /// llama.cpp nodes and consume-only caches, absent from the explicit echo
    /// development fixture unless an artifact store was requested.
    pub content_plane: Option<std::sync::Arc<crate::content::ContentPlane>>,
    /// Private native-app control; never shared with chat clients.
    pub consumer: Arc<crate::consumer::ConsumerControl>,
    pub discovery: Arc<phase_net::Discovery>,
    pub policy: Arc<crate::policy::PolicyEngine>,
    pub node_config: Arc<crate::node_config::NodeConfigStore>,
    pub cached_probe: Arc<tokio::sync::RwLock<Option<crate::runtime_manager::SystemProbe>>>,
    pub runtime_lock: Arc<tokio::sync::Mutex<()>>,
    pub started_at: tokio::time::Instant,
    /// Optional loopback port for the Tier-1 Trusted-Circle `ShardWorker` stage
    /// bridge (`--shard-stage-bridge-port`). Used only when `cluster_enabled` is
    /// explicitly enabled in `node.toml`.
    pub shard_stage_bridge_port: Option<u16>,
    /// Local Tor SOCKS5 proxy (`127.0.0.1:9050`) when fail-closed `--tor-socks5`
    /// Join-Only mode is active. Blocks clearnet downloads and local providing.
    pub tor_socks5_proxy: Option<String>,
}

impl AppState {
    /// Build the HTTP router with worker-supplied residency telemetry.
    pub fn router_with_resident_models_provider(
        self,
        loopback_bind: bool,
        resident_models_provider: ResidentModelsProvider,
    ) -> Router {
        build_router(
            self,
            loopback_bind,
            Some(resident_models_provider),
            None,
            None,
            None,
            None,
            None,
        )
    }

    /// Build the HTTP router with residency telemetry plus live encrypted
    /// `/phase/shard-rpc/1.0.0` byte counters and shared request telemetry for
    /// `/api/lucid/telemetry`.
    pub fn router_with_monitor(
        self,
        loopback_bind: bool,
        resident_models_provider: ResidentModelsProvider,
        rpc_traffic: Option<Arc<crate::worker_llama::rpc_peers::RpcTrafficTracker>>,
        telemetry: Option<Arc<TelemetryTracker>>,
        model_activator: Option<ModelActivator>,
        image_engine: Option<Arc<crate::image_engine::ImageEngine>>,
    ) -> Router {
        build_router(
            self,
            loopback_bind,
            Some(resident_models_provider),
            rpc_traffic,
            telemetry,
            model_activator,
            image_engine,
            None,
        )
    }

    /// Build the HTTP router with monitor telemetry, optional LUMEN image
    /// engine, and optional explicitly opted-in local-only PLASM numerical
    /// compute.
    #[allow(clippy::too_many_arguments)]
    pub fn router_with_monitor_and_wasm(
        self,
        loopback_bind: bool,
        resident_models_provider: ResidentModelsProvider,
        rpc_traffic: Option<Arc<crate::worker_llama::rpc_peers::RpcTrafficTracker>>,
        telemetry: Option<Arc<TelemetryTracker>>,
        model_activator: Option<ModelActivator>,
        image_engine: Option<Arc<crate::image_engine::ImageEngine>>,
        wasm_engine: Option<Arc<crate::wasm_engine::WasmEngine>>,
    ) -> Router {
        build_router(
            self,
            loopback_bind,
            Some(resident_models_provider),
            rpc_traffic,
            telemetry,
            model_activator,
            image_engine,
            wasm_engine,
        )
    }
}

/// Tracks a single in-flight `/api/lucid/models/activate` so duplicate calls
/// for the same model coalesce (preventing duplicate `LOADING` rows) while a
/// switch to a different model immediately cancels the abandoned activation.
struct InFlightActivation {
    model_cid: String,
    done_rx: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}

/// Strictly metadata-only live telemetry state shared via Axum `Extension`.
/// Never records prompt/response text, IP addresses, hostnames, paths, or
/// PeerIds in exported snapshots.
#[derive(Clone)]
struct MonitorState {
    loopback_bind: bool,
    telemetry: Arc<TelemetryTracker>,
    rpc_traffic: Option<Arc<crate::worker_llama::rpc_peers::RpcTrafficTracker>>,
    resident_models: Option<ResidentModelsProvider>,
    /// Shared execution-slot queue, for aggregate counters only.
    queue: Option<Arc<SlotQueue>>,
    /// Optional local GPU worker hook for explicit model switching/pre-warming.
    model_activator: Option<ModelActivator>,
    image_engine: Option<Arc<crate::image_engine::ImageEngine>>,
    /// Optional local-only PLASM CPU engine (default disabled).
    wasm_engine: Option<Arc<crate::wasm_engine::WasmEngine>>,
    /// Curated one-click starter text + vision models, rooted at
    /// `<artifact_dir>/starter-models`. Absent without a content store.
    starter_models: Option<Arc<crate::starter_models::StarterModels>>,
    /// Single-flight coordinator for `/api/lucid/models/activate`.
    in_flight_activation: Arc<tokio::sync::Mutex<Option<InFlightActivation>>>,
}

const MAX_RECENT_TELEMETRY_REQUESTS: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RequestTelemetrySnapshot {
    pub(crate) id: u64,
    pub(crate) endpoint: &'static str,
    pub(crate) model: String,
    pub(crate) phase: &'static str,
    pub(crate) route: Option<String>,
    pub(crate) trust_label: Option<String>,
    pub(crate) started_at_ms: u64,
    pub(crate) elapsed_ms: u64,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) total_ms: Option<u64>,
    pub(crate) tokens: u64,
    pub(crate) tok_per_s: f64,
    pub(crate) done_reason: Option<String>,
    /// 1-based place in the slot queue while `phase == "queued"`.
    pub(crate) queue_position: Option<u32>,
    /// Queue length while `phase == "queued"`.
    pub(crate) queue_depth: Option<u32>,
}

struct ActiveRequestRecord {
    id: u64,
    endpoint: &'static str,
    model: String,
    phase: &'static str,
    route: Option<String>,
    trust_label: Option<String>,
    started_at_ms: u64,
    started_instant: std::time::Instant,
    first_token_instant: Option<std::time::Instant>,
    ttft_ms: Option<u64>,
    tokens: u64,
    queue_position: Option<u32>,
    queue_depth: Option<u32>,
}

impl ActiveRequestRecord {
    fn snapshot(&self) -> RequestTelemetrySnapshot {
        let elapsed_ms = self.started_instant.elapsed().as_millis() as u64;
        let tok_per_s = match self.first_token_instant {
            Some(first) if self.tokens > 0 => {
                let decode_secs = first.elapsed().as_secs_f64().max(0.001);
                ((self.tokens as f64) / decode_secs * 10.0).round() / 10.0
            }
            _ => 0.0,
        };
        RequestTelemetrySnapshot {
            id: self.id,
            endpoint: self.endpoint,
            model: self.model.clone(),
            phase: self.phase,
            route: self.route.clone(),
            trust_label: self.trust_label.clone(),
            started_at_ms: self.started_at_ms,
            elapsed_ms,
            ttft_ms: self.ttft_ms,
            total_ms: None,
            tokens: self.tokens,
            tok_per_s,
            done_reason: None,
            queue_position: self.queue_position,
            queue_depth: self.queue_depth,
        }
    }
}

#[derive(Default)]
struct TelemetryInner {
    next_id: u64,
    active: Vec<ActiveRequestRecord>,
    recent: std::collections::VecDeque<RequestTelemetrySnapshot>,
}

/// Bounded, metadata-only in-memory tracker for round-trip Activity Monitor
/// telemetry. Prompt text, reply text, peer identifiers, and network addresses
/// are never passed into this struct.
#[derive(Default)]
pub struct TelemetryTracker {
    inner: std::sync::Mutex<TelemetryInner>,
}

impl TelemetryTracker {
    pub(crate) fn begin(
        self: &Arc<Self>,
        endpoint: &'static str,
        model: &str,
    ) -> RequestTelemetryGuard {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.next_id = inner.next_id.wrapping_add(1);
        let id = inner.next_id;
        let started_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        inner.active.push(ActiveRequestRecord {
            id,
            endpoint,
            model: sanitize_for_log(model),
            phase: "routing",
            route: None,
            trust_label: None,
            started_at_ms,
            started_instant: std::time::Instant::now(),
            first_token_instant: None,
            ttft_ms: None,
            tokens: 0,
            queue_position: None,
            queue_depth: None,
        });
        RequestTelemetryGuard {
            tracker: self.clone(),
            id,
            finished: false,
        }
    }

    fn set_routed(
        &self,
        id: u64,
        resolved_model: &str,
        route: Option<&str>,
        trust_label: Option<&str>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rec) = inner.active.iter_mut().find(|r| r.id == id) {
            rec.model = sanitize_for_log(resolved_model);
            rec.phase = "loading";
            rec.route = route.map(ToString::to_string);
            rec.trust_label = trust_label.map(ToString::to_string);
        }
    }

    /// Waiting for an execution slot. Position/depth are `None` when a peer
    /// reported its queue without numbers we accept.
    fn set_queued(&self, id: u64, status: Option<QueueStatus>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rec) = inner.active.iter_mut().find(|r| r.id == id) {
            if rec.first_token_instant.is_none() {
                rec.phase = "queued";
                rec.queue_position = status.map(|status| status.position);
                rec.queue_depth = status.map(|status| status.depth);
            }
        }
    }

    /// Left the queue; back to loading until the first token.
    fn clear_queued(&self, id: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rec) = inner.active.iter_mut().find(|r| r.id == id) {
            if rec.phase == "queued" {
                rec.phase = "loading";
            }
            rec.queue_position = None;
            rec.queue_depth = None;
        }
    }

    fn set_unresolved_model(&self, id: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rec) = inner.active.iter_mut().find(|r| r.id == id) {
            rec.model = "unmatched".to_string();
        }
    }

    fn record_token(&self, id: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rec) = inner.active.iter_mut().find(|r| r.id == id) {
            let now = std::time::Instant::now();
            if rec.ttft_ms.is_none() {
                rec.ttft_ms = Some(now.duration_since(rec.started_instant).as_millis() as u64);
                rec.first_token_instant = Some(now);
            }
            rec.phase = "streaming";
            rec.queue_position = None;
            rec.queue_depth = None;
            rec.tokens = rec.tokens.saturating_add(1);
        }
    }

    fn complete(
        &self,
        id: u64,
        phase: &'static str,
        done_reason: Option<&str>,
        trust_label: Option<&str>,
        final_tokens: Option<u64>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pos) = inner.active.iter().position(|r| r.id == id) else {
            return;
        };
        let rec = inner.active.remove(pos);
        let total_ms = rec.started_instant.elapsed().as_millis() as u64;
        let tokens = final_tokens.filter(|&n| n > 0).unwrap_or(rec.tokens);
        let tok_per_s = if tokens > 0 {
            let secs = rec
                .first_token_instant
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or_else(|| rec.started_instant.elapsed().as_secs_f64())
                .max(0.001);
            ((tokens as f64) / secs * 10.0).round() / 10.0
        } else {
            0.0
        };
        let snap = RequestTelemetrySnapshot {
            id: rec.id,
            endpoint: rec.endpoint,
            model: rec.model,
            phase,
            route: rec.route,
            trust_label: trust_label.map(ToString::to_string).or(rec.trust_label),
            started_at_ms: rec.started_at_ms,
            elapsed_ms: total_ms,
            ttft_ms: rec.ttft_ms,
            total_ms: Some(total_ms),
            tokens,
            tok_per_s,
            done_reason: done_reason.map(ToString::to_string),
            queue_position: None,
            queue_depth: None,
        };
        inner.recent.push_front(snap);
        while inner.recent.len() > MAX_RECENT_TELEMETRY_REQUESTS {
            inner.recent.pop_back();
        }
    }

    pub(crate) fn snapshot(
        &self,
    ) -> (Vec<RequestTelemetrySnapshot>, Vec<RequestTelemetrySnapshot>) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = inner
            .active
            .iter()
            .map(ActiveRequestRecord::snapshot)
            .collect();
        let recent = inner.recent.iter().cloned().collect();
        (active, recent)
    }
}

pub(crate) struct RequestTelemetryGuard {
    tracker: Arc<TelemetryTracker>,
    id: u64,
    finished: bool,
}

impl RequestTelemetryGuard {
    pub(crate) fn set_routed(
        &self,
        resolved_model: &str,
        route: Option<&str>,
        trust_label: Option<&str>,
    ) {
        self.tracker
            .set_routed(self.id, resolved_model, route, trust_label);
    }

    pub(crate) fn set_queued(&self, status: Option<QueueStatus>) {
        self.tracker.set_queued(self.id, status);
    }

    pub(crate) fn clear_queued(&self) {
        self.tracker.clear_queued(self.id);
    }

    pub(crate) fn record_token(&self) {
        self.tracker.record_token(self.id);
    }

    fn observe_progress(&self, progress: &HttpProgress) {
        match progress.phase {
            HttpProgressPhase::Queued => self.tracker.set_queued(self.id, progress.queue),
            HttpProgressPhase::Loading => self.tracker.clear_queued(self.id),
        }
    }

    pub(crate) fn finish(
        mut self,
        done_reason: &str,
        trust_label: Option<&str>,
        final_tokens: Option<u64>,
    ) {
        self.finished = true;
        let phase = if matches!(done_reason, "error" | "cancelled") {
            "error"
        } else {
            "done"
        };
        self.tracker
            .complete(self.id, phase, Some(done_reason), trust_label, final_tokens);
    }

    pub(crate) fn fail(mut self, reason: &str) {
        self.finished = true;
        self.tracker
            .complete(self.id, "error", Some(reason), None, None);
    }

    fn fail_unresolved(self, reason: &str) {
        self.tracker.set_unresolved_model(self.id);
        self.fail(reason);
    }
}

impl Drop for RequestTelemetryGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.tracker
                .complete(self.id, "error", Some("cancelled"), None, None);
        }
    }
}

/// Parse an optional comma-separated `tensor_split` string (helpers in order,
/// then local device) into rounded percentage shares. Returns `(helper_pcts, local_pct)`.
fn compute_slice_percentages(
    tensor_split: Option<&str>,
    helper_count: usize,
) -> (Vec<Option<f64>>, Option<f64>) {
    if helper_count == 0 {
        return (Vec::new(), Some(100.0));
    }
    let Some(raw) = tensor_split else {
        return (vec![None; helper_count], None);
    };
    let weights: Vec<f64> = raw
        .split(',')
        .filter_map(|part| part.trim().parse::<f64>().ok())
        .filter(|w| w.is_finite() && *w >= 0.0)
        .collect();
    let total: f64 = weights.iter().sum();
    if weights.len() < helper_count + 1 || total <= 0.0 {
        return (vec![None; helper_count], None);
    }
    let helper_pcts = weights[..helper_count]
        .iter()
        .map(|w| Some(((*w / total) * 1000.0).round() / 10.0))
        .collect();
    let local_sum: f64 = weights[helper_count..].iter().sum();
    let local_pct = Some(((local_sum / total) * 1000.0).round() / 10.0);
    (helper_pcts, local_pct)
}

/// HTTP header that flips this request to local-only mode. Honored on
/// every dispatch path — if the model isn't loaded locally we refuse
/// rather than route to a peer.
pub const HEADER_LOCAL_ONLY: &str = "x-lucid-local-only";

/// Opt-in HTTP request header restricting dispatch strictly to eligible
/// Public Pool providers (used by the stateless web chat gateway; refuses
/// local and Trusted Circle fallback, tools, and images).
pub const HEADER_PUBLIC_ONLY: &str = "x-lucid-public-only";
/// Request header on `POST /v1/chat/completions`: a random ID shared by the
/// Public Pool requests of one web chat turn, which all go to one provider.
pub const HEADER_PUBLIC_TURN: &str = "x-lucid-public-turn";
/// Request header beside [`HEADER_PUBLIC_TURN`]: a provider has already seen this
/// turn, so refuse the request rather than choose one afresh.
pub const HEADER_PUBLIC_TURN_CONTINUES: &str = "x-lucid-public-turn-continues";
const HEADER_NO_PUBLIC_FALLBACK: &str = "x-lucid-no-public-fallback";

/// Starts the name of every Public Pool model in other apps, so the choice shows
/// in any app. A model alias cannot contain `/`, so no other model has such a name.
const PUBLIC_MODEL_PREFIX: &str = "public-pool/";
const PUBLIC_POOL_NOT_CHOSEN: &str = "Only the Public Pool can answer this, and the request did not choose it. To use it for chat, pick a model whose name starts with public-pool/. They are listed while \"Let other apps use the Public Pool\" is on in LUCID, under Settings > General.";
pub(crate) const PUBLIC_POOL_APPS_OFF: &str = "Public Pool models are turned off for other apps. In LUCID, open Settings > General and turn on \"Use Public Community Pool\" and \"Let other apps use the Public Pool\".";
const PUBLIC_MODEL_NOT_OFFERED: &str =
    "No volunteer offers this Public Pool model right now. Try again later or pick another model.";
const PUBLIC_POOL_TEXT_ONLY: &str = "Public Pool models answer plain text only. Turn off tools and images for this model, or pick a model on this computer or in your Trusted Circle.";
const PUBLIC_POOL_CHAT_ONLY: &str =
    "Public Pool models answer chat requests only. Use /api/chat or /v1/chat/completions.";
const PRIVATE_CHAT_NOT_PUBLIC: &str = "Public pool fallback is disabled for private chats. Select a Public Pool model explicitly to use community inference.";

/// HTTP response header advertising where the request was actually
/// served. `local`, `trusted-circle-sharded`, `peer`, or `public-pool`;
/// omitted on Refused.
pub const HEADER_ROUTED_VIA: &str = "x-lucid-routed-via";

/// Separated route & verification provenance headers (Wave 2 B2+B3).
pub use crate::public_guard::{HEADER_ROUTE, HEADER_VERIFICATION, TERMINAL_VERIFICATION};

/// SEC-05: HTTP response header reporting whether a peer-served job's signed
/// receipt verified and bound to the dispatched job + peer. `true` / `false` /
/// `unverifiable`; omitted on the local path (no peer receipt to assert).
pub const HEADER_RECEIPT_VERIFIED: &str = "x-lucid-receipt-verified";
pub const HEADER_TRUST_LABEL: &str = "x-lucid-trust-label";
pub(crate) const TERMINAL_TRUST_LABEL: &str = "x_lucid_trust_label";

/// Provenance and empirical replay agreement reported by this daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustLabel {
    Local,
    RemotePending,
    RemoteReceiptVerified,
    RemoteSpotChecked,
    TrustedCircleSharded,
}

impl TrustLabel {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::RemotePending => "remote-pending",
            Self::RemoteReceiptVerified => "remote-receipt-verified",
            Self::RemoteSpotChecked => "remote-spot-checked",
            Self::TrustedCircleSharded => "trusted-circle-sharded",
        }
    }

    pub(crate) fn from_wire(value: &str) -> Option<Self> {
        match value {
            "local" => Some(Self::Local),
            "remote-pending" => Some(Self::RemotePending),
            "remote-receipt-verified" => Some(Self::RemoteReceiptVerified),
            "remote-spot-checked" => Some(Self::RemoteSpotChecked),
            "trusted-circle-sharded" => Some(Self::TrustedCircleSharded),
            _ => None,
        }
    }
}

/// Bounded, public routing rationale. The value is a sanitized summary only:
/// it never contains raw evidence records or a peer identifier.
pub const HEADER_ROUTE_EXPLANATION: &str = "x-lucid-route-explanation";

/// Browser access is intentionally limited to loopback origins. LUCID's HTTP
/// API is unauthenticated, so reflecting arbitrary origins would let any web
/// page drive a contributor's local daemon. `localhost`, IPv4 loopback, and
/// IPv6 loopback are sufficient for local web clients while preserving the
/// same trust boundary as the default `127.0.0.1` listener.
fn is_loopback_origin(origin: &HeaderValue) -> bool {
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Ok(uri) = origin.parse::<Uri>() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return false;
    }
    matches!(
        uri.host(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

fn loopback_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _request| {
            is_loopback_origin(origin)
        }))
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            HeaderName::from_static(HEADER_LOCAL_ONLY),
            HeaderName::from_static(HEADER_PUBLIC_ONLY),
            HeaderName::from_static(HEADER_NO_PUBLIC_FALLBACK),
        ])
        .expose_headers([
            HeaderName::from_static("x-phase-worker"),
            HeaderName::from_static(HEADER_RESOLVED_MODEL),
            HeaderName::from_static(HEADER_ROUTED_VIA),
            HeaderName::from_static(HEADER_ROUTE),
            HeaderName::from_static(HEADER_VERIFICATION),
            HeaderName::from_static(HEADER_ROUTE_EXPLANATION),
            HeaderName::from_static(HEADER_RECEIPT_VERIFIED),
            HeaderName::from_static(HEADER_TRUST_LABEL),
            HeaderName::from_static("x-phase-receipt"),
        ])
}

/// Parse `X-Lucid-Local-Only`: ambiguous or duplicate values restrict routing.
fn parse_local_only(headers: &HeaderMap) -> bool {
    parse_restrictive_header(headers, HEADER_LOCAL_ONLY)
}

/// Parse `X-Lucid-Public-Only`. When true, chat endpoints route strictly to
/// eligible Public Pool providers and refuse local/Trusted-Circle fallback.
fn parse_public_only(headers: &HeaderMap) -> bool {
    parse_truthy_header(headers, HEADER_PUBLIC_ONLY)
}

/// Parse `X-Lucid-Public-Turn`. Anything but a short plain ID is ignored.
fn parse_public_turn(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(HEADER_PUBLIC_TURN)
        .and_then(|v| v.to_str().ok())
        .filter(|v| (16..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Parse `X-Lucid-No-Public-Fallback` (sent by Desktop on private Local/Trusted
/// Circle chats). A request reaches the Public Pool only when it chooses it; this
/// header also refuses a request that does.
fn parse_no_public_fallback(headers: &HeaderMap) -> bool {
    parse_restrictive_header(headers, HEADER_NO_PUBLIC_FALLBACK)
}

/// The alias behind a `public-pool/` name.
pub fn public_model_alias(model: &str) -> Option<&str> {
    let prefix = model.get(..PUBLIC_MODEL_PREFIX.len())?;
    prefix
        .eq_ignore_ascii_case(PUBLIC_MODEL_PREFIX)
        .then(|| &model[PUBLIC_MODEL_PREFIX.len()..])
}

/// The Public Pool model a chat request chose, by header or by name, or why it
/// may not have it. `None` keeps the request on this computer and its circle.
fn chosen_public_model<'a>(
    state: &AppState,
    headers: &HeaderMap,
    model: &'a str,
    needs_tools_or_images: bool,
) -> Result<Option<&'a str>, &'static str> {
    let by_header = parse_public_only(headers);
    let by_name = public_model_alias(model);
    if !by_header && by_name.is_none() {
        return Ok(None);
    }
    if parse_local_only(headers) {
        return Err(if by_header {
            "x-lucid-local-only and x-lucid-public-only cannot both be set"
        } else {
            "x-lucid-local-only cannot be used with a Public Pool model"
        });
    }
    if parse_no_public_fallback(headers) {
        return Err(if by_header {
            "x-lucid-no-public-fallback and x-lucid-public-only cannot both be set"
        } else {
            PRIVATE_CHAT_NOT_PUBLIC
        });
    }
    if !by_header && !state.node_config.public_consume_apps_enabled() {
        return Err(PUBLIC_POOL_APPS_OFF);
    }
    if needs_tools_or_images {
        return Err(PUBLIC_POOL_TEXT_ONLY);
    }
    Ok(Some(by_name.unwrap_or(model)))
}

/// Why a request that did not choose the Public Pool is not sent there.
fn public_pool_refusal(headers: &HeaderMap) -> &'static str {
    if parse_no_public_fallback(headers) {
        PRIVATE_CHAT_NOT_PUBLIC
    } else {
        PUBLIC_POOL_NOT_CHOSEN
    }
}

/// Public Pool models other apps may choose, one per name. Empty while the
/// switch for other apps is off. A name that stands for different models is left
/// out, because the router refuses it. Any of a model's providers may answer, so
/// its context is the smallest they offer.
async fn public_models_for_apps(state: &AppState) -> Vec<crate::registry::ModelCapabilities> {
    if !state.node_config.public_consume_apps_enabled() || !public_ephemeral_active(state).await {
        return Vec::new();
    }
    let mut conflicts = std::collections::HashSet::new();
    let mut models = std::collections::BTreeMap::new();
    for (peer, caps) in state.registry.public_pool_offers().await {
        let name = public_model_name(&caps);
        let (cid, listed) = models
            .entry(name.clone())
            .or_insert((caps.model_cid, None::<crate::registry::ModelCapabilities>));
        if *cid != caps.model_cid {
            conflicts.insert(name);
        } else if state.router.classify_remote_provider(&peer)
            == Some(crate::router::PeerTier::PublicPool)
        {
            match listed {
                Some(known) => known.context_length = known.context_length.min(caps.context_length),
                None => *listed = Some(caps),
            }
        }
    }
    models.retain(|name, _| !conflicts.contains(name));
    models.into_values().filter_map(|(_, caps)| caps).collect()
}

/// The Public Pool model that other apps know by this `public-pool/` name.
async fn public_model_for_apps(
    state: &AppState,
    name: &str,
) -> Option<crate::registry::ModelCapabilities> {
    let wanted = ollama_model_name(public_model_alias(name)?);
    public_models_for_apps(state)
        .await
        .into_iter()
        .find(|caps| ollama_model_name(&caps.model_id).eq_ignore_ascii_case(&wanted))
}

fn public_model_name(caps: &crate::registry::ModelCapabilities) -> String {
    format!("{PUBLIC_MODEL_PREFIX}{}", ollama_model_name(&caps.model_id))
}

/// Only a single explicit false value can disable a supplied restrictive header.
/// Duplicate, malformed, empty and non-UTF8 values fail closed.
fn parse_restrictive_header(headers: &HeaderMap, name: &str) -> bool {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return false;
    };
    values.next().is_some()
        || !first.to_str().is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
}

fn parse_truthy_header(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Build a 503 response carrying the human-readable refusal reason.
fn refused_response(reason: &str) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        format!("router refused: {reason}"),
    )
        .into_response();
    if is_retryable_model_refusal(reason) {
        // The model comes back as soon as its helpers do.
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_static(BUSY_RETRY_AFTER_SECS),
        );
    }
    response
}

/// A refusal because a model's trusted-circle slices are not all online.
pub(crate) fn is_quorum_refusal(reason: &str) -> bool {
    reason.starts_with(crate::cluster::quorum::QUORUM_REFUSAL_PREFIX)
}

pub const HEADER_RESOLVED_MODEL: &str = "x-lucid-resolved-model";
const NO_READY_CHAT_MODEL: &str = "No chat model is ready. Start or install a chat model, or wait for an authorized provider or slice quorum.";
const NO_READY_LOCAL_CHAT_MODEL: &str =
    "No on-device chat model is ready for a local-only request.";

fn no_ready_chat_model(local_only: bool) -> &'static str {
    if local_only {
        NO_READY_LOCAL_CHAT_MODEL
    } else {
        NO_READY_CHAT_MODEL
    }
}

fn is_retryable_model_refusal(reason: &str) -> bool {
    is_quorum_refusal(reason) || matches!(reason, NO_READY_CHAT_MODEL | NO_READY_LOCAL_CHAT_MODEL)
}

fn with_resolved_model(mut response: Response, resolved: Option<&str>) -> Response {
    if let Some(alias) =
        resolved.and_then(|alias| crate::registry::normalize_model_alias(alias).ok())
    {
        if let Ok(value) = HeaderValue::from_str(&alias) {
            response.headers_mut().insert(HEADER_RESOLVED_MODEL, value);
        }
    }
    response
}

async fn select_chat_route(
    state: &AppState,
    model: &str,
    local_only: bool,
    requires_tools: bool,
    requires_vision: bool,
) -> (
    RouteDecision,
    Option<crate::registry::ModelCid>,
    Option<String>,
) {
    if !crate::router::is_virtual_chat_alias(model) {
        let (decision, cid) = state
            .router
            .route_with_capabilities(model, local_only, requires_tools, requires_vision)
            .await;
        return (decision, cid, None);
    }
    if let Some(ready) = state
        .router
        .ready_chat_model_with_capabilities(model, local_only, requires_tools, requires_vision)
        .await
    {
        return (
            ready.decision,
            Some(ready.caps.model_cid),
            Some(ready.caps.model_id),
        );
    }
    let reason = no_ready_chat_model(local_only).to_owned();
    (
        RouteDecision {
            local_only,
            via: RouteVia::Refused {
                reason: reason.clone(),
            },
            model_id: model.to_owned(),
            fallback_peers: Vec::new(),
            explanation: reason,
        },
        None,
        None,
    )
}

async fn route_job(
    state: &AppState,
    headers: &HeaderMap,
    model: &str,
    local_only: bool,
    requires_tools: bool,
    requires_vision: bool,
    chat_model: bool,
) -> Result<(RouteDecision, String, Option<String>), Box<Response>> {
    let (decision, cid, resolved) = if chat_model {
        select_chat_route(state, model, local_only, requires_tools, requires_vision).await
    } else {
        let (decision, cid) = state
            .router
            .route_with_capabilities(model, local_only, requires_tools, requires_vision)
            .await;
        (decision, cid, None)
    };
    if let RouteVia::Refused { reason } = &decision.via {
        tracing::info!(model = %sanitize_for_log(model), "router refused HTTP model request");
        if requires_vision && crate::router::is_vision_backend_refusal(reason) {
            return Err(Box::new(invalid_request_response(
                VISION_BACKEND_UNSUPPORTED,
            )));
        }
        if requires_tools && crate::router::tools::is_tool_backend_refusal(reason) {
            return Err(Box::new(invalid_request_response(TOOL_BACKEND_UNSUPPORTED)));
        }
        return Err(Box::new(refused_response(reason)));
    }
    if matches!(&decision.via, RouteVia::PublicPool { .. }) {
        // Ollama clients show the reason only when it is in `error`.
        let body = serde_json::json!({ "error": public_pool_refusal(headers) });
        return Err(Box::new(
            (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response(),
        ));
    }
    let cid = cid.ok_or_else(|| Box::new(refused_response("model CID resolution failed")))?;
    Ok((decision, cid.to_hex(), resolved))
}

fn is_loopback_authority(authority: &Authority) -> bool {
    let host = authority.host();
    if !host.eq_ignore_ascii_case("localhost") && !matches!(host, "127.0.0.1" | "[::1]") {
        return false;
    }
    match authority.as_str().strip_prefix(host) {
        Some("") => true,
        Some(suffix) => suffix.starts_with(':') && authority.port_u16().is_some(),
        None => false,
    }
}

/// Docker Desktop / OrbStack local-container-to-host alias. `.internal` is an
/// ICANN-reserved non-public TLD (cannot be delegated on the public internet),
/// so allowing it on Ollama `/api/*` endpoints lets containerized local clients
/// such as Open WebUI reach a loopback-bound `lucidd` without opening public
/// DNS-rebinding risk. Control routes (`/api/lucid/*`) remain strictly loopback.
fn is_docker_host_alias_authority(authority: &Authority) -> bool {
    let host = authority.host();
    if !host.eq_ignore_ascii_case("host.docker.internal") {
        return false;
    }
    match authority.as_str().strip_prefix(host) {
        Some("") => true,
        Some(suffix) => suffix.starts_with(':') && authority.port_u16().is_some(),
        None => false,
    }
}

async fn require_loopback_host(request: Request, next: Next) -> Response {
    let is_control_route = request.uri().path().starts_with("/api/lucid");
    let authority_allowed = |authority: &Authority| {
        is_loopback_authority(authority)
            || (!is_control_route && is_docker_host_alias_authority(authority))
    };
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host_allowed = hosts
        .next()
        .and_then(|host| Authority::try_from(host.as_bytes()).ok())
        .is_some_and(|host| authority_allowed(&host));
    if !host_allowed
        || hosts.next().is_some()
        || request
            .uri()
            .authority()
            .is_some_and(|authority| !authority_allowed(authority))
    {
        return (StatusCode::FORBIDDEN, "A loopback Host header is required").into_response();
    }
    next.run(request).await
}

/// A bridge credential cannot authenticate any other route, even a public
/// Ollama compatibility endpoint that otherwise needs no authorization.
/// Check before extracting the body and reject duplicate Authorization fields.
async fn bridge_scope_guard(
    State((consumer, loopback_bind)): State<(Arc<crate::consumer::ConsumerControl>, bool)>,
    request: Request,
    next: Next,
) -> Response {
    let is_bridge_route = matches!(
        request.uri().path(),
        "/api/lucid/bridge/register"
            | "/api/lucid/bridge/heartbeat"
            | "/api/lucid/bridge/unregister"
    );
    let mut authorizations = request.headers().get_all(header::AUTHORIZATION).iter();
    let first = authorizations.next();
    if is_bridge_route {
        if !loopback_bind {
            return control_response(
                StatusCode::FORBIDDEN,
                serde_json::json!({"error":"Loopback bridge required."}),
            );
        }
        if authorizations.next().is_some()
            || !first
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    consumer.authorize_bearer(value) || consumer.authorize_bridge_bearer(value)
                })
        {
            return control_response(
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error":"Local bridge authorization required."}),
            );
        }
    } else if first
        .into_iter()
        .chain(authorizations)
        .any(|value| consumer.contains_bridge_credential(value.as_bytes()))
    {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Bridge credentials are restricted to bridge endpoints."}),
        );
    }
    next.run(request).await
}

/// Require the native control token before parsing pairing inputs or returning
/// any local session data. Pairing is unavailable on a non-loopback router.
async fn authorize_pairing(
    State((consumer, loopback_bind)): State<(Arc<crate::consumer::ConsumerControl>, bool)>,
    request: Request,
    next: Next,
) -> Response {
    if !loopback_bind {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": "Loopback pairing is required."}),
        );
    }
    let mut headers = request.headers().get_all(header::AUTHORIZATION).iter();
    if headers
        .next()
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| !consumer.authorize_bearer(value))
        || headers.next().is_some()
    {
        return control_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "Local control authorization required."}),
        );
    }
    next.run(request).await
}

type Pairing = Arc<crate::pairing::PairingControl>;

fn pairing_routes(state: &AppState, loopback_bind: bool) -> Router<AppState> {
    Router::new()
        .route("/api/lucid/pair/nearby", get(handle_pair_nearby))
        .route("/api/lucid/pair/nearby/start", post(handle_pair_start))
        .route("/api/lucid/pair/pending", get(handle_pair_pending))
        .route("/api/lucid/pair/confirm", post(handle_pair_confirm))
        .route("/api/lucid/pair/code/create", post(handle_pair_create_code))
        .route("/api/lucid/pair/code/join", post(handle_pair_join_code))
        .route("/api/lucid/pair/cancel", post(handle_pair_cancel))
        .layer(DefaultBodyLimit::max(1024))
        .layer(Extension(crate::pairing::PairingControl::new(
            state.discovery.clone(),
            state.consumer.clone(),
        )))
        .route_layer(middleware::from_fn_with_state(
            (state.consumer.clone(), loopback_bind),
            authorize_pairing,
        ))
}

pub fn router(state: AppState, loopback_bind: bool) -> Router {
    build_router(state, loopback_bind, None, None, None, None, None, None)
}

pub fn router_with_wasm(
    state: AppState,
    loopback_bind: bool,
    wasm_engine: Option<Arc<crate::wasm_engine::WasmEngine>>,
) -> Router {
    build_router(
        state,
        loopback_bind,
        None,
        None,
        None,
        None,
        None,
        wasm_engine,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_router(
    state: AppState,
    loopback_bind: bool,
    resident_models_provider: Option<ResidentModelsProvider>,
    rpc_traffic: Option<Arc<crate::worker_llama::rpc_peers::RpcTrafficTracker>>,
    telemetry: Option<Arc<TelemetryTracker>>,
    model_activator: Option<ModelActivator>,
    image_engine: Option<Arc<crate::image_engine::ImageEngine>>,
    wasm_engine: Option<Arc<crate::wasm_engine::WasmEngine>>,
) -> Router {
    // Starter models live next to the verified content store they import
    // into; `model_dir` is set only when a llama.cpp worker is live.
    let starter_models = match (&state.artifact_store, &state.verified_model_dir) {
        (Some(store), Some(verified_model_dir)) => Some(Arc::new(
            crate::starter_models::StarterModels::new(crate::starter_models::StarterContext {
                registry: state.registry.clone(),
                node_config: state.node_config.clone(),
                artifact_store: store.clone(),
                verified_model_dir: verified_model_dir.clone(),
                content_plane: state.content_plane.clone(),
                local_llama_worker: state.model_dir.is_some(),
            }),
        )),
        _ => None,
    };
    let monitor = MonitorState {
        loopback_bind,
        telemetry: telemetry.unwrap_or_else(|| Arc::new(TelemetryTracker::default())),
        rpc_traffic,
        resident_models: resident_models_provider.clone(),
        queue: state.router.slot_queue().cloned(),
        model_activator,
        image_engine,
        wasm_engine,
        starter_models,
        in_flight_activation: Arc::new(tokio::sync::Mutex::new(None)),
    };
    let app = Router::new()
        .merge(pairing_routes(&state, loopback_bind))
        .route("/api/chat", post(handle_chat))
        .route("/api/generate", post(handle_generate))
        .route("/api/version", get(handle_version))
        .route("/api/tags", get(handle_tags))
        .route("/api/show", post(handle_show))
        .route(
            "/api/ps",
            get(handle_ps).with_state(resident_models_provider),
        )
        // Embeddings — non-streaming; both the current (`/api/embed`) and the
        // legacy singular-prompt (`/api/embeddings`) request shapes.
        .route("/api/embed", post(handle_embed))
        .route("/api/embeddings", post(handle_embeddings))
        .route("/api/pull", post(handle_pull))
        // OpenAI-compatible chat surface over the same signed pipeline.
        .route(
            "/v1/chat/completions",
            post(openai::handle_chat_completions),
        )
        .route("/v1/models", get(openai::handle_models))
        .route("/api/lucid/capabilities", get(handle_capabilities))
        .route(
            "/api/lucid/capabilities/invoke",
            post(handle_capability_invoke)
                .layer(DefaultBodyLimit::max(MAX_CAPABILITY_HTTP_BODY_BYTES)),
        )
        .route("/api/lucid/challenge", get(handle_readiness_challenge))
        .route("/api/lucid/status", get(handle_consumer_status))
        .route(
            "/api/lucid/public-identity/rotate",
            post(handle_public_identity_rotate),
        )
        .route(
            "/api/lucid/public-pool-stats",
            get(handle_public_pool_stats),
        )
        .route("/api/lucid/peers", get(handle_control_peers))
        .route("/api/lucid/telemetry", get(handle_control_telemetry))
        .route("/api/lucid/probe", get(handle_control_probe))
        .route(
            "/api/lucid/probe/refresh",
            post(handle_control_probe_refresh).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/api/lucid/models", get(handle_control_models))
        .route(
            "/api/lucid/models/activate",
            post(handle_control_activate_model).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/lucid/models/cancel",
            post(handle_control_cancel_model).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/provide",
            post(handle_control_provide).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/lucid/pull",
            post(handle_control_pull).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/lucid/folders",
            post(handle_control_folders).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/lucid/settings",
            post(handle_control_settings).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/lucid/images",
            get(handle_image_status).post(handle_image_config),
        )
        .route("/api/lucid/images/generate", post(handle_image_generate))
        .route(
            "/api/lucid/starter-models",
            get(handle_starter_models_status)
                .post(handle_starter_models_action)
                .layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/lucid/wasm", get(handle_wasm_status))
        .route(
            "/api/lucid/bridge/register",
            post(handle_bridge_register).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/api/lucid/bridge/heartbeat",
            post(handle_bridge_heartbeat).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/bridge/unregister",
            post(handle_bridge_unregister).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/wasm/execute",
            post(handle_wasm_execute).layer(DefaultBodyLimit::max(
                crate::wasm_engine::MAX_WASM_HTTP_BODY_BYTES,
            )),
        )
        .route("/api/lucid/runtime", get(handle_control_runtime))
        .route(
            "/api/lucid/runtime/setup",
            post(handle_control_runtime_setup).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        // `/join` and `/invite` are the desktop app's names; `/enroll` and
        // `/invitations` stay for the CLI and earlier clients. Same handlers.
        .route(
            "/api/lucid/enroll",
            post(handle_consumer_enroll).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/lucid/join",
            post(handle_consumer_enroll).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/lucid/invitations",
            post(handle_create_invitation).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/invite",
            post(handle_create_invitation).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/invite/inspect",
            post(handle_inspect_invitation).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/lucid/peers/revoke",
            post(handle_control_revoke_peer).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/api/lucid/cluster", get(handle_control_cluster))
        .route(
            "/api/lucid/cluster/rebalance",
            post(handle_control_cluster_rebalance).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/lucid/cluster/plan",
            post(handle_control_cluster_plan).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/lucid/cluster/execute",
            post(handle_control_cluster_execute).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/api/lucid/cluster/pin",
            post(handle_control_cluster_pin).layer(DefaultBodyLimit::max(1024)),
        )
        // Health check for liveness probes.
        .route("/", get(|| async { "lucidd ready: see /api/version" }))
        // Log unsupported routes while preserving an honest 404 contract.
        .fallback(unknown)
        .layer(Extension(monitor))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(loopback_cors())
        .layer(middleware::from_fn_with_state(
            (state.consumer.clone(), loopback_bind),
            bridge_scope_guard,
        ))
        .with_state(state);
    if loopback_bind {
        app.layer(middleware::from_fn(require_loopback_host))
    } else {
        app
    }
}

/// Max length of a sanitized log field (SEC-10). A 10 KB request path
/// shouldn't be able to blow up a log line.
const LOG_FIELD_CAP: usize = 256;

/// SEC-10: sanitize an attacker-controlled string before it goes into a
/// log line. Defends against log forging (embedded CR/LF spawning fake log
/// entries) and ANSI/terminal-escape abuse against anyone tailing logs.
///
/// - Drops C0 control bytes (`< 0x20`, includes CR/LF/TAB/NUL) and DEL
///   (`0x7f`).
/// - Replaces the ESC introducer (`0x1b`) — already covered by the C0
///   rule, but called out for clarity — so CSI/OSC sequences can't form.
/// - Caps the result at [`LOG_FIELD_CAP`] chars, appending an ellipsis
///   marker when truncated so the cap is visible in the log.
fn sanitize_for_log(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(LOG_FIELD_CAP));
    let mut count = 0usize;
    for ch in input.chars() {
        // Strip C0 controls (< 0x20) and DEL (0x7f). This covers \r, \n,
        // \t, NUL, and the ESC (0x1b) that introduces ANSI sequences.
        if (ch as u32) < 0x20 || ch == '\u{7f}' {
            continue;
        }
        if count >= LOG_FIELD_CAP {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

/// Convert the router's internal explanation into a response-header-safe
/// public summary. Router explanations contain derived policy summaries, not
/// raw evidence, but this boundary additionally redacts identifier-shaped
/// tokens, removes controls/non-ASCII bytes, collapses whitespace, and applies
/// a hard byte cap before the value reaches either a header or structured log.
fn public_route_explanation(input: &str) -> String {
    let visible = input
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() || ch == ' ' {
                ch
            } else {
                ' '
            }
        })
        .collect::<String>();
    let compact = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut public = String::with_capacity(compact.len().min(MAX_ROUTE_EXPLANATION_BYTES));
    let mut identifier_run = String::new();
    let flush_identifier = |output: &mut String, run: &mut String| {
        if run.len() > 32 {
            output.push_str("[redacted]");
        } else {
            output.push_str(run);
        }
        run.clear();
    };
    for ch in compact.chars() {
        if ch.is_ascii_alphanumeric() {
            identifier_run.push(ch);
        } else {
            flush_identifier(&mut public, &mut identifier_run);
            public.push(ch);
        }
    }
    flush_identifier(&mut public, &mut identifier_run);
    if public.is_empty() {
        public.push_str("routing policy selected this executor");
    }
    if public.len() > MAX_ROUTE_EXPLANATION_BYTES {
        public.truncate(MAX_ROUTE_EXPLANATION_BYTES - 3);
        public.push_str("...");
    }
    public
}

#[cfg(test)]
fn public_routed_via(decision: &RouteDecision) -> Option<String> {
    match decision.via {
        RouteVia::Local => Some("local".to_string()),
        RouteVia::TrustedCircleSharded => Some(
            crate::shard_plan::ShardTrustTier::TrustedCircle
                .trust_label()
                .to_string(),
        ),
        RouteVia::Peer { .. } => Some("peer".to_string()),
        RouteVia::PublicPool { .. } => Some("public-pool".to_string()),
        RouteVia::Refused { .. } => None,
    }
}

fn public_routed_via_for_router(
    router: &crate::router::Router,
    decision: &RouteDecision,
) -> Option<String> {
    match router.route_class_for_decision(decision) {
        crate::public_guard::RouteClass::Local => Some("local".to_string()),
        crate::public_guard::RouteClass::TrustedCircleSharded => Some(
            crate::shard_plan::ShardTrustTier::TrustedCircle
                .trust_label()
                .to_string(),
        ),
        crate::public_guard::RouteClass::TrustedCircle => Some("peer".to_string()),
        crate::public_guard::RouteClass::PublicPool => Some("public-pool".to_string()),
        crate::public_guard::RouteClass::Unknown => None,
    }
}

fn route_class_from_routed_via(routed_via: Option<&str>) -> crate::public_guard::RouteClass {
    match routed_via {
        Some("local") => crate::public_guard::RouteClass::Local,
        Some("trusted-circle-sharded") => crate::public_guard::RouteClass::TrustedCircleSharded,
        Some("peer") => crate::public_guard::RouteClass::TrustedCircle,
        Some(v) if v.starts_with("peer:") => crate::public_guard::RouteClass::TrustedCircle,
        Some("public-pool") => crate::public_guard::RouteClass::PublicPool,
        _ => crate::public_guard::RouteClass::Unknown,
    }
}

fn verification_state_for_result(
    route: crate::public_guard::RouteClass,
    verification: ReceiptVerification,
    trust_label: Option<TrustLabel>,
) -> crate::public_guard::VerificationState {
    use crate::public_guard::{RouteClass, VerificationState};
    let candidate = match (route, verification, trust_label) {
        (RouteClass::Local, _, _) => VerificationState::Local,
        (RouteClass::TrustedCircleSharded, ReceiptVerification::Local, _) => {
            VerificationState::Local
        }
        (_, ReceiptVerification::Verified, Some(TrustLabel::RemoteSpotChecked)) => {
            VerificationState::SpotChecked
        }
        (_, ReceiptVerification::Verified, _) => VerificationState::ReceiptVerified,
        (RouteClass::PublicPool, ReceiptVerification::Pending, _) => {
            VerificationState::CanaryQualified
        }
        _ => VerificationState::Unknown,
    };
    candidate.earned_on(route)
}

fn public_dispatch_error(error: &RouterError) -> &'static str {
    use crate::worker_llama::{HELPER_IN_USE_REFUSAL, HELPER_NOT_CONNECTED_REFUSAL};
    const HELPER_IN_USE: &str =
        "A helper this model needs is in use by another computer. Try again when it is free.";
    const HELPER_NOT_CONNECTED: &str =
        "Remote cluster helper did not attach in time while loading this model. Retry in a moment.";
    match error {
        RouterError::Relay(detail) if detail.contains("not authorized") => {
            "Access is not authorized. Join with a valid network invitation."
        }
        RouterError::Relay(detail) if detail.contains(HELPER_IN_USE_REFUSAL) => HELPER_IN_USE,
        // The second wording comes from nodes on LUCID 0.3.9 and older.
        RouterError::Relay(detail)
            if detail.contains(HELPER_NOT_CONNECTED_REFUSAL)
                || detail.contains("trusted-circle RPC") =>
        {
            HELPER_NOT_CONNECTED
        }
        RouterError::Relay(_) => "Network model request failed. Check your connection or retry.",
        RouterError::Worker(detail) => {
            let detail = detail.to_string();
            let lower = detail.to_ascii_lowercase();
            if detail.contains(HELPER_IN_USE_REFUSAL) {
                HELPER_IN_USE
            } else if detail.contains(HELPER_NOT_CONNECTED_REFUSAL) {
                HELPER_NOT_CONNECTED
            } else if lower.contains("rpc")
                && (lower.contains("allocate") || lower.contains("out of memory"))
            {
                "Cluster helper GPU ran out of memory while loading this model. Close other GPU workloads on your helper or lower its share budget."
            } else if lower.contains("failed to allocate")
                || lower.contains("unable to allocate")
                || lower.contains("out of memory")
            {
                "Local GPU ran out of memory while loading this model. Lower context size, enable q8_0 KV cache, or free GPU memory."
            } else if lower.contains("did not become healthy in time") {
                "Model timed out while loading across the cluster. Try again — weights already cached on helpers will load much faster."
            } else {
                "Local model execution failed."
            }
        }
        RouterError::Refused { .. } => "Request refused by operator policy.",
        RouterError::NoLocalWorker => "No eligible model worker is available.",
        RouterError::RequestTooLarge { .. } => REMOTE_INPUT_TOO_LARGE,
    }
}

/// Every slot and queue position is taken. The `router busy:` prefix is
/// what clients (LUCID Desktop) match on, mirroring `router refused:`.
pub(crate) const BUSY_RESPONSE: &str =
    "router busy: all model slots and the waiting queue are full. Try again in a moment.";
/// A queued job gave up waiting for a slot.
pub(crate) const QUEUE_WAIT_TIMEOUT_RESPONSE: &str =
    "router busy: timed out waiting for an open model slot. Try again in a moment.";
/// Seconds clients should wait before retrying a busy refusal.
pub(crate) const BUSY_RETRY_AFTER_SECS: &str = "5";
pub(crate) const REMOTE_INPUT_TOO_LARGE: &str =
    "input is too large to send to a network peer (peers accept at most 262144 bytes per request); run this model on this device for long contexts";

/// `503 Service Unavailable` + `Retry-After` for a busy refusal.
fn busy_response(message: &str) -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, message.to_string()).into_response();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(BUSY_RETRY_AFTER_SECS),
    );
    response
}

/// Did this job give up in a slot queue (ours, or a serving peer's)? The
/// strings are produced by `router::queue`, never by worker output.
fn queue_wait_timed_out(terminal: &HttpTerminal) -> bool {
    terminal.output_error.is_none()
        && terminal.error.as_deref().is_some_and(|error| {
            error == QUEUE_WAIT_TIMEOUT_REASON
                || error
                    .strip_prefix("serving peer failed: ")
                    .is_some_and(|reason| reason == QUEUE_WAIT_TIMEOUT_REASON)
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpProgressPhase {
    /// Waiting for an execution slot.
    Queued,
    /// Slot acquired: model loading or prompt processing.
    Loading,
}

/// What the HTTP surfaces report for a worker/relay progress event. Built
/// only from strictly parsed fields, so text a peer put in a progress
/// message never reaches a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HttpProgress {
    phase: HttpProgressPhase,
    queue: Option<QueueStatus>,
}

impl HttpProgress {
    fn from_event(progress: &phase_protocol::ProgressUpdate) -> Self {
        match parse_queued_progress(progress) {
            Some(status) => Self {
                phase: HttpProgressPhase::Queued,
                queue: Some(status),
            },
            None if progress.kind == QUEUED_PROGRESS_KIND => Self {
                phase: HttpProgressPhase::Queued,
                queue: None,
            },
            None => Self {
                phase: HttpProgressPhase::Loading,
                queue: None,
            },
        }
    }

    fn phase_str(&self) -> &'static str {
        match self.phase {
            HttpProgressPhase::Queued => "queued",
            HttpProgressPhase::Loading => "loading",
        }
    }

    fn message(&self) -> String {
        match (self.phase, self.queue) {
            (HttpProgressPhase::Queued, Some(status)) => queued_message(status),
            (HttpProgressPhase::Queued, None) => "Waiting for an open slot".to_string(),
            (HttpProgressPhase::Loading, _) => "Preparing the model".to_string(),
        }
    }

    /// The optional `x_lucid_status` object on NDJSON progress frames.
    fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "phase": self.phase_str(),
            "position": self.queue.map(|status| status.position),
            "depth": self.queue.map(|status| status.depth),
            "message": self.message(),
        })
    }

    /// An SSE comment line for OpenAI streams: valid SSE that clients
    /// ignore, keeping proxies and idle timers alive while queued.
    fn sse_comment(&self) -> Frame<Bytes> {
        let line = match self.queue {
            Some(status) => format!(
                ": lucid-status {} position={} depth={}\n\n",
                self.phase_str(),
                status.position,
                status.depth
            ),
            None => format!(": lucid-status {}\n\n", self.phase_str()),
        };
        Frame::data(Bytes::from(line))
    }
}

/// One empty-content NDJSON frame carrying `x_lucid_status`. `/api/chat`
/// frames carry `message.content = ""`; `/api/generate` frames carry
/// `response = ""`, so no client ever appends status text to a reply.
fn ndjson_status_frame(model: &str, progress: &HttpProgress, chat: bool) -> Option<Frame<Bytes>> {
    let mut value = serde_json::json!({
        "model": model,
        "created_at": rfc3339_now(),
        "done": false,
        "x_lucid_status": progress.status_json(),
    });
    if chat {
        value["message"] = serde_json::json!({ "role": "assistant", "content": "" });
    } else {
        value["response"] = serde_json::json!("");
    }
    let mut bytes = serde_json::to_vec(&value).ok()?;
    bytes.push(b'\n');
    Some(Frame::data(Bytes::from(bytes)))
}

async fn unknown(req: axum::http::Request<Body>) -> impl IntoResponse {
    // SEC-10: log only the path (not query/fragment), sanitized + capped.
    // The method is from a fixed HTTP enum, not attacker-shaped free text.
    let path = sanitize_for_log(req.uri().path());
    tracing::warn!(method = %req.method(), path = %path, "unimplemented endpoint");
    StatusCode::NOT_FOUND
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub const HEADER_LUCID_SERVER: &str = "x-lucid-server";

async fn handle_version() -> impl IntoResponse {
    (
        [(HEADER_LUCID_SERVER, HeaderValue::from_static("lucidd"))],
        Json(VersionResponse {
            version: env!("CARGO_PKG_VERSION"),
        }),
    )
}

fn authorize_control(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if state.consumer.authorize_bearer(authorization) {
        None
    } else {
        Some(control_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "Local control authorization required."}),
        ))
    }
}

fn control_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut response = (status, Json(value)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct ReadinessChallenge {
    nonce: String,
}

// Desktop checks this proof before sending its first authenticated request.
async fn handle_readiness_challenge(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    Query(ReadinessChallenge { nonce }): Query<ReadinessChallenge>,
) -> Response {
    if !monitor.loopback_bind {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !(32..=64).contains(&nonce.len()) || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({"hmac": state.consumer.readiness_hmac(&nonce)}),
    )
}

fn bridge_response(result: Result<(), crate::capability_bridge::BridgeError>) -> Response {
    use crate::capability_bridge::BridgeError;
    match result {
        Ok(()) => control_response(StatusCode::OK, serde_json::json!({"ok": true})),
        Err(error) => {
            let status = match error {
                BridgeError::Unavailable => StatusCode::NOT_FOUND,
                BridgeError::ProviderLimit => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_REQUEST,
            };
            control_response(
                status,
                serde_json::json!({"ok":false,"error": error.to_string()}),
            )
        }
    }
}

async fn handle_bridge_register(
    State(state): State<AppState>,
    Json(request): Json<crate::capability_bridge::BridgeRegistration>,
) -> Response {
    bridge_response(state.consumer.bridge_registry().register(request))
}

async fn handle_bridge_heartbeat(
    State(state): State<AppState>,
    Json(request): Json<crate::capability_bridge::BridgeProviderId>,
) -> Response {
    bridge_response(
        state
            .consumer
            .bridge_registry()
            .heartbeat(&request.provider_id),
    )
}

async fn handle_bridge_unregister(
    State(state): State<AppState>,
    Json(request): Json<crate::capability_bridge::BridgeProviderId>,
) -> Response {
    bridge_response(
        state
            .consumer
            .bridge_registry()
            .unregister(&request.provider_id),
    )
}

/// These capability APIs are private control operations, not a second public
/// ingress. Explicit loopback binding is required as well as the control token.
fn capability_gate(
    state: &AppState,
    monitor: &MonitorState,
    headers: &HeaderMap,
) -> Option<Response> {
    if !monitor.loopback_bind || state.tor_socks5_proxy.is_some() {
        return Some(control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"ok":false,"error":"Capability API requires local control"}),
        ));
    }
    authorize_control(state, headers)
}

async fn native_capability_descriptors(
    state: &AppState,
    monitor: &MonitorState,
) -> Vec<phase_protocol::CapabilityDescriptor> {
    use phase_protocol::{CapabilityDescriptor, ShareScope};
    let mut descriptors = monitor
        .image_engine
        .as_ref()
        .map(|engine| engine.capability_descriptors())
        .unwrap_or_default();
    // Resolve against the real worker and live policy; cached remote models
    // and sharded coordinators are not on-device native capability offers.
    for model in state.registry.local_models() {
        if !model.supports_chat() {
            continue;
        }
        let (decision, _) = state
            .router
            .route_with_capabilities(&model.model_id, true, false, false)
            .await;
        if !matches!(decision.via, RouteVia::Local) {
            continue;
        }
        let text = CapabilityDescriptor {
            capability_id: "text.generate".into(),
            model_id: model.model_id.clone(),
            display_name: model.model_id.clone(),
            input_mimes: Vec::new(),
            output_mime: "text/plain".into(),
            max_input_bytes: 64 * 1024,
            max_output_bytes: 1024 * 1024,
            estimated_memory_mib: 0,
            public_share_eligible: false,
            share_scope: ShareScope::LocalOnly,
        };
        if model.supports_vision() {
            descriptors.push(CapabilityDescriptor {
                capability_id: "image.describe".into(),
                input_mimes: vec!["image/png".into(), "image/jpeg".into()],
                max_input_bytes: MAX_HTTP_INPUT_BYTES as u64,
                ..text.clone()
            });
        }
        descriptors.push(text);
    }
    descriptors
        .sort_by(|a, b| (&a.capability_id, &a.model_id).cmp(&(&b.capability_id, &b.model_id)));
    descriptors
}

fn native_capability_provider_name(
    descriptor: &phase_protocol::CapabilityDescriptor,
) -> &'static str {
    if descriptor.capability_id == "image.generate" {
        "LUMEN"
    } else {
        "LUCID"
    }
}

fn capability_catalog_entry(
    descriptor: &phase_protocol::CapabilityDescriptor,
    provider_name: &str,
    route: &str,
    source: &str,
) -> serde_json::Value {
    let mut value = serde_json::to_value(descriptor).expect("serializable descriptor");
    value["provider_name"] = serde_json::json!(provider_name);
    value["route"] = serde_json::json!(route);
    value["source"] = serde_json::json!(source);
    value
}

async fn handle_capabilities(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = capability_gate(&state, &monitor, &headers) {
        return response;
    }
    let bridge = state.consumer.bridge_registry();
    let mut capabilities = native_capability_descriptors(&state, &monitor)
        .await
        .iter()
        .map(|descriptor| {
            capability_catalog_entry(
                descriptor,
                native_capability_provider_name(descriptor),
                "local",
                "native",
            )
        })
        .collect::<Vec<_>>();
    for candidate in bridge.all_candidates() {
        capabilities.push(capability_catalog_entry(
            &candidate.descriptor,
            &candidate.provider_name,
            "local",
            "bridge",
        ));
    }
    for candidate in state.router.remote_capabilities().await {
        let route = match candidate.tier {
            crate::router::PeerTier::TrustedCircle => "trusted-circle",
            crate::router::PeerTier::PublicPool => "public-pool",
            crate::router::PeerTier::Local => continue,
        };
        capabilities.push(capability_catalog_entry(
            &candidate.descriptor,
            &candidate.provider_name,
            route,
            "peer",
        ));
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({"ok":true,"capabilities":capabilities,"bridged_providers":bridge.providers()}),
    )
}

fn capability_matches(
    request: &phase_protocol::CapabilityRequest,
    descriptor: &phase_protocol::CapabilityDescriptor,
) -> bool {
    request.capability_id == descriptor.capability_id
        && request
            .model_id
            .as_ref()
            .is_none_or(|model| model == &descriptor.model_id)
}

fn capability_error(status: StatusCode, error: &str) -> Response {
    control_response(status, serde_json::json!({"ok":false,"error":error}))
}

fn capability_preflight_eligible(
    result: Result<(), crate::router::CapabilityPreflightError>,
) -> Result<bool, Box<Response>> {
    use crate::router::CapabilityPreflightError;
    match result {
        Ok(()) => Ok(true),
        Err(CapabilityPreflightError::InvalidInput) => Ok(false),
        Err(CapabilityPreflightError::TransportUnavailable) => Err(Box::new(capability_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Public Pool ephemeral transport is unavailable",
        ))),
    }
}

async fn public_ephemeral_active(state: &AppState) -> bool {
    match state.router.public_transport() {
        Some(transport) if state.node_config.public_consume_enabled() => transport.active().await,
        _ => false,
    }
}

/// This guard runs before any user payload is submitted to a remote peer.
fn public_capability_approval(
    request: &phase_protocol::CapabilityRequest,
    provider_count: usize,
) -> Option<Response> {
    if provider_count == 0 || request.allow_public_pool == Some(true) {
        return None;
    }
    Some(control_response(
        StatusCode::PRECONDITION_REQUIRED,
        serde_json::json!({
            "ok":false,"error":"public_pool_approval_required","public_fallback_available":true,
            "capability_id":request.capability_id,"provider_count":provider_count
        }),
    ))
}

fn capability_result(
    descriptor: &phase_protocol::CapabilityDescriptor,
    provider_name: &str,
    route: &'static str,
    verification: &'static str,
    output: phase_protocol::CapabilityOutput,
) -> Response {
    let mut result = serde_json::to_value(output).expect("serializable capability output");
    result["ok"] = serde_json::json!(true);
    result["capability_id"] = serde_json::json!(descriptor.capability_id);
    result["model_id"] = serde_json::json!(descriptor.model_id);
    result["route"] = serde_json::json!(route);
    result["verification"] = serde_json::json!(verification);
    result["provider_name"] = serde_json::json!(provider_name);
    let mut response = control_response(StatusCode::OK, result);
    response
        .headers_mut()
        .insert(HEADER_ROUTE, HeaderValue::from_static(route));
    response
        .headers_mut()
        .insert(HEADER_VERIFICATION, HeaderValue::from_static(verification));
    response
}

async fn invoke_native_capability(
    state: &AppState,
    monitor: &MonitorState,
    descriptor: &phase_protocol::CapabilityDescriptor,
    request: phase_protocol::CapabilityRequest,
) -> Result<phase_protocol::CapabilityOutput, String> {
    request.validate_for(descriptor)?;
    if descriptor.capability_id == "image.generate" {
        return monitor
            .image_engine
            .as_ref()
            .ok_or_else(|| "Image engine unavailable".to_owned())?
            .invoke_capability(
                descriptor,
                request,
                crate::router::queue::QueueCaller::Local,
            )
            .await;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TextParams {
        prompt: String,
        max_tokens: Option<u32>,
    }
    let params = serde_json::from_value::<TextParams>(request.params)
        .map_err(|_| "Invalid text capability parameters".to_owned())?;
    if descriptor.capability_id == "image.describe" && request.input_base64.is_none() {
        return Err("Vision capability requires an image".into());
    }
    if descriptor.capability_id == "text.generate" && request.input_base64.is_some() {
        return Err("Text capability does not accept an image".into());
    }
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_LOCAL_ONLY, HeaderValue::from_static("true"));
    let start = std::time::Instant::now();
    // Preserve all established chat validation, local-only routing, queue
    // admission, output validation and receipt handling.
    let response = handle_chat(
        State(state.clone()),
        Extension(monitor.clone()),
        headers,
        Json(ChatRequest {
            model: descriptor.model_id.clone(),
            messages: vec![WireMessage {
                role: "user".into(),
                content: params.prompt,
                images: request.input_base64.into_iter().collect(),
                tool_calls: vec![],
                tool_call_id: None,
                tool_name: None,
                name: None,
                thinking: None,
            }],
            stream: Some(false),
            keep_alive: None,
            options: params
                .max_tokens
                .map(|tokens| serde_json::json!({"num_predict":tokens})),
            format: None,
            tools: None,
            tool_choice: None,
            think: None,
        }),
    )
    .await;
    if !response.status().is_success() {
        return Err("Local text execution failed".into());
    }
    let bytes = axum::body::to_bytes(response.into_body(), MAX_HTTP_BODY_BYTES)
        .await
        .map_err(|_| "Invalid local text result".to_owned())?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid local text result".to_owned())?;
    let text = value["message"]["content"]
        .as_str()
        .ok_or_else(|| "Invalid local text result".to_owned())?;
    phase_protocol::CapabilityOutput::from_payload(
        descriptor,
        "text/plain".into(),
        Some(text.to_owned()),
        None,
        start.elapsed().as_millis() as u64,
    )
}

async fn handle_capability_invoke(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    request: Request,
) -> Response {
    if let Some(response) = capability_gate(&state, &monitor, request.headers()) {
        return response;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_CAPABILITY_HTTP_BODY_BYTES).await else {
        return capability_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Capability request too large",
        );
    };
    let Ok(request) = serde_json::from_slice::<phase_protocol::CapabilityRequest>(&bytes) else {
        return capability_error(StatusCode::BAD_REQUEST, "Invalid capability request");
    };
    if request.capability_id.is_empty()
        || request.capability_id.len() > 80
        || !request.params.is_object()
    {
        return capability_error(StatusCode::BAD_REQUEST, "Invalid capability request");
    }
    // Never retry a failed invocation at a lower-trust provider: it may have
    // already executed, and its payload may be private.
    if let Some(descriptor) = native_capability_descriptors(&state, &monitor)
        .await
        .into_iter()
        .find(|descriptor| capability_matches(&request, descriptor))
    {
        if request.validate_for(&descriptor).is_err() {
            return capability_error(StatusCode::BAD_REQUEST, "Invalid capability input");
        }
        return match invoke_native_capability(&state, &monitor, &descriptor, request).await {
            Ok(output) => capability_result(
                &descriptor,
                native_capability_provider_name(&descriptor),
                "local",
                "local",
                output,
            ),
            Err(_) => {
                capability_error(StatusCode::BAD_GATEWAY, "Local capability execution failed")
            }
        };
    }
    let bridge = state.consumer.bridge_registry();
    if let Some(candidate) = bridge
        .candidates(&request.capability_id, request.model_id.as_deref())
        .into_iter()
        .next()
    {
        if request.validate_for(&candidate.descriptor).is_err() {
            return capability_error(StatusCode::BAD_REQUEST, "Invalid capability input");
        }
        if !matches!(
            state
                .policy
                .should_serve_self(&candidate.descriptor.model_id),
            crate::policy::PolicyDecision::Allow
        ) {
            return capability_error(StatusCode::SERVICE_UNAVAILABLE, "Local compute is paused");
        }
        let Some(queue) = state.router.slot_queue() else {
            return capability_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Bridge execution unavailable",
            );
        };
        return match bridge
            .invoke(
                &candidate,
                request.params,
                request.input_mime,
                request.input_base64,
                queue,
                crate::router::queue::QueueCaller::Local,
            )
            .await
        {
            Ok(output) => capability_result(
                &candidate.descriptor,
                &candidate.provider_name,
                "local",
                "local",
                output,
            ),
            Err(_) => capability_error(
                StatusCode::BAD_GATEWAY,
                "Local bridge capability execution failed",
            ),
        };
    }
    if parse_local_only(&parts.headers) {
        return capability_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "No local capability provider available",
        );
    }
    let candidates = state
        .router
        .remote_capabilities()
        .await
        .into_iter()
        .filter(|candidate| capability_matches(&request, &candidate.descriptor))
        .collect::<Vec<_>>();
    // Preserve trust ordering even when a matching private provider rejects the
    // input. Invalid private requests must not become public fallback prompts.
    let tier = if candidates
        .iter()
        .any(|candidate| candidate.tier == crate::router::PeerTier::TrustedCircle)
    {
        crate::router::PeerTier::TrustedCircle
    } else {
        crate::router::PeerTier::PublicPool
    };
    if tier == crate::router::PeerTier::PublicPool
        && state.node_config.public_consume_enabled()
        && !public_ephemeral_active(&state).await
    {
        return capability_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Public Pool ephemeral transport is unavailable",
        );
    }
    let matching = candidates.iter().filter(|candidate| candidate.tier == tier);
    let mut eligible = Vec::new();
    for candidate in matching.clone() {
        match capability_preflight_eligible(
            state
                .router
                .preflight_remote_capability(candidate, &request)
                .await,
        ) {
            Ok(true) => eligible.push(candidate),
            Ok(false) => {}
            Err(response) => return *response,
        }
    }
    let Some(candidate) = eligible.first().copied() else {
        return if matching.count() == 0 {
            capability_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "No capability provider available",
            )
        } else {
            capability_error(StatusCode::BAD_REQUEST, "Invalid remote capability input")
        };
    };
    if tier == crate::router::PeerTier::PublicPool {
        let count = eligible
            .iter()
            .map(|candidate| candidate.peer)
            .collect::<std::collections::HashSet<_>>()
            .len();
        if let Some(response) = public_capability_approval(&request, count) {
            return response;
        }
    }
    let route = if candidate.tier == crate::router::PeerTier::TrustedCircle {
        "trusted-circle"
    } else {
        "public-pool"
    };
    match state
        .router
        .invoke_remote_capability(candidate, request)
        .await
    {
        Ok(output) => capability_result(
            &candidate.descriptor,
            &candidate.provider_name,
            route,
            "receipt-verified",
            output,
        ),
        Err(_) => capability_error(
            StatusCode::BAD_GATEWAY,
            "Remote capability execution failed",
        ),
    }
}

async fn handle_image_status(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    if state.tor_socks5_proxy.is_some() {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Image execution is disabled in Tor mode"}),
        );
    }
    let Some(engine) = monitor.image_engine else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Image execution is disabled in this node mode"}),
        );
    };
    match engine.status() {
        Ok(status) => control_response(StatusCode::OK, status),
        Err(_) => control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Invalid image configuration"}),
        ),
    }
}

async fn handle_image_config(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    request: axum::extract::Request,
) -> Response {
    if let Some(response) = authorize_control(&state, request.headers()) {
        return response;
    }
    if state.tor_socks5_proxy.is_some() {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Image execution is disabled in Tor mode"}),
        );
    }
    let Some(engine) = monitor.image_engine else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Image execution is disabled in this node mode"}),
        );
    };
    let bytes = match axum::body::to_bytes(request.into_body(), 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return control_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                serde_json::json!({"error":"Image configuration too large"}),
            )
        }
    };
    let update = match serde_json::from_slice::<crate::image_engine::ConfigUpdate>(&bytes) {
        Ok(update) => update,
        Err(_) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error":"Invalid image configuration update"}),
            )
        }
    };
    match engine
        .update(update, state.tor_socks5_proxy.is_some())
        .await
    {
        Ok(status) => control_response(StatusCode::OK, status),
        Err(error) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error":error.to_string()}),
        ),
    }
}

/// Memory, Trusted-Circle pool and disk facts used to badge and recommend
/// starter models.
async fn starter_device_capacity(state: &AppState) -> crate::starter_models::DeviceCapacity {
    let probe = current_or_fresh_probe(state).await;
    crate::starter_models::DeviceCapacity {
        local_model_bytes: probe.hardware.recommended_max_model_bytes,
        pool_bytes: state
            .router
            .cluster_quorum()
            .map(|quorum| quorum.pool_summary().total_pool_bytes)
            .unwrap_or(0),
        free_disk_bytes: probe.hardware.free_disk_bytes,
    }
}

/// Shared gate for `/api/lucid/starter-models`: control token, Tor
/// fail-closed, and a configured content store.
fn starter_models_gate(
    state: &AppState,
    monitor: &MonitorState,
    headers: &HeaderMap,
) -> Result<Arc<crate::starter_models::StarterModels>, Box<Response>> {
    if let Some(response) = authorize_control(state, headers) {
        return Err(Box::new(response));
    }
    if state.tor_socks5_proxy.is_some() {
        return Err(Box::new(control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Starter model downloads are disabled in Tor mode"}),
        )));
    }
    monitor.starter_models.clone().ok_or_else(|| {
        Box::new(control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Starter models need a local model store on this node"}),
        ))
    })
}

async fn handle_starter_models_status(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    let starters = match starter_models_gate(&state, &monitor, &headers) {
        Ok(starters) => starters,
        Err(response) => return *response,
    };
    let capacity = starter_device_capacity(&state).await;
    control_response(StatusCode::OK, starters.status(capacity).await)
}

async fn handle_starter_models_action(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    request: axum::extract::Request,
) -> Response {
    let starters = match starter_models_gate(&state, &monitor, request.headers()) {
        Ok(starters) => starters,
        Err(response) => return *response,
    };
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), 4 * 1024).await else {
        return control_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({"error":"Starter model request too large"}),
        );
    };
    let Ok(action) = serde_json::from_slice::<crate::starter_models::StarterAction>(&bytes) else {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error":"Invalid starter model request"}),
        );
    };
    let mut capacity = starter_device_capacity(&state).await;
    if matches!(
        action,
        crate::starter_models::StarterAction::Download { .. }
    ) {
        // The cached probe predates earlier downloads: measure disk now.
        let fresh = starters.fresh_free_disk_bytes().await;
        if fresh > 0 {
            capacity.free_disk_bytes = fresh;
        }
    }
    match starters
        .apply(action, state.tor_socks5_proxy.is_some(), capacity)
        .await
    {
        Ok(()) => control_response(StatusCode::OK, starters.status(capacity).await),
        Err(error) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error":error.to_string()}),
        ),
    }
}

async fn handle_image_generate(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    request: axum::extract::Request,
) -> Response {
    if let Some(response) = authorize_control(&state, request.headers()) {
        return response;
    }
    if state.tor_socks5_proxy.is_some() {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Image execution is disabled in Tor mode"}),
        );
    }
    let Some(engine) = monitor.image_engine else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Image execution is disabled in this node mode"}),
        );
    };
    let bytes =
        match axum::body::to_bytes(request.into_body(), crate::image_engine::MAX_IMAGE_REQUEST)
            .await
        {
            Ok(bytes) => bytes,
            Err(_) => {
                return control_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    serde_json::json!({"error":"Image request too large"}),
                )
            }
        };
    let request = match serde_json::from_slice::<crate::image_engine::GenerateRequest>(&bytes) {
        Ok(request) => request,
        Err(_) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error":"Invalid image request"}),
            )
        }
    };
    match engine.start(request).await {
        Ok(mut rx) => {
            let stream = async_stream::stream! {
                while let Some(event) = rx.recv().await {
                    let mut bytes = serde_json::to_vec(&event).unwrap_or_default();
                    bytes.push(b'\n');
                    yield Ok::<_, std::convert::Infallible>(bytes::Bytes::from(bytes));
                }
            };
            let mut response = axum::body::Body::from_stream(stream).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-ndjson"),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => {
            let mut response = control_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":error.to_string()}),
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            response
        }
    }
}

async fn handle_wasm_status(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let status = if state.tor_socks5_proxy.is_some() {
        crate::wasm_engine::WasmStatusResponse::disabled(true)
    } else if let Some(engine) = &monitor.wasm_engine {
        engine.status()
    } else {
        crate::wasm_engine::WasmStatusResponse::disabled(false)
    };
    control_response(
        StatusCode::OK,
        serde_json::to_value(status).unwrap_or_default(),
    )
}

async fn handle_wasm_execute(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    request: axum::extract::Request,
) -> Response {
    if let Some(response) = authorize_control(&state, request.headers()) {
        return response;
    }
    if state.tor_socks5_proxy.is_some() {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error": "Local WASM compute is disabled in Tor mode."}),
        );
    }
    let Some(engine) = monitor.wasm_engine else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error": "Local WASM compute is disabled."}),
        );
    };
    let bytes = match axum::body::to_bytes(
        request.into_body(),
        crate::wasm_engine::MAX_WASM_HTTP_BODY_BYTES,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(_) => {
            return control_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                serde_json::json!({"error": "WASM execute request body exceeds size limit."}),
            );
        }
    };
    let payload: crate::wasm_engine::WasmExecuteRequest = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "Invalid WASM execute request."}),
            );
        }
    };

    match engine.execute(payload).await {
        Ok(result) => {
            let status = if result.completion == phase_protocol::Completion::Stop {
                StatusCode::OK
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            control_response(status, serde_json::to_value(result).unwrap_or_default())
        }
        Err(error) => {
            use crate::wasm_engine::WasmEngineError;
            let status = match error {
                WasmEngineError::BadRequest(_) => StatusCode::BAD_REQUEST,
                WasmEngineError::ModuleNotApproved => StatusCode::FORBIDDEN,
                WasmEngineError::Paused
                | WasmEngineError::Capacity
                | WasmEngineError::ArtifactUnavailable
                | WasmEngineError::Cancelled => StatusCode::SERVICE_UNAVAILABLE,
                WasmEngineError::ReceiptVerificationFailed | WasmEngineError::Internal => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            let mut response =
                control_response(status, serde_json::json!({"error": error.to_string()}));
            if matches!(error, WasmEngineError::Capacity) {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            }
            response
        }
    }
}

async fn handle_consumer_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let snapshot = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        state.discovery.reachability_snapshot(),
    )
    .await
    .ok()
    .and_then(|res| res.ok());
    let peers = snapshot
        .as_ref()
        .map(|s| control_peer_entries(&state, s.connections.clone()))
        .unwrap_or_default();
    let peer_count = peers.len();
    let authorized_peer_count = peers.iter().filter(|p| p.authorized).count();
    let active_path = snapshot
        .as_ref()
        .map(|s| format!("{:?}", s.active_path).to_ascii_lowercase())
        .unwrap_or_else(|| "none".to_string());
    let connection = if peer_count > 0 {
        "connected"
    } else if state.started_at.elapsed() < std::time::Duration::from_secs(15) {
        "connecting"
    } else {
        "offline"
    };
    let mut cids = std::collections::HashSet::new();
    for model in state.registry.local_installed_async().await {
        cids.insert(model.model_cid);
    }
    for model in state.registry.local_models_async().await {
        cids.insert(model.model_cid);
    }
    for model in state.registry.cached_network_models().await {
        cids.insert(model.caps.model_cid);
    }
    let node_cfg = state.node_config.snapshot();
    let policy_cfg = state.policy.config();
    let policy_state = state.policy.state();
    let paused_reason =
        if policy_cfg.manual_pause && (node_cfg.providing_enabled || node_cfg.cluster_enabled) {
            Some("manual_pause")
        } else if policy_cfg.auto_pause_on_battery && policy_state.on_battery == Some(true) {
            Some("battery")
        } else if let (Some(limit), Some(temp)) = (
            policy_cfg.auto_pause_on_thermal_threshold_c,
            policy_state.temperature_c,
        ) {
            (temp >= limit).then_some("thermal")
        } else {
            None
        };

    let tor_socks5_active = state.tor_socks5_proxy.is_some();
    let public_ephemeral_active = public_ephemeral_active(&state).await;
    let public_pool_stats = state.router.public_pool_network_stats().await;
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "state": connection,
            "peer_count": peer_count,
            "authorized_peer_count": authorized_peer_count,
            "active_path": active_path,
            "model_count": cids.len(),
            "enrollment": state.consumer.enrollment_status(),
            "onboarding_completed": node_cfg.onboarding_completed,
            "auto_discover_local_models": node_cfg.auto_discover_local_models,
            "providing_enabled": if tor_socks5_active { false } else { node_cfg.providing_enabled },
            "cluster_enabled": if tor_socks5_active { false } else { node_cfg.cluster_enabled },
            "public_consume_enabled": node_cfg.public_consume_enabled,
            "public_consume_apps_enabled": node_cfg.public_consume_apps_enabled,
            "public_ephemeral_active": public_ephemeral_active,
            "public_donate_enabled": if tor_socks5_active { false } else { node_cfg.public_donate_enabled },
            "public_donate_cluster_models": !tor_socks5_active && node_cfg.public_donate_cluster_models,
            "public_donate_bridged_capabilities": !tor_socks5_active && node_cfg.public_donate_bridged_capabilities,
            "public_pool_stats": public_pool_stats,
            "tor_socks5_active": tor_socks5_active,
            "tor_socks5_proxy": state.tor_socks5_proxy,
            "device_name": node_cfg.device_name,
            "cluster_helper_budget_bytes": node_cfg.cluster_helper_budget_bytes,
            "cluster_spread_mode": node_cfg.cluster_spread_mode,
            "cluster_pause_on_relayed": node_cfg.cluster_pause_on_relayed,
            "cluster_exclude_local": node_cfg.cluster_exclude_local,
            "cluster_gpu_order": node_cfg.cluster_gpu_order,
            "disk_budget_bytes": node_cfg.disk_budget_bytes,
            "peer_labels": node_cfg.peer_labels,
            "providing_models": node_cfg.approved_provide_models,
            "pinned_cluster_models": node_cfg.pinned_cluster_models,
            "paused_reason": paused_reason,
            "policy": {
                "manual_pause": policy_cfg.manual_pause,
                "auto_pause_on_battery": policy_cfg.auto_pause_on_battery,
                "thermal_limit_c": policy_cfg.auto_pause_on_thermal_threshold_c,
                "max_concurrent_remote_jobs": policy_cfg.max_concurrent_remote_jobs,
            }
        }),
    )
}

/// Rotate only the separate, in-memory public consumer transport. Never
/// accept this control operation on non-loopback listeners, or return the
/// ephemeral peer ID (including in error text).
async fn handle_public_identity_rotate(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if !monitor.loopback_bind {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Public identity rotation requires local control"}),
        );
    }
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let _mutation_guard = state.node_config.lock_mutations().await;
    if !state.node_config.public_consume_enabled() {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({"error":"Public Pool consumption is disabled"}),
        );
    }
    let Some(transport) = state.router.public_transport() else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error":"Public Pool ephemeral transport is unavailable"}),
        );
    };
    use crate::public_guard::PublicRotationError;
    match transport.rotate().await {
        Ok(()) => {}
        Err(PublicRotationError::Unsupported) => {
            return control_response(
                StatusCode::CONFLICT,
                serde_json::json!({"error":"Public Pool ephemeral identity cannot be rotated in this node mode"}),
            )
        }
        Err(PublicRotationError::Unavailable) => {
            return control_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":"Public Pool ephemeral transport is unavailable"}),
            )
        }
        Err(PublicRotationError::RateLimited) => {
            return control_response(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({"error":"Public Pool identity rotation is rate limited; try again in 5 seconds"}),
            )
        }
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({"public_ephemeral_active":transport.active().await}),
    )
}

/// Loopback-only, PII-free aggregate statistics for the Public Community Pool
/// (no PeerIds, IPs, or raw hardware identifiers). Used by the stateless web
/// chat gateway to display live pooled GPU capacity and latency.
async fn handle_public_pool_stats(State(state): State<AppState>) -> Response {
    let stats = state.router.public_pool_network_stats().await;
    control_response(StatusCode::OK, serde_json::json!(stats))
}

#[derive(Serialize)]
struct ControlPeer {
    peer_id: String,
    path: String,
    authorized: bool,
    enrollment_direction: String,
}

fn reachability_path_priority(path: ReachabilityPath) -> u8 {
    match path {
        ReachabilityPath::Direct => 3,
        ReachabilityPath::Dcutr => 2,
        ReachabilityPath::Relayed => 1,
        ReachabilityPath::Unknown => 0,
    }
}

/// Collapse multiple active libp2p connections (`ConnectionId`s) to the same
/// remote `PeerId` into a single peer entry, preserving the best path
/// (`direct > dcutr > relayed > unknown`).
fn dedupe_peer_connections(
    connections: Vec<ReachabilityConnection>,
) -> Vec<ReachabilityConnection> {
    let mut best_by_peer: std::collections::BTreeMap<String, ReachabilityConnection> =
        std::collections::BTreeMap::new();
    for conn in connections {
        let key = conn.peer_id.to_string();
        match best_by_peer.get(&key) {
            Some(existing)
                if reachability_path_priority(existing.path)
                    >= reachability_path_priority(conn.path) => {}
            _ => {
                best_by_peer.insert(key, conn);
            }
        }
    }
    best_by_peer.into_values().collect()
}

fn control_peer_entries(
    state: &AppState,
    connections: Vec<ReachabilityConnection>,
) -> Vec<ControlPeer> {
    let authorized = state.consumer.authorized_circle_peers(&state.policy);
    dedupe_peer_connections(connections)
        .into_iter()
        .map(|connection| {
            let direction = state
                .consumer
                .peer_enrollment_direction(&connection.peer_id, &state.policy);
            ControlPeer {
                peer_id: connection.peer_id.to_string(),
                path: format!("{:?}", connection.path).to_ascii_lowercase(),
                authorized: authorized.contains(&connection.peer_id),
                enrollment_direction: direction.to_string(),
            }
        })
        .collect()
}

fn sorted_enrolled_circle_peers(state: &AppState) -> Vec<String> {
    let mut peers: Vec<String> = state
        .consumer
        .authorized_circle_peers(&state.policy)
        .into_iter()
        .map(|peer_id| peer_id.to_string())
        .collect();
    peers.sort();
    peers
}

async fn handle_control_peers(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let snapshot = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        state.discovery.reachability_snapshot(),
    )
    .await
    .ok()
    .and_then(|res| res.ok());

    let (active_path, nat, peers) = match snapshot {
        Some(snap) => (
            format!("{:?}", snap.active_path).to_ascii_lowercase(),
            format!("{:?}", snap.nat).to_ascii_lowercase(),
            control_peer_entries(&state, snap.connections),
        ),
        None => ("none".to_string(), "unknown".to_string(), Vec::new()),
    };
    let enrolled_peers = sorted_enrolled_circle_peers(&state);

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "peer_count": peers.len(),
            "active_path": active_path,
            "nat": nat,
            "peers": peers,
            "enrolled_peers": enrolled_peers,
            "recent_joins": state.consumer.recent_joins(),
        }),
    )
}

/// Strictly non-traceable, metadata-only live telemetry for the floating
/// Activity Monitor window. Never exposes prompt/reply text, IP addresses,
/// hostnames, PeerIds, file paths, or commitment hashes.
async fn handle_control_telemetry(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }

    let (active_requests, recent_requests) = monitor.telemetry.snapshot();
    let node_cfg = state.node_config.snapshot();
    let probe = state.cached_probe.read().await.clone();
    let local_backend = probe
        .as_ref()
        .map(|p| p.hardware.gpu_backend.clone())
        .unwrap_or_else(|| "local".to_string());

    let peer_paths: std::collections::HashMap<PeerId, String> = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        state.discovery.reachability_snapshot(),
    )
    .await
    .ok()
    .and_then(|res| res.ok())
    .map(|snap| {
        dedupe_peer_connections(snap.connections)
            .into_iter()
            .map(|c| (c.peer_id, format!("{:?}", c.path).to_ascii_lowercase()))
            .collect()
    })
    .unwrap_or_default();

    let traffic_rows = monitor
        .rpc_traffic
        .as_ref()
        .map(|t| t.snapshot())
        .unwrap_or_default();
    let helper_count = traffic_rows.len();
    let (helper_pcts, local_slice_pct) =
        compute_slice_percentages(node_cfg.cluster_tensor_split.as_deref(), helper_count);

    let resident_models: Vec<String> = match monitor.resident_models.as_ref() {
        Some(provider) => provider().await.into_iter().map(|m| m.name).collect(),
        None => Vec::new(),
    };
    // Prefer actively loading / in-flight request models ahead of resident
    // models so the Activity Monitor displays the real slice split while a
    // model is cold-loading instead of falling back to an unrelated idle model.
    let mut preferred_quorum_models: Vec<String> = active_requests
        .iter()
        .map(|req| req.model.clone())
        .collect();
    preferred_quorum_models.extend(resident_models.iter().cloned());
    // Slice counts and the quorum of the active, loaded, or first sliced model.
    // Labels and counts only: never PeerIds or addresses.
    let quorum = state
        .router
        .cluster_quorum()
        .and_then(|quorum| quorum.telemetry(&preferred_quorum_models));

    let helper_peer_ids: std::collections::HashSet<PeerId> =
        traffic_rows.iter().map(|row| row.peer_id).collect();
    let mut authorized_non_helpers: Vec<PeerId> = state
        .consumer
        .authorized_circle_peers(&state.policy)
        .into_iter()
        .filter(|peer_id| !helper_peer_ids.contains(peer_id))
        .collect();
    authorized_non_helpers.sort_by_key(|peer_id| peer_id.to_string());
    let peer_metadata = state
        .router
        .cluster_quorum()
        .map(|quorum| quorum.peer_metadata())
        .unwrap_or_default();
    let circle_peer_count = authorized_non_helpers.len();
    let circle_peers: Vec<serde_json::Value> = authorized_non_helpers
        .into_iter()
        .enumerate()
        .map(|(idx, peer_id)| {
            let peer_key = peer_id.to_string();
            let path = peer_paths
                .get(&peer_id)
                .cloned()
                .unwrap_or_else(|| "offline".to_string());
            let online = path != "offline";
            let label = node_cfg
                .peer_labels
                .get(&peer_key)
                .cloned()
                .or_else(|| {
                    peer_metadata
                        .get(&peer_key)
                        .and_then(|meta| meta.device_name.clone())
                })
                .unwrap_or_else(|| {
                    if circle_peer_count == 1 {
                        "Circle Device".to_string()
                    } else {
                        format!("Circle Device {}", idx + 1)
                    }
                });
            serde_json::json!({
                "label": label,
                "path": path,
                "online": online,
            })
        })
        .collect();

    let helpers: Vec<serde_json::Value> = traffic_rows
        .into_iter()
        .enumerate()
        .map(|(idx, row)| {
            let peer_key = row.peer_id.to_string();
            let path = peer_paths
                .get(&row.peer_id)
                .cloned()
                .unwrap_or_else(|| "offline".to_string());
            let label = node_cfg
                .peer_labels
                .get(&peer_key)
                .cloned()
                .or_else(|| {
                    peer_metadata
                        .get(&peer_key)
                        .and_then(|meta| meta.device_name.clone())
                })
                .unwrap_or_else(|| format!("Helper {}", idx + 1));
            let slices = quorum
                .as_ref()
                .and_then(|quorum| quorum.slices_for(&row.peer_id));
            let layers = quorum
                .as_ref()
                .and_then(|quorum| quorum.layers_for(&row.peer_id));
            let backend = quorum
                .as_ref()
                .and_then(|quorum| quorum.backend_for(&row.peer_id))
                .map(str::to_string);
            let rtt_ms = quorum
                .as_ref()
                .and_then(|quorum| quorum.rtt_ms_for(&row.peer_id));
            let auto_pct = match (slices, quorum.as_ref().map(|q| q.required)) {
                (Some(s), Some(req)) if req > 0 => Some(((s as f64 / req as f64) * 100.0).round()),
                _ => None,
            };
            let slice_pct = helper_pcts.get(idx).copied().flatten().or(auto_pct);
            let mut helper = serde_json::json!({
                "label": label,
                "slice_pct": slice_pct,
                "backend": backend,
                "layers": layers,
                "path": path,
                "rtt_ms": rtt_ms,
                "active_tunnels": row.active_tunnels,
                "tx_bytes": row.tx_bytes,
                "rx_bytes": row.rx_bytes,
                "dedup_hits": row.dedup_hits,
                "dedup_saved_bytes": row.dedup_saved_bytes,
            });
            if let Some(slices) = slices {
                helper["slices"] = serde_json::json!(slices);
            }
            if let Some(ref hydration) = row.hydration {
                helper["hydration"] = serde_json::json!(hydration);
            }
            helper
        })
        .collect();

    let effective_local_slice_pct = local_slice_pct.or_else(|| {
        quorum.as_ref().and_then(|q| {
            (q.required > 0).then(|| ((q.local_slices as f64 / q.required as f64) * 100.0).round())
        })
    });

    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let wasm_activity = if state.tor_socks5_proxy.is_some() {
        crate::wasm_engine::WasmActivitySnapshot::disabled()
    } else {
        monitor
            .wasm_engine
            .as_ref()
            .map(|engine| engine.activity())
            .unwrap_or_else(crate::wasm_engine::WasmActivitySnapshot::disabled)
    };

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "timestamp_ms": timestamp_ms,
            "active_requests": active_requests,
            "recent_requests": recent_requests,
            "queue": monitor.queue.as_ref().map(|queue| queue.stats()),
            "image_activity": monitor.image_engine.as_ref().map(|engine|engine.activity()),
            "wasm_activity": wasm_activity,
            "cluster": {
                "cluster_enabled": node_cfg.cluster_enabled,
                "local_excluded": node_cfg.cluster_exclude_local,
                "active_rpc_offload": state.router.local_worker_uses_rpc_offload(),
                "tensor_split": node_cfg.cluster_tensor_split,
                "local_backend": local_backend,
                "local_slice_pct": effective_local_slice_pct,
                "local_slices": quorum.as_ref().map(|quorum| quorum.local_slices),
                "local_layers": quorum.as_ref().and_then(|quorum| quorum.local_layers),
                "total_layers": quorum.as_ref().and_then(|quorum| quorum.total_layers),
                "quorum": quorum.as_ref().map(|quorum| serde_json::json!({
                    "required": quorum.required,
                    "online": quorum.online,
                    "state": quorum.state,
                })),
                "resident_models": resident_models,
                "helpers": helpers,
                "circle_peers": circle_peers,
            }
        }),
    )
}

async fn current_or_fresh_probe(state: &AppState) -> crate::runtime_manager::SystemProbe {
    if let Some(existing) = state.cached_probe.read().await.clone() {
        let cfg = state.node_config.snapshot();
        let mut copy = existing;
        copy.onboarding_completed = cfg.onboarding_completed;
        copy.providing_enabled = cfg.providing_enabled;
        return copy;
    }
    let cfg = state.node_config.snapshot();
    let probe = crate::runtime_manager::probe_system(&cfg).await;
    *state.cached_probe.write().await = Some(probe.clone());
    probe
}

async fn handle_control_probe(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let probe = current_or_fresh_probe(&state).await;
    control_response(StatusCode::OK, serde_json::json!(probe))
}

async fn handle_control_probe_refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let cfg = state.node_config.snapshot();
    let probe = crate::runtime_manager::probe_system(&cfg).await;
    *state.cached_probe.write().await = Some(probe.clone());
    control_response(StatusCode::OK, serde_json::json!(probe))
}

struct ModelPoolFit {
    fits_local: bool,
    fits_pool: bool,
    fits_hardware: bool,
    pool_mode: &'static str,
    required_slices: Option<u32>,
    online_slices: Option<u32>,
    shortfall_bytes: u64,
}

#[allow(clippy::too_many_arguments)]
fn evaluate_model_pool_fit(
    size_bytes: u64,
    on_device: bool,
    fallback_fits_local: bool,
    quorum_view: Option<&crate::cluster::quorum::ModelQuorumView>,
    local_usable_bytes: u64,
    total_pool_bytes: u64,
    spread_mode: crate::node_config::ClusterSpreadMode,
    has_counted_helpers: bool,
) -> ModelPoolFit {
    let required_slices = quorum_view
        .filter(|qv| qv.required_slices > 0)
        .map(|qv| qv.required_slices);
    let online_slices = quorum_view
        .filter(|qv| qv.required_slices > 0)
        .map(|qv| qv.online_slices);
    let quorum_ready = quorum_view.is_some_and(|qv| {
        matches!(
            qv.state,
            crate::cluster::quorum::PublicQuorumState::Ready
                | crate::cluster::quorum::PublicQuorumState::Loading
        )
    });
    let quorum_uses_helpers =
        quorum_view.is_some_and(|qv| qv.helpers.iter().any(|helper| helper.slices > 0));

    // When quorum is actively planning this model, quorum is the single source
    // of truth for readiness and memory shortfall (it accounts for exact layer
    // weights, KV cache at the active context window, and coordinator overhead).
    // For discovered GGUFs not yet tracked by quorum, include a conservative
    // 25% + 2 GiB runtime/KV overhead so an 81 GiB file is never promised as
    // ready inside an 82 GiB pool.
    let estimated_runtime_bytes = if size_bytes > 0 {
        size_bytes
            .saturating_add(size_bytes / 4)
            .saturating_add(2 * 1024 * 1024 * 1024)
    } else {
        0
    };

    let (fits_local, fits_pool) = if !on_device {
        (true, true)
    } else if let Some(qv) = quorum_view.filter(|qv| qv.required_slices > 0) {
        let local_fit = qv.local_slices >= qv.required_slices;
        (local_fit, quorum_ready)
    } else if estimated_runtime_bytes == 0 {
        (fallback_fits_local, fallback_fits_local || quorum_ready)
    } else {
        let local_fit = if local_usable_bytes == 0 {
            fallback_fits_local
        } else {
            estimated_runtime_bytes <= local_usable_bytes
        };
        let pool_fit = if total_pool_bytes == 0 {
            local_fit
        } else {
            estimated_runtime_bytes <= total_pool_bytes
        };
        (local_fit, pool_fit)
    };

    let fits_hardware = fits_local || fits_pool;
    let pool_mode = if !fits_hardware {
        "needs_memory"
    } else if quorum_uses_helpers
        || (!fits_local && fits_pool)
        || (on_device
            && quorum_view.is_none()
            && spread_mode == crate::node_config::ClusterSpreadMode::Spread
            && has_counted_helpers
            && size_bytes > crate::shard_plan::DEFAULT_SLICE_TARGET_BYTES)
    {
        "sharded"
    } else {
        "local"
    };

    let shortfall_bytes = if fits_hardware {
        0
    } else if let Some(qv) = quorum_view.filter(|qv| qv.required_slices > qv.online_slices) {
        u64::from(qv.required_slices - qv.online_slices).saturating_mul(qv.slice_bytes)
    } else if estimated_runtime_bytes > 0 {
        estimated_runtime_bytes.saturating_sub(total_pool_bytes.max(local_usable_bytes))
    } else {
        0
    };

    ModelPoolFit {
        fits_local,
        fits_pool,
        fits_hardware,
        pool_mode,
        required_slices,
        online_slices,
        shortfall_bytes,
    }
}

async fn handle_control_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let node_cfg = state.node_config.snapshot();
    let probe = current_or_fresh_probe(&state).await;
    let installed = state.registry.local_installed_async().await;
    let loaded = state.registry.local_models_async().await;
    let remote = state
        .registry
        .discover_network_models()
        .await
        .unwrap_or_default();

    let probe_local_bytes = crate::cluster::offer::effective_helper_budget_with_ceiling(
        node_cfg.cluster_helper_budget_bytes,
        probe.hardware.recommended_max_model_bytes,
        probe.hardware.physical_pool_bytes(),
    );
    let (pool_summary, quorum_views_map) = match state.router.cluster_quorum() {
        Some(quorum) => {
            let mut summary = quorum.pool_summary();
            for helper in &mut summary.online_helpers {
                if let Some(custom) = node_cfg.peer_labels.get(&helper.peer_id) {
                    helper.label = custom.clone();
                }
            }
            if !summary.local_excluded && summary.local_usable_bytes == 0 && probe_local_bytes > 0 {
                let helper_bytes = summary
                    .total_pool_bytes
                    .saturating_sub(summary.local_usable_bytes);
                summary.local_usable_bytes = probe_local_bytes;
                summary.total_pool_bytes = probe_local_bytes.saturating_add(helper_bytes);
            }
            if summary.local_backend == "local" && !probe.hardware.gpu_backend.is_empty() {
                summary.local_backend = probe.hardware.gpu_backend.clone();
            }
            let views: std::collections::HashMap<String, crate::cluster::quorum::ModelQuorumView> =
                quorum
                    .snapshot()
                    .into_iter()
                    .map(|view| (view.model_cid.to_ascii_lowercase(), view))
                    .collect();
            (summary, views)
        }
        None => {
            let local_bytes = if node_cfg.cluster_exclude_local {
                0
            } else {
                probe_local_bytes
            };
            (
                crate::cluster::quorum::PoolSummary {
                    local_usable_bytes: local_bytes,
                    local_backend: probe.hardware.gpu_backend.clone(),
                    local_excluded: node_cfg.cluster_exclude_local,
                    total_pool_bytes: local_bytes,
                    spread_mode: node_cfg.cluster_spread_mode,
                    pause_on_relayed: node_cfg.cluster_pause_on_relayed,
                    online_helpers: Vec::new(),
                },
                std::collections::HashMap::new(),
            )
        }
    };
    let has_counted_helpers = pool_summary
        .online_helpers
        .iter()
        .any(|helper| helper.state == crate::cluster::quorum::PoolHelperState::Counted);

    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut seen_names = std::collections::HashSet::new();
    let is_trusted_circle = |p: &phase_net::PeerId| {
        state.router.classify_remote_provider(p) == Some(crate::router::PeerTier::TrustedCircle)
    };

    for m in &installed {
        let cid_hex = m.model_cid.to_hex();
        let providing = node_cfg.providing_enabled
            && (node_cfg
                .approved_provide_models
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&m.model_id) || a.eq_ignore_ascii_case(&cid_hex)));
        let peer_count = remote
            .iter()
            .find(|r| r.caps.model_cid == m.model_cid)
            .map(|r| r.providers.iter().filter(|p| is_trusted_circle(p)).count())
            .unwrap_or(0);
        let is_loaded_locally = loaded.iter().any(|c| c.model_cid == m.model_cid);
        let has_remote_provider = peer_count > 0;
        let can_request = is_loaded_locally || has_remote_provider;
        let fallback_fits_local = probe.hardware.recommended_max_model_bytes == 0
            || m.size_bytes <= probe.hardware.recommended_max_model_bytes;
        let fit = evaluate_model_pool_fit(
            m.size_bytes,
            true,
            fallback_fits_local,
            quorum_views_map.get(&cid_hex.to_ascii_lowercase()),
            pool_summary.local_usable_bytes,
            pool_summary.total_pool_bytes,
            pool_summary.spread_mode,
            has_counted_helpers,
        );
        let supports_vision = loaded
            .iter()
            .find(|c| c.model_cid == m.model_cid)
            .is_some_and(|c| c.supports_vision())
            || state.verified_model_dir.as_ref().is_some_and(|dir| {
                crate::worker_llama::companion_mmproj_path(&dir.join(format!("{cid_hex}.gguf")))
                    .is_some()
            });
        let modalities: Vec<&'static str> = if supports_vision {
            vec!["text", "image"]
        } else {
            vec!["text"]
        };
        seen_names.insert(m.model_id.to_ascii_lowercase());
        entries.push(serde_json::json!({
            "id": m.model_id,
            "name": m.model_id,
            "cid": cid_hex,
            "source": "local",
            "size_bytes": m.size_bytes,
            "quantization": serde_json::Value::Null,
            "peer_count": peer_count,
            "on_device": true,
            "available_locally": is_loaded_locally,
            "providing": providing,
            "pinned": node_cfg.is_cluster_model_pinned(&m.model_id)
                || node_cfg.is_cluster_model_pinned(&cid_hex),
            "can_request": can_request,
            "supports_vision": supports_vision,
            "modalities": modalities,
            "fits_local": fit.fits_local,
            "fits_pool": fit.fits_pool,
            "fits_hardware": fit.fits_hardware,
            "pool_mode": fit.pool_mode,
            "required_slices": fit.required_slices,
            "online_slices": fit.online_slices,
            "shortfall_bytes": fit.shortfall_bytes,
            "local_path": serde_json::Value::Null,
        }));
    }

    for caps in &loaded {
        if seen_names.contains(&caps.model_id.to_ascii_lowercase()) {
            continue;
        }
        let cid_hex = caps.model_cid.to_hex();
        let providing = node_cfg.providing_enabled
            && node_cfg.approved_provide_models.iter().any(|a| {
                a.eq_ignore_ascii_case(&caps.model_id) || a.eq_ignore_ascii_case(&cid_hex)
            });
        let fit = evaluate_model_pool_fit(
            0,
            true,
            true,
            quorum_views_map.get(&cid_hex.to_ascii_lowercase()),
            pool_summary.local_usable_bytes,
            pool_summary.total_pool_bytes,
            pool_summary.spread_mode,
            has_counted_helpers,
        );
        let supports_vision = caps.supports_vision();
        let modalities: Vec<&'static str> = if supports_vision {
            vec!["text", "image"]
        } else {
            vec!["text"]
        };
        seen_names.insert(caps.model_id.to_ascii_lowercase());
        entries.push(serde_json::json!({
            "id": caps.model_id,
            "name": caps.model_id,
            "cid": cid_hex,
            "source": "local",
            "size_bytes": 0,
            "quantization": caps.quantization,
            "peer_count": 0,
            "on_device": true,
            "available_locally": true,
            "providing": providing,
            "pinned": node_cfg.is_cluster_model_pinned(&caps.model_id)
                || node_cfg.is_cluster_model_pinned(&cid_hex),
            "can_request": true,
            "supports_vision": supports_vision,
            "modalities": modalities,
            "fits_local": fit.fits_local,
            "fits_pool": fit.fits_pool,
            "fits_hardware": fit.fits_hardware,
            "pool_mode": fit.pool_mode,
            "required_slices": fit.required_slices,
            "online_slices": fit.online_slices,
            "shortfall_bytes": fit.shortfall_bytes,
            "local_path": serde_json::Value::Null,
        }));
    }

    // Trusted Circle models precede unimported on-disk discoveries and Public Pool
    // so an unimported local file never shadows a live Trusted Circle model and
    // a Public Pool stranger never shadows or hijacks local or Trusted Circle models.
    for net in &remote {
        let trusted_providers = net
            .providers
            .iter()
            .filter(|p| is_trusted_circle(p))
            .count();
        if trusted_providers == 0 {
            continue;
        }
        let name = net.caps.model_id.clone();
        if !seen_names.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let cid_hex = net.caps.model_cid.to_hex();
        let can_request = true;
        let fit = evaluate_model_pool_fit(
            0,
            false,
            true,
            quorum_views_map.get(&cid_hex.to_ascii_lowercase()),
            pool_summary.local_usable_bytes,
            pool_summary.total_pool_bytes,
            pool_summary.spread_mode,
            has_counted_helpers,
        );
        let supports_vision = net.caps.supports_vision();
        let modalities: Vec<&'static str> = if supports_vision {
            vec!["text", "image"]
        } else {
            vec!["text"]
        };
        entries.push(serde_json::json!({
            "id": name,
            "name": net.caps.model_id,
            "cid": cid_hex,
            "source": "network",
            "size_bytes": 0,
            "quantization": net.caps.quantization,
            "peer_count": trusted_providers,
            "on_device": false,
            "available_locally": can_request,
            "providing": false,
            "pinned": false,
            "can_request": can_request,
            "supports_vision": supports_vision,
            "modalities": modalities,
            "fits_local": fit.fits_local,
            "fits_pool": fit.fits_pool,
            "fits_hardware": fit.fits_hardware,
            "pool_mode": fit.pool_mode,
            "required_slices": fit.required_slices,
            "online_slices": fit.online_slices,
            "shortfall_bytes": fit.shortfall_bytes,
            "local_path": serde_json::Value::Null,
        }));
    }

    for disc in &probe.discovered_models {
        if !seen_names.insert(disc.name.to_ascii_lowercase()) {
            continue;
        }
        let providing = node_cfg.providing_enabled
            && node_cfg
                .approved_provide_models
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&disc.name));
        // Models reached here were discovered on disk only — they are NOT yet
        // verified/loaded in an active local worker, so never advertise them as
        // immediately ready on `:11435`.
        let needs_restart = providing && state.model_dir.is_none();
        let fit = evaluate_model_pool_fit(
            disc.size_bytes,
            true,
            disc.fits_hardware,
            None,
            pool_summary.local_usable_bytes,
            pool_summary.total_pool_bytes,
            pool_summary.spread_mode,
            has_counted_helpers,
        );
        let modalities: Vec<&'static str> = if disc.supports_vision {
            vec!["text", "image"]
        } else {
            vec!["text"]
        };
        entries.push(serde_json::json!({
            "id": disc.name,
            "name": disc.name,
            "cid": serde_json::Value::Null,
            "source": disc.source,
            "size_bytes": disc.size_bytes,
            "quantization": disc.quantization,
            "peer_count": 0,
            "on_device": true,
            "available_locally": false,
            "providing": providing,
            "pinned": node_cfg.is_cluster_model_pinned(&disc.name),
            "can_request": false,
            "needs_restart": needs_restart,
            "supports_vision": disc.supports_vision,
            "modalities": modalities,
            "fits_local": fit.fits_local,
            "fits_pool": fit.fits_pool,
            "fits_hardware": fit.fits_hardware,
            "pool_mode": fit.pool_mode,
            "required_slices": fit.required_slices,
            "online_slices": fit.online_slices,
            "shortfall_bytes": fit.shortfall_bytes,
            "local_path": disc.path,
        }));
    }

    if public_ephemeral_active(&state).await {
        let public_offers = state.registry.public_pool_offers().await;
        let mut by_cid: std::collections::BTreeMap<
            String,
            (
                crate::registry::ModelCapabilities,
                std::collections::HashSet<phase_net::PeerId>,
            ),
        > = std::collections::BTreeMap::new();
        for (peer, caps) in public_offers {
            if state.router.classify_remote_provider(&peer)
                != Some(crate::router::PeerTier::PublicPool)
            {
                continue;
            }
            by_cid
                .entry(caps.model_cid.to_hex())
                .and_modify(|(_, peers)| {
                    peers.insert(peer);
                })
                .or_insert_with(|| {
                    let mut peers = std::collections::HashSet::new();
                    peers.insert(peer);
                    (caps, peers)
                });
        }
        for (cid_hex, (caps, peers)) in by_cid {
            let name = caps.model_id.clone();
            if !seen_names.insert(name.to_ascii_lowercase()) {
                continue;
            }
            entries.push(serde_json::json!({
                "id": name,
                "name": caps.model_id,
                "cid": cid_hex,
                "source": "public_pool",
                "public_pool": true,
                "size_bytes": 0,
                "quantization": caps.quantization,
                "peer_count": peers.len(),
                "on_device": false,
                "available_locally": false,
                "providing": false,
                "pinned": false,
                "can_request": true,
                "supports_vision": false,
                "modalities": ["text"],
                "fits_local": false,
                "fits_pool": true,
                "fits_hardware": true,
                "pool_mode": "local",
                "required_slices": serde_json::Value::Null,
                "online_slices": serde_json::Value::Null,
                "shortfall_bytes": 0,
                "local_path": serde_json::Value::Null,
            }));
        }
    }

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "models": entries,
            "model_dirs": node_cfg.model_dirs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "providing_enabled": node_cfg.providing_enabled,
            "onboarding_completed": node_cfg.onboarding_completed,
            "pool": {
                "cluster_enabled": node_cfg.cluster_enabled,
                "spread_mode": pool_summary.spread_mode,
                "pause_on_relayed": pool_summary.pause_on_relayed,
                "local_excluded": pool_summary.local_excluded,
                "local_usable_bytes": pool_summary.local_usable_bytes,
                "local_backend": pool_summary.local_backend,
                "total_pool_bytes": pool_summary.total_pool_bytes,
                "online_helpers": pool_summary.online_helpers,
            },
        }),
    )
}

fn default_activate_unload_others() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivateModelRequest {
    model: String,
    #[serde(default)]
    local_only: bool,
    #[serde(default = "default_activate_unload_others")]
    unload_others: bool,
}

async fn handle_control_activate_model(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
    Json(req): Json<ActivateModelRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let model_name = req.model.trim().to_string();
    if model_name.is_empty() || model_name.len() > 256 {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Invalid model name."}),
        );
    }

    let (decision, cid, resolved) =
        select_chat_route(&state, &model_name, req.local_only, false, false).await;

    let resident_names = async {
        match monitor.resident_models.as_ref() {
            Some(provider) => provider()
                .await
                .into_iter()
                .map(|m| m.name)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        }
    };

    match &decision.via {
        RouteVia::Refused { reason } => {
            tracing::info!(
                model = %sanitize_for_log(&model_name),
                "model activation refused by router"
            );
            control_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": reason}),
            )
        }
        RouteVia::Peer { .. } | RouteVia::PublicPool { .. } => {
            if req.unload_others {
                if let Some(activator) = monitor.model_activator.as_ref() {
                    if let Err(err) = activator(ModelActivationOp::UnloadIdle).await {
                        tracing::warn!(
                            model = %sanitize_for_log(&model_name),
                            error = %err,
                            "idle local unload failed while switching to remote model"
                        );
                    }
                }
            }
            let display_model = resolved.unwrap_or(model_name);
            let resident_models = resident_names.await;
            let route = if matches!(decision.via, RouteVia::PublicPool { .. }) {
                "public-pool"
            } else {
                "peer"
            };
            control_response(
                StatusCode::OK,
                serde_json::json!({
                    "status": "remote",
                    "model": display_model,
                    "route": route,
                    "resident_models": resident_models,
                }),
            )
        }
        RouteVia::Local | RouteVia::TrustedCircleSharded => {
            let Some(cid) = cid else {
                return control_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({"error": "Model CID resolution failed."}),
                );
            };
            let cid_hex = cid.to_hex();
            let route_str = if matches!(decision.via, RouteVia::TrustedCircleSharded) {
                crate::shard_plan::ShardTrustTier::TrustedCircle.trust_label()
            } else {
                "local"
            };
            let display_model = match resolved {
                Some(name) => name,
                None => state
                    .registry
                    .local_models_async()
                    .await
                    .into_iter()
                    .find(|caps| caps.model_cid == cid)
                    .map(|caps| caps.model_id)
                    .unwrap_or_else(|| model_name.clone()),
            };

            let Some(activator) = monitor.model_activator.as_ref() else {
                let resident_models = resident_names.await;
                return control_response(
                    StatusCode::OK,
                    serde_json::json!({
                        "status": "ready",
                        "model": display_model,
                        "route": route_str,
                        "resident_models": resident_models,
                    }),
                );
            };

            // Deduplicate / supersede concurrent `/api/lucid/models/activate` calls:
            // - Same `model_cid` already loading -> coalesce onto its result without
            //   opening a duplicate `LOADING` telemetry row.
            // - Different `model_cid` loading -> cancel the abandoned load immediately.
            let mut coalesce_rx: Option<tokio::sync::watch::Receiver<Option<Result<(), String>>>> =
                None;
            let mut supersede_rx: Option<tokio::sync::watch::Receiver<Option<Result<(), String>>>> =
                None;
            let mut owner_tx: Option<tokio::sync::watch::Sender<Option<Result<(), String>>>> = None;
            {
                let mut slot = monitor.in_flight_activation.lock().await;
                if let Some(existing) = slot.as_ref() {
                    if existing.model_cid == cid_hex {
                        coalesce_rx = Some(existing.done_rx.clone());
                    } else {
                        supersede_rx = Some(existing.done_rx.clone());
                    }
                }
                if coalesce_rx.is_none() && supersede_rx.is_none() {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    *slot = Some(InFlightActivation {
                        model_cid: cid_hex.clone(),
                        done_rx: rx,
                    });
                    owner_tx = Some(tx);
                }
            }

            if let Some(mut rx) = coalesce_rx {
                let _ = rx.wait_for(|v| v.is_some()).await;
                let outcome = rx.borrow().clone().unwrap_or(Ok(()));
                return match outcome {
                    Ok(()) => {
                        let resident_models = resident_names.await;
                        control_response(
                            StatusCode::OK,
                            serde_json::json!({
                                "status": "loaded",
                                "model": display_model,
                                "route": route_str,
                                "resident_models": resident_models,
                            }),
                        )
                    }
                    Err(msg) if msg == crate::worker_llama::MODEL_LOAD_CANCELLED_MSG => {
                        control_response(
                            StatusCode::OK,
                            serde_json::json!({
                                "status": "cancelled",
                                "model": display_model,
                            }),
                        )
                    }
                    Err(msg) => control_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        serde_json::json!({"error": msg}),
                    ),
                };
            }

            if let Some(mut prev_rx) = supersede_rx {
                let _ = activator(ModelActivationOp::Cancel).await;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    prev_rx.wait_for(|v| v.is_some()),
                )
                .await;
                let (tx, rx) = tokio::sync::watch::channel(None);
                let mut slot = monitor.in_flight_activation.lock().await;
                *slot = Some(InFlightActivation {
                    model_cid: cid_hex.clone(),
                    done_rx: rx,
                });
                owner_tx = Some(tx);
            }

            let telemetry_guard = monitor.telemetry.begin("activate", &display_model);
            telemetry_guard.set_routed(&display_model, Some(route_str), Some(route_str));
            let activation_op = ModelActivationOp::Activate {
                model_cid: cid_hex.clone(),
                local_only: req.local_only,
                unload_others: req.unload_others,
            };
            // Prewarming uses the same local GPU scheduler as inference and images.
            let activation_result = match &monitor.queue {
                Some(queue) => match queue
                    .acquire_preempting_public(
                        crate::router::queue::QueueCaller::Local,
                        false,
                        std::time::Duration::from_secs(3),
                    )
                    .await
                {
                    Some(_permit) => activator(activation_op).await,
                    None => Err(phase_protocol::WorkerError::Capacity),
                },
                None => activator(activation_op).await,
            };

            // Release single-flight slot & wake any coalesced callers.
            {
                let mut slot = monitor.in_flight_activation.lock().await;
                if slot.as_ref().is_some_and(|cur| cur.model_cid == cid_hex) {
                    *slot = None;
                }
            }
            if let Some(tx) = owner_tx {
                let summary = match &activation_result {
                    Ok(()) => Ok(()),
                    Err(err) => Err(err.to_string()),
                };
                let _ = tx.send(Some(summary));
            }

            match activation_result {
                Ok(()) => {
                    telemetry_guard.finish("activated", Some(route_str), Some(0));
                    let resident_models = resident_names.await;
                    control_response(
                        StatusCode::OK,
                        serde_json::json!({
                            "status": "loaded",
                            "model": display_model,
                            "route": route_str,
                            "resident_models": resident_models,
                        }),
                    )
                }
                Err(err) if err.to_string() == crate::worker_llama::MODEL_LOAD_CANCELLED_MSG => {
                    telemetry_guard.fail("cancelled");
                    control_response(
                        StatusCode::OK,
                        serde_json::json!({
                            "status": "cancelled",
                            "model": display_model,
                        }),
                    )
                }
                Err(err) => {
                    telemetry_guard.fail("error");
                    tracing::warn!(
                        model = %sanitize_for_log(&display_model),
                        error = %err,
                        "explicit model activation failed"
                    );
                    let status = match &err {
                        WorkerError::Capacity => StatusCode::CONFLICT,
                        WorkerError::ArtifactUnavailable(_) => StatusCode::NOT_FOUND,
                        _ => StatusCode::SERVICE_UNAVAILABLE,
                    };
                    control_response(status, serde_json::json!({"error": err.to_string()}))
                }
            }
        }
    }
}

/// `POST /api/lucid/models/cancel`: abort any in-flight model cold load,
/// activation prewarm, or helper slice hydration cleanly.
async fn handle_control_cancel_model(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    if let Some(activator) = monitor.model_activator.as_ref() {
        let _ = activator(ModelActivationOp::Cancel).await;
    }
    if let Some(rpc_traffic) = monitor.rpc_traffic.as_ref() {
        rpc_traffic.clear_all_hydration();
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "status": "cancelled",
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvideToggleRequest {
    model_name: String,
    enable: bool,
    #[serde(default)]
    confirm_permission: bool,
    #[serde(default)]
    make_available_locally: Option<bool>,
    #[serde(default)]
    local_path: Option<String>,
    /// When `enable == false` and `purge_storage == true`, also unregisters the
    /// model and deletes LUCID's cached copy under `artifacts/` (never touching
    /// original LM Studio / Ollama / user folder files).
    #[serde(default)]
    purge_storage: bool,
}

async fn handle_control_provide(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ProvideToggleRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let model_name = req.model_name.trim().to_string();
    if model_name.is_empty() || model_name.len() > 256 {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Invalid model name."}),
        );
    }
    if req.enable && !req.confirm_permission {
        return control_response(
            StatusCode::PRECONDITION_REQUIRED,
            serde_json::json!({"error": "Explicit user permission (confirm_permission: true) is required before providing a model."}),
        );
    }

    if state.tor_socks5_proxy.is_some() && req.enable {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "Providing local models is disabled while --tor-socks5 Join-Only mode is active."
            }),
        );
    }

    let probe = current_or_fresh_probe(&state).await;
    // Match the approved model to a real read-only discovered file when present
    // (covers Ollama blobs, LM Studio nested dirs, and user-added folders).
    let discovered_match = probe.discovered_models.iter().find(|m| {
        m.name.eq_ignore_ascii_case(&model_name)
            || req
                .local_path
                .as_deref()
                .is_some_and(|p| p.trim() == m.path)
    });

    let _mutation_guard = state.node_config.lock_mutations().await;
    let previous_cfg = state.node_config.snapshot();
    let mut unpin_equivalents = Vec::new();
    if !req.enable {
        unpin_equivalents.push(model_name.clone());
        for m in state.registry.local_installed_async().await {
            let cid_hex = m.model_cid.to_hex();
            if m.model_id.eq_ignore_ascii_case(&model_name)
                || cid_hex.eq_ignore_ascii_case(&model_name)
            {
                unpin_equivalents.push(m.model_id);
                unpin_equivalents.push(cid_hex);
            }
        }
        for caps in state.registry.local_models_async().await {
            let cid_hex = caps.model_cid.to_hex();
            if caps.model_id.eq_ignore_ascii_case(&model_name)
                || cid_hex.eq_ignore_ascii_case(&model_name)
            {
                unpin_equivalents.push(caps.model_id);
                unpin_equivalents.push(cid_hex);
            }
        }
    }

    let updated = match state.node_config.update(|cfg| {
        cfg.onboarding_completed = true;
        if req.enable {
            cfg.providing_enabled = true;
            if !cfg
                .approved_provide_models
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&model_name))
            {
                cfg.approved_provide_models.push(model_name.clone());
            }
            if !cfg
                .approved_local_models
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&model_name))
            {
                cfg.approved_local_models.push(model_name.clone());
            }
            if let Some(found) = discovered_match {
                let path = std::path::PathBuf::from(&found.path);
                let mmproj_path = found
                    .mmproj_path
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_absolute());
                if path.is_absolute()
                    && !cfg
                        .approved_model_sources
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(&model_name))
                {
                    cfg.approved_model_sources
                        .push(crate::node_config::ApprovedModelSource {
                            name: model_name.clone(),
                            path,
                            source: found.source.clone(),
                            mmproj_path,
                        });
                }
            }
        } else {
            cfg.approved_provide_models
                .retain(|m| !m.eq_ignore_ascii_case(&model_name));
            cfg.unpin_cluster_model_equivalents(&unpin_equivalents);
            // Downloaded starter models stay approved for local use after
            // sharing stops; only Starter Models → Remove withdraws them.
            cfg.approved_model_sources.retain(|s| {
                !s.name.eq_ignore_ascii_case(&model_name)
                    || s.source == crate::starter_models::STARTER_SOURCE
            });
            if req.purge_storage {
                cfg.approved_local_models
                    .retain(|m| !m.eq_ignore_ascii_case(&model_name));
            }
            if cfg.approved_provide_models.is_empty() {
                cfg.providing_enabled = false;
            }
        }
        if !req.purge_storage {
            if let Some(local) = req.make_available_locally {
                if local {
                    if !cfg
                        .approved_local_models
                        .iter()
                        .any(|m| m.eq_ignore_ascii_case(&model_name))
                    {
                        cfg.approved_local_models.push(model_name.clone());
                    }
                } else {
                    cfg.approved_local_models
                        .retain(|m| !m.eq_ignore_ascii_case(&model_name));
                }
            }
        }
        Ok(())
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(error = %err, "failed to persist provide permission");
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "Could not save model permission."}),
            );
        }
    };

    // Sync PolicyEngine allowlist immediately so remote authorization matches
    // user-approved models with zero restart lag. If updating policy.toml fails,
    // roll back node.toml and fail closed instead of returning HTTP 200 while
    // the live policy still permits sharing. Never clear `manual_pause` here.
    let serve_list = if updated.providing_enabled {
        updated.approved_provide_models.clone()
    } else {
        Vec::new()
    };
    if let Err(err) = state.policy.update_config(|pol| {
        pol.serve_models = serve_list;
    }) {
        tracing::error!(error = %err, "failed to sync policy after provide toggle; rolling back node.toml");
        if let Err(rb_err) = state.node_config.update(|cfg| {
            cfg.onboarding_completed = previous_cfg.onboarding_completed;
            cfg.providing_enabled = previous_cfg.providing_enabled;
            cfg.approved_provide_models = previous_cfg.approved_provide_models.clone();
            cfg.approved_local_models = previous_cfg.approved_local_models.clone();
            cfg.approved_model_sources = previous_cfg.approved_model_sources.clone();
            Ok(())
        }) {
            tracing::error!(error = %rb_err, "failed to roll back node.toml after policy sync failure");
            return control_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "Could not apply sharing policy change and rollback of node.toml also failed."}),
            );
        }
        return control_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": "Could not apply sharing policy change; previous settings restored."}),
        );
    }
    if let Err(err) = state
        .registry
        .sync_network_publication_for_models(
            state.tor_socks5_proxy.is_none() && updated.providing_enabled,
            Some(&updated.approved_provide_models),
        )
        .await
    {
        tracing::warn!(error = %err, "failed to sync DHT model publication after provide toggle");
    }
    // Release the config mutation lock before slow GGUF hashing/hot-import so
    // concurrent Revoke, Pause, or Sharing-OFF requests are never blocked.
    drop(_mutation_guard);

    // Hot-import into the content-addressed store when this daemon already has
    // an active store/worker so newly approved Ollama/LM-Studio/local models
    // become verifiable immediately.
    let mut imported_cid: Option<String> = None;
    if req.enable {
        if let (Some(found), Some(store), Some(verified_dir)) = (
            discovered_match,
            state.artifact_store.clone(),
            state.verified_model_dir.clone(),
        ) {
            let src_path = std::path::PathBuf::from(&found.path);
            let mmproj_source = found
                .mmproj_path
                .as_deref()
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_absolute());
            if let Some(parent) = src_path.parent().map(std::path::Path::to_path_buf) {
                let context_length = state
                    .content_plane
                    .as_ref()
                    .and_then(|plane| plane.local_context_length())
                    .unwrap_or(8192);
                match state
                    .registry
                    .import_verified_gguf_file(
                        store,
                        parent,
                        src_path,
                        mmproj_source,
                        verified_dir,
                        &model_name,
                        context_length,
                        1,
                        "llama.cpp",
                    )
                    .await
                {
                    Ok(caps) => {
                        imported_cid = Some(caps.model_cid.to_hex());
                    }
                    Err(err) => {
                        tracing::warn!(model = %sanitize_for_log(&model_name), error = %err, "hot-import of approved local model deferred");
                    }
                }
            }
        }
    }

    // Optional cache purge when stopping a non-starter model: unregisters the
    // model and deletes LUCID's cached copy under `artifacts/` without ever
    // touching the user's original LM Studio / Ollama / local folder file.
    let mut purged_cid: Option<String> = None;
    let mut purged_bytes: u64 = 0;
    if !req.enable && req.purge_storage {
        let is_starter = updated.approved_model_sources.iter().any(|s| {
            s.name.eq_ignore_ascii_case(&model_name)
                && s.source == crate::starter_models::STARTER_SOURCE
        });
        if !is_starter {
            let mut target_cid: Option<crate::ModelCid> = None;
            let mut matched_aliases: Vec<String> = Vec::new();
            for caps in state.registry.local_models_async().await {
                if caps.model_id.eq_ignore_ascii_case(&model_name)
                    || caps.model_cid.to_hex().eq_ignore_ascii_case(&model_name)
                {
                    target_cid = Some(caps.model_cid);
                    matched_aliases.push(caps.model_id);
                }
            }
            for inst in state.registry.local_installed_async().await {
                if inst.model_id.eq_ignore_ascii_case(&model_name)
                    || inst.model_cid.to_hex().eq_ignore_ascii_case(&model_name)
                {
                    if target_cid.is_none() {
                        target_cid = Some(inst.model_cid);
                    }
                    if !matched_aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&inst.model_id))
                    {
                        matched_aliases.push(inst.model_id);
                    }
                }
            }
            if let Some(cid) = target_cid {
                if let Err(err) = state.registry.withdraw(&cid).await {
                    tracing::warn!(error = %err, "withdraw failed during model cache purge");
                }
                for alias in &matched_aliases {
                    if let Err(err) = state.registry.withdraw_installed_content(alias).await {
                        tracing::warn!(error = %err, "withdraw_installed_content failed during cache purge");
                    }
                }
                if let Some(plane) = &state.content_plane {
                    let _ = plane.persist_installed_catalog().await;
                }
                // Only remove the underlying blob if no other local model shares this CID.
                let still_referenced = state
                    .registry
                    .local_models_async()
                    .await
                    .iter()
                    .any(|c| c.model_cid == cid)
                    || state
                        .registry
                        .local_installed_async()
                        .await
                        .iter()
                        .any(|c| c.model_cid == cid);
                if !still_referenced {
                    let cid_hex = cid.to_hex();
                    let store = state.artifact_store.clone();
                    let verified_dir = state.verified_model_dir.clone();
                    if let Ok(Ok(freed)) = tokio::task::spawn_blocking(move || {
                        purge_cached_model_artifacts(
                            &cid_hex,
                            store.as_deref(),
                            verified_dir.as_deref(),
                        )
                    })
                    .await
                    {
                        purged_bytes = freed;
                        purged_cid = Some(cid.to_hex());
                    }
                }
            }
        }
    }

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "providing_enabled": updated.providing_enabled,
            "approved_provide_models": updated.approved_provide_models,
            "imported_cid": imported_cid,
            "purged_cid": purged_cid,
            "purged_bytes": purged_bytes,
            "runtime_ready": probe.runtime.status == "ready",
            "restart_required": req.enable && state.model_dir.is_none() && probe.runtime.status == "ready",
        }),
    )
}

/// Safely deletes LUCID's own cached files for a single unreferenced `cid_hex`
/// strictly inside `artifacts/` (`blobs/`, `verified-models/`, `slice-manifests/`,
/// `model-sources/`). Never follows symlinks and never touches original model files.
fn purge_cached_model_artifacts(
    cid_hex: &str,
    artifact_store: Option<&phase_artifact_server::ArtifactStore>,
    verified_model_dir: Option<&std::path::Path>,
) -> anyhow::Result<u64> {
    if cid_hex.len() != 64 || !cid_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("invalid model CID hex");
    }
    let cid_lower = cid_hex.to_ascii_lowercase();
    let mut freed: u64 = 0;

    // Helper: remove a regular file (never a symlink) and return its size.
    let remove_regular = |path: &std::path::Path| -> u64 {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return 0;
        };
        if !meta.file_type().is_file() {
            return 0;
        }
        let size = meta.len();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::remove_file(path).is_ok() {
            size
        } else {
            0
        }
    };

    if let Some(verified_dir) = verified_model_dir {
        let gguf = verified_dir.join(format!("{cid_lower}.gguf"));
        let mmproj = verified_dir.join(format!("{cid_lower}.mmproj.gguf"));
        let gguf_size = remove_regular(&gguf);
        let mmproj_size = remove_regular(&mmproj);
        // Verified `.gguf` is usually hardlinked to `blobs/<xx>/<cid>.bin`; only
        // count the mmproj here and let `remove_blob` count the main weight bytes
        // (or fall back to `gguf_size` if no blob existed).
        freed = freed.saturating_add(mmproj_size);
        if let Some(artifacts_root) = verified_dir.parent() {
            let src_json = artifacts_root
                .join("model-sources")
                .join(format!("{cid_lower}.json"));
            freed = freed.saturating_add(remove_regular(&src_json));
            let manifests_dir = artifacts_root.join("slice-manifests");
            if let Ok(rd) = std::fs::read_dir(&manifests_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with(&cid_lower) {
                        freed = freed.saturating_add(remove_regular(&entry.path()));
                    }
                }
            }
        }
        if let Some(store) = artifact_store {
            if let Some(blob_id) = phase_artifact_server::BlobId::from_hex(&cid_lower) {
                if let Ok(Some(blob_size)) = store.remove_blob(&blob_id) {
                    freed = freed.saturating_add(blob_size);
                } else {
                    freed = freed.saturating_add(gguf_size);
                }
            }
        } else {
            freed = freed.saturating_add(gguf_size);
        }
    } else if let Some(store) = artifact_store {
        if let Some(blob_id) = phase_artifact_server::BlobId::from_hex(&cid_lower) {
            if let Ok(Some(blob_size)) = store.remove_blob(&blob_id) {
                freed = freed.saturating_add(blob_size);
            }
        }
    }

    Ok(freed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlPullRequest {
    model: String,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    publisher: Option<String>,
}

async fn handle_control_pull(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ControlPullRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let Some(plane) = state.content_plane.clone() else {
        return control_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error": "Content store is not enabled on this node."}),
        );
    };
    let selection = match parse_pull_selection(req.cid.as_deref(), req.publisher.as_deref()) {
        Ok(sel) => sel,
        Err(err) => {
            return control_response(StatusCode::BAD_REQUEST, serde_json::json!({"error": err}));
        }
    };
    let mut trusted_publishers = state.consumer.authorized_circle_peers(&state.policy);
    trusted_publishers.insert(*state.discovery.local_peer_id());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<PullProgress>(64);
    let drain = tokio::spawn(async move {
        let mut last = None;
        while let Some(progress) = rx.recv().await {
            last = Some(progress);
        }
        last
    });
    let result = plane
        .pull_selected_with_trust(&req.model, selection, Some(trusted_publishers), Some(tx))
        .await;
    let _ = drain.await;
    match result {
        Ok(installed) => control_response(
            StatusCode::OK,
            serde_json::json!({
                "status": "installed",
                "model_id": installed.model_id,
                "cid": installed.model_cid.to_hex(),
                "size_bytes": installed.size_bytes,
            }),
        ),
        Err(err) => control_response(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({"error": format!("Model download failed: {err}")}),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderActionRequest {
    action: String,
    path: String,
}

async fn handle_control_folders(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<FolderActionRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let path = std::path::PathBuf::from(req.path.trim());
    let updated = match req.action.as_str() {
        "add" => {
            let valid = match crate::node_config::validate_model_dir(&path) {
                Ok(p) => p,
                Err(err) => {
                    return control_response(
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({"error": err.to_string()}),
                    );
                }
            };
            state.node_config.update(|cfg| {
                if !cfg.model_dirs.contains(&valid) {
                    cfg.model_dirs.push(valid);
                }
                Ok(())
            })
        }
        "remove" => state.node_config.update(|cfg| {
            cfg.model_dirs.retain(|p| p != &path);
            Ok(())
        }),
        _ => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "action must be 'add' or 'remove'"}),
            );
        }
    };

    let cfg = match updated {
        Ok(c) => c,
        Err(err) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": err.to_string()}),
            );
        }
    };

    let probe = crate::runtime_manager::probe_system(&cfg).await;
    *state.cached_probe.write().await = Some(probe.clone());
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "model_dirs": cfg.model_dirs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "probe": probe,
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsUpdateRequest {
    #[serde(default)]
    onboarding_completed: Option<bool>,
    #[serde(default)]
    manual_pause: Option<bool>,
    #[serde(default)]
    auto_pause_on_battery: Option<bool>,
    #[serde(default, deserialize_with = "present_or_null")]
    thermal_limit_c: Option<Option<f32>>,
    #[serde(default)]
    serve_model_content: Option<bool>,
    #[serde(default)]
    cluster_enabled: Option<bool>,
    #[serde(default)]
    cluster_rpc_peers: Option<Vec<String>>,
    /// Manual split: omitted leaves it, `null` (or empty) clears it.
    #[serde(default, deserialize_with = "present_or_null")]
    cluster_tensor_split: Option<Option<String>>,
    /// Helper memory budget: omitted leaves it, `null` or `0` returns to the
    /// measured safe budget, a number sets it (validated by `node.toml`).
    #[serde(default, deserialize_with = "present_or_null")]
    cluster_helper_budget_bytes: Option<Option<u64>>,
    #[serde(default)]
    cluster_auto_split: Option<bool>,
    /// Slice distribution mode across local + online helpers (`"local_first"` | `"spread"`).
    #[serde(default)]
    cluster_spread_mode: Option<crate::node_config::ClusterSpreadMode>,
    /// Pause sharding onto helpers whose live transport path is `"relayed"`.
    #[serde(default)]
    cluster_pause_on_relayed: Option<bool>,
    /// Exclude this coordinator's GPU from slice placement (helpers-only pool).
    #[serde(default)]
    cluster_exclude_local: Option<bool>,
    /// Order GPUs are filled in: helper PeerIds and `"local"` for this device.
    /// An empty list goes back to the automatic order.
    #[serde(default)]
    cluster_gpu_order: Option<Vec<String>>,
    /// Replaces every per-model slice-count override (`model CID → N`).
    #[serde(default)]
    cluster_slice_overrides: Option<std::collections::BTreeMap<String, u32>>,
    /// Explicit user consent to share local compute with authorized peers.
    #[serde(default)]
    providing_enabled: Option<bool>,
    /// Independent opt-in to consume whole-model text inference from the public community pool.
    #[serde(default)]
    public_consume_enabled: Option<bool>,
    /// Lets other apps on this computer choose Public Pool models.
    #[serde(default)]
    public_consume_apps_enabled: Option<bool>,
    /// Independent opt-in to donate idle whole-model text capacity to the public community pool.
    #[serde(default)]
    public_donate_enabled: Option<bool>,
    public_donate_cluster_models: Option<bool>,
    public_donate_bridged_capabilities: Option<bool>,
    /// Friendly human-readable name for this device (`null` or empty resets to OS name).
    #[serde(default, deserialize_with = "present_or_null")]
    device_name: Option<Option<String>>,
    /// Operator-chosen local disk budget (bytes) for storing AI models.
    #[serde(default, deserialize_with = "present_or_null")]
    disk_budget_bytes: Option<Option<u64>>,
    /// Explicit opt-in ("Discover for me") for extended read-only discovery of
    /// local inference engines and GGUF stores.
    #[serde(default)]
    auto_discover_local_models: Option<bool>,
    /// Friendly device names for paired peers (`PeerId → label`; empty label removes).
    #[serde(default)]
    peer_labels: Option<std::collections::BTreeMap<String, String>>,
}

/// `Some(None)` for an explicit `null`, `Some(Some(v))` for a value; a
/// missing field stays `None` through `#[serde(default)]`.
fn present_or_null<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn handle_control_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SettingsUpdateRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    if state.tor_socks5_proxy.is_some()
        && (req.providing_enabled == Some(true)
            || req.cluster_enabled == Some(true)
            || req.serve_model_content == Some(true)
            || req.public_donate_enabled == Some(true)
            || req.public_donate_cluster_models == Some(true)
            || req.public_donate_bridged_capabilities == Some(true))
    {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "Providing, public donation, cluster sharing, and model-content serving are disabled while --tor-socks5 Join-Only mode is active."
            }),
        );
    }
    if let Some(Some(t)) = req.thermal_limit_c {
        if !(40.0..=105.0).contains(&t) {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "Thermal limit must be between 40°C and 105°C."}),
            );
        }
    }

    let local_peer_id = state.discovery.local_peer_id().to_string();
    let _mutation_guard = state.node_config.lock_mutations().await;
    let prev_cfg = state.node_config.snapshot();
    // An opt-in is a compound control mutation: establish that the requested
    // transport can start before changing either persistent settings file.
    // The router still observes the previous consent until node.toml commits.
    let prepared_public_transport = if req.public_consume_enabled == Some(true) {
        let Some(transport) = state.router.public_transport() else {
            return control_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":"Public Pool ephemeral transport is unavailable"}),
            );
        };
        if transport.reconcile(true).await.is_err() {
            if !prev_cfg.public_consume_enabled {
                let _ = transport.reconcile(false).await;
            }
            return control_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":"Public Pool ephemeral transport is unavailable"}),
            );
        }
        (!prev_cfg.public_consume_enabled).then_some(transport)
    } else {
        None
    };
    let node_cfg = match state.node_config.update(|cfg| {
        if let Some(done) = req.onboarding_completed {
            cfg.onboarding_completed = done;
        }
        if let Some(auto_discover) = req.auto_discover_local_models {
            cfg.auto_discover_local_models = auto_discover;
        }
        if let Some(serve_content) = req.serve_model_content {
            cfg.serve_model_content = serve_content;
        }
        if let Some(cluster) = req.cluster_enabled {
            cfg.cluster_enabled = cluster;
        }
        if let Some(peers) = req.cluster_rpc_peers.clone() {
            let cleaned: Vec<String> = peers
                .into_iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            if cleaned.iter().any(|p| p == &local_peer_id) {
                anyhow::bail!("cluster_rpc_peers must not include this device's own PeerId");
            }
            if cleaned.is_empty() && req.cluster_tensor_split.is_none() {
                cfg.cluster_tensor_split = None;
            }
            cfg.cluster_rpc_peers = cleaned;
        }
        if let Some(split_opt) = req.cluster_tensor_split.clone() {
            // A manual split turns automatic slice planning off.
            cfg.set_cluster_tensor_split(
                split_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            );
        }
        if let Some(auto_split) = req.cluster_auto_split {
            cfg.set_cluster_auto_split(auto_split);
        }
        if let Some(spread_mode) = req.cluster_spread_mode {
            cfg.cluster_spread_mode = spread_mode;
        }
        if let Some(pause_on_relayed) = req.cluster_pause_on_relayed {
            cfg.cluster_pause_on_relayed = pause_on_relayed;
        }
        if let Some(exclude_local) = req.cluster_exclude_local {
            cfg.cluster_exclude_local = exclude_local;
        }
        if let Some(order) = req.cluster_gpu_order.clone() {
            cfg.cluster_gpu_order = order;
        }
        if let Some(budget) = req.cluster_helper_budget_bytes {
            cfg.cluster_helper_budget_bytes = budget.filter(|bytes| *bytes > 0);
        }
        if let Some(overrides) = req.cluster_slice_overrides.clone() {
            cfg.cluster_slice_overrides = overrides
                .into_iter()
                .map(|(cid, slices)| (cid.trim().to_ascii_lowercase(), slices))
                .collect();
        }
        if let Some(providing) = req.providing_enabled {
            cfg.providing_enabled = providing;
        }
        if let Some(public_consume) = req.public_consume_enabled {
            cfg.public_consume_enabled = public_consume;
        }
        if let Some(apps) = req.public_consume_apps_enabled {
            cfg.public_consume_apps_enabled = apps;
        }
        if let Some(public_donate) = req.public_donate_enabled {
            cfg.public_donate_enabled = public_donate;
        }
        if let Some(cluster_donate) = req.public_donate_cluster_models {
            cfg.public_donate_cluster_models = cluster_donate;
        }
        if let Some(bridge_donate) = req.public_donate_bridged_capabilities {
            cfg.public_donate_bridged_capabilities = bridge_donate;
        }
        if let Some(name_opt) = req.device_name.clone() {
            cfg.device_name = name_opt
                .as_deref()
                .and_then(crate::node_config::sanitize_device_name);
        }
        if let Some(disk_budget) = req.disk_budget_bytes {
            cfg.disk_budget_bytes = disk_budget;
        }
        if let Some(labels) = req.peer_labels.clone() {
            for (peer_id, raw_label) in labels {
                let peer_key = peer_id.trim().to_string();
                if peer_key.is_empty() {
                    continue;
                }
                if let Some(clean) = crate::node_config::sanitize_device_name(&raw_label) {
                    cfg.peer_labels.insert(peer_key, clean);
                } else {
                    cfg.peer_labels.remove(&peer_key);
                }
            }
        }
        Ok(())
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            // Validation or persistence failed before the new consent was
            // committed; discard any newly prepared transport as well.
            if let Some(transport) = prepared_public_transport {
                let _ = transport.reconcile(false).await;
            }
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": err.to_string()}),
            );
        }
    };
    // The helper budget and slice overrides apply live. Switching between
    // manual and automatic splitting, or cluster mode itself (which decides
    // whether slice planning runs at all, helpers or not), changes how the
    // worker starts.
    let rpc_config_changed = node_cfg.cluster_rpc_peers != prev_cfg.cluster_rpc_peers
        || node_cfg.cluster_tensor_split != prev_cfg.cluster_tensor_split
        || node_cfg.cluster_auto_split != prev_cfg.cluster_auto_split
        || node_cfg.cluster_enabled != prev_cfg.cluster_enabled;

    let pol_cfg = match state.policy.update_config(|pol| {
        if let Some(enabled) = req.providing_enabled {
            pol.serve_models = if enabled {
                node_cfg.approved_provide_models.clone()
            } else {
                Vec::new()
            };
        }
        if let Some(pause) = req.manual_pause {
            pol.manual_pause = pause;
        }
        if let Some(bat) = req.auto_pause_on_battery {
            pol.auto_pause_on_battery = bat;
        }
        if let Some(thermal) = req.thermal_limit_c {
            pol.auto_pause_on_thermal_threshold_c = thermal;
        }
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            if let Some(transport) = prepared_public_transport {
                let _ = transport.reconcile(false).await;
            }
            tracing::error!(error = %err, "failed to persist policy.toml in settings update; rolling back node.toml");
            let rb_result = state.node_config.update(|cfg| {
                if req.onboarding_completed.is_some() {
                    cfg.onboarding_completed = prev_cfg.onboarding_completed;
                }
                if req.auto_discover_local_models.is_some() {
                    cfg.auto_discover_local_models = prev_cfg.auto_discover_local_models;
                }
                if req.serve_model_content.is_some() {
                    cfg.serve_model_content = prev_cfg.serve_model_content;
                }
                if req.cluster_enabled.is_some() {
                    cfg.cluster_enabled = prev_cfg.cluster_enabled;
                }
                if req.cluster_rpc_peers.is_some() {
                    cfg.cluster_rpc_peers = prev_cfg.cluster_rpc_peers.clone();
                }
                if req.cluster_tensor_split.is_some()
                    || req.cluster_rpc_peers.is_some()
                    || req.cluster_auto_split.is_some()
                {
                    cfg.cluster_tensor_split = prev_cfg.cluster_tensor_split.clone();
                }
                if req.cluster_auto_split.is_some() || req.cluster_tensor_split.is_some() {
                    cfg.cluster_auto_split = prev_cfg.cluster_auto_split;
                }
                if req.cluster_spread_mode.is_some() {
                    cfg.cluster_spread_mode = prev_cfg.cluster_spread_mode;
                }
                if req.cluster_pause_on_relayed.is_some() {
                    cfg.cluster_pause_on_relayed = prev_cfg.cluster_pause_on_relayed;
                }
                if req.cluster_exclude_local.is_some() {
                    cfg.cluster_exclude_local = prev_cfg.cluster_exclude_local;
                }
                if req.cluster_gpu_order.is_some() {
                    cfg.cluster_gpu_order = prev_cfg.cluster_gpu_order.clone();
                }
                if req.cluster_helper_budget_bytes.is_some() {
                    cfg.cluster_helper_budget_bytes = prev_cfg.cluster_helper_budget_bytes;
                }
                if req.cluster_slice_overrides.is_some() {
                    cfg.cluster_slice_overrides = prev_cfg.cluster_slice_overrides.clone();
                }
                if req.providing_enabled.is_some() {
                    cfg.providing_enabled = prev_cfg.providing_enabled;
                }
                if req.public_consume_enabled.is_some() {
                    cfg.public_consume_enabled = prev_cfg.public_consume_enabled;
                }
                if req.public_consume_apps_enabled.is_some() {
                    cfg.public_consume_apps_enabled = prev_cfg.public_consume_apps_enabled;
                }
                if req.public_donate_enabled.is_some() {
                    cfg.public_donate_enabled = prev_cfg.public_donate_enabled;
                }
                if req.public_donate_cluster_models.is_some() {
                    cfg.public_donate_cluster_models = prev_cfg.public_donate_cluster_models;
                }
                if req.public_donate_bridged_capabilities.is_some() {
                    cfg.public_donate_bridged_capabilities =
                        prev_cfg.public_donate_bridged_capabilities;
                }
                if req.device_name.is_some() {
                    cfg.device_name = prev_cfg.device_name.clone();
                }
                if req.disk_budget_bytes.is_some() {
                    cfg.disk_budget_bytes = prev_cfg.disk_budget_bytes;
                }
                if req.peer_labels.is_some() {
                    cfg.peer_labels = prev_cfg.peer_labels.clone();
                }
                Ok(())
            });
            let msg = if let Err(rb_err) = rb_result {
                tracing::error!(error = %rb_err, "failed to roll back node.toml after policy update failure");
                format!("{err}; rollback of node.toml also failed: {rb_err}")
            } else {
                err.to_string()
            };
            return control_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": msg}),
            );
        }
    };
    // Only now that both files are saved: a rolled-back change must not stay
    // in effect here.
    if let Some(quorum) = state.router.cluster_quorum() {
        if node_cfg.cluster_spread_mode != prev_cfg.cluster_spread_mode {
            quorum.set_spread_mode(node_cfg.cluster_spread_mode);
        }
        if node_cfg.cluster_pause_on_relayed != prev_cfg.cluster_pause_on_relayed {
            quorum.set_pause_on_relayed(node_cfg.cluster_pause_on_relayed);
        }
        if node_cfg.cluster_exclude_local != prev_cfg.cluster_exclude_local {
            quorum.set_exclude_local(node_cfg.cluster_exclude_local);
        }
        if node_cfg.cluster_gpu_order != prev_cfg.cluster_gpu_order {
            quorum.set_gpu_order(node_cfg.cluster_gpu_order.clone());
        }
    }

    if !rpc_config_changed
        && (node_cfg.cluster_helper_budget_bytes != prev_cfg.cluster_helper_budget_bytes
            || node_cfg.cluster_slice_overrides != prev_cfg.cluster_slice_overrides)
    {
        if let Some(quorum) = state.router.cluster_quorum().cloned() {
            tokio::spawn(async move {
                quorum.rebalance(std::time::Duration::from_secs(5)).await;
            });
        }
    }
    // Stop before clearing the peer catalog, under the same mutation guard,
    // so an immediate disable/re-enable is a fresh identity and stale network
    // work from the old generation cannot refill the catalog after revocation.
    if req.public_consume_enabled == Some(false) {
        if let Some(transport) = state.router.public_transport() {
            let _ = transport.reconcile(false).await;
        }
        state.registry.clear_public_pool();
    }
    if node_cfg.auto_discover_local_models != prev_cfg.auto_discover_local_models {
        *state.cached_probe.write().await = None;
    }
    if node_cfg.providing_enabled != prev_cfg.providing_enabled {
        if let Err(err) = state
            .registry
            .sync_network_publication_for_models(
                state.tor_socks5_proxy.is_none() && node_cfg.providing_enabled,
                Some(&node_cfg.approved_provide_models),
            )
            .await
        {
            tracing::warn!(error = %err, "failed to sync DHT model publication after settings update");
        }
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "onboarding_completed": node_cfg.onboarding_completed,
            "auto_discover_local_models": node_cfg.auto_discover_local_models,
            "providing_enabled": node_cfg.providing_enabled,
            "public_consume_enabled": node_cfg.public_consume_enabled,
            "public_consume_apps_enabled": node_cfg.public_consume_apps_enabled,
            "public_donate_enabled": if state.tor_socks5_proxy.is_some() { false } else { node_cfg.public_donate_enabled },
            "public_donate_cluster_models": state.tor_socks5_proxy.is_none() && node_cfg.public_donate_cluster_models,
            "public_donate_bridged_capabilities": state.tor_socks5_proxy.is_none() && node_cfg.public_donate_bridged_capabilities,
            "serve_model_content": node_cfg.serve_model_content,
            "cluster_enabled": node_cfg.cluster_enabled,
            "cluster_rpc_peers": node_cfg.cluster_rpc_peers,
            "cluster_tensor_split": node_cfg.cluster_tensor_split,
            "cluster_helper_budget_bytes": node_cfg.cluster_helper_budget_bytes,
            "disk_budget_bytes": node_cfg.disk_budget_bytes,
            "device_name": node_cfg.device_name,
            "peer_labels": node_cfg.peer_labels,
            "cluster_auto_split": matches!(
                node_cfg.cluster_split_mode(),
                crate::node_config::ClusterSplitMode::Auto
            ),
            "cluster_spread_mode": node_cfg.cluster_spread_mode,
            "cluster_pause_on_relayed": node_cfg.cluster_pause_on_relayed,
            "cluster_exclude_local": node_cfg.cluster_exclude_local,
            "cluster_gpu_order": node_cfg.cluster_gpu_order,
            "cluster_slice_overrides": node_cfg.cluster_slice_overrides,
            "restart_required": rpc_config_changed,
            "policy": {
                "manual_pause": pol_cfg.manual_pause,
                "auto_pause_on_battery": pol_cfg.auto_pause_on_battery,
                "thermal_limit_c": pol_cfg.auto_pause_on_thermal_threshold_c,
            }
        }),
    )
}

async fn handle_control_runtime(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let probe = current_or_fresh_probe(&state).await;
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "hardware": probe.hardware,
            "runtime": probe.runtime,
        }),
    )
}

/// `POST /api/lucid/cluster/rebalance`: poll every helper now, repack every
/// sliced model onto the best current plan, and return the cluster status.
async fn handle_control_cluster_rebalance(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let Some(quorum) = state.router.cluster_quorum().cloned() else {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "automatic slice planning is not active on this node"
            }),
        );
    };
    quorum.rebalance(CLUSTER_REBALANCE_WAIT).await;
    handle_control_cluster(State(state), Query(ClusterQuery::default()), headers).await
}

/// Longest `POST /api/lucid/cluster/rebalance` waits for the replan.
const CLUSTER_REBALANCE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterPinRequest {
    model: String,
    pinned: bool,
}

/// Pin a model warm (or unpin it): `{ "model": "<alias or CID>", "pinned": bool }`.
/// Loopback control only; the body is parsed after authorization. The idle
/// and keep-warm watchers observe the committed `node.toml` change at once.
async fn handle_control_cluster_pin(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !monitor.loopback_bind {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": "Keep Warm requires local control."}),
        );
    }
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let Ok(req) = serde_json::from_slice::<ClusterPinRequest>(&body) else {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Expected {\"model\": string, \"pinned\": boolean}."}),
        );
    };
    if req.pinned && state.tor_socks5_proxy.is_some() {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "Keep Warm is unavailable while --tor-socks5 Join-Only mode is active."
            }),
        );
    }
    let _mutation_guard = state.node_config.lock_mutations().await;
    let mut unpin_equivalents = Vec::new();
    if !req.pinned {
        let needle = req.model.trim();
        let needle_base = needle
            .strip_suffix(":latest")
            .or_else(|| needle.strip_suffix(":LATEST"))
            .unwrap_or(needle);
        unpin_equivalents.push(needle.to_string());
        for m in state.registry.local_installed_async().await {
            let cid_hex = m.model_cid.to_hex();
            let id_base = m
                .model_id
                .strip_suffix(":latest")
                .or_else(|| m.model_id.strip_suffix(":LATEST"))
                .unwrap_or(&m.model_id);
            if id_base.eq_ignore_ascii_case(needle_base) || cid_hex.eq_ignore_ascii_case(needle) {
                unpin_equivalents.push(m.model_id);
                unpin_equivalents.push(cid_hex);
            }
        }
        for caps in state.registry.local_models_async().await {
            let cid_hex = caps.model_cid.to_hex();
            let id_base = caps
                .model_id
                .strip_suffix(":latest")
                .or_else(|| caps.model_id.strip_suffix(":LATEST"))
                .unwrap_or(&caps.model_id);
            if id_base.eq_ignore_ascii_case(needle_base) || cid_hex.eq_ignore_ascii_case(needle) {
                unpin_equivalents.push(caps.model_id);
                unpin_equivalents.push(cid_hex);
            }
        }
    }
    let mut outcome = Ok(false);
    let saved = state.node_config.update(|cfg| {
        if req.pinned {
            outcome = cfg.set_cluster_model_pinned(&req.model, true);
            outcome.clone().map(|_| ()).map_err(anyhow::Error::from)
        } else {
            // Validate the requested name first, then remove every equivalent
            // spelling (alias, :latest, and CID hex) so unpinning from Desktop
            // by CID always clears an alias pin written in node.toml.
            outcome = cfg.set_cluster_model_pinned(&req.model, false);
            if let Ok(removed) = outcome {
                let extra = cfg.unpin_cluster_model_equivalents(&unpin_equivalents);
                outcome = Ok(removed || extra);
            }
            outcome.clone().map(|_| ()).map_err(anyhow::Error::from)
        }
    });
    use crate::node_config::ClusterPinError;
    match (outcome, saved) {
        (Err(ClusterPinError::InvalidModel), _) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Invalid model name."}),
        ),
        (Err(ClusterPinError::LimitReached), _) => control_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!(
                    "At most {} models can be kept warm. Turn Keep Warm off for another model first.",
                    crate::node_config::MAX_PINNED_CLUSTER_MODELS
                )
            }),
        ),
        (Ok(_), Err(error)) => {
            tracing::warn!(%error, "failed to save keep-warm pin");
            control_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "Could not save the Keep Warm setting."}),
            )
        }
        (Ok(changed), Ok(cfg)) => control_response(
            StatusCode::OK,
            serde_json::json!({
                "model": req.model.trim().to_ascii_lowercase(),
                "pinned": cfg.is_cluster_model_pinned(&req.model),
                "changed": changed,
                "pinned_cluster_models": cfg.pinned_cluster_models,
                "keep_warm_active": state.tor_socks5_proxy.is_none() && cfg.cluster_keep_warm_active(),
            }),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ClusterQuery {
    #[serde(default)]
    summary: Option<String>,
}

impl ClusterQuery {
    fn is_summary(&self) -> bool {
        matches!(
            self.summary.as_deref().map(str::trim),
            Some("1" | "true" | "yes")
        )
    }
}

async fn handle_control_cluster(
    State(state): State<AppState>,
    Query(query): Query<ClusterQuery>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let summary_only = query.is_summary();
    let node_cfg = state.node_config.snapshot();
    let probe = if summary_only {
        state.cached_probe.read().await.clone()
    } else {
        Some(current_or_fresh_probe(&state).await)
    };
    let snapshot = tokio::time::timeout(
        std::time::Duration::from_millis(if summary_only { 250 } else { 1000 }),
        state.discovery.reachability_snapshot(),
    )
    .await
    .ok()
    .and_then(|res| res.ok());

    let connected_peers = snapshot
        .map(|snap| control_peer_entries(&state, snap.connections))
        .unwrap_or_default();

    let inspectable_models: Vec<serde_json::Value> = if summary_only {
        Vec::new()
    } else if let Some(discovered_clone) = probe.as_ref().map(|p| p.discovered_models.clone()) {
        tokio::task::spawn_blocking(move || {
            discovered_clone
                .into_iter()
                .map(|m| {
                    let gguf = crate::shard_plan::inspect_gguf_shard_metadata(
                        std::path::Path::new(&m.path),
                    )
                    .ok();
                    serde_json::json!({
                        "name": m.name,
                        "path": m.path,
                        "size_bytes": m.size_bytes,
                        "source": m.source,
                        "fits_local": m.fits_hardware,
                        "architecture": gguf.as_ref().map(|g| g.architecture.clone()),
                        "total_layers": gguf.as_ref().map(|g| g.block_count),
                    })
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    let local_memory = probe
        .as_ref()
        .map(|p| {
            p.hardware
                .gpu_vram_bytes
                .unwrap_or(p.hardware.recommended_max_model_bytes)
        })
        .unwrap_or(0);
    let local_device_name = node_cfg
        .device_name
        .clone()
        .or_else(|| probe.as_ref().map(|p| p.hardware.device_name.clone()))
        .unwrap_or_else(|| "This Device".to_string());
    let local_backend = probe
        .as_ref()
        .map(|p| p.hardware.gpu_backend.clone())
        .unwrap_or_else(|| "local".to_string());
    let local_summary = probe
        .as_ref()
        .map(|p| p.hardware.summary.clone())
        .unwrap_or_default();
    let peer_metadata = state
        .router
        .cluster_quorum()
        .map(|quorum| quorum.peer_metadata())
        .unwrap_or_default();
    let mut quorum_views = state
        .router
        .cluster_quorum()
        .map(|quorum| quorum.snapshot())
        .unwrap_or_default();
    for view in &mut quorum_views {
        for (idx, helper) in view.helpers.iter_mut().enumerate() {
            if let Some(peer_id) = node_cfg.cluster_rpc_peers.get(idx) {
                if let Some(custom) = node_cfg.peer_labels.get(peer_id) {
                    helper.label = custom.clone();
                } else if let Some(remote_name) = peer_metadata
                    .get(peer_id)
                    .and_then(|meta| meta.device_name.as_ref())
                {
                    helper.label = remote_name.clone();
                }
            }
        }
    }

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "cluster_enabled": node_cfg.cluster_enabled,
            "cluster_rpc_peers": node_cfg.cluster_rpc_peers,
            "cluster_tensor_split": node_cfg.cluster_tensor_split,
            "cluster_helper_budget_bytes": node_cfg.cluster_helper_budget_bytes,
            "disk_budget_bytes": node_cfg.disk_budget_bytes,
            "peer_labels": node_cfg.peer_labels,
            "peer_metadata": peer_metadata,
            "cluster_auto_split": matches!(
                node_cfg.cluster_split_mode(),
                crate::node_config::ClusterSplitMode::Auto
            ),
            "cluster_spread_mode": node_cfg.cluster_spread_mode,
            "cluster_pause_on_relayed": node_cfg.cluster_pause_on_relayed,
            "cluster_exclude_local": node_cfg.cluster_exclude_local,
            "cluster_gpu_order": node_cfg.cluster_gpu_order,
            "cluster_slice_overrides": node_cfg.cluster_slice_overrides,
            "quorum": quorum_views,
            "active_rpc_offload": state.router.local_worker_uses_rpc_offload(),
            "shard_stage_bridge_configured": state.shard_stage_bridge_port.is_some(),
            "trust_tier": "trusted-circle",
            "trust_label": crate::shard_plan::ShardTrustTier::TrustedCircle.trust_label(),
            "untrusted_sharding_allowed": false,
            "local_node": {
                "peer_id": state.discovery.local_peer_id().to_string(),
                "verifying_key_hex": hex::encode(state.client_identity.peer_id_bytes()),
                "device_name": local_device_name,
                "available_memory_bytes": local_memory,
                "backend": local_backend,
                "summary": local_summary,
            },
            "connected_peers": connected_peers,
            "enrolled_peers": sorted_enrolled_circle_peers(&state),
            "models": inspectable_models,
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterPlanRequest {
    model_name: String,
    #[serde(default)]
    model_path: Option<String>,
    #[serde(default)]
    model_cid_hex: Option<String>,
    #[serde(default)]
    total_layers: Option<u32>,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    trust_tier: Option<crate::shard_plan::ShardTrustTier>,
    peers: Vec<crate::shard_plan::PeerShardCapacity>,
}

async fn handle_control_cluster_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClusterPlanRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let tier = req
        .trust_tier
        .unwrap_or(crate::shard_plan::ShardTrustTier::TrustedCircle);
    if tier != crate::shard_plan::ShardTrustTier::TrustedCircle {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "Untrusted sharded execution is disabled pending partial-compute verification ADR approval."
            }),
        );
    }

    let alias = req.model_name.trim();
    if alias.is_empty() || alias.len() > 160 {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Invalid model_name."}),
        );
    }

    let cid_hex = req
        .model_cid_hex
        .clone()
        .unwrap_or_else(|| crate::registry::ModelCid::development_name_hash(alias).to_hex());

    // Prefer exact GGUF header metadata when an approved local model path is provided.
    let spec = if let Some(path_raw) = req.model_path.as_deref() {
        let probe = current_or_fresh_probe(&state).await;
        let allowed = probe
            .discovered_models
            .iter()
            .any(|m| m.path == path_raw.trim());
        if !allowed {
            return control_response(
                StatusCode::FORBIDDEN,
                serde_json::json!({"error": "model_path must match a read-only discovered local model."}),
            );
        }
        match crate::shard_plan::inspect_gguf_shard_metadata(std::path::Path::new(path_raw.trim()))
        {
            Ok(meta) => crate::shard_plan::shard_spec_from_gguf(cid_hex, alias.to_string(), &meta),
            Err(err) => {
                return control_response(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": format!("Could not read GGUF header: {err}")}),
                );
            }
        }
    } else {
        let total_layers = req.total_layers.unwrap_or(80);
        let size_bytes = req.size_bytes.unwrap_or(42 * 1024 * 1024 * 1024);
        let synthetic_meta = crate::shard_plan::GgufShardMetadata {
            architecture: "llama".to_string(),
            block_count: total_layers,
            embedding_length: None,
            file_size_bytes: size_bytes,
        };
        crate::shard_plan::shard_spec_from_gguf(cid_hex, alias.to_string(), &synthetic_meta)
    };

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);

    let signed = match crate::shard_plan::plan_pipeline_shards(
        &state.client_identity,
        &spec,
        &req.peers,
        tier,
        now_ms,
        30 * 60 * 1000,
    ) {
        Ok(plan) => plan,
        Err(err) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": err.to_string()}),
            );
        }
    };
    if let Err(err) = crate::shard_plan::verify_shard_plan(&signed, now_ms) {
        return control_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": format!("Plan self-verification failed: {err}")}),
        );
    }

    control_response(
        StatusCode::OK,
        serde_json::json!({
            "verified": true,
            "required_memory_bytes": spec.total_required_bytes(),
            "signed_plan": signed,
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterExecuteRequest {
    #[serde(default)]
    job_id: Option<String>,
    signed_plan: crate::shard_plan::SignedShardPartitionPlan,
    input_base64: String,
    #[serde(default)]
    per_stage_timeout_ms: Option<u64>,
}

async fn handle_control_cluster_execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClusterExecuteRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    if !state.node_config.snapshot().cluster_enabled {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "Trusted-circle cluster mode is disabled on this node. Enable cluster_enabled in /api/lucid/settings first."
            }),
        );
    }
    if req.signed_plan.plan.trust_tier != crate::shard_plan::ShardTrustTier::TrustedCircle {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "Untrusted sharded execution is disabled pending partial-compute verification ADR approval."
            }),
        );
    }

    let job_id = match req.job_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 128
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return control_response(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": "Invalid job_id."}),
                );
            }
            trimmed.to_string()
        }
        None => uuid::Uuid::new_v4().to_string(),
    };

    let input_bytes =
        match base64::engine::general_purpose::STANDARD.decode(req.input_base64.trim()) {
            Ok(bytes) => bytes,
            Err(_) => {
                return control_response(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": "input_base64 must be valid standard base64."}),
                );
            }
        };
    if input_bytes.is_empty() || input_bytes.len() > phase_net::SHARD_STAGE_MAX_PAYLOAD_BYTES {
        return control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "error": format!(
                    "Decoded input size {} outside 1..={} bytes.",
                    input_bytes.len(),
                    phase_net::SHARD_STAGE_MAX_PAYLOAD_BYTES
                )
            }),
        );
    }

    let timeout = std::time::Duration::from_millis(
        req.per_stage_timeout_ms
            .unwrap_or(30_000)
            .clamp(500, 60_000),
    );
    let local_bridge = match state.shard_stage_bridge_port {
        Some(port) => match crate::shard_worker::LoopbackStageBridgeExecutor::new(port, timeout) {
            Ok(exec) => Some(exec),
            Err(err) => {
                return control_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"error": format!("Invalid local stage bridge config: {err}")}),
                );
            }
        },
        None => None,
    };
    let local_exec_ref: Option<&dyn crate::shard_worker::ShardStageExecutor> = local_bridge
        .as_ref()
        .map(|b| b as &dyn crate::shard_worker::ShardStageExecutor);

    match crate::shard_worker::execute_sharded_pipeline(
        &state.discovery,
        &state.client_identity,
        &req.signed_plan,
        &job_id,
        &input_bytes,
        local_exec_ref,
        timeout,
    )
    .await
    {
        Ok(output) => {
            let trust_label = TrustLabel::from_wire(&output.verification.trust_label);
            let mut response = control_response(
                StatusCode::OK,
                serde_json::json!({
                "verified": true,
                "trust_label": output.verification.trust_label,
                "job_id": job_id,
                "output_base64": base64::engine::general_purpose::STANDARD.encode(&output.output_payload),
                "verification": output.verification,
                "receipts": output.receipts,
                }),
            );
            if trust_label == Some(TrustLabel::TrustedCircleSharded) {
                set_trust_label(&mut response, TrustLabel::TrustedCircleSharded);
            }
            response
        }
        Err(err) => control_response(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "verified": false,
                "error": err.to_string(),
            }),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeSetupRequest {
    /// `"pin_detected"` or `"download_pinned"`
    action: String,
    #[serde(default)]
    confirm_permission: bool,
}

async fn handle_control_runtime_setup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RuntimeSetupRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    if !req.confirm_permission {
        return control_response(
            StatusCode::PRECONDITION_REQUIRED,
            serde_json::json!({"error": "Explicit user permission (confirm_permission: true) is required before installing or pinning an inference runtime."}),
        );
    }
    if state.tor_socks5_proxy.is_some() && req.action == "download_pinned" {
        return control_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "Runtime downloads use clearnet HTTPS and are disabled while --tor-socks5 is active."
            }),
        );
    }

    let _guard = state.runtime_lock.lock().await;
    let probe = current_or_fresh_probe(&state).await;

    let result = match req.action.as_str() {
        "pin_detected" => {
            let Some(detected) = probe.runtime.detected_path.as_deref() else {
                return control_response(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({"error": "No existing llama-server binary was detected on this machine."}),
                );
            };
            crate::runtime_manager::pin_existing_runtime(std::path::Path::new(detected))
                .await
                .map(|(path, sha)| (path, sha, "pinned".to_string()))
        }
        "download_pinned" => {
            crate::runtime_manager::download_and_install_pinned_runtime(&probe.hardware, None)
                .await
                .map(|(path, sha, asset)| (path, sha, format!("downloaded {}", asset.tag)))
        }
        _ => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "action must be 'pin_detected' or 'download_pinned'"}),
            );
        }
    };

    let (binary_path, sha256, detail) = match result {
        Ok(ok) => ok,
        Err(err) => {
            tracing::warn!(error = %err, "runtime setup failed");
            return control_response(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({"error": err.to_string()}),
            );
        }
    };

    let updated = match crate::runtime_manager::persist_runtime_pin(
        &state.node_config,
        binary_path,
        sha256,
    ) {
        Ok(cfg) => cfg,
        Err(err) => {
            return control_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": err.to_string()}),
            );
        }
    };

    let refreshed = crate::runtime_manager::probe_system(&updated).await;
    *state.cached_probe.write().await = Some(refreshed.clone());
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "detail": detail,
            "runtime": refreshed.runtime,
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollRequest {
    invitation: String,
    /// Explicit consent to grant the issuer access back. Off unless sent.
    #[serde(default)]
    accept_mutual: bool,
}

fn pair_response<T: Serialize>(result: anyhow::Result<T>) -> Response {
    match result.and_then(|value| Ok(serde_json::to_value(value)?)) {
        Ok(value) => control_response(StatusCode::OK, value),
        Err(error) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": error.to_string()}),
        ),
    }
}

#[derive(Deserialize)]
struct PairNearbyQuery {
    discoverable: Option<u8>,
}

async fn handle_pair_nearby(
    State(state): State<AppState>,
    Extension(pairing): Extension<Pairing>,
    Query(query): Query<PairNearbyQuery>,
) -> Response {
    let discoverable = match query.discoverable {
        None => None,
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => return pair_response::<()>(Err(anyhow::anyhow!("discoverable must be 0 or 1"))),
    };
    pair_response(
        pairing
            .list_nearby(
                discoverable,
                &state.policy,
                state.tor_socks5_proxy.is_some(),
            )
            .await,
    )
}

#[derive(Deserialize)]
struct PairStartRequest {
    peer_id: String,
    mutual: bool,
}

async fn handle_pair_start(
    Extension(pairing): Extension<Pairing>,
    Json(request): Json<PairStartRequest>,
) -> Response {
    match request.peer_id.parse() {
        Ok(peer) => pair_response(pairing.start_nearby(peer, request.mutual).await),
        Err(_) => pair_response::<()>(Err(anyhow::anyhow!("invalid pairing peer ID"))),
    }
}

async fn handle_pair_pending(Extension(pairing): Extension<Pairing>) -> Response {
    pair_response(
        pairing
            .pending()
            .map(|sessions| serde_json::json!({ "sessions": sessions })),
    )
}

#[derive(Deserialize)]
struct PairConfirmRequest {
    session_id: String,
    approve: bool,
    accept_mutual: bool,
}

async fn handle_pair_confirm(
    Extension(pairing): Extension<Pairing>,
    Json(request): Json<PairConfirmRequest>,
) -> Response {
    pair_response(pairing.confirm(&request.session_id, request.approve, request.accept_mutual))
}

#[derive(Deserialize)]
struct PairCreateCodeRequest {
    mutual: bool,
}

async fn handle_pair_create_code(
    Extension(pairing): Extension<Pairing>,
    Json(request): Json<PairCreateCodeRequest>,
) -> Response {
    pair_response(pairing.create_pair_code(request.mutual).await)
}

#[derive(Deserialize)]
struct PairJoinCodeRequest {
    code: String,
    accept_mutual: bool,
}

async fn handle_pair_join_code(
    Extension(pairing): Extension<Pairing>,
    Json(request): Json<PairJoinCodeRequest>,
) -> Response {
    pair_response(
        pairing
            .join_pair_code(&request.code, request.accept_mutual)
            .await,
    )
}

#[derive(Deserialize)]
struct PairCancelRequest {
    session_id: String,
}

async fn handle_pair_cancel(
    Extension(pairing): Extension<Pairing>,
    Json(request): Json<PairCancelRequest>,
) -> Response {
    pair_response(
        pairing
            .cancel(&request.session_id)
            .map(|()| serde_json::json!({ "ok": true })),
    )
}

async fn handle_consumer_enroll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<EnrollRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    match state
        .consumer
        .enroll_with(&request.invitation, request.accept_mutual)
        .await
    {
        Ok(status) => control_response(StatusCode::ACCEPTED, serde_json::json!(status)),
        Err(_) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Invitation is invalid, expired, or enrollment is unavailable."}),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInvitationRequest {
    #[serde(default = "default_invitation_ttl")]
    ttl_seconds: u64,
    #[serde(default)]
    mutual: bool,
}

fn default_invitation_ttl() -> u64 {
    15 * 60
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectInvitationRequest {
    invitation: String,
}

/// Read-only: validates locally and never publishes, enrolls, or stores.
async fn handle_inspect_invitation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<InspectInvitationRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    control_response(
        StatusCode::OK,
        serde_json::json!(state.consumer.inspect_invitation(&request.invitation)),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokePeerRequest {
    peer_id: String,
}

async fn handle_control_revoke_peer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RevokePeerRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let peer_id: phase_net::PeerId = match request.peer_id.trim().parse() {
        Ok(id) => id,
        Err(_) => {
            return control_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "Invalid peer_id."}),
            );
        }
    };
    let _mutation_guard = state.node_config.lock_mutations().await;
    let summary = match state.consumer.revoke_peer(&peer_id) {
        Ok(summary) => summary,
        Err(err) => {
            tracing::warn!(error = %err, "failed to persist peer revocation");
            return control_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "Could not persist peer revocation."}),
            );
        }
    };
    let mut removed_allowlist = 0usize;
    if let Err(err) = state.policy.update_config(|pol| {
        let before = pol.authorized_submitters.len();
        pol.authorized_submitters.retain(|key_hex| {
            let mut raw = [0_u8; 32];
            if hex::decode_to_slice(key_hex, &mut raw).is_ok() {
                if let Ok(mapped) = crate::registry::peer_id_from_ed25519_pubkey(&raw) {
                    return mapped != peer_id;
                }
            }
            true
        });
        removed_allowlist = before.saturating_sub(pol.authorized_submitters.len());
    }) {
        tracing::error!(error = %err, "failed to prune revoked peer from policy allowlist");
        return control_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "revoked": false,
                "error": "Enrollment grants were cleared, but failed to update policy allowlist; peer revocation is incomplete."
            }),
        );
    }
    let peer_str = peer_id.to_string();
    if let Err(err) = state.node_config.update(|cfg| {
        cfg.cluster_rpc_peers
            .retain(|entry| !entry.contains(&peer_str));
        cfg.peer_labels.remove(&peer_str);
        Ok(())
    }) {
        tracing::error!(error = %err, "failed to prune revoked peer from node_config cluster_rpc_peers");
        return control_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "revoked": false,
                "error": "Enrollment and policy allowlist were cleared, but failed to update node cluster configuration; peer revocation is incomplete."
            }),
        );
    }
    control_response(
        StatusCode::OK,
        serde_json::json!({
            "revoked": true,
            "peer_id": peer_str,
            "removed_issued_grants": summary.removed_issued_grants,
            "removed_received_grants": summary.removed_received_grants,
            "removed_pending_invitations": summary.removed_pending_invitations,
            "removed_allowlist": removed_allowlist,
        }),
    )
}

async fn handle_create_invitation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateInvitationRequest>,
) -> Response {
    if let Some(response) = authorize_control(&state, &headers) {
        return response;
    }
    let cluster_enabled = state.node_config.snapshot().cluster_enabled;
    if state.registry.local_models_async().await.is_empty()
        && state.shard_stage_bridge_port.is_none()
        && !cluster_enabled
    {
        return control_response(
            StatusCode::CONFLICT,
            serde_json::json!({"error": "This node is not serving models or Trusted Circle GPU capacity."}),
        );
    }
    match state
        .consumer
        .create_invitation_with(request.ttl_seconds, request.mutual)
        .await
    {
        Ok(invitation) => control_response(StatusCode::CREATED, serde_json::json!(invitation)),
        Err(_) => control_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "Could not create invitation. Check its lifetime and pending invitation limit."}),
        ),
    }
}

async fn handle_tags(State(state): State<AppState>) -> Json<TagsResponse> {
    let mut installed = state.registry.local_installed_async().await;
    let mut loaded_only = state.registry.local_models_async().await;
    // A sliced model is listed only while all of its slices are online, so
    // clients never pick a model that would be refused.
    if let Some(quorum) = state.router.cluster_quorum() {
        installed.retain(|model| !quorum.hides(&model.model_cid.to_hex()));
        loaded_only.retain(|caps| !quorum.hides(&caps.model_cid.to_hex()));
    }
    loaded_only.retain(|caps| {
        !installed
            .iter()
            .any(|model| model.model_cid == caps.model_cid)
    });
    loaded_only.sort_by(|left, right| {
        left.model_id
            .cmp(&right.model_id)
            .then_with(|| left.model_cid.0.cmp(&right.model_cid.0))
    });
    let mut models = installed
        .iter()
        .map(tag_model_from_installed)
        .collect::<Vec<_>>();
    for caps in &loaded_only {
        models.push(tag_model_from_caps_async(state.verified_model_dir.as_deref(), caps).await);
    }
    let mut known = installed
        .iter()
        .map(|model| model.model_cid)
        .collect::<std::collections::HashSet<_>>();
    known.extend(loaded_only.iter().map(|caps| caps.model_cid));
    // Serve cached network models immediately so Ollama clients (e.g. Open
    // WebUI polling `/api/tags`) never stall on a multi-second Kademlia scan.
    // Refresh the network catalog asynchronously in the background.
    let cached = state.registry.cached_network_models().await;
    let remote = if !cached.is_empty() {
        let registry = state.registry.clone();
        tokio::spawn(async move {
            let _ = registry.discover_network_models().await;
        });
        Ok(cached)
    } else {
        match tokio::time::timeout(
            std::time::Duration::from_millis(400),
            state.registry.discover_network_models(),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let registry = state.registry.clone();
                tokio::spawn(async move {
                    let _ = registry.discover_network_models().await;
                });
                Ok(Vec::new())
            }
        }
    };
    let public_active = public_ephemeral_active(&state).await;
    let mut unconfirmed_remote = Vec::new();
    match remote {
        Ok(remote) => {
            for entry in remote {
                let has_trusted = entry.providers.iter().any(|peer| {
                    state.router.classify_remote_provider(peer)
                        == Some(crate::router::PeerTier::TrustedCircle)
                });
                if has_trusted {
                    if known.insert(entry.caps.model_cid) {
                        models.push(tag_model_from_network(&entry, "authorized"));
                    }
                } else if !(public_active
                    && entry
                        .providers
                        .iter()
                        .all(|peer| state.registry.is_public_pool_peer(peer)))
                {
                    unconfirmed_remote.push(entry);
                }
            }
        }
        Err(error) => tracing::debug!(%error, "network model catalog unavailable"),
    }
    for caps in public_models_for_apps(&state).await {
        // Listed even beside the same model at home: the name says where it runs.
        known.insert(caps.model_cid);
        let mut tag = tag_model_from_caps_with_size(None, &caps);
        // Open WebUI sends back `model`, others `name`: both say where it runs.
        tag.name = public_model_name(&caps);
        tag.model.clone_from(&tag.name);
        tag.x_lucid_access = Some("public-pool");
        models.push(tag);
    }
    for entry in unconfirmed_remote {
        if known.insert(entry.caps.model_cid) {
            models.push(tag_model_from_network(&entry, "access_not_confirmed"));
        }
    }
    models.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.model.cmp(&b.model)));
    Json(TagsResponse { models })
}

async fn handle_show(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ShowRequest>,
) -> Response {
    let requested = req.model.or(req.name).unwrap_or_default();
    if public_model_alias(&requested).is_some() {
        let caps = if parse_local_only(&headers) {
            None
        } else {
            public_model_for_apps(&state, &requested).await
        };
        let Some(caps) = caps else {
            return unknown_model_response(&requested);
        };
        let mut show = show_response_from_caps(&caps);
        show.capabilities
            .retain(|capability| !matches!(*capability, "tools" | "vision"));
        return Json(show).into_response();
    }
    let installed = resolve_local_installed(&state, &requested).await;
    let virtual_alias = crate::router::is_virtual_chat_alias(&requested);
    let local_only = parse_local_only(&headers);
    if virtual_alias && (local_only || installed.is_none()) {
        let Some(ready) = state
            .router
            .ready_chat_model(&requested, local_only, false)
            .await
            .filter(|ready| !matches!(&ready.decision.via, RouteVia::PublicPool { .. }))
        else {
            return busy_response(no_ready_chat_model(local_only));
        };
        let caps = ready.caps;
        let mut show = match resolve_local_installed(&state, &caps.model_cid.to_hex()).await {
            Some(installed) => show_response_from_installed_and_caps(&installed, Some(&caps)),
            None => show_response_from_caps(&caps),
        };
        show.model = Some(caps.model_id.clone());
        return with_resolved_model(Json(show).into_response(), Some(&caps.model_id));
    }
    if let Some(installed) = installed {
        let loaded = state
            .registry
            .local_models_async()
            .await
            .into_iter()
            .find(|caps| caps.model_cid == installed.model_cid);
        let mut show = show_response_from_installed_and_caps(&installed, loaded.as_ref());
        if virtual_alias {
            show.model = Some(installed.model_id.clone());
        }
        return with_resolved_model(
            Json(show).into_response(),
            virtual_alias.then_some(&installed.model_id),
        );
    }
    let resolved = match resolve_local_model_caps(&state, &requested).await {
        Ok(Some(caps)) => caps,
        Ok(None) => {
            let requested = ollama_routing_model_name(&requested);
            let cid = crate::registry::ModelCid::from_hex(&requested).ok();
            let candidates = state
                .registry
                .discover_network_models()
                .await
                .unwrap_or_default();
            let matches = candidates
                .iter()
                .filter(|model| {
                    cid == Some(model.caps.model_cid) || model.caps.model_id == requested
                })
                .collect::<Vec<_>>();
            return match matches.as_slice() {
                [model] => Json(show_response_from_caps(&model.caps)).into_response(),
                [] => unknown_model_response(&requested),
                _ => (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "error": "Model name is ambiguous. Choose its exact catalog identifier."
                    })),
                )
                    .into_response(),
            };
        }
        Err(error) => {
            tracing::warn!(
                model = %sanitize_for_log(&requested),
                error = %error,
                "model metadata resolution failed"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "model metadata resolution failed" })),
            )
                .into_response();
        }
    };

    Json(show_response_from_caps(&resolved)).into_response()
}

fn tag_model_from_installed(model: &crate::registry::InstalledModel) -> TagModel {
    let name = ollama_model_name(&model.model_id);
    let family = model
        .model_id
        .split([':', '-'])
        .next()
        .unwrap_or(&model.model_id)
        .to_string();
    TagModel {
        name: name.clone(),
        model: name,
        modified_at: rfc3339_from_unix_millis(model.installed_at),
        size: model.size_bytes,
        digest: format!("sha256:{}", model.model_cid.to_hex()),
        details: TagModelDetails {
            format: Some(model.format.clone()),
            family: family.clone(),
            families: vec![family],
            parameter_size: String::new(),
            quantization_level: "unknown".to_string(),
        },
        x_lucid_access: None,
    }
}

/// The model registry tracks availability. Only the worker snapshot can
/// establish residency for this endpoint.
async fn handle_ps(State(provider): State<Option<ResidentModelsProvider>>) -> Json<PsResponse> {
    let models = match provider {
        Some(provider) => provider().await,
        None => Vec::new(),
    };
    Json(PsResponse { models })
}

async fn tag_model_from_caps_async(
    verified_model_dir: Option<&std::path::Path>,
    caps: &crate::registry::ModelCapabilities,
) -> TagModel {
    let size = match verified_model_dir {
        Some(dir) => tokio::fs::metadata(dir.join(format!("{}.gguf", caps.model_cid.to_hex())))
            .await
            .ok()
            .map(|metadata| metadata.len()),
        None => None,
    };
    tag_model_from_caps_with_size(size, caps)
}

fn tag_model_from_caps_with_size(
    size: Option<u64>,
    caps: &crate::registry::ModelCapabilities,
) -> TagModel {
    let name = ollama_model_name(&caps.model_id);
    TagModel {
        name: name.clone(),
        model: name,
        modified_at: rfc3339_from_unix_millis(caps.advertised_at),
        size: size.unwrap_or_default(),
        digest: format!("sha256:{}", caps.model_cid.to_hex()),
        details: model_details_from_caps(caps),
        x_lucid_access: None,
    }
}

fn tag_model_from_network(model: &crate::registry::NetworkModel, access: &'static str) -> TagModel {
    let mut tag = tag_model_from_caps_with_size(model.size_bytes, &model.caps);
    // Open WebUI uses `model` as the dispatch ID and `name` for display.
    // Bind selection to exact bytes even when publishers reuse a human alias.
    tag.model = model.caps.model_cid.to_hex();
    if let Some(format) = &model.format {
        tag.details.format = Some(format.clone());
    }
    tag.x_lucid_access = Some(access);
    tag
}

fn model_details_from_caps(caps: &crate::registry::ModelCapabilities) -> TagModelDetails {
    let family = caps
        .model_id
        .split([':', '-'])
        .next()
        .unwrap_or(&caps.model_id)
        .to_string();
    let format = match caps.backend.as_str() {
        "llama.cpp"
        | crate::registry::LLAMA_CPP_EMBEDDING_BACKEND
        | crate::registry::LLAMA_CPP_VISION_BACKEND => Some("gguf".to_string()),
        "echo" => Some("phase-echo".to_string()),
        _ => None,
    };
    TagModelDetails {
        format,
        family: family.clone(),
        families: vec![family],
        parameter_size: String::new(),
        quantization_level: caps.quantization.clone(),
    }
}

fn show_response_from_caps(caps: &crate::registry::ModelCapabilities) -> ShowResponse {
    let mut model_info = std::collections::BTreeMap::new();
    model_info.insert(
        "phase.model_cid".to_string(),
        serde_json::Value::String(caps.model_cid.to_hex()),
    );
    model_info.insert(
        "phase.backend".to_string(),
        serde_json::Value::String(caps.backend.clone()),
    );
    model_info.insert(
        "phase.context_length".to_string(),
        serde_json::Value::from(caps.context_length),
    );
    model_info.insert(
        "phase.max_concurrent".to_string(),
        serde_json::Value::from(caps.max_concurrent),
    );
    model_info.insert(
        "phase.advertised_at".to_string(),
        serde_json::Value::from(caps.advertised_at),
    );
    model_info.insert(
        "phase.valid_until".to_string(),
        serde_json::Value::from(caps.valid_until),
    );
    ShowResponse {
        model: None,
        details: model_details_from_caps(caps),
        capabilities: model_capabilities(caps),
        model_info,
    }
}

/// Ollama `/api/show` capabilities. Clients such as Open WebUI only offer
/// native function calling when `"tools"` is listed and image uploads when
/// `"vision"` is listed.
fn model_capabilities(caps: &crate::registry::ModelCapabilities) -> Vec<&'static str> {
    if !caps.supports_chat() {
        return vec!["embedding"];
    }
    let mut out = vec!["completion"];
    if crate::router::tools::backend_supports_tool_calling(&caps.backend) {
        out.push("tools");
    }
    if caps.supports_vision() {
        out.push("vision");
    }
    out
}

fn show_response_from_installed_and_caps(
    model: &crate::registry::InstalledModel,
    caps: Option<&crate::registry::ModelCapabilities>,
) -> ShowResponse {
    let mut model_info = std::collections::BTreeMap::new();
    model_info.insert(
        "phase.model_cid".to_string(),
        serde_json::Value::String(model.model_cid.to_hex()),
    );
    model_info.insert(
        "phase.verification".to_string(),
        serde_json::Value::String("content_verified".to_string()),
    );
    model_info.insert(
        "phase.size_bytes".to_string(),
        serde_json::Value::from(model.size_bytes),
    );
    model_info.insert(
        "phase.installed_at".to_string(),
        serde_json::Value::from(model.installed_at),
    );
    if let Some(caps) = caps {
        model_info.insert(
            "phase.backend".to_string(),
            serde_json::Value::String(caps.backend.clone()),
        );
        model_info.insert(
            "phase.context_length".to_string(),
            serde_json::Value::from(caps.context_length),
        );
        model_info.insert(
            "phase.max_concurrent".to_string(),
            serde_json::Value::from(caps.max_concurrent),
        );
        model_info.insert(
            "phase.advertised_at".to_string(),
            serde_json::Value::from(caps.advertised_at),
        );
        model_info.insert(
            "phase.valid_until".to_string(),
            serde_json::Value::from(caps.valid_until),
        );
    }
    let family = model
        .model_id
        .split([':', '-'])
        .next()
        .unwrap_or(&model.model_id)
        .to_string();
    ShowResponse {
        model: None,
        details: TagModelDetails {
            format: Some(model.format.clone()),
            family: family.clone(),
            families: vec![family],
            parameter_size: String::new(),
            quantization_level: caps
                .map(|caps| caps.quantization.clone())
                .unwrap_or_else(|| "unknown".to_string()),
        },
        capabilities: caps.map(model_capabilities).unwrap_or_default(),
        model_info,
    }
}

fn ollama_model_name(model_id: &str) -> String {
    if model_id.contains(':') {
        model_id.to_string()
    } else {
        format!("{model_id}:latest")
    }
}

fn ollama_routing_model_name(model: &str) -> String {
    crate::registry::normalize_model_alias(model)
        .map(|normalized| {
            normalized
                .strip_suffix(":latest")
                .unwrap_or(&normalized)
                .to_string()
        })
        .unwrap_or_else(|_| model.to_string())
}

async fn resolve_local_model_caps(
    state: &AppState,
    requested: &str,
) -> anyhow::Result<Option<crate::registry::ModelCapabilities>> {
    let local_models = state.registry.local_models_async().await;
    let requested_cid = match crate::registry::ModelCid::from_hex(requested) {
        Ok(cid) => Some(cid),
        Err(_) => {
            let normalized = match crate::registry::normalize_model_alias(requested) {
                Ok(alias) => alias,
                Err(_) => return Ok(None),
            };
            let alias = normalized.strip_suffix(":latest").unwrap_or(&normalized);
            if let Some(caps) = find_local_model_by_alias(&local_models, &normalized) {
                return Ok(Some(caps.clone()));
            }
            state.registry.resolve_model_cid(alias).await?
        }
    };
    Ok(requested_cid.and_then(|cid| local_models.into_iter().find(|caps| caps.model_cid == cid)))
}

async fn resolve_local_installed(
    state: &AppState,
    requested: &str,
) -> Option<crate::registry::InstalledModel> {
    let installed = state.registry.local_installed_async().await;
    if let Ok(cid) = crate::registry::ModelCid::from_hex(requested) {
        return installed.into_iter().find(|model| model.model_cid == cid);
    }
    let normalized = crate::registry::normalize_model_alias(requested).ok()?;
    let alias = normalized.strip_suffix(":latest").unwrap_or(&normalized);
    installed.into_iter().find(|model| model.model_id == alias)
}

fn unknown_model_response(requested: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "error": format!("model '{}' not found", sanitize_for_log(requested)),
        })),
    )
        .into_response()
}

fn invalid_request_response(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

fn validate_chat_request(request: &ChatRequest) -> Result<(), &'static str> {
    if request.keep_alive.is_some() {
        return Err("keep_alive is not supported; contributor policy controls model residency");
    }
    if request.format.is_some() {
        return Err("structured format is not supported");
    }
    match &request.think {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(_)) => {}
        Some(serde_json::Value::String(level))
            if matches!(level.as_str(), "low" | "medium" | "high") => {}
        Some(_) => return Err("think must be a boolean or one of low, medium, high"),
    }
    let mut total_bytes = 0usize;
    let mut total_images = 0usize;
    let mut total_image_bytes = 0usize;
    for message in &request.messages {
        if parse_role(&message.role).is_none() {
            return Err("chat message role must be system, user, assistant, or tool");
        }
        if message.images.len() > crate::worker_llama::MAX_IMAGES_PER_MESSAGE {
            return Err("at most 4 images per message are allowed");
        }
        for image in &message.images {
            total_images += 1;
            if total_images > crate::worker_llama::MAX_TOTAL_IMAGES_PER_REQUEST {
                return Err("at most 8 images per request are allowed");
            }
            let normalized = crate::worker_llama::image_data_url_from_base64(image)?;
            total_image_bytes = total_image_bytes
                .checked_add(normalized.len())
                .ok_or("attached images exceed the maximum request payload limit")?;
            if total_image_bytes > crate::worker_llama::MAX_TOTAL_IMAGE_BASE64_BYTES {
                return Err("attached images exceed the maximum request payload limit");
            }
        }
        total_bytes = total_bytes
            .checked_add(message.content.len())
            .ok_or("chat input is too large")?;
        if total_bytes > MAX_HTTP_INPUT_BYTES {
            return Err("chat input exceeds the 1572864-byte limit");
        }
    }
    Ok(())
}

/// The tool-calling parts of a chat request, translated to the protocol.
#[derive(Debug, Default)]
struct WireToolRequest {
    messages: Vec<PhaseChatMessage>,
    tools: Vec<ToolDefinition>,
    tool_choice: Option<ToolChoice>,
}

/// Translate chat messages, tools and tool choice into protocol types.
/// Shared by Ollama `/api/chat` and OpenAI `/v1/chat/completions`. Error
/// messages are fixed literals: they never echo tool names, schemas or
/// arguments.
fn chat_tool_request_from_wire(
    messages: &[WireMessage],
    tools: Option<&serde_json::Value>,
    tool_choice: Option<&serde_json::Value>,
) -> Result<WireToolRequest, String> {
    let messages = messages
        .iter()
        .map(chat_message_from_wire)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(WireToolRequest {
        messages,
        tools: tools_from_wire(tools)?,
        tool_choice: tool_choice_from_wire(tool_choice)?,
    })
}

fn chat_message_from_wire(message: &WireMessage) -> Result<PhaseChatMessage, String> {
    let role = parse_role(&message.role)
        .ok_or_else(|| "chat message role must be system, user, assistant, or tool".to_string())?;
    let name = match (&message.tool_name, &message.name) {
        (Some(tool_name), Some(name)) if tool_name != name => {
            return Err("message tool_name and name must agree".to_string())
        }
        (Some(name), _) | (None, Some(name)) => Some(name.clone()),
        (None, None) => None,
    };
    Ok(PhaseChatMessage {
        role,
        content: message.content.clone(),
        images: message.images.clone(),
        tool_calls: message
            .tool_calls
            .iter()
            .map(tool_call_from_wire)
            .collect::<Result<Vec<_>, _>>()?,
        tool_call_id: message.tool_call_id.clone(),
        name,
    })
}

fn tool_call_from_wire(call: &WireToolCall) -> Result<ToolCall, String> {
    let arguments_json = match &call.function.arguments {
        None | Some(serde_json::Value::Null) => "{}".to_string(),
        Some(serde_json::Value::String(encoded)) if encoded.trim().is_empty() => "{}".to_string(),
        Some(serde_json::Value::String(encoded)) => encoded.clone(),
        Some(object @ serde_json::Value::Object(_)) => serde_json::to_string(object)
            .map_err(|_| "tool call arguments could not be encoded".to_string())?,
        Some(_) => {
            return Err("tool call arguments must be a JSON object or JSON string".to_string())
        }
    };
    Ok(ToolCall {
        id: call.id.clone().unwrap_or_default(),
        r#type: call.kind.clone().unwrap_or_else(|| "function".to_string()),
        function: ToolFunctionCall {
            name: call.function.name.clone(),
            arguments_json,
        },
    })
}

fn tools_from_wire(tools: Option<&serde_json::Value>) -> Result<Vec<ToolDefinition>, String> {
    let entries = match tools {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(serde_json::Value::Array(entries)) => entries,
        Some(_) => return Err("tools must be an array".to_string()),
    };
    if entries.len() > crate::router::tools::MAX_TOOLS_PER_REQUEST {
        return Err(format!(
            "tool count exceeds {} per request",
            crate::router::tools::MAX_TOOLS_PER_REQUEST
        ));
    }
    entries
        .iter()
        .map(|entry| {
            let tool: WireTool = serde_json::from_value(entry.clone())
                .map_err(|_| "each tool must be {\"type\":\"function\",\"function\":{\"name\",\"description\",\"parameters\"}}".to_string())?;
            if tool.function.strict == Some(true) {
                return Err("strict tool schemas are not supported".to_string());
            }
            let parameters_json = match tool.function.parameters {
                None | Some(serde_json::Value::Null) => None,
                // `serde_json` maps are ordered, so this is a canonical encoding.
                Some(schema) => Some(
                    serde_json::to_string(&schema)
                        .map_err(|_| "tool parameter schema could not be encoded".to_string())?,
                ),
            };
            Ok(ToolDefinition {
                r#type: tool.kind,
                function: ToolFunctionDefinition {
                    name: tool.function.name,
                    description: tool.function.description,
                    parameters_json,
                },
            })
        })
        .collect()
}

fn tool_choice_from_wire(choice: Option<&serde_json::Value>) -> Result<Option<ToolChoice>, String> {
    const INVALID: &str =
        "tool_choice must be \"auto\", \"none\", \"required\", or {\"type\":\"function\",\"function\":{\"name\"}}";
    let Some(choice) = choice else {
        return Ok(None);
    };
    match choice {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(mode) => match mode.as_str() {
            "auto" => Ok(Some(ToolChoice::Auto)),
            "none" => Ok(Some(ToolChoice::None)),
            "required" => Ok(Some(ToolChoice::Required)),
            _ => Err(INVALID.to_string()),
        },
        serde_json::Value::Object(object) => {
            let function_type = object.get("type").and_then(serde_json::Value::as_str);
            let name = object
                .get("function")
                .and_then(serde_json::Value::as_object)
                .filter(|function| function.len() == 1)
                .and_then(|function| function.get("name"))
                .and_then(serde_json::Value::as_str);
            match (function_type, name, object.len()) {
                (Some("function"), Some(name), 2) => Ok(Some(ToolChoice::Function {
                    name: name.to_string(),
                })),
                _ => Err(INVALID.to_string()),
            }
        }
        _ => Err(INVALID.to_string()),
    }
}

/// Everything a tool-calling HTTP turn must prove before any call is
/// released to the client (who may execute it):
///
/// - the calls honour the signed request's tool contract
///   ([`ToolCallPolicy`]: declared names, unique ids, `tool_choice`, parallel
///   limit) and the terminal agrees with them;
/// - for a local executor, a real signed receipt exists, is signed by this
///   node, is bound to this manifest, equals the terminal result, and commits
///   exactly the ordered chunks that were streamed.
///
/// Remote results are already bound to their receipt by the router, which
/// applies the same tool contract before recording a verified success.
struct ToolTurn {
    policy: crate::router::tools::ToolCallPolicy,
    calls: crate::router::tools::ToolCallCollector,
    replay: phase_protocol::CommitmentAccumulator,
    terminal_result: Option<phase_protocol::JobResult>,
    manifest_hash: [u8; 32],
    local_signer: [u8; 32],
}

impl ToolTurn {
    fn new(spec: &InferenceJobSpec, manifest_hash: [u8; 32], local_signer: &NodeIdentity) -> Self {
        Self {
            policy: crate::router::tools::ToolCallPolicy::for_spec(spec),
            calls: crate::router::tools::ToolCallCollector::default(),
            replay: phase_protocol::CommitmentAccumulator::new(),
            terminal_result: None,
            manifest_hash,
            local_signer: local_signer.verifying_key().to_bytes(),
        }
    }

    fn calls(&self) -> &[ToolCall] {
        self.calls.calls()
    }

    fn observe_final(&mut self, result: &phase_protocol::JobResult) {
        if self.terminal_result.is_none() {
            self.terminal_result = Some(result.clone());
        }
    }

    /// Error text is fixed: it never echoes tool content (SEC-10).
    fn verify(&self, terminal: &HttpTerminal, finished: &FinishedReceipt) -> Result<(), String> {
        let completion = terminal
            .completion
            .as_ref()
            .ok_or_else(|| "worker stream ended without a terminal event".to_string())?;
        self.policy
            .check_outcome(completion, self.calls())
            .map_err(|reason| format!("tool-call result violates the request: {reason}"))?;
        if finished.verification != ReceiptVerification::Local {
            return Ok(());
        }
        let receipt = finished
            .receipt
            .as_ref()
            .ok_or_else(|| "local tool-call result has no signed receipt".to_string())?;
        receipt
            .verify()
            .map_err(|_| "local receipt signature is invalid".to_string())?;
        if receipt.verifying_key().map(|key| key.to_bytes()) != Some(self.local_signer) {
            return Err("local receipt was not signed by this node".to_string());
        }
        if receipt.result.job_spec_hash != self.manifest_hash
            || receipt.job_id_bytes() != Some(self.manifest_hash)
        {
            return Err("local receipt is bound to a different job".to_string());
        }
        if self.terminal_result.as_ref() != Some(&receipt.result) {
            return Err("local receipt does not match the terminal result".to_string());
        }
        if (
            receipt.result.output_commitment,
            receipt.result.output_chunk_count,
        ) != self.replay.peek()
        {
            return Err("local receipt does not commit the streamed output".to_string());
        }
        Ok(())
    }
}

/// The [`ToolTurn`] for a signed manifest, when it is a tool-calling request.
fn tool_turn_for(
    manifest: &phase_protocol::SignedManifest<JobSpec>,
    local_signer: &NodeIdentity,
) -> Result<Option<ToolTurn>, String> {
    let JobSpec::Inference(spec) = &manifest.payload else {
        return Ok(None);
    };
    if !spec.uses_tools() {
        return Ok(None);
    }
    let manifest_hash = manifest
        .manifest_hash()
        .map_err(|error| error.to_string())?;
    Ok(Some(ToolTurn::new(spec, manifest_hash, local_signer)))
}

/// Validate one committed chat output chunk. `"token"` chunks are text;
/// `"tool_call"` chunks are accepted only for tool requests, must decode to a
/// bounded, valid [`ToolCall`] (within the per-turn count and aggregate
/// argument caps), and must follow all text. Calls are collected (not
/// exposed) so they can be released only after [`ToolTurn::verify`].
fn validated_chat_chunk<'a>(
    chunk: &'a OutputChunk,
    next_output_seq: &mut u64,
    tool_turn: &mut Option<ToolTurn>,
) -> Result<Option<&'a str>, String> {
    if let Some(turn) = tool_turn.as_mut() {
        turn.replay.update(chunk);
    }
    if chunk.kind != OUTPUT_CHUNK_KIND_TOOL_CALL {
        if let Some(turn) = tool_turn.as_mut() {
            turn.calls.observe(chunk)?;
        }
        return validated_text_chunk(chunk, next_output_seq).map(Some);
    }
    let Some(turn) = tool_turn.as_mut() else {
        return Err("worker emitted a tool call for a request without tools".to_string());
    };
    if chunk.seq != *next_output_seq {
        return Err("worker emitted an out-of-sequence tool call chunk".to_string());
    }
    turn.calls.observe(chunk)?;
    *next_output_seq = next_output_seq
        .checked_add(1)
        .ok_or_else(|| "worker output sequence overflowed".to_string())?;
    Ok(None)
}

/// Ollama wire shape for emitted tool calls: `arguments` is a JSON *object*,
/// and `function.index` lets Open WebUI accumulate calls by position.
fn ollama_tool_calls_json(calls: &[ToolCall]) -> serde_json::Value {
    serde_json::Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                serde_json::json!({
                    "id": call.id,
                    "function": {
                        "index": index,
                        "name": call.function.name,
                        "arguments": tool_arguments_object(call),
                    },
                })
            })
            .collect(),
    )
}

/// Arguments were validated as a JSON object when the chunk was accepted.
fn tool_arguments_object(call: &ToolCall) -> serde_json::Value {
    serde_json::from_str(&call.function.arguments_json)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()))
}

/// Router or worker refusals that are the client's fault for tool requests.
fn tool_request_rejection(error: &RouterError) -> Option<Response> {
    match error {
        RouterError::Worker(WorkerError::BadManifest(reason)) => Some(invalid_request_response(
            &format!("tool request rejected: {}", sanitize_for_log(reason)),
        )),
        RouterError::Refused { reason }
            if crate::router::tools::is_tool_backend_refusal(reason) =>
        {
            Some(invalid_request_response(TOOL_BACKEND_UNSUPPORTED))
        }
        _ => None,
    }
}

const TOOL_BACKEND_UNSUPPORTED: &str =
    "tool calling requires a llama.cpp backend; no eligible executor for this model supports it";
const VISION_BACKEND_UNSUPPORTED: &str =
    "Selected model does not support image inputs. Choose a Vision model.";

fn validate_generate_request(request: &GenerateRequest) -> Result<(), &'static str> {
    if request.system.is_some()
        || request.keep_alive.is_some()
        || request.raw.is_some()
        || request.suffix.is_some()
        || request.images.is_some()
        || request.template.is_some()
    {
        return Err(
            "system, keep_alive, raw, suffix, images, and template controls are not supported",
        );
    }
    if request.prompt.as_deref().unwrap_or_default().len() > MAX_HTTP_INPUT_BYTES {
        return Err("generate input exceeds the 1572864-byte limit");
    }
    Ok(())
}

fn validate_embedding_input(input: &[String]) -> Result<(), &'static str> {
    if input.len() > MAX_EMBED_INPUTS {
        return Err("embedding input count exceeds 128");
    }
    let mut total_bytes = 0usize;
    for item in input {
        total_bytes = total_bytes
            .checked_add(item.len())
            .ok_or("embedding input is too large")?;
        if total_bytes > MAX_HTTP_INPUT_BYTES {
            return Err("embedding input exceeds the 1572864-byte limit");
        }
    }
    Ok(())
}

/// Translate the bounded Ollama option subset into Phase's signed sampling
/// map. Unknown keys are refused at the HTTP boundary instead of being
/// silently ignored or becoming meaningful after a backend upgrade.
fn parse_ollama_options(
    options: Option<&serde_json::Value>,
) -> Result<(SamplingParams, u32), String> {
    let Some(options) = options else {
        return Ok((SamplingParams::default(), DEFAULT_MAX_TOKENS));
    };
    let object = options
        .as_object()
        .ok_or_else(|| "options must be a JSON object".to_string())?;
    let mut sampling = SamplingParams::default();
    let mut max_tokens = DEFAULT_MAX_TOKENS;
    for (wire_key, value) in object {
        if wire_key == "num_predict" {
            let bound_error = || {
                format!("options.num_predict must be an integer within 1..={MAX_HTTP_MAX_TOKENS}")
            };
            let Some(requested) = value.as_u64() else {
                return Err(bound_error());
            };
            if !(1..=u64::from(MAX_HTTP_MAX_TOKENS)).contains(&requested) {
                return Err(bound_error());
            }
            max_tokens = requested as u32;
            continue;
        }

        let protocol_key = match wire_key.as_str() {
            "temperature" | "top_p" | "top_k" | "min_p" | "seed" | "stop" => wire_key.as_str(),
            "presence_penalty" | "frequency_penalty" => {
                if !value
                    .as_f64()
                    .is_some_and(|penalty| (-2.0..=2.0).contains(&penalty))
                {
                    return Err(format!(
                        "options.{wire_key} must be a number within -2.0..=2.0"
                    ));
                }
                wire_key.as_str()
            }
            "repeat_penalty" | "repetition_penalty" => "repetition_penalty",
            _ => return Err("request contains an unsupported generation option".to_string()),
        };
        if sampling.params.contains_key(protocol_key) {
            return Err("request repeats the same generation option".to_string());
        }
        let encoded = serde_json::to_string(value)
            .map_err(|_| "generation option could not be encoded".to_string())?;
        sampling.params.insert(protocol_key.to_string(), encoded);
    }
    Ok((sampling, max_tokens))
}

/// The generation bound signed into a manifest for `via`: requests relayed to
/// a network peer never exceed [`MAX_REMOTE_MAX_TOKENS`].
fn max_tokens_for_route(via: &RouteVia, requested: u32) -> u32 {
    match via {
        RouteVia::Peer { .. } | RouteVia::PublicPool { .. } => requested.min(MAX_REMOTE_MAX_TOKENS),
        RouteVia::Local | RouteVia::TrustedCircleSharded | RouteVia::Refused { .. } => requested,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateRequest {
    pub model: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub keep_alive: Option<serde_json::Value>,
    #[serde(default)]
    pub options: Option<serde_json::Value>,
    #[serde(default)]
    pub raw: Option<bool>,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub images: Option<Vec<String>>,
    #[serde(default)]
    pub template: Option<String>,
}

/// `/api/generate` — same streaming machinery as `/api/chat`, but the
/// per-chunk field is `"response"` and there's no `"message"` wrapper.
/// `ollama run <model> "<prompt>"` (non-interactive) hits this path.
async fn handle_generate(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
    Json(req): Json<GenerateRequest>,
) -> Response {
    if let Err(error) = validate_generate_request(&req) {
        return invalid_request_response(error);
    }
    let model = req.model.clone();
    let stream_mode = req.stream.unwrap_or(true);
    let prompt = req.prompt.clone().unwrap_or_default();
    let telemetry_guard = monitor.telemetry.begin("generate", "resolving");

    let local_only = parse_local_only(&headers);
    if parse_public_only(&headers) || public_model_alias(&model).is_some() {
        telemetry_guard.fail_unresolved("refused");
        return invalid_request_response(PUBLIC_POOL_CHAT_ONLY);
    }

    // Route decision. Refusals short-circuit to 503 without ever
    // touching the worker.
    let (decision, model_cid, resolved) =
        match route_job(&state, &headers, &model, local_only, false, false, true).await {
            Ok(route) => route,
            Err(response) => {
                telemetry_guard.fail_unresolved("refused");
                return *response;
            }
        };
    let model = resolved.as_deref().unwrap_or(&model);
    let routed_via = public_routed_via_for_router(&state.router, &decision);
    let route_explanation = public_route_explanation(&decision.explanation);
    telemetry_guard.set_routed(
        model,
        routed_via.as_deref(),
        match routed_via.as_deref() {
            Some("local") => Some("local"),
            Some("trusted-circle-sharded") => Some("trusted-circle-sharded"),
            Some("peer") | Some("public-pool") => Some("remote-pending"),
            _ => None,
        },
    );
    tracing::info!(
        routed_via = routed_via.as_deref().unwrap_or("unknown"),
        route_explanation = %route_explanation,
        "HTTP generate route selected"
    );
    let (sampling, max_tokens) = match parse_ollama_options(req.options.as_ref()) {
        Ok(options) => options,
        Err(error) => return invalid_request_response(&error),
    };

    let job_spec = JobSpec::Inference(InferenceJobSpec {
        model_cid,
        messages: Vec::new(),
        prompt: Some(prompt),
        resume_from: None,
        sampling,
        max_tokens: Some(max_tokens_for_route(&decision.via, max_tokens)),
        stream: stream_mode,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    });

    // Public routes sign with their isolated transport identity. Each call's
    // `created_at` differs by wall-clock, keeping manifest hashes distinct.
    let manifest = match state
        .router
        .sign_for_route(&decision, http_manifest(job_spec), &state.client_identity)
        .await
    {
        Ok(m) => m,
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            return refused_response(&reason);
        }
        Err(e) => {
            tracing::error!(error = %e, "manifest signing failed (/api/generate)");
            return (StatusCode::INTERNAL_SERVER_ERROR, "manifest signing failed").into_response();
        }
    };

    let ((handle, mut job_stream, receipt_verification), spot_check) = match state
        .router
        .execute_with_spot_check(&decision, manifest)
        .await
    {
        Ok(t) => t,
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            return refused_response(&reason);
        }
        Err(e) if is_busy_dispatch_error(&e) => {
            tracing::info!("no free model slot or queue position (/api/generate)");
            telemetry_guard.fail("busy");
            return busy_response(BUSY_RESPONSE);
        }
        Err(RouterError::RequestTooLarge { .. }) => {
            telemetry_guard.fail("refused");
            return invalid_request_response(REMOTE_INPUT_TOO_LARGE);
        }
        Err(e) => {
            tracing::error!(error = %e, "router dispatch failed (/api/generate)");
            telemetry_guard.fail("dispatch_error");
            return (StatusCode::INTERNAL_SERVER_ERROR, public_dispatch_error(&e)).into_response();
        }
    };

    let job_id = handle.job_id().clone();
    let started_at = std::time::Instant::now();

    if !stream_mode {
        let mut acc = String::new();
        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        while let Some(ev) = job_stream.next().await {
            match ev {
                JobEvent::Output(chunk) if terminal.output_error.is_none() => {
                    match validated_text_chunk(&chunk, &mut next_output_seq) {
                        Ok(text) => {
                            telemetry_guard.record_token();
                            acc.push_str(text);
                        }
                        Err(error) => {
                            tracing::error!(%job_id, seq = chunk.seq, "invalid generate output chunk");
                            terminal.observe_output_error(error);
                        }
                    }
                }
                JobEvent::Final { result, error } => {
                    prompt_tokens = result.metrics.prompt_tokens;
                    completion_tokens = result.metrics.completion_tokens;
                    terminal.observe(result.completion, error);
                }
                JobEvent::Progress(progress) if next_output_seq == 0 => {
                    telemetry_guard.observe_progress(&HttpProgress::from_event(&progress));
                }
                _ => {}
            }
        }
        let finished_receipt = finish_http_receipt(handle, receipt_verification).await;
        if let Some(reason) = execution_failure_reason(&terminal, finished_receipt.verification) {
            telemetry_guard.fail("execution_error");
            return execution_failure_response(
                reason,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(&route_explanation),
            );
        }
        let total_duration = started_at.elapsed().as_nanos() as u64;
        let body = serde_json::json!({
            "model": model,
            "created_at": rfc3339_now(),
            "response": acc,
            "done": true,
            "done_reason": terminal.done_reason(),
            "context": [],
            "total_duration": total_duration,
            "load_duration": 0u64,
            "prompt_eval_count": prompt_tokens,
            "prompt_eval_duration": 0u64,
            "eval_count": completion_tokens,
            "eval_duration": total_duration,
        });
        let mut resp = (StatusCode::OK, Json(body)).into_response();
        if let Some(commitment) = finished_receipt.commitment.as_ref() {
            if let Ok(hv) = receipt_header_value(commitment).parse() {
                resp.headers_mut().insert("X-Phase-Receipt", hv);
            }
        }
        apply_result_headers(
            &mut resp,
            routed_via.as_deref(),
            finished_receipt.verification,
            Some(&route_explanation),
        );
        let final_label =
            completed_trust_label(routed_via.as_deref(), &finished_receipt, spot_check).await;
        if let Some(label) = final_label {
            set_trust_label(&mut resp, label);
            set_verification_header(
                &mut resp,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(label),
            );
        }
        telemetry_guard.finish(
            terminal.done_reason(),
            final_label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        tracing::info!(%job_id, "non-streaming generate complete");
        return with_resolved_model(resp, resolved.as_deref());
    }

    let model_for_body = model.to_owned();
    let routed_via_for_stream = routed_via.clone();
    let ndjson = stream! {
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;

        while let Some(ev) = job_stream.next().await {
            match ev {
                JobEvent::Output(chunk) if terminal.output_error.is_none() => {
                    match validated_text_chunk(&chunk, &mut next_output_seq) {
                        Ok(text) => {
                            telemetry_guard.record_token();
                            let payload = serde_json::json!({
                                "model": &model_for_body,
                                "created_at": rfc3339_now(),
                                "response": text,
                                "done": false,
                            });
                            if let Ok(mut bytes) = serde_json::to_vec(&payload) {
                                bytes.push(b'\n');
                                yield Ok::<Frame<Bytes>, std::io::Error>(Frame::data(Bytes::from(bytes)));
                            }
                        }
                        Err(error) => {
                            tracing::error!(%job_id, seq = chunk.seq, "invalid generate output chunk");
                            terminal.observe_output_error(error);
                        }
                    }
                }
                JobEvent::Final { result, error } => {
                    prompt_tokens = result.metrics.prompt_tokens;
                    completion_tokens = result.metrics.completion_tokens;
                    terminal.observe(result.completion, error);
                }
                JobEvent::Progress(progress) => {
                    // Queue position / preparation status, only until the
                    // first token: empty-content frames keep clients and
                    // proxies alive without touching the reply text.
                    if next_output_seq == 0 {
                        let progress = HttpProgress::from_event(&progress);
                        telemetry_guard.observe_progress(&progress);
                        if let Some(frame) = ndjson_status_frame(&model_for_body, &progress, false) {
                            yield Ok(frame);
                        }
                    }
                }
                _ => {}
            }
        }
        let finished_receipt = finish_http_receipt(handle, receipt_verification).await;
        let total_duration = started_at.elapsed().as_nanos() as u64;
        if let Some(commitment) = finished_receipt.commitment.as_ref() {
            tracing::info!(
                %job_id,
                commitment = %hex32(commitment),
                verification = ?finished_receipt.verification,
                "terminal receipt resolved (generate)"
            );
        }
        let mut final_value = serde_json::json!({
            "model": &model_for_body,
            "created_at": rfc3339_now(),
            "response": "",
            "done": true,
            "done_reason": terminal.done_reason(),
            "context": [],
            "total_duration": total_duration,
            "load_duration": 0,
            "prompt_eval_count": prompt_tokens,
            "prompt_eval_duration": 0,
            "eval_count": completion_tokens,
            "eval_duration": total_duration,
        });
        let trust_label = stream_terminal_trust_label(
            routed_via_for_stream.as_deref(),
            &mut final_value,
            &terminal,
            &finished_receipt,
            spot_check,
        )
        .await;
        telemetry_guard.finish(
            terminal.done_reason(),
            trust_label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        if let Ok(mut bytes) = serde_json::to_vec(&final_value) {
            bytes.push(b'\n');
            yield Ok(Frame::data(Bytes::from(bytes)));
            if let Some(label) = trust_label {
                yield Ok(trust_label_trailer(label));
            }
        }
    };
    with_resolved_model(
        inference_stream_response(
            ndjson,
            routed_via.as_deref(),
            &route_explanation,
            receipt_verification,
        ),
        resolved.as_deref(),
    )
}

async fn handle_chat(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Response {
    if let Err(error) = validate_chat_request(&req) {
        return invalid_request_response(error);
    }
    // Translate and bound the tool-calling surface before routing, so a
    // malformed tool request is a clean 400 that never reaches a worker.
    let tool_request = match chat_tool_request_from_wire(
        &req.messages,
        req.tools.as_ref(),
        req.tool_choice.as_ref(),
    ) {
        Ok(tool_request) => tool_request,
        Err(error) => return invalid_request_response(&error),
    };
    let mut job = InferenceJobSpec {
        model_cid: String::new(),
        messages: tool_request.messages,
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: None,
        stream: req.stream.unwrap_or(true),
        tools: tool_request.tools,
        tool_choice: tool_request.tool_choice,
        // Ollama's chat API has no parallel-call switch.
        parallel_tool_calls: None,
    };
    let uses_tools = job.uses_tools();
    let uses_images = job.messages.iter().any(|m| !m.images.is_empty());
    // Local bound here; a job this large that routes to a peer is refused
    // by the router before any relay.
    if let Err(error) =
        crate::router::tools::validate_tool_request_within(&job, MAX_HTTP_INPUT_BYTES)
    {
        return invalid_request_response(&error);
    }
    let model = req.model.clone();
    let stream_mode = job.stream;
    let telemetry_guard = monitor.telemetry.begin("chat", "resolving");

    let local_only = parse_local_only(&headers);
    let public_model =
        match chosen_public_model(&state, &headers, &model, uses_tools || uses_images) {
            Ok(public_model) => public_model,
            Err(reason) => {
                telemetry_guard.fail_unresolved("refused");
                return invalid_request_response(reason);
            }
        };

    // Route decision (M5). Refusals short-circuit to 503 before we
    // build a manifest or touch a worker.
    let (decision, model_cid, resolved) = if let Some(public_model) = public_model {
        let (decision, cid) = state.router.route_public_only(public_model).await;
        if let RouteVia::Refused { reason } = &decision.via {
            telemetry_guard.fail_unresolved("refused");
            return refused_response(reason);
        }
        let Some(cid) = cid else {
            telemetry_guard.fail_unresolved("refused");
            return refused_response("model CID resolution failed");
        };
        (decision, cid.to_hex(), None)
    } else {
        match route_job(
            &state,
            &headers,
            &model,
            local_only,
            uses_tools,
            uses_images,
            true,
        )
        .await
        {
            Ok(route) => route,
            Err(response) => {
                telemetry_guard.fail_unresolved("refused");
                return *response;
            }
        }
    };
    let model = resolved.as_deref().unwrap_or(&model);
    let routed_via = public_routed_via_for_router(&state.router, &decision);
    let route_explanation = public_route_explanation(&decision.explanation);
    telemetry_guard.set_routed(
        model,
        routed_via.as_deref(),
        match routed_via.as_deref() {
            Some("local") => Some("local"),
            Some("trusted-circle-sharded") => Some("trusted-circle-sharded"),
            Some("peer") | Some("public-pool") => Some("remote-pending"),
            _ => None,
        },
    );
    tracing::info!(
        routed_via = routed_via.as_deref().unwrap_or("unknown"),
        route_explanation = %route_explanation,
        "HTTP chat route selected"
    );
    let (sampling, max_tokens) = match parse_ollama_options(req.options.as_ref()) {
        Ok(options) => options,
        Err(error) => return invalid_request_response(&error),
    };

    // Translate wire → JobSpec. Non-tool requests keep their v0.2.0 shape
    // (all tool fields empty), so their canonical bytes are unchanged.
    job.model_cid = model_cid;
    job.sampling = sampling;
    job.max_tokens = Some(max_tokens_for_route(&decision.via, max_tokens));
    let job_spec = JobSpec::Inference(job);

    // Real signed manifest. M5 swapped the pseudo-manifest UUID for a
    // canonical Ed25519 signature over the job spec; `created_at` carries
    // enough entropy to keep successive JobIds distinct.
    let manifest = match state
        .router
        .sign_for_route(&decision, http_manifest(job_spec), &state.client_identity)
        .await
    {
        Ok(m) => m,
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            return refused_response(&reason);
        }
        Err(e) => {
            tracing::error!(error = %e, "manifest signing failed (/api/chat)");
            return (StatusCode::INTERNAL_SERVER_ERROR, "manifest signing failed").into_response();
        }
    };
    let mut tool_turn = match tool_turn_for(&manifest, &state.client_identity) {
        Ok(turn) => turn,
        Err(error) => {
            tracing::error!(%error, "manifest hashing failed (/api/chat)");
            return (StatusCode::INTERNAL_SERVER_ERROR, "manifest hashing failed").into_response();
        }
    };

    // A choice by header is LUCID's own, and does not need the switch for other apps.
    let named_public = public_model.is_some() && !parse_public_only(&headers);
    let dispatched = crate::router::dispatch_named_public(named_public, || {
        state.router.execute_with_spot_check(&decision, manifest)
    })
    .await;
    let ((handle, mut job_stream, receipt_verification), spot_check) = match dispatched {
        Ok(t) => t,
        Err(e) if (uses_tools || uses_images) && tool_request_rejection(&e).is_some() => {
            telemetry_guard.fail("refused");
            return tool_request_rejection(&e).expect("checked by the match guard");
        }
        Err(RouterError::Refused { reason })
            if uses_images && crate::router::is_vision_backend_refusal(&reason) =>
        {
            telemetry_guard.fail("refused");
            return invalid_request_response(VISION_BACKEND_UNSUPPORTED);
        }
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            return refused_response(&reason);
        }
        Err(e) if is_busy_dispatch_error(&e) => {
            tracing::info!("no free model slot or queue position (/api/chat)");
            telemetry_guard.fail("busy");
            return busy_response(BUSY_RESPONSE);
        }
        Err(RouterError::RequestTooLarge { .. }) => {
            telemetry_guard.fail("refused");
            return invalid_request_response(REMOTE_INPUT_TOO_LARGE);
        }
        Err(e) => {
            if matches!(decision.via, RouteVia::PublicPool { .. }) {
                tracing::warn!(
                    reason = "public_dispatch_error",
                    "public pool chat dispatch failed"
                );
            } else {
                tracing::error!(error = %e, "router dispatch failed");
            }
            telemetry_guard.fail("dispatch_error");
            return (StatusCode::INTERNAL_SERVER_ERROR, public_dispatch_error(&e)).into_response();
        }
    };

    let job_id = handle.job_id().clone();
    let started_at = std::time::Instant::now();

    // ----- non-streaming path: collect everything, send a single JSON ----
    if !stream_mode {
        let mut acc = String::new();
        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        while let Some(ev) = job_stream.next().await {
            match ev {
                JobEvent::Output(chunk) if terminal.output_error.is_none() => {
                    match validated_chat_chunk(&chunk, &mut next_output_seq, &mut tool_turn) {
                        Ok(Some(text)) => {
                            telemetry_guard.record_token();
                            acc.push_str(text);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::error!(%job_id, seq = chunk.seq, "invalid chat output chunk");
                            terminal.observe_output_error(error);
                        }
                    }
                }
                JobEvent::Final { result, error } => {
                    prompt_tokens = result.metrics.prompt_tokens;
                    completion_tokens = result.metrics.completion_tokens;
                    if let Some(turn) = tool_turn.as_mut() {
                        turn.observe_final(&result);
                    }
                    terminal.observe(result.completion, error);
                }
                JobEvent::Progress(progress) if next_output_seq == 0 => {
                    telemetry_guard.observe_progress(&HttpProgress::from_event(&progress));
                }
                _ => {}
            }
        }
        terminal.require_tool_calls_only_for_tool_requests(uses_tools);

        let finished_receipt = finish_http_receipt(handle, receipt_verification).await;
        if let Some(turn) = tool_turn.as_ref() {
            if let Err(reason) = turn.verify(&terminal, &finished_receipt) {
                terminal.observe_output_error(reason);
            }
        }
        if let Some(reason) = execution_failure_reason(&terminal, finished_receipt.verification) {
            telemetry_guard.fail("execution_error");
            return execution_failure_response(
                reason,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(&route_explanation),
            );
        }

        let total_duration = started_at.elapsed().as_nanos() as u64;
        let mut message = serde_json::json!({ "role": "assistant", "content": acc });
        if let Some(calls) = tool_turn
            .as_ref()
            .map(ToolTurn::calls)
            .filter(|calls| !calls.is_empty())
        {
            message["tool_calls"] = ollama_tool_calls_json(calls);
        }
        let body = serde_json::json!({
            "model": model,
            "created_at": rfc3339_now(),
            "message": message,
            "done": true,
            "done_reason": terminal.done_reason(),
            "total_duration": total_duration,
            "load_duration": 0u64,
            "prompt_eval_count": prompt_tokens,
            "prompt_eval_duration": 0u64,
            "eval_count": completion_tokens,
            "eval_duration": total_duration,
        });

        let mut resp = (StatusCode::OK, Json(body)).into_response();
        if let Some(commitment) = finished_receipt.commitment.as_ref() {
            if let Ok(hv) = receipt_header_value(commitment).parse() {
                resp.headers_mut().insert("X-Phase-Receipt", hv);
            }
        }
        apply_result_headers(
            &mut resp,
            routed_via.as_deref(),
            finished_receipt.verification,
            Some(&route_explanation),
        );
        let final_label =
            completed_trust_label(routed_via.as_deref(), &finished_receipt, spot_check).await;
        if let Some(label) = final_label {
            set_trust_label(&mut resp, label);
            set_verification_header(
                &mut resp,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(label),
            );
        }
        telemetry_guard.finish(
            terminal.done_reason(),
            final_label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        tracing::info!(%job_id, "non-streaming chat complete");
        return with_resolved_model(resp, resolved.as_deref());
    }

    // ----- streaming path: NDJSON body driven by the JobStream -----------
    let model_for_body = model.to_owned();
    let routed_via_for_stream = routed_via.clone();
    let ndjson = stream! {
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;

        while let Some(ev) = job_stream.next().await {
            match ev {
                JobEvent::Output(chunk) if terminal.output_error.is_none() => {
                    match validated_chat_chunk(&chunk, &mut next_output_seq, &mut tool_turn) {
                        Ok(None) => {}
                        Ok(Some(text)) => {
                            telemetry_guard.record_token();
                            let payload = ChatChunkResponse {
                                model: &model_for_body,
                                created_at: rfc3339_now(),
                                message: ChatChunkMessage {
                                    role: "assistant",
                                    content: text,
                                },
                                done: false,
                            };
                            match serde_json::to_vec(&payload) {
                                Ok(mut bytes) => {
                                    bytes.push(b'\n');
                                    yield Ok::<Frame<Bytes>, std::io::Error>(Frame::data(Bytes::from(bytes)));
                                }
                                Err(e) => {
                                    tracing::error!(error = %e, "failed to serialize chunk");
                                }
                            }
                        }
                        Err(error) => {
                            tracing::error!(%job_id, seq = chunk.seq, "invalid chat output chunk");
                            terminal.observe_output_error(error);
                        }
                    }
                }
                JobEvent::Final { result, error } => {
                    prompt_tokens = result.metrics.prompt_tokens;
                    completion_tokens = result.metrics.completion_tokens;
                    if let Some(turn) = tool_turn.as_mut() {
                        turn.observe_final(&result);
                    }
                    terminal.observe(result.completion, error);
                }
                JobEvent::Progress(progress) => {
                    // Queue position / preparation status, only until the
                    // first token: empty-content frames keep clients and
                    // proxies alive without touching the reply text.
                    if next_output_seq == 0 {
                        let progress = HttpProgress::from_event(&progress);
                        telemetry_guard.observe_progress(&progress);
                        if let Some(frame) = ndjson_status_frame(&model_for_body, &progress, true) {
                            yield Ok(frame);
                        }
                    }
                }
                _ => {}
            }
        }
        terminal.require_tool_calls_only_for_tool_requests(uses_tools);

        let finished_receipt = finish_http_receipt(handle, receipt_verification).await;
        if let Some(turn) = tool_turn.as_ref() {
            if let Err(reason) = turn.verify(&terminal, &finished_receipt) {
                terminal.observe_output_error(reason);
            }
        }
        let total_duration = started_at.elapsed().as_nanos() as u64;
        if let Some(commitment) = finished_receipt.commitment.as_ref() {
            tracing::info!(
                %job_id,
                commitment = %hex32(commitment),
                verification = ?finished_receipt.verification,
                "terminal receipt resolved"
            );
        }

        // Tool calls are side-effect requests: release them only once the
        // stream terminated cleanly and its receipt verified.
        if let Some(calls) = tool_turn.as_ref().map(ToolTurn::calls).filter(|calls| !calls.is_empty()) {
            if execution_failure_reason(&terminal, finished_receipt.verification).is_none() {
                let payload = serde_json::json!({
                    "model": &model_for_body,
                    "created_at": rfc3339_now(),
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": ollama_tool_calls_json(calls),
                    },
                    "done": false,
                });
                if let Ok(mut bytes) = serde_json::to_vec(&payload) {
                    bytes.push(b'\n');
                    yield Ok(Frame::data(Bytes::from(bytes)));
                }
            }
        }

        let final_payload = ChatFinalResponse {
            model: &model_for_body,
            created_at: rfc3339_now(),
            message: ChatChunkMessage { role: "assistant", content: "" },
            done: true,
            done_reason: terminal.done_reason(),
            total_duration,
            load_duration: 0,
            prompt_eval_count: prompt_tokens,
            prompt_eval_duration: 0,
            eval_count: completion_tokens,
            eval_duration: total_duration,
        };
        let mut final_value = serde_json::to_value(&final_payload).unwrap_or(serde_json::json!({}));
        let trust_label = stream_terminal_trust_label(
            routed_via_for_stream.as_deref(),
            &mut final_value,
            &terminal,
            &finished_receipt,
            spot_check,
        )
        .await;
        telemetry_guard.finish(
            terminal.done_reason(),
            trust_label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        if let Ok(mut bytes) = serde_json::to_vec(&final_value) {
            bytes.push(b'\n');
            yield Ok(Frame::data(Bytes::from(bytes)));
            if let Some(label) = trust_label {
                yield Ok(trust_label_trailer(label));
            }
        }
    };

    with_resolved_model(
        inference_stream_response(
            ndjson,
            routed_via.as_deref(),
            &route_explanation,
            receipt_verification,
        ),
        resolved.as_deref(),
    )
}

// ---------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------

/// Strictly reconstruct one embedding vector per input from sequence-labelled
/// output chunks. The collector records the first protocol violation but the
/// caller continues draining the stream so receipt/commitment verification is
/// never bypassed by malformed worker output.
struct EmbeddingCollector {
    slots: Vec<Option<Vec<f32>>>,
    dimensions: Option<usize>,
    error: Option<String>,
}

impl EmbeddingCollector {
    fn new(expected_outputs: usize) -> Self {
        Self {
            slots: vec![None; expected_outputs],
            dimensions: None,
            error: None,
        }
    }

    fn observe(&mut self, chunk: &OutputChunk) {
        if self.error.is_some() {
            return;
        }
        let result = self.validate_and_store(chunk);
        if let Err(error) = result {
            self.error = Some(error);
        }
    }

    fn validate_and_store(&mut self, chunk: &OutputChunk) -> Result<(), String> {
        if chunk.kind != "embedding" {
            return Err("worker emitted a non-embedding chunk for embedding inference".to_string());
        }
        let index = usize::try_from(chunk.seq)
            .map_err(|_| "worker emitted an out-of-range embedding sequence".to_string())?;
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(|| "worker emitted an extra embedding vector".to_string())?;
        if slot.is_some() {
            return Err("worker emitted a duplicate embedding vector".to_string());
        }
        let vector = serde_json::from_slice::<Vec<f32>>(&chunk.data)
            .map_err(|_| "worker emitted a malformed embedding vector".to_string())?;
        validate_embedding_values(&vector)?;
        match self.dimensions {
            Some(dimensions) if dimensions != vector.len() => {
                return Err("worker emitted inconsistent embedding dimensions".to_string());
            }
            None => self.dimensions = Some(vector.len()),
            Some(_) => {}
        }
        *slot = Some(vector);
        Ok(())
    }

    fn finish(self) -> Result<Vec<Vec<f32>>, String> {
        if let Some(error) = self.error {
            return Err(error);
        }
        self.slots
            .into_iter()
            .map(|slot| {
                slot.ok_or_else(|| {
                    "worker returned fewer embedding vectors than inputs".to_string()
                })
            })
            .collect()
    }
}

fn validate_embedding_values(vector: &[f32]) -> Result<(), String> {
    if vector.is_empty() || vector.len() > MAX_EMBED_DIMENSIONS {
        return Err("worker emitted an invalid embedding dimension".to_string());
    }
    if vector.iter().any(|value| !value.is_finite()) {
        return Err("worker emitted a non-finite embedding value".to_string());
    }
    Ok(())
}

/// Outcome of running the embedding pipeline: the ordered vectors plus the
/// header values that `handle_chat`'s non-streaming branch also sets. Kept as
/// a small struct so both embedding handlers share the route → sign → execute
/// → drain machinery without duplicating it.
struct EmbedOutcome {
    /// Per-input embedding vectors, ordered by `OutputChunk::seq`.
    vectors: Vec<Vec<f32>>,
    /// `X-Lucid-Routed-Via` value (`local` / `peer`), if any.
    routed_via: Option<String>,
    /// `X-Lucid-Receipt-Verified` value (peer path only), if any.
    receipt_verified: Option<&'static str>,
    /// `X-Phase-Receipt` value (commitment) once `finish()` surfaced it.
    receipt: Option<String>,
    /// Sanitized, bounded explanation derived from the successful route.
    route_explanation: String,
}

/// Run an embedding job through the SAME pipeline as `handle_chat`:
/// `router.route()` → refused-check → `ManifestBuilder.sign_with` →
/// `router.execute()` → drain the `JobStream`. Embeddings are never streamed
/// to the client (Ollama returns them in one JSON body), so we always collect.
///
/// Per the shared embedding wire convention, every `JobEvent::Output` with
/// `kind == "embedding"` carries `serde_json::to_vec(&Vec<f32>)`; we key each
/// by `chunk.seq` and sort so the result order matches the input order
/// regardless of the order chunks arrived in. `Err` is a `Response` ready to
/// return (router refusal → 503, signing / dispatch failure → 500).
async fn run_embedding(
    state: &AppState,
    headers: &HeaderMap,
    model: &str,
    input: Vec<String>,
) -> Result<EmbedOutcome, Box<Response>> {
    let local_only = parse_local_only(headers);
    if parse_public_only(headers) || public_model_alias(model).is_some() {
        return Err(Box::new(invalid_request_response(PUBLIC_POOL_CHAT_ONLY)));
    }

    // Route decision. Refusals short-circuit to 503 before we build a
    // manifest or touch a worker — identical to handle_chat.
    let (decision, model_cid, _) =
        route_job(state, headers, model, local_only, false, false, false).await?;
    let routed_via = public_routed_via_for_router(&state.router, &decision);
    let route_explanation = public_route_explanation(&decision.explanation);
    tracing::info!(
        routed_via = routed_via.as_deref().unwrap_or("unknown"),
        route_explanation = %route_explanation,
        "HTTP embedding route selected"
    );
    let expected_output_count = input.len();
    let job_spec = JobSpec::Embedding(phase_protocol::EmbeddingJobSpec { model_cid, input });

    let manifest = match http_manifest(job_spec).sign_with(&state.client_identity) {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, "manifest signing failed (/api/embed)");
            return Err(Box::new(
                (StatusCode::INTERNAL_SERVER_ERROR, "manifest signing failed").into_response(),
            ));
        }
    };

    let (handle, mut job_stream, receipt_verification) =
        match state.router.execute(&decision, manifest).await {
            Ok(t) => t,
            Err(RouterError::Refused { reason }) => {
                return Err(Box::new(refused_response(&reason)))
            }
            Err(e) if is_busy_dispatch_error(&e) => {
                tracing::info!("no free model slot or queue position (/api/embed)");
                return Err(Box::new(busy_response(BUSY_RESPONSE)));
            }
            Err(RouterError::RequestTooLarge { .. }) => {
                return Err(Box::new(invalid_request_response(REMOTE_INPUT_TOO_LARGE)));
            }
            Err(e) => {
                tracing::error!(error = %e, "router dispatch failed (/api/embed)");
                return Err(Box::new(
                    (StatusCode::INTERNAL_SERVER_ERROR, public_dispatch_error(&e)).into_response(),
                ));
            }
        };

    let job_id = handle.job_id().clone();

    let mut collector = EmbeddingCollector::new(expected_output_count);
    let mut terminal = HttpTerminal::default();
    while let Some(ev) = job_stream.next().await {
        match ev {
            JobEvent::Output(chunk) => {
                collector.observe(&chunk);
            }
            JobEvent::Final { result, error } => {
                terminal.observe(result.completion, error);
            }
            JobEvent::Progress(_) => {}
            _ => {}
        }
    }
    let vectors = match collector.finish() {
        Ok(vectors) => vectors,
        Err(error) => {
            tracing::error!(%job_id, "invalid embedding output stream");
            terminal.observe_output_error(error);
            Vec::new()
        }
    };

    let finished_receipt = finish_http_receipt(handle, receipt_verification).await;
    if let Some(reason) = execution_failure_reason(&terminal, finished_receipt.verification) {
        return Err(Box::new(execution_failure_response(
            reason,
            routed_via.as_deref(),
            finished_receipt.verification,
            Some(&route_explanation),
        )));
    }
    let receipt = finished_receipt
        .commitment
        .as_ref()
        .map(receipt_header_value);

    tracing::info!(%job_id, count = vectors.len(), "embedding job complete");

    Ok(EmbedOutcome {
        vectors,
        routed_via,
        receipt_verified: finished_receipt.verification.header_value(),
        receipt,
        route_explanation,
    })
}

/// Attach the standard LUCID headers to an embedding response, mirroring the
/// header-setting logic in `handle_chat`'s non-streaming branch.
fn apply_embed_headers(resp: &mut Response, outcome: &EmbedOutcome) {
    if let Some(v) = outcome.receipt.as_deref() {
        if let Ok(hv) = v.parse() {
            resp.headers_mut().insert("X-Phase-Receipt", hv);
        }
    }
    if let Some(rv) = outcome.routed_via.as_deref() {
        if let Ok(hv) = rv.parse() {
            resp.headers_mut().insert(HEADER_ROUTED_VIA, hv);
        }
    }
    if let Ok(hv) = outcome.route_explanation.parse() {
        resp.headers_mut().insert(HEADER_ROUTE_EXPLANATION, hv);
    }
    // SEC-05: surface peer-receipt verification status.
    if let Some(v) = outcome.receipt_verified {
        if let Ok(hv) = v.parse() {
            resp.headers_mut().insert(HEADER_RECEIPT_VERIFIED, hv);
        }
    }
}

/// `/api/embed` — current Ollama embedding endpoint. Accepts `input` as a
/// single string or an array; returns an `embeddings` array (one vector per
/// input). Non-streaming: Ollama never streams embeddings.
async fn handle_embed(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EmbedRequest>,
) -> Response {
    if req.truncate.is_some()
        || req.dimensions.is_some()
        || req.keep_alive.is_some()
        || req.options.is_some()
    {
        return invalid_request_response(
            "truncate, dimensions, keep_alive, and embedding options are not supported",
        );
    }
    let model = req.model.clone();
    let input = req.input.map(EmbedInput::into_vec).unwrap_or_default();
    if let Err(error) = validate_embedding_input(&input) {
        return invalid_request_response(error);
    }

    let outcome = match run_embedding(&state, &headers, &model, input).await {
        Ok(o) => o,
        Err(resp) => return *resp,
    };

    let body = serde_json::json!({
        "model": model,
        "embeddings": outcome.vectors,
    });
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    apply_embed_headers(&mut resp, &outcome);
    resp
}

/// `/api/embeddings` — LEGACY singular-prompt endpoint. Takes one `prompt`
/// string and returns a single `embedding` vector. An empty prompt sends no
/// input (and yields `[]`).
async fn handle_embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EmbeddingsRequest>,
) -> Response {
    let model = req.model.clone();
    // Empty prompt → no input → empty result, rather than embedding "".
    let input = if req.prompt.is_empty() {
        Vec::new()
    } else {
        vec![req.prompt.clone()]
    };

    let outcome = match run_embedding(&state, &headers, &model, input).await {
        Ok(o) => o,
        Err(resp) => return *resp,
    };

    // Legacy shape: a single `embedding` (the first vector, or `[]` if none).
    let first: Vec<f32> = outcome.vectors.first().cloned().unwrap_or_default();
    let body = serde_json::json!({
        "model": model,
        "embedding": first,
    });
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    apply_embed_headers(&mut resp, &outcome);
    resp
}

// ---------------------------------------------------------------------------
// Pull / verified local import
// ---------------------------------------------------------------------------

/// SEC-04-style name hygiene for `/api/pull`: reject anything that could
/// escape `model_dir` or be mistaken for a flag, matching `worker_llama`'s
/// `resolve_model_path` guard (separators, `..`, leading `-`, empty). We keep
/// the simple `dir.join("<name>.gguf").is_file()` shape the task calls for
/// rather than the full canonicalize-and-confine resolver, but the *name*
/// hygiene is identical so a hostile name never reaches the filesystem.
fn pull_name_is_safe(name: &str) -> bool {
    crate::registry::normalize_model_alias(name).is_ok()
}

fn parse_pull_selection(
    cid: Option<&str>,
    publisher: Option<&str>,
) -> Result<PullSelection, String> {
    let exact_cid = cid
        .map(crate::registry::ModelCid::from_hex)
        .transpose()
        .map_err(|_| "cid must be exactly 64 hexadecimal characters".to_string())?;
    let publisher = publisher
        .map(str::parse::<PeerId>)
        .transpose()
        .map_err(|_| "publisher must be a valid libp2p PeerId".to_string())?;
    Ok(PullSelection {
        exact_cid,
        publisher,
    })
}

/// Resolve/import local source content first, then fall back to the signed
/// peer-to-peer content plane. Both paths publish metadata only after exact
/// size/CID verification and atomic installation.
async fn handle_pull(State(state): State<AppState>, Json(req): Json<PullRequest>) -> Response {
    let stream_mode = req.stream.unwrap_or(true);
    let selection = match parse_pull_selection(req.cid.as_deref(), req.publisher.as_deref()) {
        Ok(selection) => selection,
        Err(error) => return invalid_request_response(&error),
    };
    let name = match req.model.or(req.name) {
        Some(n) => n,
        None => {
            // No name at all — treat like a not-found so clients get a clear
            // signal rather than a silent success.
            return pull_not_found_response("", stream_mode);
        }
    };
    if !pull_name_is_safe(&name) {
        tracing::info!(model = %sanitize_for_log(&name), "rejected unsafe /api/pull name");
        return pull_not_found_response(&name, stream_mode);
    }

    match (
        &state.model_dir,
        &state.artifact_store,
        &state.verified_model_dir,
    ) {
        (Some(dir), Some(artifact_store), Some(verified_model_dir)) => {
            let source_path = dir.join(format!("{name}.gguf"));
            if selection == PullSelection::default() && source_path.is_file() {
                return match state
                    .registry
                    .import_verified_gguf(
                        artifact_store.clone(),
                        dir.clone(),
                        source_path,
                        verified_model_dir.clone(),
                        &name,
                        8192,
                        1,
                        "llama.cpp",
                    )
                    .await
                {
                    Ok(caps) => pull_success_response(stream_mode, Some(&caps.model_cid.to_hex())),
                    Err(error) => {
                        tracing::error!(
                            model = %sanitize_for_log(&name),
                            error = %error,
                            "verified /api/pull import failed"
                        );
                        pull_error_response("verified model import failed", stream_mode)
                    }
                };
            }
        }
        (None, Some(_), Some(_)) => {}
        (None, None, None) => {}
        _ => {
            tracing::error!("incomplete artifact-store configuration for /api/pull");
            return pull_error_response("model store is not configured correctly", stream_mode);
        }
    }

    let Some(content_plane) = state.content_plane else {
        return pull_unavailable_response(
            "model pull is unavailable: no verified content store is configured",
            stream_mode,
        );
    };
    // Anchor unpinned alias pulls strictly to Trusted Circle peers (and self)
    // so an arbitrary unknown signer on the public DHT cannot hijack a model name.
    let mut trusted_publishers = state.consumer.authorized_circle_peers(&state.policy);
    trusted_publishers.insert(*state.discovery.local_peer_id());
    if stream_mode {
        return pull_network_stream(content_plane, name, selection, trusted_publishers);
    }

    match content_plane
        .pull_selected_with_trust(&name, selection, Some(trusted_publishers), None)
        .await
    {
        Ok(installed) => pull_success_response(false, Some(&installed.model_cid.to_hex())),
        Err(error) => {
            tracing::warn!(
                model = %sanitize_for_log(&name),
                error = %error,
                "peer-to-peer model pull failed"
            );
            pull_content_error_response(error)
        }
    }
}

fn pull_network_stream(
    content_plane: Arc<crate::content::ContentPlane>,
    name: String,
    selection: PullSelection,
    trusted_publishers: std::collections::HashSet<phase_net::PeerId>,
) -> Response {
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(16);
    let task = tokio::spawn(async move {
        content_plane
            .pull_selected_with_trust(
                &name,
                selection,
                Some(trusted_publishers),
                Some(progress_tx),
            )
            .await
    });
    let abort_guard = AbortTaskOnDrop(task.abort_handle());
    let body_stream = stream! {
        let _abort_guard = abort_guard;
        let mut task = task;
        let mut emitted_success = false;
        loop {
            tokio::select! {
                progress = progress_rx.recv() => {
                    if let Some(progress) = progress {
                        emitted_success |= matches!(progress, PullProgress::Success { .. });
                        yield Ok::<Bytes, std::convert::Infallible>(pull_progress_line(progress));
                    }
                }
                result = &mut task => {
                    while let Ok(progress) = progress_rx.try_recv() {
                        emitted_success |= matches!(progress, PullProgress::Success { .. });
                        yield Ok::<Bytes, std::convert::Infallible>(pull_progress_line(progress));
                    }
                    match result {
                        Ok(Ok(installed)) if !emitted_success => {
                            yield Ok::<Bytes, std::convert::Infallible>(json_line(serde_json::json!({
                                "status": "success",
                                "phase": "success",
                                "digest": format!("sha256:{}", installed.model_cid.to_hex()),
                            })));
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => {
                            tracing::warn!(error = %error, "peer-to-peer model pull failed");
                            yield Ok::<Bytes, std::convert::Infallible>(json_line(serde_json::json!({
                                "status": "error",
                                "error": public_content_error(&error),
                            })));
                        }
                        Err(error) => {
                            tracing::error!(error = %error, "content pull task failed");
                            yield Ok::<Bytes, std::convert::Infallible>(json_line(serde_json::json!({
                                "status": "error",
                                "error": "content pull task failed",
                            })));
                        }
                    }
                    break;
                }
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| {
            (StatusCode::INTERNAL_SERVER_ERROR, "response build failure").into_response()
        })
}

struct AbortTaskOnDrop(tokio::task::AbortHandle);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn pull_progress_line(progress: PullProgress) -> Bytes {
    let value = match progress {
        PullProgress::Resolving { alias } => {
            serde_json::json!({ "status": "resolving", "phase": "resolving", "model": alias })
        }
        PullProgress::SelectingProvider { cid, providers } => serde_json::json!({
            "status": "selecting provider", "phase": "selecting_provider",
            "digest": format!("sha256:{cid}"), "providers": providers,
        }),
        PullProgress::Downloading {
            cid,
            completed,
            total,
            provider: _,
        } => serde_json::json!({
            "status": "downloading", "phase": "downloading",
            "digest": format!("sha256:{cid}"), "completed": completed,
            "total": total,
        }),
        PullProgress::Verifying { cid, total } => serde_json::json!({
            "status": "verifying", "phase": "verifying",
            "digest": format!("sha256:{cid}"), "total": total,
        }),
        PullProgress::Installing { cid } => serde_json::json!({
            "status": "installing", "phase": "installing",
            "digest": format!("sha256:{cid}"),
        }),
        PullProgress::Registering { alias, cid } => serde_json::json!({
            "status": "registering", "phase": "registering", "model": alias,
            "digest": format!("sha256:{cid}"),
        }),
        PullProgress::Success { alias, cid, size } => serde_json::json!({
            "status": "success", "phase": "success", "model": alias,
            "digest": format!("sha256:{cid}"), "total": size,
        }),
    };
    json_line(value)
}

fn json_line(value: serde_json::Value) -> Bytes {
    let mut bytes = serde_json::to_vec(&value)
        .unwrap_or_else(|_| b"{\"status\":\"error\",\"error\":\"serialization failure\"}".to_vec());
    bytes.push(b'\n');
    Bytes::from(bytes)
}

fn public_content_error(error: &ContentError) -> &'static str {
    match error {
        ContentError::UnknownAlias => "Model alias is unknown or has no signed mapping.",
        ContentError::AliasConflict => "Signed model records conflict. Select an exact model CID.",
        ContentError::PinMismatch => "No signed model record matches the requested selection.",
        ContentError::UnsupportedFormat(_) => "The model format is not supported.",
        ContentError::ModelTooLarge { .. } => "The model exceeds the local pull limit.",
        ContentError::NoProviders => "No authenticated provider is available for this model.",
        ContentError::Transfer(_) | ContentError::ProvidersExhausted { .. } => {
            "Model transfer failed. Check your connection or retry."
        }
        ContentError::DeadlineExceeded => "Model transfer exceeded its deadline.",
        ContentError::Verification(_) => "Model content verification or installation failed.",
        ContentError::Cancelled => "Model transfer was cancelled.",
        ContentError::Configuration(_) | ContentError::Registration(_) => {
            "The local model store could not complete the request."
        }
    }
}

fn pull_content_error_response(error: ContentError) -> Response {
    let status = match &error {
        ContentError::UnknownAlias => StatusCode::NOT_FOUND,
        ContentError::AliasConflict => StatusCode::CONFLICT,
        ContentError::PinMismatch => StatusCode::PRECONDITION_FAILED,
        ContentError::UnsupportedFormat(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ContentError::ModelTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        ContentError::NoProviders => StatusCode::SERVICE_UNAVAILABLE,
        ContentError::Transfer(_) | ContentError::ProvidersExhausted { .. } => {
            StatusCode::BAD_GATEWAY
        }
        ContentError::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
        ContentError::Verification(_) => StatusCode::UNPROCESSABLE_ENTITY,
        ContentError::Cancelled => StatusCode::REQUEST_TIMEOUT,
        ContentError::Configuration(_) | ContentError::Registration(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (
        status,
        Json(serde_json::json!({ "status": "error", "error": public_content_error(&error) })),
    )
        .into_response()
}

/// Build the success response for `/api/pull` in the requested transport.
fn pull_success_response(stream_mode: bool, digest: Option<&str>) -> Response {
    let terminal = match digest {
        Some(digest) => {
            serde_json::json!({ "status": "success", "digest": format!("sha256:{digest}") })
        }
        None => serde_json::json!({ "status": "success" }),
    };
    if stream_mode {
        ndjson_response(vec![
            serde_json::json!({ "status": "pulling manifest" }),
            terminal,
        ])
    } else {
        (StatusCode::OK, Json(terminal)).into_response()
    }
}

/// Build the not-found response for `/api/pull`. Streaming can't carry a 404
/// mid-NDJSON, so it emits an error status line and ends; non-streaming returns
/// a real 404 with the same message.
fn pull_not_found_response(name: &str, stream_mode: bool) -> Response {
    let msg = format!("model '{name}' not found in the configured source model directory");
    if stream_mode {
        ndjson_response(vec![serde_json::json!({ "status": "error", "error": msg })])
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "status": "error", "error": msg })),
        )
            .into_response()
    }
}

fn pull_error_response(message: &str, stream_mode: bool) -> Response {
    if stream_mode {
        ndjson_response(vec![
            serde_json::json!({ "status": "error", "error": message }),
        ])
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "status": "error", "error": message })),
        )
            .into_response()
    }
}

fn pull_unavailable_response(message: &str, stream_mode: bool) -> Response {
    let body = serde_json::json!({ "status": "error", "error": message });
    if stream_mode {
        ndjson_response_with_status(StatusCode::SERVICE_UNAVAILABLE, vec![body])
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
    }
}

/// Serialize a sequence of JSON values as an `application/x-ndjson` body — one
/// object per line, newline-terminated — the framing Ollama's pull progress
/// uses. Values are owned (not streamed off a worker), so we build the body
/// eagerly rather than through `async_stream`.
fn ndjson_response(lines: Vec<serde_json::Value>) -> Response {
    ndjson_response_with_status(StatusCode::OK, lines)
}

fn ndjson_response_with_status(status: StatusCode, lines: Vec<serde_json::Value>) -> Response {
    let mut buf = Vec::new();
    for value in &lines {
        if let Ok(mut bytes) = serde_json::to_vec(value) {
            bytes.push(b'\n');
            buf.extend_from_slice(&bytes);
        }
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from(buf))
        .unwrap_or_else(|_| {
            (StatusCode::INTERNAL_SERVER_ERROR, "response build failure").into_response()
        })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct HttpTerminal {
    completion: Option<Completion>,
    error: Option<String>,
    output_error: Option<String>,
}

impl HttpTerminal {
    fn observe_output_error(&mut self, error: String) {
        if self.output_error.is_none() {
            self.output_error = Some(error);
        }
    }

    /// A `ToolCalls` terminal is meaningful only for a request that used
    /// tools; anything else is a worker protocol violation.
    fn require_tool_calls_only_for_tool_requests(&mut self, uses_tools: bool) {
        if !uses_tools && matches!(self.completion, Some(Completion::ToolCalls)) {
            self.observe_output_error(
                "worker reported tool calls for a request without tools".to_string(),
            );
        }
    }

    fn observe(&mut self, completion: Completion, error: Option<String>) {
        if self.completion.is_some() {
            self.completion = Some(Completion::Error);
            self.error = Some("worker stream emitted multiple terminal events".to_string());
            return;
        }
        self.completion = Some(completion);
        self.error = error;
    }

    fn done_reason(&self) -> &'static str {
        match self.completion.as_ref() {
            // Ollama has no tool-call finish reason; clients key off
            // `message.tool_calls`.
            Some(Completion::Stop) | Some(Completion::ToolCalls) => "stop",
            Some(Completion::Length) => "length",
            Some(Completion::Cancelled) => "cancelled",
            Some(Completion::Error) | None => "error",
            Some(_) => "unknown",
        }
    }

    fn failure_reason(&self) -> Option<String> {
        if let Some(error) = &self.output_error {
            return Some(error.clone());
        }
        match self.completion.as_ref() {
            None => Some("worker stream ended without a terminal event".to_string()),
            Some(Completion::Error) => Some(
                self.error
                    .clone()
                    .unwrap_or_else(|| "worker execution failed".to_string()),
            ),
            Some(_) => self.error.clone(),
        }
    }
}

/// Validate the workload-specific interpretation of a committed inference
/// chunk before exposing it as Ollama text. The router/receipt pipeline still
/// sees and commits the original bytes; this check only controls whether those
/// bytes may be represented as textual HTTP output.
fn validated_text_chunk<'a>(
    chunk: &'a OutputChunk,
    next_output_seq: &mut u64,
) -> Result<&'a str, String> {
    if chunk.kind != "token" {
        return Err("worker emitted a non-token chunk for text inference".to_string());
    }
    if chunk.seq != *next_output_seq {
        return Err("worker emitted an out-of-sequence text chunk".to_string());
    }
    let text = std::str::from_utf8(&chunk.data)
        .map_err(|_| "worker emitted a non-UTF-8 text chunk".to_string())?;
    *next_output_seq = next_output_seq
        .checked_add(1)
        .ok_or_else(|| "worker text sequence overflowed".to_string())?;
    Ok(text)
}

#[derive(Debug)]
struct FinishedReceipt {
    verification: ReceiptVerification,
    commitment: Option<[u8; 32]>,
    /// The receipt itself, kept so tool-calling turns can verify a local
    /// receipt instead of trusting the `Local` route label.
    receipt: Option<phase_protocol::SignedReceipt<phase_protocol::JobResult>>,
}

fn finalized_receipt_verification(
    initial: ReceiptVerification,
    receipt_present: bool,
) -> ReceiptVerification {
    match initial {
        ReceiptVerification::Pending | ReceiptVerification::Verified if receipt_present => {
            ReceiptVerification::Verified
        }
        ReceiptVerification::Pending | ReceiptVerification::Verified => ReceiptVerification::Failed,
        ReceiptVerification::Local => ReceiptVerification::Local,
        ReceiptVerification::Failed => ReceiptVerification::Failed,
        ReceiptVerification::Unverifiable => ReceiptVerification::Unverifiable,
    }
}

async fn finish_http_receipt(handle: JobHandle, initial: ReceiptVerification) -> FinishedReceipt {
    let receipt = handle.finish().await.ok();
    FinishedReceipt {
        verification: finalized_receipt_verification(initial, receipt.is_some()),
        commitment: receipt
            .as_ref()
            .map(|receipt| receipt.result.output_commitment),
        receipt,
    }
}

fn peer_receipt_failure_reason(verification: ReceiptVerification) -> Option<&'static str> {
    match verification {
        ReceiptVerification::Failed => {
            Some("peer receipt verification failed or receipt is missing")
        }
        ReceiptVerification::Unverifiable => Some("peer returned no verifiable receipt"),
        ReceiptVerification::Pending => Some("peer receipt verification did not complete"),
        ReceiptVerification::Local | ReceiptVerification::Verified => None,
    }
}

fn execution_failure_reason(
    terminal: &HttpTerminal,
    verification: ReceiptVerification,
) -> Option<String> {
    if queue_wait_timed_out(terminal) {
        return Some(QUEUE_WAIT_TIMEOUT_RESPONSE.to_string());
    }
    if terminal
        .error
        .as_deref()
        .is_some_and(|e| e.contains("exceed_context_size_error"))
    {
        tracing::warn!(
            reason = "context_window_exceeded",
            "model execution exceeded active context window"
        );
        return Some(
            "context window exceeded: prompt and tool output exceed the active context size"
                .to_string(),
        );
    }
    if terminal.output_error.is_none() && terminal.error.is_some() {
        // SEC-10: worker/peer diagnostic text can quote prompts, tool
        // arguments or tool results; log a fixed reason code only.
        tracing::warn!(
            reason = "worker_terminal_error",
            "model execution terminal failed"
        );
        return Some("model execution failed".to_string());
    }
    terminal
        .failure_reason()
        .or_else(|| peer_receipt_failure_reason(verification).map(str::to_string))
}

fn apply_result_headers(
    resp: &mut Response,
    routed_via: Option<&str>,
    verification: ReceiptVerification,
    route_explanation: Option<&str>,
) {
    if let Some(routed_via) = routed_via {
        let routed_via = if routed_via.starts_with("peer:") {
            "peer"
        } else {
            routed_via
        };
        if let Ok(value) = routed_via.parse() {
            resp.headers_mut().insert(HEADER_ROUTED_VIA, value);
        }
    }
    let route_class = route_class_from_routed_via(routed_via);
    if route_class != crate::public_guard::RouteClass::Unknown {
        resp.headers_mut().insert(
            HEADER_ROUTE,
            HeaderValue::from_static(route_class.as_header_value()),
        );
    }
    set_verification_header(resp, routed_via, verification, None);
    if let Some(verification) = verification.header_value() {
        if let Ok(value) = verification.parse() {
            resp.headers_mut().insert(HEADER_RECEIPT_VERIFIED, value);
        }
    }
    if let Some(route_explanation) = route_explanation {
        if let Ok(value) = route_explanation.parse() {
            resp.headers_mut().insert(HEADER_ROUTE_EXPLANATION, value);
        }
    }
}

fn set_verification_header(
    resp: &mut Response,
    routed_via: Option<&str>,
    verification: ReceiptVerification,
    trust_label: Option<TrustLabel>,
) {
    let route_class = route_class_from_routed_via(routed_via);
    let state = verification_state_for_result(route_class, verification, trust_label);
    resp.headers_mut().insert(
        HEADER_VERIFICATION,
        HeaderValue::from_static(state.as_header_value()),
    );
}

fn execution_failure_response(
    reason: String,
    routed_via: Option<&str>,
    verification: ReceiptVerification,
    route_explanation: Option<&str>,
) -> Response {
    let busy = reason == QUEUE_WAIT_TIMEOUT_RESPONSE;
    let status = if busy {
        StatusCode::SERVICE_UNAVAILABLE
    } else if verification == ReceiptVerification::Local {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::BAD_GATEWAY
    };
    let mut response = (
        status,
        Json(serde_json::json!({
            "error": reason,
            "done": true,
            "done_reason": "error",
        })),
    )
        .into_response();
    if busy {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_static(BUSY_RETRY_AFTER_SECS),
        );
    }
    apply_result_headers(&mut response, routed_via, verification, route_explanation);
    response
}

async fn completed_trust_label(
    routed_via: Option<&str>,
    receipt: &FinishedReceipt,
    spot_check: Option<SpotCheckResult>,
) -> Option<TrustLabel> {
    match receipt.verification {
        ReceiptVerification::Local
            if routed_via == Some(TrustLabel::TrustedCircleSharded.as_str()) =>
        {
            Some(TrustLabel::TrustedCircleSharded)
        }
        ReceiptVerification::Local => Some(TrustLabel::Local),
        ReceiptVerification::Verified => {
            // Keep a slow validator from delaying completion indefinitely.
            if let Some(check) = spot_check {
                if matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(1), check).await,
                    Ok(Ok(RedundantCheckResult::Agreement { commitment }))
                        if receipt.commitment == Some(commitment)
                ) {
                    return Some(TrustLabel::RemoteSpotChecked);
                }
            }
            Some(TrustLabel::RemoteReceiptVerified)
        }
        _ => None,
    }
}

fn set_trust_label(response: &mut Response, label: TrustLabel) {
    response
        .headers_mut()
        .insert(HEADER_TRUST_LABEL, HeaderValue::from_static(label.as_str()));
}

fn trust_label_trailer(label: TrustLabel) -> Frame<Bytes> {
    let mut trailers = HeaderMap::new();
    trailers.insert(HEADER_TRUST_LABEL, HeaderValue::from_static(label.as_str()));
    Frame::trailers(trailers)
}

struct InferenceBody<S>(Pin<Box<S>>);

impl<S: Stream<Item = Result<Frame<Bytes>, std::io::Error>>> axum::body::HttpBody
    for InferenceBody<S>
{
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.get_mut().0.as_mut().poll_next(cx)
    }
}

fn inference_stream_response(
    stream: impl Stream<Item = Result<Frame<Bytes>, std::io::Error>> + Send + 'static,
    routed_via: Option<&str>,
    route_explanation: &str,
    verification: ReceiptVerification,
) -> Response {
    let mut response = Response::new(Body::new(InferenceBody(Box::pin(stream))));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    headers.insert("x-phase-worker", HeaderValue::from_static("lucidd"));
    headers.insert(
        header::TRAILER,
        HeaderValue::from_static(HEADER_TRUST_LABEL),
    );
    let label = if routed_via == Some(TrustLabel::TrustedCircleSharded.as_str()) {
        TrustLabel::TrustedCircleSharded
    } else if verification == ReceiptVerification::Local {
        TrustLabel::Local
    } else {
        TrustLabel::RemotePending
    };
    set_trust_label(&mut response, label);
    apply_result_headers(
        &mut response,
        routed_via,
        verification,
        Some(route_explanation),
    );
    response
}

async fn stream_terminal_trust_label(
    routed_via: Option<&str>,
    value: &mut serde_json::Value,
    terminal: &HttpTerminal,
    receipt: &FinishedReceipt,
    spot_check: Option<SpotCheckResult>,
) -> Option<TrustLabel> {
    if !annotate_stream_terminal(value, terminal, receipt) {
        return None;
    }
    let label = completed_trust_label(routed_via, receipt, spot_check).await?;
    value[TERMINAL_TRUST_LABEL] = serde_json::Value::String(label.as_str().to_string());
    let route_class = route_class_from_routed_via(routed_via);
    let verification_state =
        verification_state_for_result(route_class, receipt.verification, Some(label));
    value[TERMINAL_VERIFICATION] =
        serde_json::Value::String(verification_state.as_header_value().to_string());
    Some(label)
}

fn annotate_stream_terminal(
    value: &mut serde_json::Value,
    terminal: &HttpTerminal,
    receipt: &FinishedReceipt,
) -> bool {
    let Some(map) = value.as_object_mut() else {
        return false;
    };
    if let Some(verification) = receipt.verification.header_value() {
        map.insert(
            "x_lucid_receipt_verified".to_string(),
            serde_json::Value::String(verification.to_string()),
        );
    }
    if let Some(reason) = execution_failure_reason(terminal, receipt.verification) {
        map.insert(
            "done_reason".to_string(),
            serde_json::Value::String("error".to_string()),
        );
        map.insert("error".to_string(), serde_json::Value::String(reason));
        return false;
    }
    if let Some(commitment) = receipt.commitment.as_ref() {
        map.insert(
            "x_phase_commitment".to_string(),
            serde_json::Value::String(hex32(commitment)),
        );
    }
    true
}

/// HTTP-submitted jobs get a short replay window so a captured signed request
/// cannot be dispatched indefinitely. Ten minutes leaves room for a full
/// slot-queue wait plus a long-context prefill before dispatch, and stays
/// inside the manifest verifier's 15-minute remote-execution maximum.
const HTTP_MANIFEST_TTL_MINUTES: i64 = 10;

fn http_manifest<T>(payload: T) -> ManifestBuilder<T>
where
    T: Serialize + serde::de::DeserializeOwned,
{
    ManifestBuilder::new(payload)
        .expires_at(chrono::Utc::now() + chrono::Duration::minutes(HTTP_MANIFEST_TTL_MINUTES))
}

fn parse_role(s: &str) -> Option<PhaseChatRole> {
    match s {
        "system" => Some(PhaseChatRole::System),
        "user" => Some(PhaseChatRole::User),
        "assistant" => Some(PhaseChatRole::Assistant),
        "tool" => Some(PhaseChatRole::Tool),
        _ => None,
    }
}

fn rfc3339_now() -> String {
    // Hand-roll an RFC3339-shaped timestamp so we don't drag in `chrono`
    // or `time` just for one field. Ollama clients accept any RFC3339-ish
    // string; they don't parse it.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339_from_unix_parts(now.as_secs(), now.subsec_nanos())
}

fn rfc3339_from_unix_millis(timestamp_ms: u64) -> String {
    rfc3339_from_unix_parts(
        timestamp_ms / 1_000,
        ((timestamp_ms % 1_000) * 1_000_000) as u32,
    )
}

fn rfc3339_from_unix_parts(secs: u64, nanos: u32) -> String {
    let days_since_epoch = secs / 86_400;
    let time_of_day = secs % 86_400;
    let h = time_of_day / 3600;
    let m = (time_of_day % 3600) / 60;
    let s = time_of_day % 60;

    let (year, month, day) = days_to_ymd(days_since_epoch as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        year, month, day, h, m, s, nanos
    )
}

/// Convert "days since 1970-01-01" into a (Y, M, D) tuple. Civil calendar
/// algorithm from Howard Hinnant. We need this because we deliberately don't
/// pull in `chrono`/`time` for the spike.
fn days_to_ymd(days: i64) -> (i32, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn receipt_header_value(commitment: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(commitment)
}

fn hex32(b: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for byte in b {
        s.push_str(&format!("{:02x}", byte));
    }
    s
}

mod openai;

#[cfg(test)]
mod tests;
