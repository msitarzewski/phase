// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared fail-closed bounds for tool-calling inference.
//!
//! One validator is enforced at all three trust boundaries — the HTTP edge
//! (`ollama`), inbound remote relay admission (`router::prepare_inbound_relay`)
//! and the llama.cpp worker — so a request that passes one boundary passes
//! (or fails) the others identically, regardless of how it arrived.
//!
//! Error messages are fixed literals or numeric limits. They never reflect
//! tool names, descriptions, schemas, arguments or tool outputs, so they are
//! safe to log and to return to remote peers (SEC-10).

use std::collections::HashSet;

use phase_protocol::{
    ChatRole, Completion, InferenceJobSpec, OutputChunk, ToolCall, ToolChoice, ToolDefinition,
    OUTPUT_CHUNK_KIND_TOOL_CALL,
};

pub(crate) const MAX_TOOLS_PER_REQUEST: usize = 64;
pub(crate) const MAX_TOOL_NAME_BYTES: usize = 128;
pub(crate) const MAX_TOOL_DESCRIPTION_BYTES: usize = 4 * 1024;
pub(crate) const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
pub(crate) const MAX_TOTAL_TOOLS_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TOOL_SCHEMA_DEPTH: usize = 16;
pub(crate) const MAX_TOOL_CALLS_PER_MESSAGE: usize = 32;
pub(crate) const MAX_TOOL_CALLS_PER_TURN: usize = 32;
pub(crate) const MAX_TOOL_CALL_ID_BYTES: usize = 128;
pub(crate) const MAX_TOOL_CALL_ARGS_BYTES: usize = 32 * 1024;
pub(crate) const MAX_TOTAL_TOOL_CALL_ARGS_BYTES: usize = 128 * 1024;
/// Combined tool-request input (message content + tool declarations +
/// history tool calls + ids + names) for jobs that cross a peer relay. Same
/// 256 KiB envelope as the relay's `MAX_PROMPT_CHARS`, counted in bytes.
pub(crate) const MAX_COMBINED_INPUT_BYTES: usize = 256 * 1024;
/// The same combined bound for this node's own HTTP callers running on its
/// local (or trusted-circle sharded) worker: 1.5 MiB, matching the local
/// HTTP input cap, so coding agents with 128K–256K contexts and tools fit.
/// A job this large that routes to a peer is refused before the relay.
pub(crate) const MAX_LOCAL_COMBINED_INPUT_BYTES: usize = 1536 * 1024;

const TOOL_TYPE_FUNCTION: &str = "function";

/// Backends that execute tool calls (llama-server `--jinja` +
/// `/v1/chat/completions`, with or without a multimodal vision projector).
/// MLX, embedding-only, and echo fail closed.
const TOOL_CAPABLE_BACKEND: &str = "llama.cpp";
const TOOL_BACKEND_REFUSAL_PREFIX: &str = "tool calling is not supported by any eligible backend";

pub(crate) fn backend_supports_tool_calling(backend: &str) -> bool {
    backend == TOOL_CAPABLE_BACKEND || backend == crate::registry::LLAMA_CPP_VISION_BACKEND
}

/// Router refusal reason when tool calling filtered out every candidate.
pub(crate) fn tool_backend_refusal(model_id: &str) -> String {
    format!("{TOOL_BACKEND_REFUSAL_PREFIX} for model '{model_id}'")
}

/// Whether a router refusal means "the model exists, but nothing that serves
/// it can run tools" — a client error (HTTP 400), not unavailability.
pub(crate) fn is_tool_backend_refusal(reason: &str) -> bool {
    reason.starts_with(TOOL_BACKEND_REFUSAL_PREFIX)
}

/// Validate a tool-calling request against the relay bound
/// ([`MAX_COMBINED_INPUT_BYTES`]). Returns the combined input size in bytes.
///
/// Requests for which [`InferenceJobSpec::uses_tools`] is false are not
/// inspected (and report `0`): the existing text-only limits govern them
/// unchanged.
pub(crate) fn validate_tool_request(spec: &InferenceJobSpec) -> Result<usize, String> {
    validate_tool_request_within(spec, MAX_COMBINED_INPUT_BYTES)
}

/// [`validate_tool_request`] with the caller's combined byte bound: the
/// relay bound for peer jobs, [`MAX_LOCAL_COMBINED_INPUT_BYTES`] for local
/// HTTP callers and the local worker.
pub(crate) fn validate_tool_request_within(
    spec: &InferenceJobSpec,
    max_combined_bytes: usize,
) -> Result<usize, String> {
    if !spec.uses_tools() {
        return Ok(0);
    }
    if spec.prompt.is_some() {
        return Err("tool calling requires chat messages, not a raw prompt".to_string());
    }
    if spec.messages.is_empty() {
        return Err("tool calling requires at least one chat message".to_string());
    }

    let add = |total: usize, bytes: usize| add_combined(total, bytes, max_combined_bytes);
    let mut combined = add(0, validate_tool_definitions(&spec.tools)?)?;
    validate_tool_choice(spec.tool_choice.as_ref(), &spec.tools)?;
    if spec.parallel_tool_calls.is_some() && spec.tools.is_empty() {
        return Err("parallel_tool_calls needs at least one declared tool".to_string());
    }

    for message in &spec.messages {
        combined = add(combined, message.content.len())?;
        if !message.tool_calls.is_empty() {
            if message.role != ChatRole::Assistant {
                return Err("only assistant messages may carry tool_calls".to_string());
            }
            combined = add(combined, validate_message_tool_calls(&message.tool_calls)?)?;
        }
        if let Some(id) = &message.tool_call_id {
            if message.role != ChatRole::Tool {
                return Err("only tool messages may carry tool_call_id".to_string());
            }
            validate_tool_call_id(id)?;
            combined = add(combined, id.len())?;
        }
        if let Some(name) = &message.name {
            validate_tool_name(name).map_err(|_| {
                format!("message name must match [A-Za-z0-9_.-]{{1,{MAX_TOOL_NAME_BYTES}}}")
            })?;
            combined = add(combined, name.len())?;
        }
    }
    Ok(combined)
}

/// The tool-use contract a request signed, applied to the calls an executor
/// produced. Enforced by the worker before it signs, by the router before it
/// records a remote success, and by the HTTP edge before it releases calls.
#[derive(Debug, Clone)]
pub(crate) struct ToolCallPolicy {
    declared: HashSet<String>,
    choice: Option<ToolChoice>,
    parallel: bool,
}

impl ToolCallPolicy {
    pub(crate) fn for_spec(spec: &InferenceJobSpec) -> Self {
        Self {
            declared: spec
                .tools
                .iter()
                .map(|tool| tool.function.name.clone())
                .collect(),
            choice: spec.tool_choice.clone(),
            parallel: spec.parallel_tool_calls.unwrap_or(true),
        }
    }

    /// Most calls one turn may carry.
    pub(crate) fn max_calls(&self) -> usize {
        if self.parallel {
            MAX_TOOL_CALLS_PER_TURN
        } else {
            1
        }
    }

    /// Check that a signed terminal and the emitted calls are consistent with
    /// the request:
    ///
    /// - `ToolCalls` needs at least one call, unique non-empty ids, only
    ///   declared function names, the forced function (if any), at most one
    ///   call when parallel calls are off, and is forbidden by
    ///   `tool_choice: "none"`.
    /// - Any other terminal must carry no tool calls.
    /// - A plain `Stop` is not an answer to `"required"` or a forced function.
    pub(crate) fn check_outcome(
        &self,
        completion: &Completion,
        calls: &[ToolCall],
    ) -> Result<(), String> {
        if !matches!(completion, Completion::ToolCalls) {
            if !calls.is_empty() {
                return Err("tool calls are only valid with a tool_calls terminal".to_string());
            }
            if matches!(completion, Completion::Stop)
                && matches!(
                    self.choice,
                    Some(ToolChoice::Required) | Some(ToolChoice::Function { .. })
                )
            {
                return Err("tool_choice requires a tool call but the model stopped".to_string());
            }
            return Ok(());
        }
        if calls.is_empty() {
            return Err("a tool_calls terminal must carry at least one tool call".to_string());
        }
        if matches!(self.choice, Some(ToolChoice::None)) {
            return Err("tool_choice \"none\" forbids tool calls".to_string());
        }
        if calls.len() > self.max_calls() {
            return Err(format!(
                "turn carries more than the {} tool call(s) the request allows",
                self.max_calls()
            ));
        }
        let mut ids = HashSet::with_capacity(calls.len());
        for call in calls {
            validate_tool_call(call)?;
            if call.id.is_empty() {
                return Err("emitted tool calls must carry an id".to_string());
            }
            if !ids.insert(call.id.as_str()) {
                return Err("tool call ids must be unique within a turn".to_string());
            }
            if !self.declared.contains(&call.function.name) {
                return Err("tool call names a function the request did not declare".to_string());
            }
            if let Some(ToolChoice::Function { name }) = &self.choice {
                if call.function.name != *name {
                    return Err("tool call does not match the forced function".to_string());
                }
            }
        }
        Ok(())
    }
}

/// Collects the `"tool_call"` chunks of one output stream in order, with the
/// per-turn count and aggregate-argument bounds, and rejects text after a
/// call (workers emit calls last).
#[derive(Debug, Default)]
pub(crate) struct ToolCallCollector {
    calls: Vec<ToolCall>,
    argument_bytes: usize,
}

impl ToolCallCollector {
    /// Observe one committed chunk. Returns the decoded call for
    /// `"tool_call"` chunks and `None` for anything else.
    pub(crate) fn observe(&mut self, chunk: &OutputChunk) -> Result<Option<&ToolCall>, String> {
        if chunk.kind != OUTPUT_CHUNK_KIND_TOOL_CALL {
            if !self.calls.is_empty() {
                return Err("worker emitted output after a tool call".to_string());
            }
            return Ok(None);
        }
        if self.calls.len() >= MAX_TOOL_CALLS_PER_TURN {
            return Err("worker emitted too many tool calls".to_string());
        }
        let call: ToolCall = serde_json::from_slice(&chunk.data)
            .map_err(|_| "worker emitted a malformed tool call chunk".to_string())?;
        validate_tool_call(&call).map_err(|_| "worker emitted an invalid tool call".to_string())?;
        if call.id.is_empty() {
            return Err("worker emitted a tool call without an id".to_string());
        }
        self.argument_bytes = self
            .argument_bytes
            .saturating_add(call.function.arguments_json.len());
        if self.argument_bytes > MAX_TOTAL_TOOL_CALL_ARGS_BYTES {
            return Err(format!(
                "worker tool call arguments exceed {MAX_TOTAL_TOOL_CALL_ARGS_BYTES} bytes per turn"
            ));
        }
        self.calls.push(call);
        Ok(self.calls.last())
    }

    pub(crate) fn calls(&self) -> &[ToolCall] {
        &self.calls
    }
}

/// Validate one completed tool call a worker is about to emit (or an edge
/// is about to accept). `arguments_json` must already be normalized: empty
/// arguments are represented as `{}`.
pub(crate) fn validate_tool_call(call: &ToolCall) -> Result<(), String> {
    if call.r#type != TOOL_TYPE_FUNCTION {
        return Err("tool call type must be \"function\"".to_string());
    }
    validate_tool_call_id(&call.id)?;
    validate_tool_name(&call.function.name)?;
    validate_tool_call_arguments(&call.function.arguments_json)
}

/// `[A-Za-z0-9_.-]{1,128}` — strict ASCII so names are safe in logs,
/// templates and every client's function registry.
pub(crate) fn validate_tool_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "tool name must match [A-Za-z0-9_.-]{{1,{MAX_TOOL_NAME_BYTES}}}"
        ))
    }
}

/// Tool-call ids are opaque, but must be printable ASCII without spaces and
/// at most 128 bytes. Empty ids are allowed in history (Ollama clients often
/// omit them); workers always emit a non-empty id.
pub(crate) fn validate_tool_call_id(id: &str) -> Result<(), String> {
    if id.len() > MAX_TOOL_CALL_ID_BYTES || !id.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "tool call id must be at most {MAX_TOOL_CALL_ID_BYTES} printable ASCII bytes"
        ));
    }
    Ok(())
}

/// Arguments must be a JSON object of at most 32 KiB.
pub(crate) fn validate_tool_call_arguments(arguments_json: &str) -> Result<(), String> {
    if arguments_json.len() > MAX_TOOL_CALL_ARGS_BYTES {
        return Err(format!(
            "tool call arguments exceed {MAX_TOOL_CALL_ARGS_BYTES} bytes"
        ));
    }
    match serde_json::from_str::<serde_json::Value>(arguments_json) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        Ok(_) => Err("tool call arguments must be a JSON object".to_string()),
        Err(_) => Err("tool call arguments are not valid JSON".to_string()),
    }
}

fn validate_tool_definitions(tools: &[ToolDefinition]) -> Result<usize, String> {
    if tools.len() > MAX_TOOLS_PER_REQUEST {
        return Err(format!(
            "tool count exceeds {MAX_TOOLS_PER_REQUEST} per request"
        ));
    }
    let mut total = 0usize;
    let mut names = std::collections::HashSet::with_capacity(tools.len());
    for tool in tools {
        if tool.r#type != TOOL_TYPE_FUNCTION {
            return Err("tool type must be \"function\"".to_string());
        }
        let function = &tool.function;
        validate_tool_name(&function.name)?;
        if !names.insert(function.name.as_str()) {
            return Err("tool names must be unique within a request".to_string());
        }
        let description_bytes = function.description.as_ref().map_or(0, String::len);
        if description_bytes > MAX_TOOL_DESCRIPTION_BYTES {
            return Err(format!(
                "tool description exceeds {MAX_TOOL_DESCRIPTION_BYTES} bytes"
            ));
        }
        let schema_bytes = match &function.parameters_json {
            Some(schema) => {
                validate_tool_schema(schema)?;
                schema.len()
            }
            None => 0,
        };
        total = [
            tool.r#type.len(),
            function.name.len(),
            description_bytes,
            schema_bytes,
        ]
        .into_iter()
        .try_fold(total, add_bytes)?;
        if total > MAX_TOTAL_TOOLS_BYTES {
            return Err(format!(
                "tool declarations exceed {MAX_TOTAL_TOOLS_BYTES} bytes in total"
            ));
        }
    }
    Ok(total)
}

fn validate_tool_schema(schema: &str) -> Result<(), String> {
    if schema.len() > MAX_TOOL_SCHEMA_BYTES {
        return Err(format!(
            "tool parameter schema exceeds {MAX_TOOL_SCHEMA_BYTES} bytes"
        ));
    }
    let value: serde_json::Value = serde_json::from_str(schema)
        .map_err(|_| "tool parameter schema is not valid JSON".to_string())?;
    if !value.is_object() {
        return Err("tool parameter schema must be a JSON object".to_string());
    }
    if json_depth(&value) > MAX_TOOL_SCHEMA_DEPTH {
        return Err(format!(
            "tool parameter schema nests deeper than {MAX_TOOL_SCHEMA_DEPTH} levels"
        ));
    }
    Ok(())
}

fn validate_tool_choice(
    choice: Option<&ToolChoice>,
    tools: &[ToolDefinition],
) -> Result<(), String> {
    match choice {
        Some(ToolChoice::Required) if tools.is_empty() => {
            Err("tool_choice \"required\" needs at least one declared tool".to_string())
        }
        Some(ToolChoice::Function { name }) => {
            validate_tool_name(name)?;
            if tools.iter().any(|tool| tool.function.name == *name) {
                Ok(())
            } else {
                Err("tool_choice names a function that is not declared in tools".to_string())
            }
        }
        _ => Ok(()),
    }
}

fn validate_message_tool_calls(calls: &[ToolCall]) -> Result<usize, String> {
    if calls.len() > MAX_TOOL_CALLS_PER_MESSAGE {
        return Err(format!(
            "message tool_calls exceed {MAX_TOOL_CALLS_PER_MESSAGE} per message"
        ));
    }
    let mut args_total = 0usize;
    let mut total = 0usize;
    for call in calls {
        validate_tool_call(call)?;
        args_total = add_bytes(args_total, call.function.arguments_json.len())?;
        if args_total > MAX_TOTAL_TOOL_CALL_ARGS_BYTES {
            return Err(format!(
                "message tool call arguments exceed {MAX_TOTAL_TOOL_CALL_ARGS_BYTES} bytes in total"
            ));
        }
        total = [
            call.id.len(),
            call.r#type.len(),
            call.function.name.len(),
            call.function.arguments_json.len(),
        ]
        .into_iter()
        .try_fold(total, add_bytes)?;
    }
    Ok(total)
}

fn add_bytes(total: usize, bytes: usize) -> Result<usize, String> {
    total
        .checked_add(bytes)
        .ok_or_else(|| "tool request size overflowed".to_string())
}

/// Add to the combined request size, enforcing the caller's bound.
fn add_combined(total: usize, bytes: usize, max_combined_bytes: usize) -> Result<usize, String> {
    let total = add_bytes(total, bytes)?;
    if total > max_combined_bytes {
        return Err(format!(
            "tool request input exceeds {max_combined_bytes} bytes"
        ));
    }
    Ok(total)
}

/// Nesting depth of a JSON value: scalars are 0, `{}` / `[]` are 1.
/// `serde_json` already caps parse recursion at 128, so recursion is bounded.
fn json_depth(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        serde_json::Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Test doubles shared by the router and HTTP tool-calling tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_stream::stream;
    use bytes::Bytes;
    use phase_identity::NodeIdentity;
    use phase_protocol::{
        CommitmentAccumulator, Completion, JobEvent, JobHandle, JobId, JobMetrics, JobResult,
        JobSpec, JobSpecKind, JobStream, OutputChunk, SignedManifest, ToolCall, ToolFunctionCall,
        Worker, WorkerError, OUTPUT_CHUNK_KIND_TOOL_CALL,
    };
    use phase_receipt::ReceiptBuilder;

    /// How [`ScriptedToolWorker`] delivers its receipt.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ScriptedReceipt {
        /// Signed by the worker identity over exactly the streamed result.
        Honest,
        /// No receipt is delivered.
        Missing,
        /// Signed over the streamed result, but by an unrelated key.
        ForeignSigner,
        /// Signed by the worker identity over a result whose commitment does
        /// not match the streamed chunks.
        Tampered,
    }

    /// A worker that streams fixed text tokens, then fixed tool calls, then a
    /// signed terminal — exactly the chunk order `worker_llama` produces.
    #[derive(Clone)]
    pub(crate) struct ScriptedToolWorker {
        pub identity: NodeIdentity,
        pub text: Vec<String>,
        pub calls: Vec<ToolCall>,
        pub completion: Completion,
        pub receipt: ScriptedReceipt,
    }

    impl ScriptedToolWorker {
        pub(crate) fn weather(identity: NodeIdentity) -> Self {
            Self {
                identity,
                text: vec!["Let me ".into(), "check.".into()],
                calls: vec![
                    call("call_a", "get_weather", r#"{"city":"Austin"}"#),
                    call("call_b", "get_time", r#"{"tz":"America/Chicago"}"#),
                ],
                completion: Completion::ToolCalls,
                receipt: ScriptedReceipt::Honest,
            }
        }
    }

    pub(crate) fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: ToolFunctionCall {
                name: name.into(),
                arguments_json: args.into(),
            },
        }
    }

    impl Worker for ScriptedToolWorker {
        fn supported_kinds(&self) -> &[JobSpecKind] {
            &[JobSpecKind::Inference]
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            let manifest_hash = job
                .manifest_hash()
                .map_err(|error| WorkerError::BadManifest(error.to_string()))?;
            let (handle, mut producer) = JobHandle::new(JobId(manifest_hash));
            let script = self.clone();
            let stream: JobStream = Box::pin(stream! {
                let mut acc = CommitmentAccumulator::new();
                let mut seq = 0u64;
                for text in &script.text {
                    let chunk = OutputChunk {
                        kind: "token".into(),
                        data: Bytes::from(text.clone().into_bytes()),
                        seq,
                    };
                    seq += 1;
                    acc.update(&chunk);
                    yield JobEvent::Output(chunk);
                }
                for call in &script.calls {
                    let chunk = OutputChunk {
                        kind: OUTPUT_CHUNK_KIND_TOOL_CALL.into(),
                        data: Bytes::from(serde_json::to_vec(call).unwrap()),
                        seq,
                    };
                    seq += 1;
                    acc.update(&chunk);
                    yield JobEvent::Output(chunk);
                }
                let (output_commitment, output_chunk_count) = acc.finalize();
                let result = JobResult {
                    job_spec_hash: manifest_hash,
                    output_commitment,
                    output_chunk_count,
                    completion: script.completion.clone(),
                    resumption: None,
                    metrics: JobMetrics {
                        prompt_tokens: 7,
                        completion_tokens: script.text.len() as u64,
                        ..JobMetrics::default()
                    },
                };
                let (signed, signer) = match script.receipt {
                    ScriptedReceipt::Honest => (Some(result.clone()), script.identity.clone()),
                    ScriptedReceipt::Missing => (None, script.identity.clone()),
                    ScriptedReceipt::ForeignSigner => (Some(result.clone()), NodeIdentity::generate()),
                    ScriptedReceipt::Tampered => {
                        let mut tampered = result.clone();
                        tampered.output_commitment[0] ^= 0xff;
                        (Some(tampered), script.identity.clone())
                    }
                };
                if let Some(signed) = signed {
                    let receipt = ReceiptBuilder::new(signed, manifest_hash)
                        .sign_with(&signer)
                        .unwrap();
                    producer.deliver_receipt(receipt);
                }
                yield JobEvent::Final { result, error: None };
            });
            Ok((handle, stream))
        }
    }

    /// In-memory DHT for registries that never touch libp2p.
    #[derive(Default)]
    pub(crate) struct MemoryDht {
        store: Mutex<HashMap<Vec<u8>, Vec<Vec<u8>>>>,
    }

    #[async_trait::async_trait]
    impl crate::registry::DhtTransport for MemoryDht {
        async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> anyhow::Result<()> {
            self.store
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .push(value);
            Ok(())
        }

        async fn get_record(&self, key: Vec<u8>) -> anyhow::Result<Vec<Vec<u8>>> {
            Ok(self
                .store
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phase_protocol::{ChatMessage, SamplingParams, ToolFunctionCall, ToolFunctionDefinition};

    fn message(role: ChatRole, content: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: content.to_string(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: ToolFunctionDefinition {
                name: name.into(),
                description: Some("d".into()),
                parameters_json: Some(r#"{"type":"object"}"#.into()),
            },
        }
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: ToolFunctionCall {
                name: name.into(),
                arguments_json: args.into(),
            },
        }
    }

    fn spec(tools: Vec<ToolDefinition>) -> InferenceJobSpec {
        InferenceJobSpec {
            model_cid: "ab".repeat(32),
            messages: vec![message(ChatRole::User, "weather?")],
            prompt: None,
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(64),
            stream: true,
            tools,
            tool_choice: None,
            parallel_tool_calls: None,
        }
    }

    #[test]
    fn non_tool_requests_are_not_inspected() {
        let mut plain = spec(Vec::new());
        plain.messages[0].content = "x".repeat(MAX_COMBINED_INPUT_BYTES * 2);
        assert_eq!(validate_tool_request(&plain), Ok(0));
    }

    #[test]
    fn accepts_a_full_tool_round_trip() {
        let mut request = spec(vec![tool("get_weather"), tool("ns.lookup-v2")]);
        request.tool_choice = Some(ToolChoice::Function {
            name: "get_weather".into(),
        });
        let mut assistant = message(ChatRole::Assistant, "");
        assistant.tool_calls = vec![call("call_1", "get_weather", r#"{"city":"Austin"}"#)];
        let mut result = message(ChatRole::Tool, r#"{"temp_f":71}"#);
        result.tool_call_id = Some("call_1".into());
        result.name = Some("get_weather".into());
        request.messages.extend([assistant, result]);
        let bytes = validate_tool_request(&request).expect("valid tool request");
        assert!(bytes > 0);
    }

    #[test]
    fn rejects_prompt_or_empty_messages() {
        let mut prompt = spec(vec![tool("a")]);
        prompt.prompt = Some("p".into());
        assert!(validate_tool_request(&prompt).is_err());
        let mut empty = spec(vec![tool("a")]);
        empty.messages.clear();
        assert!(validate_tool_request(&empty).is_err());
    }

    #[test]
    fn enforces_declaration_bounds() {
        let too_many = (0..=MAX_TOOLS_PER_REQUEST)
            .map(|i| tool(&format!("t{i}")))
            .collect();
        assert!(validate_tool_request(&spec(too_many)).is_err());

        for bad in [
            "",
            "has space",
            "ünicode",
            &"n".repeat(MAX_TOOL_NAME_BYTES + 1),
        ] {
            assert!(
                validate_tool_request(&spec(vec![tool(bad)])).is_err(),
                "{bad:?}"
            );
        }
        assert!(validate_tool_request(&spec(vec![tool(&"n".repeat(MAX_TOOL_NAME_BYTES))])).is_ok());
        assert!(validate_tool_request(&spec(vec![tool("dup"), tool("dup")])).is_err());

        let mut not_function = tool("a");
        not_function.r#type = "retrieval".into();
        assert!(validate_tool_request(&spec(vec![not_function])).is_err());

        let mut long_description = tool("a");
        long_description.function.description = Some("d".repeat(MAX_TOOL_DESCRIPTION_BYTES + 1));
        assert!(validate_tool_request(&spec(vec![long_description])).is_err());

        let mut big_schema = tool("a");
        big_schema.function.parameters_json = Some(format!(
            r#"{{"description":"{}"}}"#,
            "s".repeat(MAX_TOOL_SCHEMA_BYTES)
        ));
        assert!(validate_tool_request(&spec(vec![big_schema])).is_err());

        for schema in ["not json", "[1,2]", "\"string\""] {
            let mut bad = tool("a");
            bad.function.parameters_json = Some(schema.into());
            assert!(validate_tool_request(&spec(vec![bad])).is_err(), "{schema}");
        }

        let nest = |depth: usize| "{\"a\":".repeat(depth - 1) + "{}" + &"}".repeat(depth - 1);
        let mut deep_ok = tool("a");
        deep_ok.function.parameters_json = Some(nest(MAX_TOOL_SCHEMA_DEPTH));
        assert!(validate_tool_request(&spec(vec![deep_ok])).is_ok());
        let mut too_deep = tool("a");
        too_deep.function.parameters_json = Some(nest(MAX_TOOL_SCHEMA_DEPTH + 1));
        assert!(validate_tool_request(&spec(vec![too_deep])).is_err());

        // 8 tools x ~10 KiB schemas stays per-tool legal but busts the total.
        let wide = (0..8)
            .map(|i| {
                let mut t = tool(&format!("w{i}"));
                t.function.parameters_json =
                    Some(format!(r#"{{"description":"{}"}}"#, "s".repeat(10 * 1024)));
                t
            })
            .collect();
        assert!(validate_tool_request(&spec(wide)).is_err());
    }

    #[test]
    fn enforces_tool_choice_consistency() {
        let mut required_without_tools = spec(Vec::new());
        required_without_tools.tool_choice = Some(ToolChoice::Required);
        assert!(validate_tool_request(&required_without_tools).is_err());

        let mut undeclared = spec(vec![tool("a")]);
        undeclared.tool_choice = Some(ToolChoice::Function { name: "b".into() });
        assert!(validate_tool_request(&undeclared).is_err());

        let mut none = spec(Vec::new());
        none.tool_choice = Some(ToolChoice::None);
        assert!(validate_tool_request(&none).is_ok());
    }

    #[test]
    fn enforces_history_tool_call_bounds() {
        let with_calls = |calls: Vec<ToolCall>| {
            let mut request = spec(vec![tool("a")]);
            let mut assistant = message(ChatRole::Assistant, "");
            assistant.tool_calls = calls;
            request.messages.push(assistant);
            request
        };
        let ok = |i: usize| call(&format!("c{i}"), "a", "{}");
        assert!(validate_tool_request(&with_calls(
            (0..MAX_TOOL_CALLS_PER_MESSAGE).map(ok).collect()
        ))
        .is_ok());
        assert!(validate_tool_request(&with_calls(
            (0..=MAX_TOOL_CALLS_PER_MESSAGE).map(ok).collect()
        ))
        .is_err());

        let big_args = format!(r#"{{"k":"{}"}}"#, "v".repeat(MAX_TOOL_CALL_ARGS_BYTES));
        assert!(validate_tool_request(&with_calls(vec![call("c", "a", &big_args)])).is_err());
        let near_cap = format!(r#"{{"k":"{}"}}"#, "v".repeat(MAX_TOOL_CALL_ARGS_BYTES - 16));
        let five = (0..5)
            .map(|i| call(&format!("c{i}"), "a", &near_cap))
            .collect();
        assert!(validate_tool_request(&with_calls(five)).is_err());

        for args in ["", "[]", "nope", "1"] {
            assert!(validate_tool_request(&with_calls(vec![call("c", "a", args)])).is_err());
        }
        assert!(
            validate_tool_request(&with_calls(vec![call(&"i".repeat(129), "a", "{}")])).is_err()
        );
        assert!(validate_tool_request(&with_calls(vec![call("has space", "a", "{}")])).is_err());

        let mut wrong_type = call("c", "a", "{}");
        wrong_type.r#type = "code".into();
        assert!(validate_tool_request(&with_calls(vec![wrong_type])).is_err());

        let mut user_calls = spec(vec![tool("a")]);
        user_calls.messages[0].tool_calls = vec![call("c", "a", "{}")];
        assert!(validate_tool_request(&user_calls).is_err());

        let mut user_call_id = spec(vec![tool("a")]);
        user_call_id.messages[0].tool_call_id = Some("c".into());
        assert!(validate_tool_request(&user_call_id).is_err());

        let mut bad_name = spec(vec![tool("a")]);
        bad_name.messages[0].name = Some("bad name".into());
        assert!(validate_tool_request(&bad_name).is_err());
    }

    #[test]
    fn enforces_combined_input_cap() {
        let mut request = spec(vec![tool("a")]);
        request.messages[0].content = "x".repeat(MAX_COMBINED_INPUT_BYTES);
        assert!(validate_tool_request(&request).is_err());
        request.messages[0].content = "x".repeat(MAX_COMBINED_INPUT_BYTES - 1024);
        assert!(validate_tool_request(&request).is_ok());
    }

    #[test]
    fn local_callers_get_the_long_context_bound_and_relays_keep_256_kib() {
        let mut request = spec(vec![tool("a")]);
        // A 128K–256K-token coding-agent turn with tools: too big for a
        // relay, fine for the local worker.
        request.messages[0].content = "x".repeat(MAX_COMBINED_INPUT_BYTES * 4);
        assert!(validate_tool_request(&request).is_err());
        assert!(validate_tool_request_within(&request, MAX_LOCAL_COMBINED_INPUT_BYTES).is_ok());
        request.messages[0].content = "x".repeat(MAX_LOCAL_COMBINED_INPUT_BYTES);
        assert_eq!(
            validate_tool_request_within(&request, MAX_LOCAL_COMBINED_INPUT_BYTES),
            Err(format!(
                "tool request input exceeds {MAX_LOCAL_COMBINED_INPUT_BYTES} bytes"
            ))
        );
        // Bytes, not characters: multi-byte text counts at its encoded size.
        request.messages[0].content = "é".repeat(MAX_COMBINED_INPUT_BYTES / 2);
        assert!(validate_tool_request(&request).is_err());
        assert!(validate_tool_request_within(&request, MAX_LOCAL_COMBINED_INPUT_BYTES).is_ok());
    }

    #[test]
    fn parallel_switch_needs_declared_tools() {
        let mut serial = spec(vec![tool("a")]);
        serial.parallel_tool_calls = Some(false);
        assert!(validate_tool_request(&serial).is_ok());
        serial.tools.clear();
        assert!(serial.uses_tools());
        assert!(validate_tool_request(&serial).is_err());
    }

    #[test]
    fn policy_checks_terminals_against_the_signed_contract() {
        let policy = |edit: fn(&mut InferenceJobSpec)| {
            let mut request = spec(vec![tool("a"), tool("b")]);
            edit(&mut request);
            ToolCallPolicy::for_spec(&request)
        };
        let auto = policy(|_| {});
        let a = call("c1", "a", "{}");
        let b = call("c2", "b", "{}");
        assert!(auto
            .check_outcome(&Completion::ToolCalls, &[a.clone(), b.clone()])
            .is_ok());
        assert!(auto.check_outcome(&Completion::ToolCalls, &[]).is_err());
        assert!(auto
            .check_outcome(&Completion::ToolCalls, &[call("c1", "zzz", "{}")])
            .is_err());
        assert!(auto
            .check_outcome(&Completion::ToolCalls, &[a.clone(), call("c1", "b", "{}")])
            .is_err());
        assert!(auto
            .check_outcome(&Completion::ToolCalls, &[call("", "a", "{}")])
            .is_err());
        for terminal in [
            Completion::Stop,
            Completion::Length,
            Completion::Cancelled,
            Completion::Error,
        ] {
            assert!(
                auto.check_outcome(&terminal, std::slice::from_ref(&a))
                    .is_err(),
                "{terminal:?}"
            );
            assert!(auto.check_outcome(&terminal, &[]).is_ok(), "{terminal:?}");
        }

        let none = policy(|request| request.tool_choice = Some(ToolChoice::None));
        assert!(none
            .check_outcome(&Completion::ToolCalls, std::slice::from_ref(&a))
            .is_err());
        assert!(none.check_outcome(&Completion::Stop, &[]).is_ok());

        let required = policy(|request| request.tool_choice = Some(ToolChoice::Required));
        assert!(required.check_outcome(&Completion::Stop, &[]).is_err());
        assert!(required.check_outcome(&Completion::Length, &[]).is_ok());
        assert!(required
            .check_outcome(&Completion::ToolCalls, std::slice::from_ref(&b))
            .is_ok());

        let forced =
            policy(|request| request.tool_choice = Some(ToolChoice::Function { name: "b".into() }));
        assert!(forced
            .check_outcome(&Completion::ToolCalls, std::slice::from_ref(&a))
            .is_err());
        assert!(forced
            .check_outcome(&Completion::ToolCalls, std::slice::from_ref(&b))
            .is_ok());
        assert!(forced.check_outcome(&Completion::Stop, &[]).is_err());

        let serial = policy(|request| request.parallel_tool_calls = Some(false));
        assert_eq!(serial.max_calls(), 1);
        assert!(serial
            .check_outcome(&Completion::ToolCalls, &[a.clone(), b])
            .is_err());
        assert!(serial.check_outcome(&Completion::ToolCalls, &[a]).is_ok());
    }

    #[test]
    fn collector_bounds_calls_and_rejects_trailing_output() {
        let chunk = |seq: u64, kind: &str, data: Vec<u8>| OutputChunk {
            kind: kind.to_string(),
            data: data.into(),
            seq,
        };
        let encoded = |call: &ToolCall| serde_json::to_vec(call).unwrap();
        let mut collector = ToolCallCollector::default();
        assert!(collector
            .observe(&chunk(0, "token", b"hi".to_vec()))
            .unwrap()
            .is_none());
        assert!(collector
            .observe(&chunk(
                1,
                OUTPUT_CHUNK_KIND_TOOL_CALL,
                encoded(&call("c1", "a", "{}"))
            ))
            .unwrap()
            .is_some());
        assert!(collector
            .observe(&chunk(2, "token", b"late".to_vec()))
            .is_err());
        assert_eq!(collector.calls().len(), 1);

        for bad in [
            b"not json".to_vec(),
            encoded(&call("", "a", "{}")),
            encoded(&call("c", "a", "[]")),
        ] {
            let mut collector = ToolCallCollector::default();
            assert!(collector
                .observe(&chunk(0, OUTPUT_CHUNK_KIND_TOOL_CALL, bad))
                .is_err());
        }

        let mut collector = ToolCallCollector::default();
        for index in 0..MAX_TOOL_CALLS_PER_TURN {
            collector
                .observe(&chunk(
                    index as u64,
                    OUTPUT_CHUNK_KIND_TOOL_CALL,
                    encoded(&call(&format!("c{index}"), "a", "{}")),
                ))
                .unwrap();
        }
        assert!(collector
            .observe(&chunk(
                99,
                OUTPUT_CHUNK_KIND_TOOL_CALL,
                encoded(&call("cx", "a", "{}"))
            ))
            .is_err());

        let near_cap = format!(r#"{{"k":"{}"}}"#, "v".repeat(MAX_TOOL_CALL_ARGS_BYTES - 16));
        let mut collector = ToolCallCollector::default();
        let results: Vec<_> = (0..5)
            .map(|index| {
                collector
                    .observe(&chunk(
                        index,
                        OUTPUT_CHUNK_KIND_TOOL_CALL,
                        encoded(&call(&format!("c{index}"), "a", &near_cap)),
                    ))
                    .map(|_| ())
            })
            .collect();
        assert!(results[..4].iter().all(Result::is_ok));
        assert!(results[4].is_err());
    }

    #[test]
    fn validates_emitted_calls() {
        assert!(validate_tool_call(&call("call_1", "a", "{}")).is_ok());
        assert!(validate_tool_call(&call("", "a", "{}")).is_ok());
        assert!(validate_tool_call(&call("call_1", "a", "")).is_err());
        assert!(validate_tool_call(&call("call_1", "a", "[]")).is_err());
        assert!(validate_tool_call(&call("call_1", "", "{}")).is_err());
    }
}
