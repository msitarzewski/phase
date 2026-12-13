// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP 2026-07-28 multi round-trip requests. Only the form description and
//! a single-use handle cross IPC. The original call, destination, roots and
//! opaque server state stay in Rust.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{State, WebviewWindow};
use url::Url;
use uuid::Uuid;

use super::{
    format_mcp_tool_result, is_browser_navigation_or_script_tool, is_http_mcp_approved,
    is_modern_mcp_version, is_stdio_mcp_approved, load_tools_state, mcp_http_exec_fingerprint,
    mcp_jsonrpc_exchange_bound, mcp_oauth, mcp_stdio_exec_fingerprint, permitted_tool_route,
    tor_proxy_addr, truncate_output, truncate_output_for_context, validate_approved_folder,
    validate_browser_tool_urls, McpServerConfig, McpTransport, ToolExecutionResult, ToolsHubState,
    MCP_CALL_TIMEOUT,
};
use crate::mcp_extensions::{clean_label, sanitize_context_text};
use crate::{require_main_window, AppController};

const MAX_ROUNDS: u8 = 3;
const MAX_PENDING: usize = 32;
const TTL: Duration = Duration::from_secs(5 * 60);
const MAX_STATE_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 16;
const MAX_REQUESTS: usize = 16;
const MAX_OPTIONS: usize = 64;
const MAX_TEXT: usize = 8192;
const MAX_TITLE_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 1000;
const JS_MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub(super) fn is_submission(params: &Value) -> bool {
    params.get("inputResponses").is_some() || params.get("requestState").is_some()
}

/// Ordinary transport retries can reconnect or negotiate an older protocol.
/// Never forward a submitted answer twice or downgrade it to a legacy RPC.
pub(super) fn check_submission(params: &Value, version: &str, attempt: usize) -> Result<()> {
    if is_submission(params) {
        ensure!(
            attempt == 0 && is_modern_mcp_version(version),
            "Cannot replay MCP input or send it to a legacy server."
        );
    }
    Ok(())
}

/// Server-assigned keys eventually become JS object keys in the form editor.
fn safe_key(key: &str) -> bool {
    !key.trim().is_empty()
        && key.len() <= 256
        && !key.chars().any(char::is_control)
        && sanitize_context_text(key) == key
        && !matches!(key, "__proto__" | "prototype" | "constructor")
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
}

impl FieldType {
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::String => value.as_str().is_some_and(|s| {
                s.encode_utf16().count() <= MAX_TEXT
                    && !s.chars().any(char::is_control)
                    && sanitize_context_text(s) == s
            }),
            Self::Number => value.as_f64().is_some_and(f64::is_finite),
            Self::Integer => value
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && n.abs() <= JS_MAX_SAFE_INTEGER),
            Self::Boolean => value.is_boolean(),
        }
    }
}

// An omitted keyword is optional. An explicit null must never silently remove
// a constraint (in particular an enum) or become a default.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn clean_optional_label(value: &mut Option<String>, limit: usize) {
    *value = value
        .as_deref()
        .map(|s| clean_label(s, limit))
        .filter(|s| !s.is_empty());
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Field {
    #[serde(rename = "type")]
    kind: FieldType,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    title: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    description: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    default: Option<Value>,
    #[serde(
        rename = "enum",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    choices: Option<Vec<Value>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    enum_names: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    min_length: Option<usize>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    max_length: Option<usize>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    minimum: Option<f64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    maximum: Option<f64>,
    // Leave format and ECMA-262 pattern checks to the server. In particular,
    // never evaluate a server-provided regular expression in the WebView.
    #[serde(default, deserialize_with = "present", skip_serializing)]
    pattern: Option<String>,
    #[serde(default, deserialize_with = "present", skip_serializing)]
    format: Option<String>,
}

fn same_scalar(a: &Value, b: &Value) -> bool {
    // JSON 1.0 is the same choice as 1 after a trip through the WebView.
    // Never collapse distinct large integers through a lossy f64 conversion.
    a == b
        || a.as_f64()
            .is_some_and(|n| n.abs() <= JS_MAX_SAFE_INTEGER && Some(n) == b.as_f64())
}

impl Field {
    fn accepts(&self, value: &Value) -> bool {
        self.kind.accepts(value)
            && value.as_str().is_none_or(|text| {
                // JSON Schema counts Unicode code points, not UTF-16 units.
                let len = text.chars().count();
                self.min_length.is_none_or(|min| len >= min)
                    && self.max_length.is_none_or(|max| len <= max)
            })
            && value.as_f64().is_none_or(|n| {
                self.minimum.is_none_or(|min| n >= min) && self.maximum.is_none_or(|max| n <= max)
            })
            && self
                .choices
                .as_ref()
                .is_none_or(|items| items.iter().any(|item| same_scalar(item, value)))
    }

    fn validate(&mut self) -> Result<()> {
        clean_optional_label(&mut self.title, MAX_TITLE_CHARS);
        clean_optional_label(&mut self.description, MAX_DESCRIPTION_CHARS);
        ensure!(
            self.pattern.as_ref().is_none_or(|v| v.len() <= MAX_TEXT)
                && self.format.as_ref().is_none_or(|v| v.len() <= MAX_TEXT),
            "MCP schema annotation is too long."
        );
        if let Some(names) = &mut self.enum_names {
            ensure!(
                self.choices
                    .as_ref()
                    .is_some_and(|items| items.len() == names.len() && items.len() <= MAX_OPTIONS),
                "Invalid MCP enum labels."
            );
            for name in names {
                *name = clean_label(name, MAX_TITLE_CHARS);
            }
        }
        if let Some(choices) = &self.choices {
            ensure!(
                (1..=MAX_OPTIONS).contains(&choices.len()),
                "Invalid MCP enum size."
            );
            for (i, value) in choices.iter().enumerate() {
                ensure!(
                    self.kind.accepts(value)
                        && !value.as_str().is_some_and(|s| s.trim().is_empty())
                        && !choices[..i].iter().any(|v| same_scalar(v, value)),
                    "Invalid or duplicate MCP enum option."
                );
            }
        }
        ensure!(
            self.default.as_ref().is_none_or(|v| self.accepts(v)),
            "Invalid MCP form default."
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FormSchema {
    #[serde(rename = "type")]
    kind: String,
    properties: BTreeMap<String, Field>,
    #[serde(default)]
    required: Vec<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    title: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    description: Option<String>,
}

impl FormSchema {
    fn parse(value: &Value) -> Result<Self> {
        // Serde also accepts positional arrays for structs. MCP schemas and
        // their field definitions must be JSON objects.
        ensure!(
            value["properties"].as_object().is_some_and(
                |fields| fields.len() <= MAX_FIELDS && fields.values().all(Value::is_object)
            ),
            "MCP form requires an object with at most 16 primitive fields."
        );
        let mut schema: Self = Self::deserialize(value)
            .context("Unsupported MCP form schema. Only flat primitive fields are supported.")?;
        ensure!(schema.kind == "object", "MCP form must be an object.");
        clean_optional_label(&mut schema.title, MAX_TITLE_CHARS);
        clean_optional_label(&mut schema.description, MAX_DESCRIPTION_CHARS);
        let mut required = HashSet::new();
        for key in &schema.required {
            ensure!(
                schema.properties.contains_key(key) && required.insert(key),
                "Invalid MCP required field."
            );
        }
        for (key, field) in &mut schema.properties {
            ensure!(safe_key(key), "Invalid MCP form field name.");
            field.validate()?;
        }
        Ok(schema)
    }

    fn validate_content(&self, content: &Value) -> Result<()> {
        let values = content.as_object().context("Expected MCP form values.")?;
        for key in &self.required {
            let value = values
                .get(key)
                .context("Missing required MCP form field.")?;
            ensure!(
                !value.as_str().is_some_and(|s| s.trim().is_empty()),
                "Missing required MCP form value."
            );
        }
        for (key, value) in values {
            let field = self
                .properties
                .get(key)
                .context("Unexpected MCP form field.")?;
            ensure!(
                field.accepts(value),
                "MCP form value does not match its schema."
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
struct Form {
    id: String,
    message: String,
    #[serde(rename = "requestedSchema")]
    schema: FormSchema,
}

impl Form {
    fn parse(id: &str, params: &Value) -> Result<Self> {
        ensure!(
            params.get("mode").is_none_or(|mode| mode == "form"),
            "Only form-mode MCP elicitation is supported."
        );
        let message = params["message"]
            .as_str()
            .context("Missing MCP form message.")?;
        ensure!(message.len() <= MAX_TEXT, "Invalid MCP form message.");
        let message = clean_label(message, MAX_TEXT);
        ensure!(!message.is_empty(), "Invalid MCP form message.");
        Ok(Self {
            id: id.to_owned(),
            message,
            schema: FormSchema::parse(&params["requestedSchema"])?,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct McpInputRequired {
    continuation_id: String,
    round_trip_count: u8,
    forms: Vec<Form>,
    requests_roots: bool,
}

struct InputRequests {
    forms: Vec<Form>,
    roots: Vec<String>,
    request_state: Option<String>,
}

impl InputRequests {
    fn parse(result: &Value) -> Result<Self> {
        let request_state = result
            .get("requestState")
            .map(|state| {
                let text = state
                    .as_str()
                    .context("MCP requestState must be a string.")?;
                ensure!(
                    text.len() <= MAX_STATE_BYTES,
                    "MCP requestState exceeds 64 KiB."
                );
                Ok::<_, anyhow::Error>(text.to_owned())
            })
            .transpose()?;
        let mut inputs = Self {
            forms: Vec::new(),
            roots: Vec::new(),
            request_state,
        };
        // A state-only continuation is legal. It still costs one round.
        let Some(requests) = result.get("inputRequests") else {
            ensure!(
                inputs.request_state.is_some(),
                "Missing MCP inputRequests and requestState."
            );
            return Ok(inputs);
        };
        let requests = requests
            .as_object()
            .context("MCP inputRequests must be a map.")?;
        ensure!(
            requests.len() <= MAX_REQUESTS
                && (!requests.is_empty() || inputs.request_state.is_some()),
            "Invalid MCP input request count."
        );
        let mut fields = 0;
        for (id, request) in requests {
            ensure!(safe_key(id), "Invalid MCP input request ID.");
            match request["method"].as_str() {
                Some("roots/list") => inputs.roots.push(id.clone()),
                Some("elicitation/create") => {
                    let form = Form::parse(id, &request["params"])?;
                    fields += form.schema.properties.len();
                    ensure!(fields <= MAX_FIELDS, "MCP input request exceeds 16 fields.");
                    inputs.forms.push(form);
                }
                _ => {
                    bail!("Unsupported MCP input request method. Expected elicitation/create or roots/list.")
                }
            }
        }
        Ok(inputs)
    }
}

struct BoundCall {
    server_id: String,
    fingerprint: String,
    // A fresh sign-in changes this binding even at the same approved URL.
    // A token refresh within that login leaves it unchanged.
    login_generation: Option<String>,
    raw_tool_name: String,
    original_arguments: Value,
    route: &'static str,
    round_trip_count: u8,
}

struct PendingMrtrContinuation {
    call: BoundCall,
    input_requests: InputRequests,
    issued: Instant,
}

#[derive(Default)]
pub(crate) struct PendingMrtrStore {
    entries: Mutex<HashMap<String, PendingMrtrContinuation>>,
}

impl PendingMrtrStore {
    pub(crate) fn clear_server(&self, server_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, item| item.call.server_id != server_id);
    }

    fn park(&self, mut call: BoundCall, result: &Value, now: Instant) -> Result<McpInputRequired> {
        ensure!(
            call.round_trip_count < MAX_ROUNDS,
            "MCP tool exceeded 3 input rounds."
        );
        call.round_trip_count += 1;
        let input_requests = InputRequests::parse(result)?;
        let payload = McpInputRequired {
            continuation_id: Uuid::new_v4().to_string(),
            round_trip_count: call.round_trip_count,
            forms: input_requests.forms.clone(),
            requests_roots: !input_requests.roots.is_empty(),
        };
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.retain(|_, item| now.saturating_duration_since(item.issued) < TTL);
        ensure!(
            entries.len() < MAX_PENDING,
            "Too many pending MCP input requests."
        );
        entries.insert(
            payload.continuation_id.clone(),
            PendingMrtrContinuation {
                call,
                input_requests,
                issued: now,
            },
        );
        Ok(payload)
    }

    // Remove under the lock, before validation or I/O. Even a malformed
    // response burns its handle, and concurrent attempts cannot both run.
    fn take(&self, id: &str, now: Instant) -> Result<PendingMrtrContinuation> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
            .filter(|item| now.saturating_duration_since(item.issued) < TTL)
            .context("MCP input request is unknown, expired, or already used.")
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum FormAnswer {
    Accept { content: Value },
    Decline {},
    Cancel {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Responses {
    forms: BTreeMap<String, FormAnswer>,
    share_roots: bool,
}

impl InputRequests {
    fn validate_responses(&self, responses: Value) -> Result<Responses> {
        ensure!(responses.is_object(), "Expected MCP input response object.");
        let answers: Responses =
            serde_json::from_value(responses).context("Invalid MCP input responses.")?;
        ensure!(
            answers.forms.len() == self.forms.len(),
            "Unexpected MCP form responses."
        );
        ensure!(
            !answers.share_roots || !self.roots.is_empty(),
            "Unrequested MCP roots."
        );
        for form in &self.forms {
            match answers
                .forms
                .get(&form.id)
                .context("Missing MCP form response.")?
            {
                FormAnswer::Accept { content } => form.schema.validate_content(content)?,
                _ => ensure!(
                    !answers.share_roots,
                    "Cannot share roots on decline or cancellation."
                ),
            }
        }
        Ok(answers)
    }

    fn retry_params(self, answers: Responses, state: &ToolsHubState, state_dir: &Path) -> Value {
        let mut params = json!({});
        if let Some(state) = self.request_state {
            params["requestState"] = Value::String(state);
        }
        if !self.forms.is_empty() || !self.roots.is_empty() {
            let mut responses = json!(answers.forms);
            if !self.roots.is_empty() {
                let roots = if answers.share_roots {
                    approved_roots(state, state_dir)
                } else {
                    Vec::new()
                };
                for id in self.roots {
                    responses[id] = json!({ "roots": roots });
                }
            }
            params["inputResponses"] = responses;
        }
        params
    }
}

fn approved_roots(state: &ToolsHubState, state_dir: &Path) -> Vec<Value> {
    if !state.builtins.local_files {
        return Vec::new();
    }
    state
        .builtins
        .allowed_folders
        .iter()
        .filter_map(|folder| {
            // The picker persisted canonical paths. Drop missing, protected or
            // redirected entries, including a newly symlinked ancestor.
            let canonical = validate_approved_folder(Path::new(folder), state_dir).ok()?;
            if &canonical != folder {
                return None;
            }
            let uri = Url::from_file_path(folder).ok()?;
            Some(json!({ "uri": uri.as_str() }))
        })
        .collect()
}

fn destination(server: &McpServerConfig) -> String {
    match server.transport {
        McpTransport::Stdio => mcp_stdio_exec_fingerprint(server),
        McpTransport::Http => mcp_http_exec_fingerprint(server),
    }
}

fn login_generation(state_dir: &Path, server: &McpServerConfig) -> Result<Option<String>> {
    match server.transport {
        McpTransport::Stdio => Ok(None),
        McpTransport::Http => mcp_oauth::login_generation(state_dir, server).map(Some),
    }
}

impl BoundCall {
    fn approved_server<'a>(
        &self,
        state: &'a ToolsHubState,
        tor_locked: bool,
    ) -> Result<&'a McpServerConfig> {
        ensure!(
            !tor_locked,
            "External MCP tools are disabled in Tor / TailsOS mode."
        );
        ensure!(
            permitted_tool_route(self.route).is_some(),
            "Unverified MCP tool route."
        );
        let server = state
            .mcp_servers
            .iter()
            .find(|s| s.id == self.server_id && s.enabled)
            .context("MCP server was removed or disabled.")?;
        // Even a newly approved destination must never inherit input, state,
        // or arguments from a different server under the same ID.
        ensure!(
            destination(server) == self.fingerprint
                && is_stdio_mcp_approved(server)
                && is_http_mcp_approved(server),
            "MCP server changed or approval was revoked."
        );
        ensure!(
            server
                .discovered_tools
                .iter()
                .any(|t| t.name == self.raw_tool_name && t.enabled),
            "MCP tool was removed or disabled."
        );
        Ok(server)
    }

    async fn exchange(
        mut self,
        store: &PendingMrtrStore,
        state_dir: &Path,
        server: &McpServerConfig,
        mut params: Value,
    ) -> Result<ToolExecutionResult> {
        let login = login_generation(state_dir, server)?;
        if self.round_trip_count == 0 {
            self.login_generation = login;
        } else {
            ensure!(
                self.login_generation == login,
                "MCP login changed. Start the tool call again."
            );
        }
        params["name"] = Value::String(self.raw_tool_name.clone());
        params["arguments"] = self.original_arguments.clone();
        let exchange = mcp_jsonrpc_exchange_bound(
            server,
            Some(state_dir),
            "tools/call",
            params,
            MCP_CALL_TIMEOUT,
            self.login_generation.as_deref(),
        )
        .await;
        // Transport errors can include raw server text or subprocess stderr,
        // which may echo user answers or opaque state into the model transcript.
        let (result, protocol, _) = if self.round_trip_count > 0 {
            exchange.context("MCP server failed to resume the tool call.")?
        } else {
            exchange?
        };
        let source = format!("MCP · {}", server.name);
        if result["resultType"] == "input_required" {
            ensure!(
                is_modern_mcp_version(&protocol),
                "Legacy MCP server requested unsupported interactive input."
            );
            // Serialize this last check and insertion with server edits and
            // sign-out, so a late response cannot recreate a revoked handle.
            let _guard = super::tools_state_lock().lock().await;
            let state = load_tools_state(state_dir);
            let current = self.approved_server(&state, tor_proxy_addr()?.is_some())?;
            ensure!(
                self.login_generation == login_generation(state_dir, current)?,
                "MCP login changed while awaiting input."
            );
            let pending = store.park(self, &result, Instant::now())?;
            return Ok(ToolExecutionResult {
                input_required: Some(pending),
                ok: false,
                output: String::new(),
                source,
            });
        }
        let (ok, output) = format_mcp_tool_result(&result);
        Ok(ToolExecutionResult {
            input_required: None,
            ok,
            output: truncate_output(&output),
            source,
        })
    }
}

pub(super) async fn call_mcp_server_tool(
    store: &PendingMrtrStore,
    state_dir: &Path,
    server: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
    route: &'static str,
) -> ToolExecutionResult {
    let call = BoundCall {
        server_id: server.id.clone(),
        fingerprint: destination(server),
        login_generation: None,
        raw_tool_name: tool_name.to_owned(),
        original_arguments: if arguments.is_object() {
            arguments.clone()
        } else {
            json!({})
        },
        route,
        round_trip_count: 0,
    };
    call.exchange(store, state_dir, server, json!({}))
        .await
        .unwrap_or_else(|err| ToolExecutionResult {
            input_required: None,
            ok: false,
            output: err.to_string(),
            source: format!("MCP · {}", server.name),
        })
}

async fn resume(
    store: &PendingMrtrStore,
    state_dir: &Path,
    continuation_id: &str,
    responses: Value,
) -> Result<ToolExecutionResult> {
    let PendingMrtrContinuation {
        call,
        input_requests,
        ..
    } = store.take(continuation_id, Instant::now())?;
    let answers = input_requests.validate_responses(responses)?;
    let tor_locked = tor_proxy_addr()?.is_some();
    if !tor_locked && is_browser_navigation_or_script_tool(&call.raw_tool_name) {
        validate_browser_tool_urls(&call.original_arguments).await?;
        for answer in answers.forms.values() {
            if let FormAnswer::Accept { content } = answer {
                validate_browser_tool_urls(content).await?;
            }
        }
    }
    let state = load_tools_state(state_dir);
    let server = call.approved_server(&state, tor_locked)?;
    let params = input_requests.retry_params(answers, &state, state_dir);
    call.exchange(store, state_dir, server, params).await
}

#[tauri::command]
pub(crate) async fn resume_mcp_tool_call(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    continuation_id: String,
    responses: Value,
) -> Result<ToolExecutionResult, String> {
    require_main_window(&window)?;
    let mut result = resume(
        &ctrl.pending_mrtr,
        &ctrl.state_dir,
        &continuation_id,
        responses,
    )
    .await
    .map_err(|err| err.to_string())?;
    result.output =
        truncate_output_for_context(&result.output, ctrl.prefs.lock().await.llama_ctx_size);
    Ok(result)
}

/// Stop and thread changes end locally. Unlike a protocol "cancel" response,
/// this must never issue another tools/call.
#[tauri::command]
pub(crate) fn discard_mcp_tool_call(
    window: WebviewWindow,
    ctrl: State<'_, Arc<AppController>>,
    continuation_id: String,
) -> Result<(), String> {
    require_main_window(&window)?;
    let _ = ctrl.pending_mrtr.take(&continuation_id, Instant::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools_hub::{
        close_mcp_session, save_tools_state,
        tests::{discovered, test_server},
        MCP_PROTOCOL_VERSION_LATEST, MCP_PROTOCOL_VERSION_LEGACY_DEFAULT,
    };
    use std::fs;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn form_request() -> Value {
        json!({
            "resultType": "input_required", "requestState": " opaque\n+/= ",
            "inputRequests": {
                "choice": {"method":"elicitation/create", "params": {
                    "mode":"form", "message":"Choose an option",
                    "requestedSchema": {
                        "type":"object", "required":["color", "flag"],
                        "properties": {
                            "color":{"type":"string", "title":"Color", "description":"Choose one",
                                "enum":["red","blue"], "default":"red"},
                            "flag":{"type":"boolean","default":false},
                            "count":{"type":"integer","default":0},
                            "size":{"type":"number"},
                            "note":{"type":"string"}
                        }
                    }
                }},
                "folders": {"method":"roots/list"}
            }
        })
    }

    fn accept() -> Value {
        json!({"forms":{"choice":{"action":"accept","content":{
            "color":"blue","flag":false,"count":0,"size":1.25
        }}}, "share_roots":true})
    }

    fn http_server(url: &str) -> McpServerConfig {
        let mut server = test_server(&Uuid::new_v4().to_string(), "Colors", McpTransport::Http);
        server.url = url.into();
        server
            .discovered_tools
            .push(discovered("color.choose", true));
        server.approved_http_fingerprint = Some(destination(&server));
        server
    }

    fn bound_call(server: &McpServerConfig) -> BoundCall {
        BoundCall {
            server_id: server.id.clone(),
            fingerprint: destination(server),
            login_generation: None,
            raw_tool_name: "color.choose".into(),
            original_arguments: json!({"line":3}),
            route: "trusted-circle",
            round_trip_count: 0,
        }
    }

    #[test]
    fn input_bounds_and_state_only_rounds() {
        let mut request = form_request();
        let state = "é".repeat(MAX_STATE_BYTES / 2);
        request["requestState"] = json!(state);
        let schema = &mut request["inputRequests"]["choice"]["params"]["requestedSchema"];
        for i in 5..MAX_FIELDS {
            schema["properties"][format!("f{i}")] = json!({"type":"number"});
        }
        let valid = InputRequests::parse(&request).unwrap();
        assert_eq!(valid.request_state.as_deref(), Some(state.as_str()));
        let mut split = request.clone();
        split["inputRequests"]["second"] = form_request()["inputRequests"]["choice"].clone();
        assert!(InputRequests::parse(&split).is_err());
        let mut too_many = request.clone();
        too_many["inputRequests"]["choice"]["params"]["requestedSchema"]["properties"]["extra"] =
            json!({"type":"string"});
        assert!(InputRequests::parse(&too_many).is_err());
        request["requestState"] = json!(format!("{state}x"));
        assert!(InputRequests::parse(&request).is_err());

        let state_only = InputRequests::parse(&json!({"requestState":"x"})).unwrap();
        let empty = state_only
            .validate_responses(json!({"share_roots":false,"forms":{}}))
            .unwrap();
        assert_eq!(
            state_only.retry_params(empty, &ToolsHubState::default(), Path::new(".")),
            json!({"requestState":"x"})
        );
        let mut without_state = form_request();
        without_state
            .as_object_mut()
            .unwrap()
            .remove("requestState");
        assert!(InputRequests::parse(&without_state)
            .unwrap()
            .request_state
            .is_none());
        assert!(InputRequests::parse(&json!({"requestState":"x","inputRequests":{}})).is_ok());
    }

    #[test]
    fn multiple_forms_require_exact_ids_and_independent_typed_answers() {
        let mut request = form_request();
        request["inputRequests"]["second"] = json!({
            "method":"elicitation/create",
            "params":{"message":"Select size","requestedSchema":{
                "type":"object","required":["size"],
                "properties":{"size":{"type":"number","enum":[1.0,2.5]}}
            }}
        });
        let inputs = InputRequests::parse(&request).unwrap();
        let mut answers = accept();
        assert!(inputs.validate_responses(answers.clone()).is_err());
        answers["forms"]["second"] = json!({"action":"accept","content":{"size":1}});
        assert!(inputs.validate_responses(answers.clone()).is_ok());
        answers["forms"]["second"]["content"]["size"] = json!(3);
        assert!(inputs.validate_responses(answers.clone()).is_err());
        answers["forms"].as_object_mut().unwrap().remove("second");
        answers["forms"]["extra"] = json!({"action":"accept","content":{"size":1}});
        assert!(inputs.validate_responses(answers).is_err());
        assert!(!same_scalar(
            &json!(9_007_199_254_740_993_u64),
            &json!(9_007_199_254_740_992_u64)
        ));
    }

    #[test]
    fn optional_schema_keywords_keep_native_bounds_and_clean_presentation() {
        let mut request = form_request();
        let params = &mut request["inputRequests"]["choice"]["params"];
        params["message"] = json!("Pick\u{202e} a\u{e0061} color");
        let schema = &mut params["requestedSchema"];
        schema["title"] = json!("Safe\u{2066} title");
        schema["description"] = json!("例".repeat(MAX_DESCRIPTION_CHARS + 1));
        let fields = &mut schema["properties"];
        fields["color"]["enumNames"] = json!(["R\u{202a}ed", "Blue"]);
        fields["color"]["title"] = json!("é".repeat(MAX_TITLE_CHARS + 1));
        fields["color"]["description"] = json!("Color\u{200b}\tchoice");
        fields["note"] = json!({
            "type":"string","minLength":2,"maxLength":3,"pattern":".*","format":"custom"
        });
        fields["count"] = json!({"type":"integer","minimum":0,"maximum":3});
        fields["size"] = json!({"type":"number","minimum":0.5,"maximum":1.25});
        let inputs = InputRequests::parse(&request).unwrap();
        let form = json!(inputs.forms[0]);
        assert_eq!(form["message"], "Pick a color");
        let schema = &form["requestedSchema"];
        assert_eq!(schema["title"], "Safe title");
        assert_eq!(schema["description"], "例".repeat(MAX_DESCRIPTION_CHARS));
        let color = &schema["properties"]["color"];
        assert_eq!(color["title"], "é".repeat(MAX_TITLE_CHARS));
        assert_eq!(color["description"], "Color choice");
        assert_eq!(color["enumNames"], json!(["Red", "Blue"]));
        assert_eq!(color["enum"], json!(["red", "blue"]));
        assert!(schema["properties"]["note"].get("pattern").is_none());
        let mut answers = accept();
        answers["forms"]["choice"]["content"]["note"] = json!("😀😀😀");
        assert!(inputs.validate_responses(answers).is_ok());
        for (key, value) in [
            ("note", json!("😀")),
            ("note", json!("abcd")),
            ("count", json!(-1)),
            ("count", json!(4)),
            ("size", json!(0.49)),
            ("size", json!(1.26)),
        ] {
            let mut answers = accept();
            answers["forms"]["choice"]["content"][key] = value;
            assert!(inputs.validate_responses(answers).is_err());
        }
    }

    #[test]
    fn form_message_must_be_visible_and_bounded() {
        for message in ["\u{202e}\u{e0061}".to_owned(), "a".repeat(MAX_TEXT + 1)] {
            let mut request = form_request();
            request["inputRequests"]["choice"]["params"]["message"] = json!(message);
            assert!(InputRequests::parse(&request).is_err());
        }
    }

    #[test]
    fn rejects_unknown_methods_malformed_requests_and_unsupported_schemas() {
        for invalid in [
            json!({}),
            json!({"requestState":1}),
            json!({"inputRequests":[]}),
            json!({"inputRequests":{}}),
            json!({"inputRequests":{"a":{"method":"sampling/createMessage"}}}),
            json!({"inputRequests":{"a":{"method":"elicitation/create","params":{"mode":"url"}}}}),
            json!({"inputRequests":{"__proto__":{"method":"roots/list"}}}),
        ] {
            assert!(InputRequests::parse(&invalid).is_err(), "{invalid}");
        }
        let mut mixed = form_request();
        mixed["inputRequests"]["unknown"] = json!({"method":"other"});
        assert!(InputRequests::parse(&mixed)
            .err()
            .unwrap()
            .to_string()
            .contains("Unsupported MCP input request method"));
        for field in [
            json!({"type":"object","properties":{"deep":{"type":"object"}}}),
            json!({"type":"array"}),
            json!({"type":"string","pattern":null}),
            json!({"type":"string","format":false}),
            json!({"type":"string","minLength":-1}),
            json!({"type":"number","maximum":"3"}),
            json!({"type":"string","enum":["a"],"enumNames":["A","B"]}),
            json!({"type":"string","enum":["a\u{202e}"]}),
            json!({"type":"string","$ref":"#"}),
            json!({"type":"integer","default":1.5}),
            json!({"type":"boolean","default":null}),
            json!({"type":"string","enum":null}),
            json!({"type":"string","enum":[]}),
            json!({"type":"string","enum":["ok",false]}),
            json!({"type":"number","enum":[1,1.0]}),
            json!({"type":"string","enum":["a"],"default":"b"}),
            json!({"type":"string","default":"hidden\nvalue"}),
            json!({"type":"string","enum":(0..65).map(|n|n.to_string()).collect::<Vec<_>>()}),
            json!(["integer"]),
        ] {
            assert!(
                FormSchema::parse(&json!({"type":"object","properties":{"f":field}})).is_err(),
                "{field}"
            );
        }
        for invalid in [
            json!({"type":"object","properties":{},"required":["missing"]}),
            json!({"type":"object","properties":{"constructor":{"type":"boolean"}}}),
            json!({"type":"object","properties":{},"$ref":"#"}),
        ] {
            assert!(FormSchema::parse(&invalid).is_err());
        }
    }

    #[test]
    fn validation_rejects_wrong_types_extra_fields_and_forged_responses() {
        let requests = InputRequests::parse(&form_request()).unwrap();
        assert!(requests.validate_responses(accept()).is_ok());
        for (key, bad) in [
            ("color", json!("green")),
            ("color", json!(" ")),
            ("flag", json!("false")),
            ("count", json!(1.5)),
            ("count", json!(9_007_199_254_740_992_u64)),
            ("size", json!("1.25")),
            ("note", json!({"$ref":"x"})),
            ("note", json!("a".repeat(MAX_TEXT + 1))),
            ("extra", json!("injected")),
        ] {
            let mut input = accept();
            input["forms"]["choice"]["content"][key] = bad;
            assert!(requests.validate_responses(input).is_err(), "{key}");
        }
        let mut missing = accept();
        missing["forms"]["choice"]["content"]
            .as_object_mut()
            .unwrap()
            .remove("flag");
        assert!(requests.validate_responses(missing).is_err());
        let mut forged = accept();
        forged["forms"]["folders"] = json!({"roots":[{"uri":"file:///bogus"}]});
        assert!(requests.validate_responses(forged).is_err());
        for answer in [
            json!({"action":"decline","content":{}}),
            json!({"action":"cancel","unexpected":1}),
            json!({"action":"accept"}),
            json!({"action":"execute"}),
        ] {
            assert!(requests
                .validate_responses(json!({"forms":{"choice":answer},"share_roots":false}))
                .is_err());
        }
    }

    #[test]
    fn decline_and_cancel_include_no_draft_values_or_roots() {
        for action in ["decline", "cancel"] {
            let requests = InputRequests::parse(&form_request()).unwrap();
            let mut data = json!({"forms":{"choice":{"action":action}},"share_roots":true});
            assert!(requests.validate_responses(data.clone()).is_err());
            data["share_roots"] = json!(false);
            let answers = requests.validate_responses(data).unwrap();
            let params = requests.retry_params(answers, &ToolsHubState::default(), Path::new("."));
            assert_eq!(
                params["inputResponses"],
                json!({"choice":{"action":action},"folders":{"roots":[]}})
            );
        }
    }

    #[test]
    fn roots_use_only_current_picker_approved_canonical_folders() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let state_dir = base.join("private");
        let ok = base.join("Photos #1");
        let missing = base.join("missing");
        let other = base.join("other");
        for path in [&state_dir, &ok, &other] {
            fs::create_dir(path).unwrap();
        }
        let mut state = ToolsHubState::default();
        state.builtins.local_files = true;
        for path in [&ok, &state_dir, &base, &missing] {
            state
                .builtins
                .allowed_folders
                .push(path.to_str().unwrap().to_owned());
        }
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&other, &alias).unwrap();
            state
                .builtins
                .allowed_folders
                .push(alias.to_str().unwrap().to_owned());
        }
        let request = json!({"inputRequests":{"r":{"method":"roots/list","params":{
            "path":other,"roots":[{"uri":"file:///unapproved"}]
        }}}});
        let requests = InputRequests::parse(&request).unwrap();
        let answers = requests
            .validate_responses(json!({"forms":{},"share_roots":true}))
            .unwrap();
        let params = requests.retry_params(answers, &state, &state_dir);
        let uri = Url::from_file_path(&ok).unwrap();
        assert!(uri.as_str().ends_with("/Photos%20%231"));
        assert_eq!(
            params,
            json!({"inputResponses":{"r":{"roots":[{"uri":uri.as_str()}]}}})
        );
        state.builtins.local_files = false;
        assert!(approved_roots(&state, &state_dir).is_empty());
        state.builtins.local_files = true;
        state.builtins.allowed_folders.remove(0);
        assert!(approved_roots(&state, &state_dir).is_empty());
    }

    #[test]
    fn pending_handles_are_bounded_expire_and_are_single_use() {
        let server = http_server("https://example.com/mcp");
        let store = PendingMrtrStore::default();
        let now = Instant::now();
        let park = |at| store.park(bound_call(&server), &form_request(), at);
        let first = park(now).unwrap();
        assert!(store.take("unknown", now).is_err());
        assert!(store.take(&first.continuation_id, now).is_ok());
        assert!(store.take(&first.continuation_id, now).is_err());
        let old = park(now).unwrap();
        for _ in 1..32 {
            park(now).unwrap();
        }
        assert!(park(now).is_err());
        let later = now + Duration::from_secs(300);
        assert!(store.take(&old.continuation_id, later).is_err());
        park(later).unwrap();
        assert_eq!(store.entries.lock().unwrap().len(), 1);
    }

    #[test]
    fn clearing_a_server_invalidates_only_its_own_continuations() {
        let store = PendingMrtrStore::default();
        let first = http_server("https://first.example/mcp");
        let second = http_server("https://second.example/mcp");
        let now = Instant::now();
        let park = |server| {
            store
                .park(bound_call(server), &form_request(), now)
                .unwrap()
                .continuation_id
        };
        let a = park(&first);
        let b = park(&second);
        let c = park(&first);
        store.clear_server(&first.id);
        assert!(store.take(&a, now).is_err());
        assert!(store.take(&c, now).is_err());
        assert!(store.take(&b, now).is_ok());
    }

    #[tokio::test]
    async fn stale_login_burns_handle_even_when_server_approval_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let server = http_server("https://example.com/mcp");
        let mut call = bound_call(&server);
        call.login_generation = Some("previous-login".into());
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(server);
        save_tools_state(dir.path(), &state).unwrap();
        let store = PendingMrtrStore::default();
        let payload = store.park(call, &form_request(), Instant::now()).unwrap();
        assert!(!json!(payload).to_string().contains("previous-login"));
        let id = &payload.continuation_id;
        let err = resume(&store, dir.path(), id, accept()).await.unwrap_err();
        assert!(err.to_string().contains("login changed"));
        assert!(store.take(id, Instant::now()).is_err());
    }

    #[test]
    fn three_round_limit_and_private_call_binding_survive_rotation() {
        let server = http_server("https://example.com/mcp");
        let store = PendingMrtrStore::default();
        let mut call = bound_call(&server);
        let mut ids = HashSet::new();
        let now = Instant::now();
        for round in 1..=3 {
            let payload = store.park(call, &form_request(), now).unwrap();
            assert!(ids.insert(payload.continuation_id.clone()));
            assert_eq!(payload.round_trip_count, round);
            let public = serde_json::to_string(&payload).unwrap();
            for private in [
                "opaque",
                "requestState",
                "color.choose",
                "trusted-circle",
                "line",
                &server.id,
            ] {
                assert!(!public.contains(private));
            }
            call = store.take(&payload.continuation_id, now).unwrap().call;
            assert_eq!(call.route, "trusted-circle");
            assert_eq!(call.original_arguments, json!({"line":3}));
        }
        assert!(store.park(call, &form_request(), now).is_err());
        assert!(store.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tampering_burns_handle_before_any_dispatch() {
        let server = http_server("https://example.com/mcp");
        let store = PendingMrtrStore::default();
        let id = store
            .park(bound_call(&server), &form_request(), Instant::now())
            .unwrap()
            .continuation_id;
        let dir = tempfile::tempdir().unwrap();
        let mut forged = accept();
        forged["arguments"] = json!({"line":999});
        let err = resume(&store, dir.path(), &id, forged).await.unwrap_err();
        assert!(err.to_string().contains("Invalid MCP input responses"));
        assert!(store.take(&id, Instant::now()).is_err());
    }

    #[test]
    fn retries_recheck_tor_route_tool_and_destination_even_after_reapproval() {
        let server = http_server("https://example.com/mcp");
        let mut call = bound_call(&server);
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(server);
        assert!(call.approved_server(&state, false).is_ok());
        assert!(call.approved_server(&state, true).is_err());
        call.route = "public-pool";
        assert!(call.approved_server(&state, false).is_err());
        call.route = "local";
        state.mcp_servers[0].discovered_tools[0].enabled = false;
        assert!(call.approved_server(&state, false).is_err());
        state.mcp_servers[0].discovered_tools[0].enabled = true;
        state.mcp_servers[0].approved_http_fingerprint = None;
        assert!(call.approved_server(&state, false).is_err());
        state.mcp_servers[0].url = "https://new.example/mcp".into();
        state.mcp_servers[0].approved_http_fingerprint = Some(destination(&state.mcp_servers[0]));
        assert!(call.approved_server(&state, false).is_err());
        state.mcp_servers.clear();
        assert!(call.approved_server(&state, false).is_err());
        let mut stdio = test_server("local", "Local", McpTransport::Stdio);
        stdio
            .discovered_tools
            .push(discovered("color.choose", true));
        stdio.approved_stdio_fingerprint = Some(destination(&stdio));
        let call = bound_call(&stdio);
        state.mcp_servers.push(stdio);
        assert!(call.approved_server(&state, false).is_ok());
        state.mcp_servers[0].enabled = false;
        assert!(call.approved_server(&state, false).is_err());
        state.mcp_servers[0].enabled = true;
        state.mcp_servers[0].approved_stdio_fingerprint = None;
        assert!(call.approved_server(&state, false).is_err());
        assert!(!is_submission(&json!({"arguments":{"requestState":"s"}})));
        for params in [json!({"inputResponses":{}}), json!({"requestState":"s"})] {
            assert!(is_submission(&params));
            assert!(check_submission(&params, MCP_PROTOCOL_VERSION_LATEST, 0).is_ok());
            assert!(check_submission(&params, MCP_PROTOCOL_VERSION_LATEST, 1).is_err());
            assert!(check_submission(&params, MCP_PROTOCOL_VERSION_LEGACY_DEFAULT, 0).is_err());
        }
    }

    /// Read a whole HTTP body even when headers and JSON arrive separately.
    async fn reply(listener: &TcpListener, result: Value) -> Value {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut size = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = Some(raw.trim().parse::<usize>().unwrap());
            }
        }
        let mut buffer = vec![0; size.unwrap()];
        reader.read_exact(&mut buffer).await.unwrap();
        let request: Value = serde_json::from_slice(&buffer).unwrap();
        let body = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        request
    }

    #[tokio::test]
    async fn a_late_input_request_cannot_repark_after_server_removal() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = http_server(&format!("http://{}/mcp", listener.local_addr().unwrap()));
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(server.clone());
        save_tools_state(dir.path(), &state).unwrap();
        let store = PendingMrtrStore::default();
        let respond = async {
            reply(&listener, json!({"supportedVersions":["2026-07-28"]})).await;
            state.mcp_servers.clear();
            save_tools_state(dir.path(), &state).unwrap();
            store.clear_server(&server.id);
            reply(&listener, form_request()).await;
        };
        let args = json!({});
        let call =
            call_mcp_server_tool(&store, dir.path(), &server, "color.choose", &args, "local");
        let (result, _) = tokio::join!(call, respond);
        assert!(result.input_required.is_none());
        assert!(result.output.contains("removed"));
        assert!(store.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn http_tool_call_resumes_with_bound_arguments_and_fresh_state_until_complete() {
        let dir = tempfile::tempdir().unwrap();
        let approved = tempfile::tempdir().unwrap();
        let folder = validate_approved_folder(approved.path(), dir.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = http_server(&format!("http://{}/mcp", listener.local_addr().unwrap()));
        let mut state = ToolsHubState::default();
        state.mcp_servers.push(server.clone());
        state.builtins.local_files = true;
        state.builtins.allowed_folders.push(folder.clone());
        save_tools_state(dir.path(), &state).unwrap();
        let mock = tokio::spawn(async move {
            let discover = reply(&listener, json!({
                "resultType":"complete", "supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}
            })).await;
            assert_eq!(discover["method"], "server/discover");
            let first = reply(&listener, form_request()).await;
            let second = reply(
                &listener,
                json!({
                    "resultType":"input_required","requestState":"second",
                    "inputRequests":{"confirm":{"method":"elicitation/create","params":{
                        "message":"Proceed?","requestedSchema":{"type":"object","properties":{}}
                    }}}
                }),
            )
            .await;
            let last = reply(
                &listener,
                json!({
                    "resultType":"complete","content":[{"type":"text","text":"done"}]
                }),
            )
            .await;
            [first, second, last]
        });

        let store = PendingMrtrStore::default();
        let result = call_mcp_server_tool(
            &store,
            dir.path(),
            &server,
            "color.choose",
            &json!({"line":3}),
            "local",
        )
        .await;
        assert!(result.output.is_empty(), "{}", result.output);
        let first = result.input_required.unwrap();
        assert!(first.requests_roots);
        assert_eq!(first.forms[0].message, "Choose an option");
        let result = resume(&store, dir.path(), &first.continuation_id, accept())
            .await
            .unwrap();
        let second = result.input_required.unwrap();
        assert_ne!(first.continuation_id, second.continuation_id);
        assert_eq!(second.round_trip_count, 2);
        assert!(resume(&store, dir.path(), &first.continuation_id, accept())
            .await
            .is_err());
        let finish =
            json!({"forms":{"confirm":{"action":"accept","content":{}}},"share_roots":false});
        let result = resume(&store, dir.path(), &second.continuation_id, finish.clone())
            .await
            .unwrap();
        assert_eq!(
            json!(result),
            json!({"ok":true,"output":"done","source":"MCP · Colors"})
        );
        close_mcp_session(&server.id).await;

        let requests = mock.await.unwrap();
        let mut ids = HashSet::new();
        for request in &requests {
            assert!(ids.insert(request["id"].as_u64().unwrap()));
            assert_eq!(request["method"], "tools/call");
            let params = &request["params"];
            assert_eq!(params["name"], "color.choose");
            assert_eq!(params["arguments"], json!({"line":3}));
            let capabilities = &params["_meta"]["io.modelcontextprotocol/clientCapabilities"];
            assert_eq!(capabilities["elicitation"], json!({"form":{}}));
            assert!(capabilities["roots"].is_object());
        }
        assert!(requests[0]["params"].get("inputResponses").is_none());
        assert!(requests[0]["params"].get("requestState").is_none());
        let uri = Url::from_file_path(folder).unwrap();
        assert_eq!(
            requests[1]["params"]["inputResponses"],
            json!({
                "choice":accept()["forms"]["choice"],"folders":{"roots":[{"uri":uri.as_str()}]}
            })
        );
        assert_eq!(requests[1]["params"]["requestState"], " opaque\n+/= ");
        assert_eq!(requests[2]["params"]["inputResponses"], finish["forms"]);
        assert_eq!(requests[2]["params"]["requestState"], "second");
    }
}
