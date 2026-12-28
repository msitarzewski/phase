// SPDX-License-Identifier: AGPL-3.0-or-later

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderMap, CONTENT_TYPE, HOST};
use reqwest::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, EventTarget, Manager, State, WebviewWindow};
use tokio::sync::oneshot;
use url::Url;
use uuid::Uuid;

use super::{response_trust_label, AppController};

const CHAT_PATH: &str = "/api/chat";
const CHAT_CHUNK: &str = "lucid://chat-chunk";
const CHAT_DONE: &str = "lucid://chat-done";
const CHAT_ERROR: &str = "lucid://chat-error";
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Whole-reply bound. Cold-loading an 80+ GB sharded model across helpers can
/// take up to 15 min on the first uncached transfer, plus queue wait and decode.
const CHAT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const MAX_ERROR_BYTES: usize = 4096;
const INTERRUPTED: &str = "The reply was interrupted before it finished. Try again.";
const INVALID_STREAM: &str = "The LUCID service returned an invalid chat stream.";
const OFFLINE_PEER: &str =
    "No active device is serving this model right now. If it’s on this device, make sure the local runtime and model are ready in Models (or restart LUCID); otherwise ask its owner to check LUCID.";
const NO_LOCAL_MODEL: &str =
    "This model isn’t loaded on this device right now. Select a local model in Models (or restart LUCID), or turn off Local Only.";
/// Prefix lucidd uses for slot-queue refusals (503 body or terminal frame error).
const ROUTER_BUSY_PREFIX: &str = "router busy:";
const ROUTER_BUSY: &str =
    "All model slots and the waiting queue are currently full. Try again in a moment.";
/// Prefix lucidd uses when llama-server rejects a turn for exceeding `n_ctx`.
const CONTEXT_EXCEEDED_PREFIX: &str = "context window exceeded:";
const CONTEXT_EXCEEDED: &str =
    "This turn exceeded the model’s active context window. Compact the chat, increase Context Size in Settings, or start a new chat.";
/// The WebView asked to send file attachments to a Public Pool model.
const PUBLIC_ATTACHMENTS_REFUSED: &str =
    "Attachments never go to the Public Pool. Remove them, or switch to a local or Trusted Circle model.";
/// A reply on a Public Pool or unverified route asked to run a tool here.
const PUBLIC_TOOL_REFUSED: &str =
    "This reply asked to run a tool on this device from a Public Pool or unverified route. LUCID refused: tools never run on those routes.";

/// `X-Lucid-Route` values, matched exactly. Anything else is `unknown`.
const ROUTE_CLASSES: [&str; 5] = [
    "local",
    "trusted-circle",
    "trusted-circle-sharded",
    "public-pool",
    "unknown",
];
/// `X-Lucid-Verification` values, matched exactly. Anything else is `unknown`.
const VERIFICATION_STATES: [&str; 5] = [
    "local",
    "receipt-verified",
    "canary-qualified",
    "spot-checked",
    "unknown",
];

/// Reply-length choices offered in Settings, sent as `options.num_predict`.
pub(crate) const ALLOWED_CHAT_OUTPUT_TOKENS: [u32; 5] = [1024, 2048, 4096, 8192, 16384];
pub(crate) const DEFAULT_CHAT_OUTPUT_TOKENS: u32 = 4096;
/// Bound for every route. lucidd signs peer manifests no larger than this and
/// peers refuse larger ones, so remote relays stay tightly bounded.
const STANDARD_OUTPUT_CEILING: u32 = 8192;
/// Longer replies for reasoning and coding models, only with a context window
/// large enough to hold them. lucidd still caps a peer-routed reply at 8192.
const EXTENDED_OUTPUT_CEILING: u32 = 16384;
const EXTENDED_OUTPUT_MIN_CTX: u32 = 32768;

type ChatResult<T> = std::result::Result<T, &'static str>;

pub(super) struct ActiveChat {
    id: Uuid,
    window: String,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChatToolFunction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChatToolCall {
    #[serde(default)]
    pub id: String,
    pub function: ChatToolFunction,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ChatMessage {
    role: String,
    #[serde(default)]
    content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Function name for `role: "tool"` results (required by Gemma 4 and other
    /// Jinja chat templates to pair tool responses with their calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct ChatEvidence {
    routed_via: Option<&'static str>,
    receipt_verified: Option<bool>,
    trust_label: Option<&'static str>,
    /// Who ran the reply: one of [`ROUTE_CLASSES`].
    route: &'static str,
    /// What was verified, never more than `route` could have earned: one of
    /// [`VERIFICATION_STATES`].
    verification: &'static str,
}

/// Where the current response came from, fixed when its headers arrive.
#[derive(Clone, Copy, Debug)]
struct StreamRoute {
    routed_via: Option<&'static str>,
    route: &'static str,
    /// The WebView sent this turn to a Public Pool model.
    public_request: bool,
}

impl StreamRoute {
    /// Replies may ask this device to run tools only on a known non-public
    /// route; an unknown route fails closed.
    fn tools_allowed(self) -> bool {
        !self.public_request && route_permits_local_tools(self.route)
    }
}

#[derive(Clone, Serialize)]
struct ChatChunk<'a> {
    request_id: &'a str,
    delta: &'a str,
    evidence: Option<ChatEvidence>,
    /// Derived locally from `x_lucid_status`; never daemon- or peer-supplied text.
    status_message: Option<&'a str>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitment: Option<String>,
}

impl ChatUsage {
    fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none()
            && self.completion_tokens.is_none()
            && self.eval_duration_ms.is_none()
            && self.total_duration_ms.is_none()
            && self.commitment.is_none()
    }
}

#[derive(Clone, Serialize)]
struct ChatDone<'a> {
    request_id: &'a str,
    cancelled: bool,
    evidence: Option<ChatEvidence>,
    tool_calls: Vec<ChatToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<ChatUsage>,
    /// Allowlisted terminal reason: `length` when the reply hit the output
    /// token limit, `stop` on a natural end. Never daemon-supplied text.
    #[serde(skip_serializing_if = "Option::is_none")]
    done_reason: Option<&'static str>,
}

/// Everything a finished stream reports back to the WebView.
#[derive(Debug)]
struct StreamOutcome {
    evidence: ChatEvidence,
    tool_calls: Vec<ChatToolCall>,
    usage: Option<ChatUsage>,
    done_reason: Option<&'static str>,
}

/// What the terminal NDJSON frame carries.
#[derive(Debug, PartialEq, Eq)]
struct FrameEnd {
    evidence: ChatEvidence,
    usage: Option<ChatUsage>,
    done_reason: Option<&'static str>,
}

#[derive(Clone, Serialize)]
struct ChatError<'a> {
    request_id: &'a str,
    message: &'static str,
}

#[derive(Deserialize)]
struct ChatFrame {
    done: Option<bool>,
    done_reason: Option<String>,
    message: Option<ChatMessage>,
    error: Option<String>,
    x_lucid_trust_label: Option<String>,
    x_lucid_receipt_verified: Option<String>,
    /// Final `X-Lucid-Verification` value for this reply.
    x_lucid_verification: Option<String>,
    /// Advisory queue/progress metadata, read leniently by [`status_message`]
    /// so a malformed or newer status object can never fail a reply.
    x_lucid_status: Option<serde_json::Value>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    eval_duration: Option<u64>,
    #[serde(default)]
    total_duration: Option<u64>,
    #[serde(default)]
    x_phase_commitment: Option<String>,
    /// OpenAI-shaped terminal reason, accepted alongside Ollama's `done_reason`.
    #[serde(default)]
    finish_reason: Option<String>,
}

/// Largest reply this device may request: 8192 everywhere, 16384 when the
/// local context window is at least 32K.
pub(crate) fn chat_output_ceiling(ctx_size: u32) -> u32 {
    if ctx_size >= EXTENDED_OUTPUT_MIN_CTX {
        EXTENDED_OUTPUT_CEILING
    } else {
        STANDARD_OUTPUT_CEILING
    }
}

/// Settings validation: an allowlisted value within the ceiling for `ctx_size`.
pub(crate) fn validate_chat_output_tokens(tokens: u32, ctx_size: u32) -> Result<u32> {
    if !ALLOWED_CHAT_OUTPUT_TOKENS.contains(&tokens) {
        bail!("Invalid reply length {tokens}. Choose 1K, 2K, 4K, 8K, or 16K tokens.");
    }
    if tokens > chat_output_ceiling(ctx_size) {
        bail!("16K-token replies need a Context Window of 32K or more.");
    }
    Ok(tokens)
}

/// The limit actually used: a stored value that is unknown, or too large for
/// the current context window, falls back within bounds.
pub(crate) fn effective_chat_output_tokens(tokens: u32, ctx_size: u32) -> u32 {
    let tokens = if ALLOWED_CHAT_OUTPUT_TOKENS.contains(&tokens) {
        tokens
    } else {
        DEFAULT_CHAT_OUTPUT_TOKENS
    };
    tokens.min(chat_output_ceiling(ctx_size))
}

/// A request may lower the configured limit (Compact bounds its summary) but
/// never raise it.
fn request_output_tokens(configured: u32, requested: Option<u32>) -> ChatResult<u32> {
    match requested {
        None => Ok(configured),
        Some(0) => Err("Invalid reply length."),
        Some(tokens) => Ok(tokens.min(configured)),
    }
}

/// Only `length` changes the UI; `stop` is kept for completeness and every
/// other value is dropped rather than forwarded.
fn terminal_reason(done_reason: Option<&str>, finish_reason: Option<&str>) -> Option<&'static str> {
    let reasons = [done_reason, finish_reason];
    if reasons.contains(&Some("length")) {
        Some("length")
    } else if reasons.contains(&Some("stop")) {
        Some("stop")
    } else {
        None
    }
}

fn chat_payload(
    model: String,
    messages: Vec<ChatMessage>,
    num_predict: u32,
    tools: Option<Vec<serde_json::Value>>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "options": {
            "num_predict": num_predict
        },
    });
    if let Some(tools) = tools.filter(|t| !t.is_empty()) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("tools".to_string(), serde_json::Value::Array(tools));
        }
    }
    payload
}

/// Status text for a non-terminal frame's `x_lucid_status`, built locally
/// from the structured fields. The daemon's free-text `message` is never
/// read, so it can never reach the WebView. Anything unrecognized yields no
/// status (or the generic queued text) rather than an error.
fn status_message(status: &serde_json::Value) -> Option<String> {
    let number = |key: &str| {
        status
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    };
    match status.get("phase")?.as_str()? {
        "queued" => Some(match (number("position"), number("depth")) {
            (Some(position), Some(depth)) if (1..=depth).contains(&position) => {
                format!("Waiting for an open slot (position {position} of {depth})")
            }
            _ => "Waiting for an open slot…".to_string(),
        }),
        "loading" => Some("Preparing the model…".to_string()),
        // Unknown phases come from newer daemons; ignore them.
        _ => None,
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(value)
}

fn response_routed_via(headers: &HeaderMap) -> Option<&'static str> {
    let mut values = headers.get_all("x-lucid-routed-via").iter();
    let first = values.next()?;
    if values.next().is_some() {
        return Some("unknown");
    }
    match first.to_str().ok() {
        Some("local") => Some("local"),
        Some("peer") => Some("peer"),
        Some("trusted-circle-sharded") => Some("trusted-circle-sharded"),
        _ => Some("unknown"),
    }
}

/// `None` when absent; `Some(None)` when repeated or not visible ASCII.
fn header_state<'a>(headers: &'a HeaderMap, name: &str) -> Option<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return Some(None);
    }
    Some(first.to_str().ok())
}

fn allowlisted(value: &str, allowed: &[&'static str; 5]) -> &'static str {
    allowed
        .iter()
        .copied()
        .find(|candidate| *candidate == value)
        .unwrap_or("unknown")
}

/// Before the Public Pool existed, a remote `peer` route reached only a
/// Trusted Circle or operator-pinned peer.
fn legacy_route(routed_via: Option<&str>) -> &'static str {
    match routed_via {
        Some("local") => "local",
        Some("peer") => "trusted-circle",
        Some("trusted-circle-sharded") => "trusted-circle-sharded",
        _ => "unknown",
    }
}

/// `X-Lucid-Route`, else the legacy route. A repeated or unrecognized value
/// is `unknown`, never `local`.
fn response_route(headers: &HeaderMap, routed_via: Option<&'static str>) -> &'static str {
    match header_state(headers, "x-lucid-route") {
        Some(Some(value)) => allowlisted(value, &ROUTE_CLASSES),
        Some(None) => "unknown",
        None => legacy_route(routed_via),
    }
}

/// A legacy label's claim; [`earned_verification`] still requires the route
/// and a verified receipt to back it.
fn legacy_verification(trust_label: Option<&str>) -> &'static str {
    match trust_label {
        Some("local") => "local",
        // The sharded label names the route; a verified receipt adds the rest.
        Some("remote-receipt-verified" | "trusted-circle-sharded") => "receipt-verified",
        Some("remote-spot-checked") => "spot-checked",
        _ => "unknown",
    }
}

/// `claimed` when `route` could have earned it with this receipt result,
/// otherwise `unknown`. Receipt and spot-check claims need a verified receipt.
fn earned_verification(
    route: &str,
    claimed: &'static str,
    receipt_verified: Option<bool>,
) -> &'static str {
    let earned = match (route, claimed) {
        (_, "unknown") | ("local", "local") => true,
        ("trusted-circle-sharded", "local") => receipt_verified != Some(false),
        ("trusted-circle", "receipt-verified" | "spot-checked")
        | ("trusted-circle-sharded", "receipt-verified")
        | ("public-pool", "receipt-verified" | "spot-checked") => receipt_verified == Some(true),
        ("public-pool", "canary-qualified") => receipt_verified != Some(false),
        _ => false,
    };
    if earned {
        claimed
    } else {
        "unknown"
    }
}

fn route_permits_local_tools(route: &str) -> bool {
    matches!(route, "local" | "trusted-circle" | "trusted-circle-sharded")
}

/// A Public Pool turn carries no tool history: output from tools that ran on
/// this device never reaches a volunteer provider.
fn strip_tool_history(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    messages
        .into_iter()
        .filter(|message| message.role != "tool")
        .map(|mut message| {
            message.tool_calls = None;
            message.tool_call_id = None;
            message.name = None;
            message
        })
        .filter(|message| {
            !(message.role == "assistant"
                && message.content.is_empty()
                && message.images.is_empty())
        })
        .collect()
}

/// Files attached on this device, and MCP resources and prompts read on it,
/// never leave it for a volunteer provider.
fn refuse_public_attachments(public_pool: bool, has_attachments: bool) -> ChatResult<()> {
    if public_pool && has_attachments {
        Err(PUBLIC_ATTACHMENTS_REFUSED)
    } else {
        Ok(())
    }
}

/// Register a finished reply's tool calls with the Rust tool-call authority,
/// before the WebView learns of them, so `execute_chat_tool` can bind each
/// call to this reply. Public and unverified replies register nothing.
/// `reply_text` lets a leaked ReAct envelope register as that reply's call.
fn record_reply_tool_calls(
    authority: &crate::tools_hub::ToolCallAuthority,
    request_id: &str,
    public_pool: bool,
    offered_tools: &[String],
    outcome: &StreamOutcome,
    reply_text: Option<&str>,
) {
    let calls: Vec<crate::tools_hub::ModelToolCall<'_>> = outcome
        .tool_calls
        .iter()
        .map(|call| crate::tools_hub::ModelToolCall {
            call_id: &call.id,
            tool_name: &call.function.name,
            arguments: &call.function.arguments,
        })
        .collect();
    authority.record_reply(
        request_id,
        outcome.evidence.route,
        public_pool,
        offered_tools,
        &calls,
        reply_text,
    );
}

/// The streamed reply text, kept only while it could still be one leaked
/// ReAct tool call; `None` once it outgrows that.
struct ReplyTextCapture {
    text: Option<String>,
}

impl ReplyTextCapture {
    fn new(enabled: bool) -> Self {
        Self {
            text: enabled.then(String::new),
        }
    }

    fn push(&mut self, delta: &str) {
        if let Some(text) = self.text.as_mut() {
            if text.len() + delta.len() > crate::tools_hub::MAX_REACT_REPLY_BYTES {
                self.text = None;
            } else {
                text.push_str(delta);
            }
        }
    }

    fn as_deref(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

fn validate_loopback_chat_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid local chat URL")?;
    let port = url
        .port_or_known_default()
        .filter(|port| *port != 0)
        .context("missing local chat port")?;
    if raw != format!("http://127.0.0.1:{port}{CHAT_PATH}") {
        bail!("refusing non-loopback local chat URL");
    }
    Ok(url)
}

fn loopback_chat_url(port: u16) -> Result<Url> {
    validate_loopback_chat_url(&format!("http://127.0.0.1:{port}{CHAT_PATH}"))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri command arguments are the IPC payload.
pub async fn send_chat_message(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    request_id: String,
    model: String,
    messages: Vec<ChatMessage>,
    local_only: bool,
    tools: Option<Vec<serde_json::Value>>,
    max_output_tokens: Option<u32>,
    public_pool: Option<bool>,
    has_attachments: Option<bool>,
) -> Result<(), String> {
    crate::require_main_window(&window)?;
    // Public Pool turns never advertise tools or send tool history.
    let public_pool = public_pool.unwrap_or(false);
    refuse_public_attachments(public_pool, has_attachments.unwrap_or(false))?;
    let (messages, tools) = if public_pool {
        (strip_tool_history(messages), None)
    } else {
        (messages, tools)
    };
    let offered_tools = tools
        .as_deref()
        .map(crate::tools_hub::offered_tool_names)
        .unwrap_or_default();
    let id = Uuid::parse_str(&request_id).map_err(|_| "Invalid chat request ID.")?;
    let num_predict = {
        let prefs = ctrl.prefs.lock().await;
        let configured =
            effective_chat_output_tokens(prefs.chat_max_output_tokens, prefs.llama_ctx_size);
        request_output_tokens(configured, max_output_tokens)?
    };
    let (cancel, cancelled) = oneshot::channel();
    let mut active = ctrl.active_chat.lock().await;
    if active.is_some() {
        return Err("A reply is already in progress.".to_string());
    }
    *active = Some(ActiveChat {
        id,
        window: window.label().to_string(),
        cancel: Some(cancel),
    });
    drop(active);

    let ctrl = ctrl.inner().clone();
    tauri::async_runtime::spawn(async move {
        let target = EventTarget::webview_window(window.label());
        let mut reply_text = ReplyTextCapture::new(!public_pool && !offered_tools.is_empty());
        let result = until_cancelled(cancelled, async {
            let (port, _) = ctrl
                .ensure_started(window.app_handle())
                .await
                .map_err(|_| {
                    "Couldn’t start the local LUCID service. Reopen LUCID and try again."
                })?;
            stream_chat_with_tools(
                &ctrl.http,
                port,
                model,
                messages,
                local_only,
                tools,
                public_pool,
                num_predict,
                |delta, evidence, status_message| {
                    reply_text.push(delta);
                    window
                        .emit_to(
                            target.clone(),
                            CHAT_CHUNK,
                            ChatChunk {
                                request_id: &request_id,
                                delta,
                                evidence,
                                status_message,
                            },
                        )
                        .map_err(|_| INTERRUPTED)
                },
            )
            .await
        })
        .await;

        *ctrl.active_chat.lock().await = None;
        match result {
            Some(Err(message)) => {
                let _ = window.emit_to(
                    target,
                    CHAT_ERROR,
                    ChatError {
                        request_id: &request_id,
                        message,
                    },
                );
            }
            Some(Ok(outcome)) => {
                record_reply_tool_calls(
                    &ctrl.tool_calls,
                    &request_id,
                    public_pool,
                    &offered_tools,
                    &outcome,
                    reply_text.as_deref(),
                );
                let _ = window.emit_to(
                    target,
                    CHAT_DONE,
                    ChatDone {
                        request_id: &request_id,
                        cancelled: false,
                        evidence: Some(outcome.evidence),
                        tool_calls: outcome.tool_calls,
                        usage: outcome.usage,
                        done_reason: outcome.done_reason,
                    },
                );
            }
            None => {
                let _ = window.emit_to(
                    target,
                    CHAT_DONE,
                    ChatDone {
                        request_id: &request_id,
                        cancelled: true,
                        evidence: None,
                        tool_calls: Vec::new(),
                        usage: None,
                        done_reason: None,
                    },
                );
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub async fn cancel_chat_message(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    request_id: String,
) -> Result<(), String> {
    crate::require_main_window(&window)?;
    let id = Uuid::parse_str(&request_id).map_err(|_| "Invalid chat request ID.")?;
    let mut active = ctrl.active_chat.lock().await;
    if let Some(cancel) = active
        .as_mut()
        .filter(|active| active.id == id && active.window == window.label())
        .and_then(|active| active.cancel.take())
    {
        let _ = cancel.send(());
    }
    Ok(())
}

/// Returning on cancellation drops the request or response future before we
/// report completion to the WebView.
async fn until_cancelled<T>(
    mut cancelled: oneshot::Receiver<()>,
    stream: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = &mut cancelled => None,
        result = stream => Some(result),
    }
}

#[cfg(test)]
async fn stream_chat(
    client: &reqwest::Client,
    port: u16,
    model: String,
    messages: Vec<ChatMessage>,
    local_only: bool,
    on_chunk: impl FnMut(&str, Option<ChatEvidence>, Option<&str>) -> ChatResult<()> + Send,
) -> ChatResult<ChatEvidence> {
    let outcome = stream_chat_with_tools(
        client,
        port,
        model,
        messages,
        local_only,
        None,
        false,
        DEFAULT_CHAT_OUTPUT_TOKENS,
        on_chunk,
    )
    .await?;
    Ok(outcome.evidence)
}

#[allow(clippy::too_many_arguments)]
async fn stream_chat_with_tools(
    client: &reqwest::Client,
    port: u16,
    model: String,
    messages: Vec<ChatMessage>,
    local_only: bool,
    tools: Option<Vec<serde_json::Value>>,
    public_request: bool,
    num_predict: u32,
    on_chunk: impl FnMut(&str, Option<ChatEvidence>, Option<&str>) -> ChatResult<()> + Send,
) -> ChatResult<StreamOutcome> {
    let url = loopback_chat_url(port).map_err(|_| "Invalid local LUCID chat endpoint.")?;
    let (messages, tools) = if public_request {
        (strip_tool_history(messages), None)
    } else {
        (messages, tools)
    };
    let payload = chat_payload(model, messages, num_predict, tools);
    let mut request = client
        .post(url)
        .header(HOST, format!("127.0.0.1:{port}"))
        .json(&payload)
        // Per-request override. Control API requests keep the shorter client timeout.
        .timeout(CHAT_REQUEST_TIMEOUT);
    if local_only {
        request = request.header("X-Lucid-Local-Only", "true");
    } else if public_request {
        request = request.header("X-Lucid-Public-Only", "true");
    } else {
        request = request.header("X-Lucid-No-Public-Fallback", "true");
    }

    let response = request.send().await.map_err(|error| {
        if error.is_timeout() && !local_only {
            OFFLINE_PEER
        } else {
            "Couldn’t get a reply from the local LUCID service. Try again."
        }
    })?;
    if !response.status().is_success() {
        return Err(chat_refusal(response, local_only).await);
    }
    read_chat_stream(response, public_request, on_chunk).await
}

async fn chat_refusal(mut response: Response, local_only: bool) -> &'static str {
    let status = response.status();
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > MAX_ERROR_BYTES - body.len() {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&body);
    if status == StatusCode::SERVICE_UNAVAILABLE && body.starts_with(ROUTER_BUSY_PREFIX) {
        ROUTER_BUSY
    } else if status == StatusCode::SERVICE_UNAVAILABLE && body.contains("cluster quorum not met") {
        "Not enough cluster GPU memory is online for this model yet. Check Cluster or raise your memory allocation."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("no public-pool providers serving model")
    {
        "No Public Pool volunteer is serving this model right now. Pick another Public Pool model or try again in a moment."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("public community pool consumption is disabled")
    {
        "Public Community Pool is turned off. Enable it in Settings to chat with community models."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && (body.contains("public pool ephemeral transport is unavailable")
            || body.contains("public ephemeral transport is unavailable"))
    {
        "Connecting to the Public Community Pool… Try again in a few seconds."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("Public pool fallback is disabled for private chats")
    {
        "This chat stays private and won’t fall back to the Public Pool. Pick a Public Pool model explicitly or start a new chat."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("public provider offer is no longer eligible")
    {
        "This Public Pool volunteer just went offline or changed models. Pick another model or try again."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("canary qualifier is not configured")
    {
        "Public Pool verification isn’t ready yet. Restart LUCID or try again."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && (body.contains("canary qualification") || body.contains("canary check failed"))
    {
        "LUCID is verifying this Public Pool volunteer before sending your prompt. Try again in a moment or pick another model."
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("quarantined or in backoff")
    {
        "This Public Pool volunteer is temporarily paused after a health check. Pick another model or try again shortly."
    } else if (status == StatusCode::BAD_REQUEST || status == StatusCode::SERVICE_UNAVAILABLE)
        && (body.contains("public-pool requests accept whole-model text-only")
            || body.contains("public pool accepts whole-model text-only")
            || body.contains("Public Pool models answer plain text only"))
    {
        "Public Pool chats are text-only. Remove images or tools, or switch to a local or Trusted Circle model."
    } else if local_only
        && status == StatusCode::SERVICE_UNAVAILABLE
        && (body.starts_with("router refused: local-only requested")
            || body.starts_with("router refused: no peers serving model")
            || body.starts_with("router refused: no authorized peers serving model"))
    {
        NO_LOCAL_MODEL
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && (body.starts_with("router refused: no peers serving model")
            || body.starts_with("router refused: no authorized peers serving model"))
        || status == StatusCode::INTERNAL_SERVER_ERROR
            && body.starts_with("Network model request failed.")
    {
        OFFLINE_PEER
    } else if status == StatusCode::SERVICE_UNAVAILABLE && body.contains("operator paused") {
        "Local inference is paused on this device. Resume it in Settings to run local models."
    } else if body.starts_with("Access is not authorized.") {
        "This device doesn’t have access to the model. Ask its owner for a valid invitation."
    } else if status == StatusCode::INTERNAL_SERVER_ERROR
        && body.starts_with("Remote cluster helper did not attach")
    {
        "A remote cluster helper didn’t attach in time while switching models. Try again in a moment."
    } else if status == StatusCode::INTERNAL_SERVER_ERROR
        && body.starts_with("Cluster helper GPU ran out of memory")
    {
        "A cluster helper GPU ran out of memory while loading this model. Close other GPU apps on that helper or lower its share budget."
    } else if status == StatusCode::INTERNAL_SERVER_ERROR
        && body.starts_with("Local GPU ran out of memory")
    {
        "This GPU ran out of memory while loading this model. Lower context size, enable q8_0 KV cache, or free GPU memory."
    } else if status == StatusCode::INTERNAL_SERVER_ERROR
        && body.starts_with("Model timed out while loading")
    {
        "Model timed out while loading across the cluster. Try again — weights already cached on helpers will load faster."
    } else if status == StatusCode::BAD_REQUEST
        && (body.contains("does not support image inputs") || body.contains("multimodal images"))
    {
        "This model is text-only. Switch to a Vision model to analyze images."
    } else if status == StatusCode::BAD_REQUEST
        && (body.contains("unsupported image")
            || body.contains("WebP images are not supported")
            || body.contains("not valid base64")
            || body.contains("image MIME header"))
    {
        "Only PNG, JPEG, and GIF images are supported directly by the model. Re-attach the image to convert it automatically."
    } else if status == StatusCode::BAD_REQUEST
        && (body.contains("attached images exceed") || body.contains("exceeds the remote peer"))
    {
        "Attached images are too large for this route. Try fewer or smaller images."
    } else if status == StatusCode::BAD_REQUEST
        && body.contains("tool calling requires a llama.cpp backend")
    {
        "Tool calling requires a llama.cpp model. Turn off Tools or pick a llama.cpp model."
    } else if status == StatusCode::BAD_REQUEST && body.contains("tool request rejected") {
        "Active tools exceeded this route’s size limit. Disable a few tools and try again."
    } else if status == StatusCode::INTERNAL_SERVER_ERROR
        && body.starts_with("Local model execution failed.")
    {
        "Local model failed to start. If Cluster pooling is enabled, check Cluster settings or try again."
    } else {
        "LUCID couldn’t start this reply. Check the selected model and try again."
    }
}

async fn read_chat_stream(
    mut response: Response,
    public_request: bool,
    mut on_chunk: impl FnMut(&str, Option<ChatEvidence>, Option<&str>) -> ChatResult<()>,
) -> ChatResult<StreamOutcome> {
    let headers = response.headers();
    let media_type = single_header(headers, CONTENT_TYPE.as_str())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if media_type != Some("application/x-ndjson") {
        return Err(INVALID_STREAM);
    }
    let routed_via = response_routed_via(headers);
    let route = response_route(headers, routed_via);
    let trust_label = match response_trust_label(headers) {
        label @ (Some("local") | Some("remote-pending") | Some("trusted-circle-sharded")) => label,
        _ => None,
    };
    let claimed = match header_state(headers, "x-lucid-verification") {
        Some(Some(value)) => allowlisted(value, &VERIFICATION_STATES),
        Some(None) => "unknown",
        None => legacy_verification(trust_label),
    };
    let initial = ChatEvidence {
        routed_via,
        trust_label,
        // Only the terminal frame can report a verified receipt.
        receipt_verified: None,
        route,
        verification: earned_verification(route, claimed, None),
    };
    let stream = StreamRoute {
        routed_via,
        route,
        public_request,
    };
    on_chunk("", Some(initial), None)?;

    let mut pending = Vec::new();
    let mut tool_calls = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| INTERRUPTED)? {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if part.len() > MAX_FRAME_BYTES - pending.len() {
                return Err(INVALID_STREAM);
            }
            pending.extend_from_slice(part);
            if part.ends_with(b"\n") {
                if let Some(end) =
                    apply_frame_with_tools(&pending, stream, &mut on_chunk, &mut tool_calls)?
                {
                    return Ok(StreamOutcome::finished(end, tool_calls));
                }
                pending.clear();
            }
        }
    }
    let end = apply_frame_with_tools(&pending, stream, &mut on_chunk, &mut tool_calls)?
        .ok_or(INTERRUPTED)?;
    Ok(StreamOutcome::finished(end, tool_calls))
}

impl StreamOutcome {
    fn finished(end: FrameEnd, tool_calls: Vec<ChatToolCall>) -> Self {
        Self {
            evidence: end.evidence,
            tool_calls,
            usage: end.usage,
            done_reason: end.done_reason,
        }
    }
}

#[cfg(test)]
fn legacy_stream(routed_via: Option<&'static str>) -> StreamRoute {
    StreamRoute {
        routed_via,
        route: legacy_route(routed_via),
        public_request: false,
    }
}

#[cfg(test)]
fn apply_frame(
    line: &[u8],
    routed_via: Option<&'static str>,
    on_chunk: &mut impl FnMut(&str, Option<ChatEvidence>, Option<&str>) -> ChatResult<()>,
) -> ChatResult<Option<ChatEvidence>> {
    let mut ignored_calls = Vec::new();
    Ok(apply_frame_with_tools(
        line,
        legacy_stream(routed_via),
        on_chunk,
        &mut ignored_calls,
    )?
    .map(|end| end.evidence))
}

fn sanitize_hex_commitment(raw: Option<String>) -> Option<String> {
    let text = raw?.trim().to_string();
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(text)
    } else {
        None
    }
}

fn apply_frame_with_tools(
    line: &[u8],
    stream: StreamRoute,
    on_chunk: &mut impl FnMut(&str, Option<ChatEvidence>, Option<&str>) -> ChatResult<()>,
    tool_calls: &mut Vec<ChatToolCall>,
) -> ChatResult<Option<FrameEnd>> {
    let routed_via = stream.routed_via;
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let frame: ChatFrame = serde_json::from_slice(line).map_err(|_| INVALID_STREAM)?;
    if frame.error.is_some() || matches!(frame.done_reason.as_deref(), Some("error" | "cancelled"))
    {
        return Err(
            if frame
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with(ROUTER_BUSY_PREFIX))
            {
                ROUTER_BUSY
            } else if frame
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with(CONTEXT_EXCEEDED_PREFIX))
            {
                CONTEXT_EXCEEDED
            } else if routed_via == Some("peer") || stream.route == "public-pool" {
                "The remote reply couldn’t be completed or verified. Check the model’s device and try again."
            } else {
                INTERRUPTED
            },
        );
    }
    let done = frame.done.ok_or(INVALID_STREAM)?;
    if let Some(message) = frame.message {
        if message.role != "assistant" {
            return Err(INVALID_STREAM);
        }
        if let Some(calls) = message.tool_calls {
            if !calls.is_empty() && !stream.tools_allowed() {
                return Err(PUBLIC_TOOL_REFUSED);
            }
            for mut call in calls {
                if call.id.trim().is_empty() {
                    call.id = format!("call_{}", tool_calls.len() + 1);
                }
                tool_calls.push(call);
            }
        }
        if !message.content.is_empty() {
            // Generated text supersedes any queue status on the same frame.
            on_chunk(&message.content, None, None)?;
        } else if let Some(status) = frame.x_lucid_status.as_ref().and_then(status_message) {
            on_chunk("", None, Some(&status))?;
        }
    } else if !done {
        return Err(INVALID_STREAM);
    }

    Ok(done.then(|| {
        let receipt_verified = match frame.x_lucid_receipt_verified.as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        let trust_label = match super::parse_trust_label(
            frame.x_lucid_trust_label.as_deref().unwrap_or_default(),
        ) {
            Some("local") if routed_via == Some("local") => Some("local"),
            Some("trusted-circle-sharded") if routed_via == Some("trusted-circle-sharded") => {
                Some("trusted-circle-sharded")
            }
            label @ (Some("remote-receipt-verified") | Some("remote-spot-checked"))
                if routed_via == Some("peer") && receipt_verified == Some(true) =>
            {
                label
            }
            _ => None,
        };
        let claimed = match frame.x_lucid_verification.as_deref() {
            Some(value) => allowlisted(value, &VERIFICATION_STATES),
            None => legacy_verification(trust_label),
        };
        let evidence = ChatEvidence {
            routed_via,
            receipt_verified,
            trust_label,
            route: stream.route,
            verification: earned_verification(stream.route, claimed, receipt_verified),
        };
        let usage = ChatUsage {
            prompt_tokens: frame.prompt_eval_count,
            completion_tokens: frame.eval_count,
            eval_duration_ms: frame.eval_duration.map(|ns| ns / 1_000_000),
            total_duration_ms: frame.total_duration.map(|ns| ns / 1_000_000),
            commitment: sanitize_hex_commitment(frame.x_phase_commitment),
        };
        FrameEnd {
            evidence,
            usage: (!usage.is_empty()).then_some(usage),
            done_reason: terminal_reason(
                frame.done_reason.as_deref(),
                frame.finish_reason.as_deref(),
            ),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome_on(route: &'static str, calls: Vec<ChatToolCall>) -> StreamOutcome {
        StreamOutcome {
            evidence: ChatEvidence {
                routed_via: Some("local"),
                receipt_verified: None,
                trust_label: None,
                route,
                verification: "unknown",
            },
            tool_calls: calls,
            usage: None,
            done_reason: Some("stop"),
        }
    }

    fn model_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> ChatToolCall {
        ChatToolCall {
            id: id.to_string(),
            function: ChatToolFunction {
                index: None,
                name: name.to_string(),
                arguments,
            },
        }
    }

    #[test]
    fn public_pool_turns_refuse_attachments_before_anything_is_sent() {
        assert_eq!(
            refuse_public_attachments(true, true),
            Err(PUBLIC_ATTACHMENTS_REFUSED)
        );
        assert_eq!(refuse_public_attachments(true, false), Ok(()));
        assert_eq!(refuse_public_attachments(false, true), Ok(()));
        assert_eq!(refuse_public_attachments(false, false), Ok(()));
    }

    #[test]
    fn only_permitted_replies_register_tool_calls_for_execution() {
        use crate::tools_hub::{ApprovalGrant, ToolCallAuthority, ToolCallClaim, ToolPolicyFacts};
        let request_id = Uuid::new_v4().to_string();
        let args = serde_json::json!({ "expression": "2+2" });
        let claim = |grant| ToolCallClaim {
            request_id: Some(&request_id),
            call_id: Some("call_1"),
            thread_id: None,
            tool_name: "calculate",
            arguments: &args,
            grant,
        };
        let offered = vec!["calculate".to_string()];

        // A local reply's call is bound to its request and runs once.
        let authority = ToolCallAuthority::default();
        let outcome = outcome_on(
            "local",
            vec![model_tool_call("call_1", "calculate", args.clone())],
        );
        record_reply_tool_calls(&authority, &request_id, false, &offered, &outcome, None);
        let ran = authority
            .authorize(
                &claim(Some(ApprovalGrant::Once)),
                ToolPolicyFacts::default(),
            )
            .unwrap();
        assert_eq!(ran.route, "local");
        assert!(authority
            .authorize(
                &claim(Some(ApprovalGrant::Once)),
                ToolPolicyFacts::default()
            )
            .is_err());

        // Public Pool turns and unverified or public routes register nothing.
        for (public_pool, route) in [(true, "local"), (false, "public-pool"), (false, "unknown")] {
            let authority = ToolCallAuthority::default();
            let outcome = outcome_on(
                route,
                vec![model_tool_call("call_1", "calculate", args.clone())],
            );
            record_reply_tool_calls(
                &authority,
                &request_id,
                public_pool,
                &offered,
                &outcome,
                None,
            );
            assert!(authority
                .authorize(
                    &claim(Some(ApprovalGrant::Once)),
                    ToolPolicyFacts::default()
                )
                .is_err());
        }

        // A call to a tool the request never offered is not registered.
        let authority = ToolCallAuthority::default();
        let outcome = outcome_on(
            "local",
            vec![model_tool_call("call_1", "calculate", args.clone())],
        );
        record_reply_tool_calls(
            &authority,
            &request_id,
            false,
            &["web_search".to_string()],
            &outcome,
            None,
        );
        assert!(authority
            .authorize(
                &claim(Some(ApprovalGrant::Once)),
                ToolPolicyFacts::default()
            )
            .is_err());

        // A reply whose whole text is a leaked ReAct call registers exactly that call.
        let authority = ToolCallAuthority::default();
        let mut text = ReplyTextCapture::new(true);
        text.push("```json\n{\"action\": \"calculate\", ");
        text.push("\"action_input\": \"{\\\"expression\\\": \\\"2+2\\\"}\"}\n```");
        record_reply_tool_calls(
            &authority,
            &request_id,
            false,
            &offered,
            &outcome_on("local", Vec::new()),
            text.as_deref(),
        );
        let react = |args: &serde_json::Value| {
            authority.authorize(
                &ToolCallClaim {
                    request_id: Some(&request_id),
                    call_id: Some("react-calculate-0"),
                    thread_id: None,
                    tool_name: "calculate",
                    arguments: args,
                    grant: Some(ApprovalGrant::Once),
                },
                ToolPolicyFacts::default(),
            )
        };
        assert!(react(&args).is_ok());
        assert!(react(&args).is_err());
    }

    #[test]
    fn reply_text_capture_is_bounded_and_off_when_tools_cannot_run() {
        let mut off = ReplyTextCapture::new(false);
        off.push("{}");
        assert_eq!(off.as_deref(), None);
        let mut on = ReplyTextCapture::new(true);
        on.push("ab");
        on.push("cd");
        assert_eq!(on.as_deref(), Some("abcd"));
        on.push(&"x".repeat(crate::tools_hub::MAX_REACT_REPLY_BYTES));
        assert_eq!(on.as_deref(), None);
        on.push("{}");
        assert_eq!(on.as_deref(), None);
    }
    use reqwest::header::HeaderValue;

    #[test]
    fn chat_url_accepts_only_explicit_loopback_endpoint() {
        let url = validate_loopback_chat_url("http://127.0.0.1:11435/api/chat").unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:11435/api/chat");
        assert!(validate_loopback_chat_url("http://127.0.0.1:80/api/chat").is_ok());

        for invalid in [
            "https://127.0.0.1:11435/api/chat",
            "http://localhost:11435/api/chat",
            "http://127.0.0.2:11435/api/chat",
            "http://2130706433:11435/api/chat",
            "http://127.0.0.1:0/api/chat",
            "http://203.0.113.10:11435/api/chat",
            "http://127.0.0.1:11435/api/generate",
            "http://127.0.0.1:11435/other/../api/chat",
            "http://127.0.0.1:11435/api/chat#fragment",
            "http://127.0.0.1:11435/api/chat?stream=true",
            "http://user@127.0.0.1:11435/api/chat",
            "http://127.0.0.1/api/chat",
        ] {
            assert!(
                validate_loopback_chat_url(invalid).is_err(),
                "accepted invalid URL: {invalid}"
            );
        }
    }

    #[test]
    fn chat_headers_require_single_allowlisted_values() {
        let empty = HeaderMap::new();
        assert_eq!(response_routed_via(&empty), None);
        assert_eq!(response_trust_label(&empty), None);

        let mut headers = HeaderMap::new();
        headers.insert("x-lucid-routed-via", HeaderValue::from_static("peer"));
        headers.insert("x-lucid-trust-label", HeaderValue::from_static("local"));
        assert_eq!(response_routed_via(&headers), Some("peer"));
        assert_eq!(response_trust_label(&headers), Some("local"));

        // Duplicate or unrecognized route headers fail closed as "unknown"
        // so the UI never mislabels future/foreign routes as "Local".
        headers.append("x-lucid-routed-via", HeaderValue::from_static("local"));
        headers.append(
            "x-lucid-trust-label",
            HeaderValue::from_static("remote-receipt-verified"),
        );
        assert_eq!(response_routed_via(&headers), Some("unknown"));
        assert_eq!(response_trust_label(&headers), None);

        headers.insert(
            "x-lucid-routed-via",
            HeaderValue::from_static("public-pool"),
        );
        headers.insert(
            "x-lucid-trust-label",
            HeaderValue::from_static("public-receipt-verified"),
        );
        assert_eq!(response_routed_via(&headers), Some("unknown"));
        assert_eq!(response_trust_label(&headers), None);
    }

    async fn reply_to(
        listener: tokio::net::TcpListener,
        response_head: &[u8],
        local_only: bool,
    ) -> tokio::net::TcpStream {
        let (socket, _) = reply_with_body(listener, response_head, local_only).await;
        socket
    }

    /// Like [`reply_to`], also returning the JSON request body.
    async fn reply_with_body(
        listener: tokio::net::TcpListener,
        response_head: &[u8],
        local_only: bool,
    ) -> (tokio::net::TcpStream, serde_json::Value) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let port = listener.local_addr().unwrap().port();
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let body_start = loop {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let header = std::str::from_utf8(&request[..body_start]).unwrap();
        assert!(header.starts_with("POST /api/chat HTTP/1.1\r\n"));
        let header = header.to_ascii_lowercase();
        assert!(header.contains(&format!("\r\nhost: 127.0.0.1:{port}\r\n")));
        assert_eq!(
            header.contains("\r\nx-lucid-local-only: true\r\n"),
            local_only
        );
        let length: usize = header
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        while request.len() < body_start + length {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
        }
        let body: serde_json::Value =
            serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
        assert_eq!(body["stream"], true);
        socket.write_all(response_head).await.unwrap();
        (socket, body)
    }

    async fn write_chunk(socket: &mut tokio::net::TcpStream, bytes: &[u8]) {
        use tokio::io::AsyncWriteExt;

        socket
            .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
            .await
            .unwrap();
        socket.write_all(bytes).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
    }

    #[tokio::test]
    async fn chat_stream_delivers_split_utf8_before_final_evidence() {
        use tokio::io::AsyncWriteExt;

        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (seen_first, wait_for_first) = oneshot::channel();

            let server = tokio::spawn(async move {
                let mut socket = reply_to(
                    listener,
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nX-Lucid-Routed-Via: peer\r\nX-Lucid-Trust-Label: remote-pending\r\nX-Lucid-Receipt-Verified: true\r\n\r\n",
                    false,
                )
                .await;
                let line = "{\"done\":false,\"message\":{\"role\":\"assistant\",\"content\":\"hé\"},\"x_lucid_trust_label\":\"remote-spot-checked\"}\n";
                let split = line.find('é').unwrap() + 1;
                write_chunk(&mut socket, &line.as_bytes()[..split]).await;
                write_chunk(&mut socket, &line.as_bytes()[split..]).await;
                wait_for_first.await.unwrap();
                write_chunk(
                    &mut socket,
                    b"{\"done\":true,\"done_reason\":\"stop\",\"x_lucid_trust_label\":\"remote-receipt-verified\",\"x_lucid_receipt_verified\":\"true\"}\n",
                )
                .await;
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut seen_first = Some(seen_first);
            let mut events = Vec::new();
            let final_evidence = stream_chat(&client, port, "echo".into(), Vec::new(), false, |delta, evidence, status| {
                events.push((delta.to_string(), evidence, status.map(str::to_string)));
                if delta == "hé" {
                    seen_first.take().unwrap().send(()).unwrap();
                }
                Ok(())
            })
            .await
            .unwrap();

            assert_eq!(
                events,
                [
                    (
                        String::new(),
                        Some(ChatEvidence {
                            routed_via: Some("peer"),
                            receipt_verified: None,
                            trust_label: Some("remote-pending"),
                            route: "trusted-circle",
                            verification: "unknown",
                        }),
                        None,
                    ),
                    ("hé".to_string(), None, None),
                ]
            );
            assert_eq!(final_evidence.trust_label, Some("remote-receipt-verified"));
            assert_eq!(final_evidence.receipt_verified, Some(true));
            assert_eq!(final_evidence.route, "trusted-circle");
            assert_eq!(final_evidence.verification, "receipt-verified");
            server.await.unwrap();
        })
        .await
        .expect("streaming test timed out");
    }

    #[tokio::test]
    async fn stopping_chat_closes_an_incomplete_http_response() {
        use tokio::io::AsyncReadExt;

        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = reply_to(
                    listener,
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n",
                    true,
                )
                .await;
                write_chunk(
                    &mut socket,
                    b"{\"done\":false,\"message\":{\"role\":\"assistant\",\"content\":\"partial\"}}\n",
                )
                .await;
                assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let (cancel, cancelled) = oneshot::channel();
            let mut cancel = Some(cancel);
            let result = until_cancelled(
                cancelled,
                stream_chat(&client, port, "echo".into(), Vec::new(), true, |delta, _, _| {
                    if delta == "partial" {
                        cancel.take().unwrap().send(()).unwrap();
                    }
                    Ok(())
                }),
            )
            .await;
            assert!(result.is_none());
            server.await.unwrap();
        })
        .await
        .expect("cancellation test timed out");
    }

    #[test]
    fn chat_frame_refuses_unearned_or_failed_terminal_evidence() {
        let mut ignore = |_: &str, _, _: Option<&str>| Ok(());
        let final_frame = br#"{"done":true,"x_lucid_trust_label":"remote-spot-checked","x_lucid_receipt_verified":"false"}"#;
        let evidence = apply_frame(final_frame, Some("peer"), &mut ignore)
            .unwrap()
            .unwrap();
        assert_eq!(evidence.trust_label, None);
        assert_eq!(evidence.receipt_verified, Some(false));

        let error_frame = br#"{"done":true,"done_reason":"error","error":"failed","x_lucid_trust_label":"remote-spot-checked","x_lucid_receipt_verified":"true"}"#;
        assert!(apply_frame(error_frame, Some("peer"), &mut ignore).is_err());
    }

    #[tokio::test]
    async fn chat_refusal_distinguishes_local_only_and_unloaded_503() {
        for (local_only, expected) in [(true, NO_LOCAL_MODEL), (false, OFFLINE_PEER)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let body = b"router refused: no peers serving model qwen3-vl:8b";
            let head = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let server = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut socket = reply_to(listener, head.as_bytes(), local_only).await;
                socket.write_all(body).await.unwrap();
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let err = stream_chat(
                &client,
                port,
                "qwen3-vl:8b".into(),
                Vec::new(),
                local_only,
                |_, _, _| Ok(()),
            )
            .await
            .unwrap_err();
            assert_eq!(err, expected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn chat_refusal_surfaces_actionable_public_pool_messages() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "503 Service Unavailable",
                "router refused: no public-pool providers serving model 'qwen3.8'",
                "No Public Pool volunteer is serving this model right now. Pick another Public Pool model or try again in a moment.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public community pool consumption is disabled",
                "Public Community Pool is turned off. Enable it in Settings to chat with community models.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public pool ephemeral transport is unavailable",
                "Connecting to the Public Community Pool… Try again in a few seconds.",
            ),
            (
                "503 Service Unavailable",
                "router refused: Public pool fallback is disabled for private chats. Select a Public Pool model explicitly to use community inference.",
                "This chat stays private and won’t fall back to the Public Pool. Pick a Public Pool model explicitly or start a new chat.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public provider offer is no longer eligible",
                "This Public Pool volunteer just went offline or changed models. Pick another model or try again.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public provider canary qualifier is not configured",
                "Public Pool verification isn’t ready yet. Restart LUCID or try again.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public provider is awaiting canary qualification",
                "LUCID is verifying this Public Pool volunteer before sending your prompt. Try again in a moment or pick another model.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public provider is quarantined or in backoff",
                "This Public Pool volunteer is temporarily paused after a health check. Pick another model or try again shortly.",
            ),
            (
                "400 Bad Request",
                "public-pool requests accept whole-model text-only prompts",
                "Public Pool chats are text-only. Remove images or tools, or switch to a local or Trusted Circle model.",
            ),
            (
                "503 Service Unavailable",
                "router refused: public pool accepts whole-model text-only jobs",
                "Public Pool chats are text-only. Remove images or tools, or switch to a local or Trusted Circle model.",
            ),
            (
                "400 Bad Request",
                "Public Pool models answer plain text only. Turn off tools and images for this model, or pick a model on this computer or in your Trusted Circle.",
                "Public Pool chats are text-only. Remove images or tools, or switch to a local or Trusted Circle model.",
            ),
        ];

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status_line, body, expected) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let body_bytes = body.as_bytes().to_vec();
            let head = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n\r\n",
                body_bytes.len()
            );
            let server = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut socket = reply_to(listener, head.as_bytes(), false).await;
                socket.write_all(&body_bytes).await.unwrap();
            });
            let err = stream_chat(
                &client,
                port,
                "qwen3.8".into(),
                Vec::new(),
                false,
                |_, _, _| Ok(()),
            )
            .await
            .unwrap_err();
            assert_eq!(err, *expected, "mismatch for body: {body}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn chat_refusal_surfaces_cluster_hint_for_local_execution_failure() {
        let body = b"Local model execution failed.";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let head = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut socket = reply_to(listener, head.as_bytes(), false).await;
            socket.write_all(body).await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = stream_chat(
            &client,
            port,
            "gemma-4-12b-it-qat-q4_0".into(),
            Vec::new(),
            false,
            |_, _, _| Ok(()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            "Local model failed to start. If Cluster pooling is enabled, check Cluster settings or try again."
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn chat_refusal_maps_router_busy_503_ahead_of_other_refusals() {
        let busy: &'static [u8] =
            b"router busy: all model slots and the waiting queue are full. Try again in a moment.";
        for (local_only, status_line, expected) in [
            (true, "503 Service Unavailable", ROUTER_BUSY),
            (false, "503 Service Unavailable", ROUTER_BUSY),
            // Only a 503 carries the queue-full meaning.
            (
                false,
                "500 Internal Server Error",
                "LUCID couldn’t start this reply. Check the selected model and try again.",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let head = format!(
                "HTTP/1.1 {status_line}\r\nRetry-After: 5\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                busy.len()
            );
            let server = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut socket = reply_to(listener, head.as_bytes(), local_only).await;
                socket.write_all(busy).await.unwrap();
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let err = stream_chat(
                &client,
                port,
                "qwen3-vl:8b".into(),
                Vec::new(),
                local_only,
                |_, _, _| Ok(()),
            )
            .await
            .unwrap_err();
            assert_eq!(err, expected, "{status_line} local_only={local_only}");
            server.await.unwrap();
        }
    }

    /// `(delta, status_message)` pairs emitted through `on_chunk`.
    type EmittedChunks = Vec<(String, Option<String>)>;

    /// Runs one NDJSON line through `apply_frame`, collecting the chunks it emits.
    fn apply_one(
        line: &[u8],
        routed_via: Option<&'static str>,
    ) -> (ChatResult<Option<ChatEvidence>>, EmittedChunks) {
        let mut chunks = Vec::new();
        let result = apply_frame(
            line,
            routed_via,
            &mut |delta: &str, _: Option<ChatEvidence>, status: Option<&str>| {
                chunks.push((delta.to_string(), status.map(str::to_string)));
                Ok(())
            },
        );
        (result, chunks)
    }

    #[test]
    fn status_frames_emit_only_locally_derived_text() {
        for (status, expected) in [
            (
                r#"{"phase":"queued","position":2,"depth":3,"message":"Waiting for an open slot (position 2 of 3)"}"#,
                Some("Waiting for an open slot (position 2 of 3)"),
            ),
            // The daemon's free-text message is never forwarded.
            (
                r#"{"phase":"queued","position":1,"depth":1,"message":"<b>text from a peer</b>"}"#,
                Some("Waiting for an open slot (position 1 of 1)"),
            ),
            (
                r#"{"phase":"queued","position":0,"depth":3}"#,
                Some("Waiting for an open slot…"),
            ),
            (
                r#"{"phase":"queued","position":4,"depth":3}"#,
                Some("Waiting for an open slot…"),
            ),
            (
                r#"{"phase":"queued","position":2,"depth":null}"#,
                Some("Waiting for an open slot…"),
            ),
            (r#"{"phase":"queued"}"#, Some("Waiting for an open slot…")),
            (
                r#"{"phase":"loading","position":null,"depth":null,"message":"Loading weights"}"#,
                Some("Preparing the model…"),
            ),
            (r#"{"phase":"loading"}"#, Some("Preparing the model…")),
            // Unknown phases (and unknown fields) from newer daemons are ignored.
            (
                r#"{"phase":"warming","position":1,"depth":2,"message":"unknown","eta_ms":900}"#,
                None,
            ),
        ] {
            let line = format!(
                r#"{{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{{"role":"assistant","content":""}},"done":false,"x_lucid_status":{status}}}"#
            );
            let (result, chunks) = apply_one(line.as_bytes(), Some("local"));
            assert_eq!(
                result,
                Ok(None),
                "status frame must be non-terminal: {status}"
            );
            let expected: Vec<_> = expected
                .map(|text| (String::new(), Some(text.to_string())))
                .into_iter()
                .collect();
            assert_eq!(chunks, expected, "{status}");
        }

        // Text supersedes status on the same frame; plain empty frames still emit nothing.
        let (result, chunks) = apply_one(
            br#"{"done":false,"message":{"role":"assistant","content":"hi"},"x_lucid_status":{"phase":"queued","position":1,"depth":1}}"#,
            None,
        );
        assert_eq!(result, Ok(None));
        assert_eq!(chunks, [("hi".to_string(), None)]);
        let (result, chunks) = apply_one(
            br#"{"done":false,"message":{"role":"assistant","content":""},"x_lucid_status":null}"#,
            None,
        );
        assert_eq!(result, Ok(None));
        assert!(chunks.is_empty());

        // Status is advisory: malformed values degrade, they never fail the reply.
        let (result, chunks) = apply_one(
            br#"{"done":false,"message":{"role":"assistant","content":""},"x_lucid_status":{"phase":"queued","position":-1,"depth":"3"}}"#,
            None,
        );
        assert_eq!(result, Ok(None));
        assert_eq!(
            chunks,
            [(String::new(), Some("Waiting for an open slot…".to_string()))]
        );
        for malformed in [r#"{"phase":7}"#, r#""queued""#, "[]"] {
            let line = format!(
                r#"{{"done":false,"message":{{"role":"assistant","content":""}},"x_lucid_status":{malformed}}}"#
            );
            let (result, chunks) = apply_one(line.as_bytes(), None);
            assert_eq!(result, Ok(None), "{malformed}");
            assert!(chunks.is_empty(), "{malformed}");
        }
    }

    #[test]
    fn busy_terminal_frame_maps_to_router_busy_on_every_route() {
        let busy = br#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":""},"done":true,"done_reason":"error","error":"router busy: timed out waiting for an open model slot. Try again in a moment."}"#;
        for routed_via in [
            Some("local"),
            Some("peer"),
            Some("trusted-circle-sharded"),
            None,
        ] {
            assert_eq!(apply_one(busy, routed_via).0, Err(ROUTER_BUSY));
        }

        // Other terminal errors keep their route-specific mapping.
        let failed = br#"{"done":true,"done_reason":"error","error":"backend failed"}"#;
        assert_eq!(apply_one(failed, Some("local")).0, Err(INTERRUPTED));
        assert_eq!(apply_one(failed, None).0, Err(INTERRUPTED));
        assert_eq!(
            apply_one(failed, Some("peer")).0,
            Err("The remote reply couldn’t be completed or verified. Check the model’s device and try again.")
        );
        let cancelled = br#"{"done":true,"done_reason":"cancelled"}"#;
        assert_eq!(apply_one(cancelled, Some("local")).0, Err(INTERRUPTED));
    }

    #[test]
    fn chat_chunk_serializes_status_message_for_the_webview() {
        let chunk = |status_message| {
            serde_json::to_value(ChatChunk {
                request_id: "r",
                delta: "",
                evidence: None,
                status_message,
            })
            .unwrap()
        };
        assert_eq!(
            chunk(None).get("status_message"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            chunk(Some("Preparing the model…"))["status_message"],
            "Preparing the model…"
        );
    }

    #[tokio::test]
    async fn chat_stream_reports_queue_status_before_text() {
        use tokio::io::AsyncWriteExt;

        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut socket = reply_to(
                    listener,
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nX-Lucid-Routed-Via: local\r\nX-Lucid-Trust-Label: local\r\n\r\n",
                    false,
                )
                .await;
                for line in [
                    r#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":""},"done":false,"x_lucid_status":{"phase":"queued","position":2,"depth":3,"message":"Waiting for an open slot (position 2 of 3)"}}"#,
                    r#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":""},"done":false,"x_lucid_status":{"phase":"queued","position":1,"depth":2,"message":"Waiting for an open slot (position 1 of 2)"}}"#,
                    r#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":""},"done":false,"x_lucid_status":{"phase":"loading","position":null,"depth":null,"message":"Preparing"}}"#,
                    r#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":"hi"},"done":false}"#,
                    r#"{"model":"m","created_at":"2026-11-29T00:00:00Z","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","x_lucid_trust_label":"local"}"#,
                ] {
                    write_chunk(&mut socket, format!("{line}\n").as_bytes()).await;
                }
                socket.write_all(b"0\r\n\r\n").await.unwrap();
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut events = Vec::new();
            let final_evidence = stream_chat(&client, port, "m".into(), Vec::new(), false, |delta, evidence, status| {
                events.push((delta.to_string(), evidence, status.map(str::to_string)));
                Ok(())
            })
            .await
            .unwrap();

            let status = |text: &str| (String::new(), None, Some(text.to_string()));
            assert_eq!(
                events,
                [
                    (
                        String::new(),
                        Some(ChatEvidence {
                            routed_via: Some("local"),
                            receipt_verified: None,
                            trust_label: Some("local"),
                            route: "local",
                            verification: "local",
                        }),
                        None,
                    ),
                    status("Waiting for an open slot (position 2 of 3)"),
                    status("Waiting for an open slot (position 1 of 2)"),
                    status("Preparing the model…"),
                    ("hi".to_string(), None, None),
                ]
            );
            assert_eq!(final_evidence.routed_via, Some("local"));
            assert_eq!(final_evidence.trust_label, Some("local"));
            server.await.unwrap();
        })
        .await
        .expect("queue status test timed out");
    }

    #[test]
    fn output_token_limits_are_allowlisted_and_bounded_by_context() {
        for tokens in [1024, 2048, 4096, 8192] {
            for ctx in [8192, 16384, 32768, 262144] {
                assert_eq!(validate_chat_output_tokens(tokens, ctx).unwrap(), tokens);
            }
        }
        // 16K replies only with a 32K+ window.
        assert!(validate_chat_output_tokens(16384, 8192).is_err());
        assert!(validate_chat_output_tokens(16384, 16384).is_err());
        assert_eq!(validate_chat_output_tokens(16384, 32768).unwrap(), 16384);
        assert_eq!(validate_chat_output_tokens(16384, 131072).unwrap(), 16384);
        for invalid in [0, 1, 512, 4095, 12000, 16385, 32768, u32::MAX] {
            assert!(
                validate_chat_output_tokens(invalid, 262144).is_err(),
                "accepted {invalid}"
            );
        }

        assert_eq!(chat_output_ceiling(8192), 8192);
        assert_eq!(chat_output_ceiling(32767), 8192);
        assert_eq!(chat_output_ceiling(32768), 16384);
        // Stored values degrade safely when the window shrinks or a file is edited.
        assert_eq!(effective_chat_output_tokens(16384, 32768), 16384);
        assert_eq!(effective_chat_output_tokens(16384, 8192), 8192);
        assert_eq!(effective_chat_output_tokens(2048, 8192), 2048);
        assert_eq!(effective_chat_output_tokens(999_999, 262144), 4096);
        assert_eq!(effective_chat_output_tokens(0, 8192), 4096);
    }

    #[test]
    fn requests_may_lower_but_never_raise_the_output_limit() {
        assert_eq!(request_output_tokens(4096, None), Ok(4096));
        assert_eq!(request_output_tokens(4096, Some(1024)), Ok(1024));
        assert_eq!(request_output_tokens(4096, Some(16384)), Ok(4096));
        assert_eq!(request_output_tokens(4096, Some(u32::MAX)), Ok(4096));
        assert!(request_output_tokens(4096, Some(0)).is_err());
    }

    #[test]
    fn chat_payload_carries_the_configured_num_predict() {
        let payload = chat_payload("m".into(), Vec::new(), 16384, None);
        assert_eq!(payload["options"]["num_predict"], 16384);
        assert_eq!(payload["stream"], true);
        assert!(payload.get("tools").is_none());

        let tools = vec![serde_json::json!({"type": "function"})];
        let payload = chat_payload("m".into(), Vec::new(), 2048, Some(tools));
        assert_eq!(payload["options"]["num_predict"], 2048);
        assert_eq!(payload["tools"][0]["type"], "function");
        assert!(chat_payload("m".into(), Vec::new(), 2048, Some(Vec::new()))
            .get("tools")
            .is_none());
    }

    #[test]
    fn terminal_frames_report_only_allowlisted_reasons() {
        let end = |line: &[u8]| {
            let mut calls = Vec::new();
            apply_frame_with_tools(
                line,
                legacy_stream(Some("local")),
                &mut |_, _, _| Ok(()),
                &mut calls,
            )
            .unwrap()
            .unwrap()
        };
        assert_eq!(
            end(
                br#"{"done":true,"done_reason":"length","prompt_eval_count":12,"eval_count":4096}"#
            )
            .done_reason,
            Some("length")
        );
        assert_eq!(
            end(br#"{"done":true,"finish_reason":"length"}"#).done_reason,
            Some("length")
        );
        assert_eq!(
            end(br#"{"done":true,"done_reason":"stop","finish_reason":"length"}"#).done_reason,
            Some("length")
        );
        assert_eq!(
            end(br#"{"done":true,"done_reason":"stop"}"#).done_reason,
            Some("stop")
        );
        for other in [
            br#"{"done":true}"#.as_slice(),
            br#"{"done":true,"done_reason":"<b>peer text</b>"}"#,
            br#"{"done":true,"done_reason":"tool_calls"}"#,
        ] {
            assert_eq!(end(other).done_reason, None);
        }
        // A capped reply keeps its usage numbers.
        let capped = end(
            br#"{"done":true,"done_reason":"length","prompt_eval_count":12,"eval_count":4096}"#,
        );
        let usage = capped.usage.unwrap();
        assert_eq!(usage.prompt_tokens, Some(12));
        assert_eq!(usage.completion_tokens, Some(4096));
    }

    #[test]
    fn chat_done_serializes_the_length_reason_for_the_webview() {
        let done = |done_reason| {
            serde_json::to_value(ChatDone {
                request_id: "r",
                cancelled: false,
                evidence: None,
                tool_calls: Vec::new(),
                usage: None,
                done_reason,
            })
            .unwrap()
        };
        assert_eq!(done(Some("length"))["done_reason"], "length");
        assert!(done(None).get("done_reason").is_none());
    }

    #[test]
    fn context_window_exceeded_terminal_frame_maps_cleanly() {
        let frame = br#"{"done":true,"done_reason":"error","error":"context window exceeded: prompt and tool output exceed the active context size"}"#;
        let err = apply_frame(frame, Some("local"), &mut |_, _, _| Ok(())).unwrap_err();
        assert_eq!(err, CONTEXT_EXCEEDED);
    }

    fn headers_of(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    fn route_of(pairs: &[(&'static str, &'static str)]) -> &'static str {
        let headers = headers_of(pairs);
        response_route(&headers, response_routed_via(&headers))
    }

    #[test]
    fn route_headers_are_single_allowlisted_values_and_never_default_to_local() {
        assert_eq!(route_of(&[]), "unknown");
        for route in ROUTE_CLASSES {
            let value = HeaderValue::from_str(route).unwrap();
            let mut headers = HeaderMap::new();
            headers.insert("x-lucid-route", value);
            assert_eq!(response_route(&headers, None), route);
        }
        for hostile in [
            "Local",
            "LOCAL",
            " local",
            "local ",
            "local,public-pool",
            "peer",
            "",
            "public_pool",
        ] {
            assert_eq!(
                route_of(&[("x-lucid-route", hostile), ("x-lucid-routed-via", "local")]),
                "unknown",
                "{hostile:?}"
            );
        }
        // Even two identical values are ambiguous.
        assert_eq!(
            route_of(&[("x-lucid-route", "local"), ("x-lucid-route", "local")]),
            "unknown"
        );
        let mut opaque = HeaderMap::new();
        opaque.insert(
            "x-lucid-route",
            HeaderValue::from_bytes(b"loc\xffal").unwrap(),
        );
        assert_eq!(response_route(&opaque, Some("local")), "unknown");

        // Legacy route headers still map when X-Lucid-Route is absent.
        assert_eq!(route_of(&[("x-lucid-routed-via", "local")]), "local");
        assert_eq!(
            route_of(&[("x-lucid-routed-via", "peer")]),
            "trusted-circle"
        );
        assert_eq!(
            route_of(&[("x-lucid-routed-via", "trusted-circle-sharded")]),
            "trusted-circle-sharded"
        );
        assert_eq!(
            route_of(&[("x-lucid-routed-via", "public-pool")]),
            "unknown"
        );
        assert_eq!(
            route_of(&[
                ("x-lucid-routed-via", "local"),
                ("x-lucid-routed-via", "local")
            ]),
            "unknown"
        );
    }

    #[test]
    fn verification_is_allowlisted_and_must_be_earned_by_route_and_receipt() {
        for state in VERIFICATION_STATES {
            assert_eq!(allowlisted(state, &VERIFICATION_STATES), state);
        }
        for hostile in ["Receipt-Verified", "verified", "local ", "", "canary"] {
            assert_eq!(allowlisted(hostile, &VERIFICATION_STATES), "unknown");
        }
        for (route, claim, receipt, expected) in [
            ("local", "local", None, "local"),
            ("local", "receipt-verified", Some(true), "unknown"),
            ("public-pool", "local", Some(true), "unknown"),
            ("public-pool", "canary-qualified", None, "canary-qualified"),
            ("public-pool", "canary-qualified", Some(false), "unknown"),
            ("public-pool", "receipt-verified", None, "unknown"),
            (
                "public-pool",
                "receipt-verified",
                Some(true),
                "receipt-verified",
            ),
            ("public-pool", "spot-checked", Some(true), "spot-checked"),
            ("trusted-circle", "canary-qualified", Some(true), "unknown"),
            ("trusted-circle", "spot-checked", Some(true), "spot-checked"),
            ("trusted-circle", "receipt-verified", Some(false), "unknown"),
            ("trusted-circle-sharded", "local", None, "local"),
            ("trusted-circle-sharded", "local", Some(false), "unknown"),
            (
                "trusted-circle-sharded",
                "spot-checked",
                Some(true),
                "unknown",
            ),
            ("unknown", "receipt-verified", Some(true), "unknown"),
            ("unknown", "local", None, "unknown"),
        ] {
            assert_eq!(
                earned_verification(route, claim, receipt),
                expected,
                "{route} {claim} {receipt:?}"
            );
        }

        let public = StreamRoute {
            routed_via: Some("peer"),
            route: "public-pool",
            public_request: true,
        };
        let terminal = |line: &[u8]| {
            let mut calls = Vec::new();
            apply_frame_with_tools(line, public, &mut |_, _, _| Ok(()), &mut calls)
                .unwrap()
                .unwrap()
                .evidence
        };
        let verified = terminal(
            br#"{"done":true,"x_lucid_verification":"receipt-verified","x_lucid_receipt_verified":"true"}"#,
        );
        assert_eq!(
            (verified.route, verified.verification),
            ("public-pool", "receipt-verified")
        );
        for line in [
            br#"{"done":true,"x_lucid_verification":"local","x_lucid_receipt_verified":"true"}"#
                .as_slice(),
            br#"{"done":true,"x_lucid_verification":"receipt-verified"}"#,
            br#"{"done":true,"x_lucid_verification":"Receipt-Verified","x_lucid_receipt_verified":"true"}"#,
            br#"{"done":true,"x_lucid_trust_label":"local"}"#,
        ] {
            assert_eq!(terminal(line).verification, "unknown");
        }
        // A duplicated terminal field is malformed, not a second opinion.
        let mut calls = Vec::new();
        assert_eq!(
            apply_frame_with_tools(
                br#"{"done":true,"x_lucid_verification":"local","x_lucid_verification":"local"}"#,
                public,
                &mut |_, _, _| Ok(()),
                &mut calls,
            )
            .unwrap_err(),
            INVALID_STREAM
        );
        // Legacy local evidence still maps to Local / local.
        let mut ignore = |_: &str, _, _: Option<&str>| Ok(());
        let local = apply_frame(
            br#"{"done":true,"x_lucid_trust_label":"local"}"#,
            Some("local"),
            &mut ignore,
        )
        .unwrap()
        .unwrap();
        assert_eq!((local.route, local.verification), ("local", "local"));
    }

    #[test]
    fn tool_calls_are_refused_on_public_and_unverified_turns() {
        let frame = br#"{"done":false,"message":{"role":"assistant","content":"","tool_calls":[{"id":"c1","function":{"name":"local_files","arguments":{"path":"/"}}}]}}"#;
        let run = |stream: StreamRoute| {
            let mut calls = Vec::new();
            let result = apply_frame_with_tools(frame, stream, &mut |_, _, _| Ok(()), &mut calls)
                .map(|_| ());
            (result, calls.len())
        };
        for stream in [
            StreamRoute {
                routed_via: Some("peer"),
                route: "public-pool",
                public_request: false,
            },
            StreamRoute {
                routed_via: None,
                route: "unknown",
                public_request: false,
            },
            StreamRoute {
                routed_via: Some("local"),
                route: "local",
                public_request: true,
            },
            StreamRoute {
                routed_via: Some("peer"),
                route: "trusted-circle",
                public_request: true,
            },
        ] {
            assert_eq!(run(stream), (Err(PUBLIC_TOOL_REFUSED), 0), "{stream:?}");
        }
        for routed_via in ["local", "peer", "trusted-circle-sharded"] {
            assert_eq!(run(legacy_stream(Some(routed_via))), (Ok(()), 1));
        }
        // An empty tool-call list asks for nothing.
        let mut calls = Vec::new();
        assert!(apply_frame_with_tools(
            br#"{"done":false,"message":{"role":"assistant","content":"hi","tool_calls":[]}}"#,
            StreamRoute {
                routed_via: Some("peer"),
                route: "public-pool",
                public_request: true,
            },
            &mut |_, _, _| Ok(()),
            &mut calls,
        )
        .is_ok());
    }

    fn message(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: content.to_string(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    fn tool_call(name: &str) -> ChatToolCall {
        ChatToolCall {
            id: "call_1".to_string(),
            function: ChatToolFunction {
                index: None,
                name: name.to_string(),
                arguments: serde_json::json!({ "path": "/Users" }),
            },
        }
    }

    fn history_with_tools() -> Vec<ChatMessage> {
        vec![
            message("user", "list my files"),
            ChatMessage {
                tool_calls: Some(vec![tool_call("local_files")]),
                ..message("assistant", "")
            },
            ChatMessage {
                tool_call_id: Some("call_1".to_string()),
                ..message("tool", "secret.txt")
            },
            ChatMessage {
                tool_calls: Some(vec![tool_call("calculate")]),
                ..message("assistant", "You have one file.")
            },
            message("user", "thanks"),
        ]
    }

    #[test]
    fn public_requests_carry_no_tool_history() {
        let stripped = strip_tool_history(history_with_tools());
        assert_eq!(
            stripped
                .iter()
                .map(|m| (m.role.as_str(), m.content.as_str()))
                .collect::<Vec<_>>(),
            [
                ("user", "list my files"),
                ("assistant", "You have one file."),
                ("user", "thanks"),
            ]
        );
        let wire = serde_json::to_string(&stripped).unwrap();
        assert!(!wire.contains("tool_calls"));
        assert!(!wire.contains("tool_call_id"));
        assert!(!wire.contains("secret.txt"));
    }

    /// The last gate: whatever the model list says by now, lucidd must never
    /// serve a turn the panel built as private from the Public Pool.
    #[tokio::test]
    async fn only_public_turns_may_reach_the_public_pool() {
        for (local_only, public_request, expected) in [
            (false, false, "x-lucid-no-public-fallback"),
            (true, false, "x-lucid-local-only"),
            (false, true, "x-lucid-public-only"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;

                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                String::from_utf8_lossy(&request).to_ascii_lowercase()
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let sent = stream_chat_with_tools(
                &client,
                port,
                "model".into(),
                history_with_tools(),
                local_only,
                None,
                public_request,
                DEFAULT_CHAT_OUTPUT_TOKENS,
                |_, _, _| Ok(()),
            );
            let (_, request) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(sent, server) })
                    .await
                    .expect("header test timed out");
            let request = request.unwrap();
            let scopes: Vec<_> = request
                .lines()
                .filter_map(|line| line.strip_suffix(": true"))
                .filter(|name| name.starts_with("x-lucid-"))
                .collect();
            assert_eq!(scopes, [expected]);
        }
    }

    #[tokio::test]
    async fn public_pool_stream_sends_no_tools_and_reports_route_and_verification() {
        use tokio::io::AsyncWriteExt;

        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut socket, body) = reply_with_body(
                    listener,
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nX-Lucid-Routed-Via: peer\r\nX-Lucid-Route: public-pool\r\nX-Lucid-Verification: canary-qualified\r\n\r\n",
                    false,
                )
                .await;
                write_chunk(
                    &mut socket,
                    b"{\"done\":false,\"message\":{\"role\":\"assistant\",\"content\":\"hi\"}}\n",
                )
                .await;
                write_chunk(
                    &mut socket,
                    b"{\"done\":true,\"done_reason\":\"stop\",\"x_lucid_verification\":\"receipt-verified\",\"x_lucid_receipt_verified\":\"true\"}\n",
                )
                .await;
                socket.write_all(b"0\r\n\r\n").await.unwrap();
                body
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut initial = None;
            let outcome = stream_chat_with_tools(
                &client,
                port,
                "public-model".into(),
                history_with_tools(),
                false,
                Some(vec![serde_json::json!({"type": "function"})]),
                true,
                DEFAULT_CHAT_OUTPUT_TOKENS,
                |_, evidence, _| {
                    if evidence.is_some() {
                        initial = evidence;
                    }
                    Ok(())
                },
            )
            .await
            .unwrap();

            let initial = initial.unwrap();
            assert_eq!(
                (initial.route, initial.verification),
                ("public-pool", "canary-qualified")
            );
            assert_eq!(
                (outcome.evidence.route, outcome.evidence.verification),
                ("public-pool", "receipt-verified")
            );
            assert!(outcome.tool_calls.is_empty());
            let body = server.await.unwrap();
            assert!(body.get("tools").is_none());
            let wire = body["messages"].to_string();
            assert!(!wire.contains("tool_calls"));
            assert!(!wire.contains("secret.txt"));
            assert!(body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|message| message["role"] != "tool"));
        })
        .await
        .expect("public pool streaming test timed out");
    }
}
