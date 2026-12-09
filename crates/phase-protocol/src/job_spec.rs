// SPDX-License-Identifier: Apache-2.0

//! Job specifications — the workload payload carried inside a signed manifest.
//!
//! [`JobSpec`] is the discriminated union of every workload type Phase can
//! carry. Plasm cares about [`JobSpec::Wasm`]; LUCID cares about
//! [`JobSpec::Inference`]; future workers will add new variants without
//! disturbing the trait surface in [`crate::worker`].
//!
//! ## Compatibility contract
//!
//! - `JobSpec` is `#[non_exhaustive]`. Adding a new variant is a minor-version
//!   change for downstreams that only construct `JobSpec` values they
//!   recognize; downstream matches must always include a `_` arm.
//! - Workers advertise the kinds they handle via
//!   [`crate::Worker::supported_kinds`] and may reject a job with
//!   [`crate::WorkerError::Unsupported`] if asked to run one they don't.
//! - Field additions inside an individual `*JobSpec` struct are minor as long
//!   as new fields are `Option<_>` or `#[serde(default)]`.
//!
//! ## Why an enum, not a trait object?
//!
//! A `Box<dyn Job>` would force every JobSpec to share a runtime vtable but
//! would also defeat the point of `SignedManifest<JobSpec>` — the wire format
//! has to be exhaustively deserializable from any honest peer's bytes, which
//! demands a closed (in the cryptographic sense — what bytes count as a valid
//! manifest) set of recognised variants per protocol version. The enum makes
//! that set explicit and versionable; new variants are a protocol-level event,
//! not a runtime plugin.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A workload payload carried inside a [`crate::SignedManifest`].
///
/// Marked `#[non_exhaustive]` so downstream crates that match on `JobSpec` are
/// required to keep a wildcard arm — protecting them when new variants land.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobSpec {
    /// A WebAssembly module + arguments — Plasm's domain.
    Wasm(WasmJobSpec),
    /// A model inference request — LUCID's domain.
    Inference(InferenceJobSpec),
    /// An embedding request — LUCID's domain (produces a vector, not tokens).
    Embedding(EmbeddingJobSpec),
    /// A bounded image generation request (LUMEN).
    ImageGen(ImageGenJobSpec),
    /// A high-level, bounded capability catalog or invocation request.
    Capability(crate::CapabilityJobSpec),
    // Future variants slot in here. Examples that have been considered:
    //   FineTune(FineTuneJobSpec),
    //   Render(RenderJobSpec),
    //   Science(ScienceJobSpec),
}

impl JobSpec {
    /// Returns the lightweight discriminator a worker uses to decide whether
    /// it can serve this job *before* deserializing the full payload.
    pub fn kind(&self) -> JobSpecKind {
        match self {
            JobSpec::Wasm(_) => JobSpecKind::Wasm,
            JobSpec::Inference(_) => JobSpecKind::Inference,
            JobSpec::Embedding(_) => JobSpecKind::Embedding,
            JobSpec::ImageGen(_) => JobSpecKind::ImageGen,
            JobSpec::Capability(_) => JobSpecKind::Capability,
        }
    }
}

/// A lightweight discriminator for a [`JobSpec`] — what a worker advertises
/// it can serve, and what a scheduler matches against before paying the cost
/// of deserialising the full payload.
///
/// `Copy + Eq + Hash` so it can sit in `&[JobSpecKind]` capability lists and
/// `HashMap<JobSpecKind, _>` dispatch tables without ceremony.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobSpecKind {
    Wasm,
    Inference,
    Embedding,
    ImageGen,
    Capability,
}

/// Generate one image from an exact, content-addressed checkpoint.
/// Model resolution and supported parameter ranges are enforced by the worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageGenJobSpec {
    pub model_cid: String,
    pub prompt: String,
    pub width: u32,
    pub height: u32,
    pub steps: u32,
    pub seed: u64,
    pub sampler: String,
    pub scheduler: String,
    pub max_duration_ms: u64,
    /// Optional split model bundle. Omitted for the original SD checkpoint format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub components: Option<ImageGenComponents>,
    /// Optional exact reference image bytes for profile-supported editing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_image_cid: Option<String>,
    /// Exact runtime-enforced distributed diffusion placement commitment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<ImageGenPlacement>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageGenPlacement {
    pub plan_sha256: String,
    pub block_counts: Vec<u32>,
}

/// Content identities for auxiliary weights and an explicit sampling profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageGenComponents {
    pub text_encoder_cid: String,
    pub vae_cid: String,
    pub profile: ImageGenProfile,
}

/// The prototype's reviewed distilled profiles use Euler and CFG 1.0.
/// Qwen Turbo additionally requires the fixed eight-step sigma schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageGenProfile {
    Flux3Klein,
    QwenImage21Turbo,
}

// ---------------------------------------------------------------------------
// WasmJobSpec
// ---------------------------------------------------------------------------

/// Plasm's WASM workload. Mirrors the existing `daemon/src/wasm/` job shape
/// the November 2025 MVP already wire-formats and signs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmJobSpec {
    /// Content-address of the `.wasm` module — resolved against
    /// `phase-artifact-server`.
    pub module_cid: String,

    /// Stdin / argv-style input handed to the module.
    #[serde(with = "serde_bytes")]
    pub input: Vec<u8>,

    /// Wall-clock cap. The worker enforces this; jobs that overrun terminate
    /// with [`crate::WorkerError::DeadlineExceeded`].
    #[serde(default)]
    pub max_duration_ms: Option<u64>,

    /// Memory cap in bytes (mapped to wasmtime's `Store` limits).
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
}

// ---------------------------------------------------------------------------
// InferenceJobSpec
// ---------------------------------------------------------------------------

/// LUCID's inference workload. Generic enough to map onto llama.cpp, MLX,
/// or a future remote backend without leaking backend-specific knobs into
/// the protocol layer.
///
/// The Ollama-compat HTTP surface in `lucidd::api` translates incoming
/// `/api/chat` / `/api/generate` requests into this spec; the worker
/// translates back when emitting `OutputChunk`s.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceJobSpec {
    /// Content-address (or human alias resolved to one) of the model weights.
    pub model_cid: String,

    /// Conversation messages. Empty `messages` + non-empty `prompt` selects
    /// the `/api/generate`-style path; non-empty `messages` selects `/api/chat`.
    #[serde(default)]
    pub messages: Vec<ChatMessage>,

    /// Single-turn completion prompt. Mutually exclusive with `messages`
    /// in practice; workers MAY reject specs with both populated.
    #[serde(default)]
    pub prompt: Option<String>,

    /// Resumption handle from a previous call's [`crate::JobEvent::Final`].
    /// Workers SHOULD attempt cache reuse against this; if the underlying
    /// state is gone, they MUST fall back to a cold prefill rather than
    /// failing the request.
    ///
    /// See the KV-cache contract in `SPEC.md`.
    #[serde(default)]
    pub resume_from: Option<ConversationToken>,

    /// Sampling parameters. Workers MUST reject unrecognised or unsupported
    /// keys rather than silently changing the semantics of a signed request.
    /// The map remains extensible so supported keys can land without a wire
    /// schema revision.
    #[serde(default)]
    pub sampling: SamplingParams,

    /// Maximum tokens to generate. `None` = backend default.
    #[serde(default)]
    pub max_tokens: Option<u32>,

    /// Delivery preference for the requester edge. Workers still emit ordered
    /// `OutputChunk`s so commitments and receipts bind the exact result; an
    /// HTTP/API edge requesting `false` buffers those chunks and returns one
    /// terminal response.
    #[serde(default = "default_true")]
    pub stream: bool,

    /// Function tools the model may call. Omitted from the wire when empty so
    /// non-tool specs keep their v0.2.0 canonical bytes (and manifest hashes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,

    /// How the model must use [`Self::tools`]. Omitted from the wire when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,

    /// Whether one turn may contain several tool calls. `None` means the
    /// OpenAI default (`true`); `Some(false)` limits a turn to one call. Signed
    /// with the request so every executor enforces the same contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
}

impl InferenceJobSpec {
    /// Whether this request needs a tool-calling capable backend: it declares
    /// tools, a tool choice or a parallel-call limit, or its history carries
    /// tool-call turns (assistant `tool_calls`, `role: "tool"` results,
    /// tool-call ids, or message names).
    ///
    /// A `v0.2.0` peer drops these fields on decode, which changes the signed
    /// canonical bytes, so it rejects such a manifest's signature instead of
    /// silently running a different job.
    pub fn uses_tools(&self) -> bool {
        !self.tools.is_empty()
            || self.tool_choice.is_some()
            || self.parallel_tool_calls.is_some()
            || self.messages.iter().any(|message| {
                message.role == ChatRole::Tool
                    || !message.tool_calls.is_empty()
                    || message.tool_call_id.is_some()
                    || message.name.is_some()
            })
    }
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Tool calling
// ---------------------------------------------------------------------------

/// [`crate::OutputChunk::kind`] for one completed tool call. The chunk `data`
/// is the JSON encoding of a [`ToolCall`]; [`crate::CommitmentAccumulator`]
/// folds the kind into the chain, so a tool call can never be replayed as (or
/// confused with) a `"token"` chunk carrying the same bytes.
pub const OUTPUT_CHUNK_KIND_TOOL_CALL: &str = "tool_call";

/// A tool the model may call. Only `type: "function"` is defined; workers and
/// edges reject any other type rather than guessing its semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub r#type: String,
    pub function: ToolFunctionDefinition,
}

/// A callable function declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFunctionDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the arguments, as a canonical JSON string (same
    /// encoding strategy as [`SamplingParams`]: no dynamic JSON values in the
    /// protocol crate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters_json: Option<String>,
}

/// Tool-use policy for one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides whether to call a tool.
    Auto,
    /// The model must not call a tool.
    None,
    /// The model must call at least one declared tool.
    Required,
    /// The model must call this declared function.
    Function { name: String },
}

/// A tool call made by the assistant: either produced by a worker (one
/// `"tool_call"` output chunk each) or replayed in conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub r#type: String,
    pub function: ToolFunctionCall,
}

/// The function name and arguments of a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFunctionCall {
    pub name: String,
    /// Arguments as a JSON object string.
    pub arguments_json: String,
}

// ---------------------------------------------------------------------------
// EmbeddingJobSpec
// ---------------------------------------------------------------------------

/// LUCID's embedding workload. Mirrors the Ollama /api/embed request:
/// one or more input strings, each mapped to an embedding vector by the
/// worker. The vector rides back as "embedding"-kind OutputChunks (see
/// the worker docs), so the existing commitment/receipt machinery covers
/// it without a new JobResult shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingJobSpec {
    /// Content-address (or human alias resolved to one) of the model.
    pub model_cid: String,
    /// One or more input strings to embed.
    #[serde(default)]
    pub input: Vec<String>,
}

/// A chat-style message. Mirrors the Ollama `/api/chat` request shape so the
/// edge translator in `lucidd::api::ollama` is a straight field copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    /// Base64-encoded images (vision models). The protocol layer doesn't
    /// inspect these; it's the worker's job to know whether its model
    /// supports them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// Tool calls the assistant made in this turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// For `role: "tool"` results: the id of the call being answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Function name of a tool result (or an optional participant name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Extensible sampling knobs. Workers extract keys they support and reject
/// the request if any remaining key is unknown or unsupported. Concrete keys
/// consumers may set today:
/// `temperature`, `top_p`, `top_k`, `min_p`, `repetition_penalty`, `seed`,
/// `stop` (as a JSON-encoded array).
///
/// Values are JSON-encoded strings so this struct is portable across the
/// protocol without dragging `serde_json::Value` into the wire schema —
/// workers parse and validate before dispatch. The cost is a double-encoding
/// for numeric params (e.g. `"0.7"` instead of `0.7`),
/// which is negligible vs the upside of not coupling the protocol crate
/// to a specific dynamic-JSON representation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SamplingParams {
    #[serde(flatten)]
    pub params: BTreeMap<String, String>,
}

/// Opaque KV-cache resumption handle. Bytes are interpreted only by the
/// worker that issued them — typically `(slot_id || prefix_hash || nonce)`
/// for llama.cpp, or an MLX session ID, or a remote-backend cursor.
///
/// Conversations route to the same worker when possible (see SPEC.md §
/// "Resumption affinity"); when not possible the worker silently cold-starts
/// and the next emitted token is just slower, never wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationToken {
    /// The worker peer that issued this token. Schedulers SHOULD route the
    /// follow-up turn back to the same peer for cache reuse.
    pub issuer: PeerId,

    /// Worker-defined opaque bytes. MUST be small enough to fit in a
    /// libp2p control message (target: <= 256 bytes).
    #[serde(with = "serde_bytes_field")]
    pub state: Bytes,

    /// Wall-clock the worker promised to retain this state until.
    /// Workers MAY evict earlier under memory pressure (see SPEC.md).
    pub valid_until_unix_ms: u64,
}

/// Placeholder for `phase-identity::PeerId`. When that crate lands and the
/// `real-envelopes` feature flips on, this becomes a re-export.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerId(pub String);

// Local serde adapter — `bytes::Bytes` round-trips through `serde_bytes`
// but inside a struct field we need a tiny module wrapper.
mod serde_bytes_field {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(b: &Bytes, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::ByteBuf::from(b.to_vec()).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        let v = serde_bytes::ByteBuf::deserialize(d)?;
        Ok(Bytes::from(v.into_vec()))
    }
}

// ---------------------------------------------------------------------------
// JobResult
// ---------------------------------------------------------------------------

/// The terminal record for a completed job. Wrapped in
/// [`crate::SignedReceipt`] for accounting and verification.
///
/// Why a single `JobResult` type for every workload? Because all the
/// workload-specific bits are already in the [`crate::OutputChunk`] stream
/// that produced them, and re-encoding them here would either duplicate
/// (bloat) or summarise (lossy). `JobResult` instead carries the *commitment*
/// over the stream and the metadata a verifier needs to replay it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    /// Hash of the [`JobSpec`] this result corresponds to. Lets a verifier
    /// link receipt → manifest without having to carry the full spec twice.
    pub job_spec_hash: [u8; 32],

    /// Final value of the streaming commitment accumulator (SHA-256 chain
    /// over `OutputChunk`s, in order). The signed receipt's signature is
    /// over a message containing this value; reconstructing the accumulator
    /// from the on-the-wire chunk stream lets a verifier confirm the
    /// signature without trusting any intermediate node. See SPEC.md.
    pub output_commitment: [u8; 32],

    /// Number of `OutputChunk`s emitted. Combined with `output_commitment`,
    /// this lets a verifier detect truncation attacks (an attacker dropping
    /// the last N chunks would change the commitment AND the count).
    pub output_chunk_count: u64,

    /// Whether the run completed normally, was cancelled, or errored.
    pub completion: Completion,

    /// Optional resumption token for KV-cache reuse on the next turn.
    /// Distinct from the `Final` event's token (this is the persisted
    /// version in the signed receipt; the live one is in the event).
    #[serde(default)]
    pub resumption: Option<ConversationToken>,

    /// Worker-attested metrics — populated for observability, not for
    /// verification. Verifiers MUST NOT trust these for correctness; they're
    /// here so reputation systems and the Ollama API can surface
    /// `total_duration` / `eval_count` / etc.
    #[serde(default)]
    pub metrics: JobMetrics,
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completion {
    /// Job finished naturally — model emitted EOS, WASM returned, etc.
    Stop,
    /// Hit a generation cap (max_tokens, max_duration_ms, etc.).
    Length,
    /// Client cancelled mid-stream. The accumulator and chunk count still
    /// cover everything that was emitted before cancellation, so partial
    /// results are signed and verifiable.
    Cancelled,
    /// Worker-side error. The error message is in the receipt's signed
    /// envelope alongside this completion code.
    Error,
    /// The model finished by calling tools. Each call is one committed
    /// `"tool_call"` output chunk ([`OUTPUT_CHUNK_KIND_TOOL_CALL`]).
    ToolCalls,
}

/// Best-effort metrics. Not load-bearing for verification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMetrics {
    #[serde(default)]
    pub total_duration_ms: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    /// Free-form backend telemetry — e.g. `gpu_layers`, `slot_id`,
    /// `model_revision`. Surfaces in observability, never affects signing.
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitmentAccumulator, OutputChunk};
    use phase_identity::NodeIdentity;
    use phase_manifest::{ManifestBuilder, SignedManifest};

    fn chat(role: ChatRole, content: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: content.to_string(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    fn plain_spec() -> InferenceJobSpec {
        let mut sampling = SamplingParams::default();
        sampling.params.insert("temperature".into(), "0.7".into());
        InferenceJobSpec {
            model_cid: "ab".repeat(32),
            messages: vec![
                chat(ChatRole::System, "be brief"),
                chat(ChatRole::User, "hi"),
            ],
            prompt: None,
            resume_from: None,
            sampling,
            max_tokens: Some(64),
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
        }
    }

    fn weather_tool() -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: ToolFunctionDefinition {
                name: "get_weather".into(),
                description: Some("Current weather".into()),
                parameters_json: Some(
                    r#"{"properties":{"city":{"type":"string"}},"type":"object"}"#.into(),
                ),
            },
        }
    }

    fn weather_call() -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            r#type: "function".into(),
            function: ToolFunctionCall {
                name: "get_weather".into(),
                arguments_json: r#"{"city":"Austin"}"#.into(),
            },
        }
    }

    /// Exact `serde_json` bytes a v0.2.0 node produced for this spec. Any
    /// drift would change manifest hashes and break signed-request interop.
    const V020_PLAIN_SPEC_JSON: &str = concat!(
        r#"{"model_cid":"abababababababababababababababababababababababababababababababab","#,
        r#""messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}],"#,
        r#""prompt":null,"resume_from":null,"sampling":{"temperature":"0.7"},"#,
        r#""max_tokens":64,"stream":true}"#
    );

    #[test]
    fn non_tool_specs_keep_v020_wire_bytes() {
        let json = serde_json::to_string(&plain_spec()).unwrap();
        assert_eq!(json, V020_PLAIN_SPEC_JSON);
        let message = serde_json::to_string(&chat(ChatRole::Assistant, "ok")).unwrap();
        assert_eq!(message, r#"{"role":"assistant","content":"ok"}"#);
    }

    #[test]
    fn v020_specs_decode_without_tool_fields() {
        let spec: InferenceJobSpec = serde_json::from_str(V020_PLAIN_SPEC_JSON).unwrap();
        assert!(spec.tools.is_empty());
        assert!(spec.tool_choice.is_none());
        assert!(spec
            .messages
            .iter()
            .all(|m| m.tool_calls.is_empty() && m.tool_call_id.is_none() && m.name.is_none()));
        assert!(!spec.uses_tools());
        // Re-encoding a decoded v0.2.0 spec is byte-for-byte stable.
        assert_eq!(serde_json::to_string(&spec).unwrap(), V020_PLAIN_SPEC_JSON);
    }

    #[test]
    fn tool_fields_round_trip() {
        let mut spec = plain_spec();
        spec.tools = vec![weather_tool()];
        spec.tool_choice = Some(ToolChoice::Function {
            name: "get_weather".into(),
        });
        spec.parallel_tool_calls = Some(false);
        let mut assistant = chat(ChatRole::Assistant, "");
        assistant.tool_calls = vec![weather_call()];
        let mut result = chat(ChatRole::Tool, r#"{"temp_f":71}"#);
        result.tool_call_id = Some("call_1".into());
        result.name = Some("get_weather".into());
        spec.messages.extend([assistant, result]);

        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["tools"][0]["type"], "function");
        assert_eq!(json["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(json["tool_choice"]["function"]["name"], "get_weather");
        assert_eq!(json["messages"][2]["tool_calls"][0]["type"], "function");
        assert_eq!(
            json["messages"][2]["tool_calls"][0]["function"]["arguments_json"],
            r#"{"city":"Austin"}"#
        );
        assert_eq!(json["messages"][3]["tool_call_id"], "call_1");
        assert_eq!(json["parallel_tool_calls"], false);

        let back: InferenceJobSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back.tools, spec.tools);
        assert_eq!(back.tool_choice, spec.tool_choice);
        assert_eq!(back.parallel_tool_calls, Some(false));
        assert_eq!(back.messages[2].tool_calls, vec![weather_call()]);
        assert_eq!(back.messages[3].name.as_deref(), Some("get_weather"));
        assert!(back.uses_tools());

        for (choice, wire) in [
            (ToolChoice::Auto, r#""auto""#),
            (ToolChoice::None, r#""none""#),
            (ToolChoice::Required, r#""required""#),
        ] {
            assert_eq!(serde_json::to_string(&choice).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ToolChoice>(wire).unwrap(), choice);
        }
        assert_eq!(
            serde_json::to_string(&Completion::ToolCalls).unwrap(),
            r#""tool_calls""#
        );
    }

    #[test]
    fn uses_tools_detects_every_tool_signal() {
        assert!(!plain_spec().uses_tools());

        let mut with_tools = plain_spec();
        with_tools.tools = vec![weather_tool()];
        assert!(with_tools.uses_tools());

        let mut with_choice = plain_spec();
        with_choice.tool_choice = Some(ToolChoice::None);
        assert!(with_choice.uses_tools());

        let mut serial = plain_spec();
        serial.parallel_tool_calls = Some(false);
        assert!(serial.uses_tools());

        let mut tool_role = plain_spec();
        tool_role.messages.push(chat(ChatRole::Tool, "42"));
        assert!(tool_role.uses_tools());

        let mut history_call = plain_spec();
        let mut assistant = chat(ChatRole::Assistant, "");
        assistant.tool_calls = vec![weather_call()];
        history_call.messages.push(assistant);
        assert!(history_call.uses_tools());

        let mut call_id = plain_spec();
        call_id.messages[1].tool_call_id = Some("call_1".into());
        assert!(call_id.uses_tools());

        let mut named = plain_spec();
        named.messages[1].name = Some("alice".into());
        assert!(named.uses_tools());
    }

    #[test]
    fn tool_call_chunks_are_domain_separated_from_tokens() {
        let data = serde_json::to_vec(&weather_call()).unwrap();
        let mut as_tool_call = CommitmentAccumulator::new();
        as_tool_call.update(&OutputChunk {
            kind: OUTPUT_CHUNK_KIND_TOOL_CALL.into(),
            data: data.clone().into(),
            seq: 0,
        });
        let mut as_token = CommitmentAccumulator::new();
        as_token.update(&OutputChunk {
            kind: "token".into(),
            data: data.into(),
            seq: 0,
        });
        assert_ne!(as_tool_call.finalize(), as_token.finalize());
    }

    #[test]
    fn signed_tool_manifest_fails_verification_when_tool_fields_are_dropped() {
        // A v0.2.0 peer deserializes `InferenceJobSpec` without the tool
        // fields (unknown keys are ignored). Simulate that by stripping them
        // from the wire JSON: the canonical bytes change, so the signature
        // must no longer verify and the peer refuses rather than running a
        // different job than the one signed.
        let identity = NodeIdentity::generate();
        let mut spec = plain_spec();
        spec.tools = vec![weather_tool()];
        spec.tool_choice = Some(ToolChoice::Auto);
        let signed = ManifestBuilder::new(JobSpec::Inference(spec))
            .sign_with(&identity)
            .unwrap();
        signed.verify().expect("signed tool manifest verifies");

        let mut wire = serde_json::to_value(&signed).unwrap();
        let payload = wire["payload"].as_object_mut().unwrap();
        assert!(payload.remove("tools").is_some());
        assert!(payload.remove("tool_choice").is_some());
        let downgraded: SignedManifest<JobSpec> = serde_json::from_value(wire).unwrap();
        assert!(downgraded.verify().is_err());
    }
}
