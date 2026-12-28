// SPDX-License-Identifier: AGPL-3.0-or-later

//! OpenAI-compatible surface: `POST /v1/chat/completions` and `GET /v1/models`.
//!
//! Shares the Ollama surface's routing, signed-manifest, receipt-verification,
//! trust-label and telemetry pipeline. Only the wire format differs:
//!
//! - `stream` defaults to `false` (OpenAI spec); streaming responses are SSE
//!   (`data: {...}\n\n` … `data: [DONE]\n\n`) with the `X-Lucid-Trust-Label`
//!   trailer.
//! - `tool_calls[i].function.arguments` is a JSON *string*, and a tool-call
//!   turn finishes with `finish_reason: "tool_calls"`.
//! - Errors use the OpenAI `{"error":{"message","type",...}}` envelope;
//!   worker `BadManifest` rejections are `400 Bad Request`.

use super::*;

/// The accepted OpenAI request subset. Unknown fields are refused rather than
/// silently ignored, matching the Ollama surface's fail-closed contract.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OpenAiChatRequest {
    model: String,
    #[serde(default)]
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    stream_options: Option<OpenAiStreamOptions>,
    #[serde(default)]
    store: Option<bool>,
    #[serde(default)]
    max_tokens: Option<serde_json::Value>,
    #[serde(default)]
    max_completion_tokens: Option<serde_json::Value>,
    #[serde(default)]
    temperature: Option<serde_json::Value>,
    #[serde(default)]
    top_p: Option<serde_json::Value>,
    #[serde(default)]
    top_k: Option<serde_json::Value>,
    #[serde(default)]
    min_p: Option<serde_json::Value>,
    #[serde(default)]
    repeat_penalty: Option<serde_json::Value>,
    #[serde(default)]
    seed: Option<serde_json::Value>,
    #[serde(default)]
    presence_penalty: Option<serde_json::Value>,
    #[serde(default)]
    frequency_penalty: Option<serde_json::Value>,
    #[serde(default)]
    stop: Option<serde_json::Value>,
    #[serde(default)]
    tools: Option<serde_json::Value>,
    #[serde(default)]
    tool_choice: Option<serde_json::Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    n: Option<u64>,
    /// End-user identifier for the caller's own abuse monitoring; it has no
    /// effect on generation and is not forwarded.
    #[serde(default)]
    #[allow(dead_code)]
    user: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenAiStreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenAiMessage {
    role: String,
    /// A string, `null` (assistant tool-call turns), or an array of
    /// `{"type":"text","text":...}` parts.
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCall>>,
    #[serde(default)]
    tool_call_id: Option<String>,
}

fn openai_error(status: StatusCode, message: &str) -> Response {
    let kind = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "server_error"
    };
    (
        status,
        Json(serde_json::json!({
            "error": {"message": message, "type": kind, "param": null, "code": null}
        })),
    )
        .into_response()
}

fn bad_request(message: &str) -> Response {
    openai_error(StatusCode::BAD_REQUEST, message)
}

/// `503` + `Retry-After` in OpenAI's error shape.
fn busy_openai_error(message: &str) -> Response {
    let mut response = openai_error(StatusCode::SERVICE_UNAVAILABLE, message);
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(BUSY_RETRY_AFTER_SECS),
    );
    response
}

/// Translate an OpenAI message into the shared wire message shape.
fn wire_message(message: OpenAiMessage) -> Result<WireMessage, String> {
    let role = match message.role.as_str() {
        // OpenAI's newer name for system instructions.
        "developer" => "system".to_string(),
        _ => message.role,
    };
    let mut images = Vec::new();
    let content = match message.content {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) => text,
        Some(serde_json::Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
                match part.get("type").and_then(serde_json::Value::as_str) {
                    Some("text") if part.as_object().is_some_and(|object| object.len() == 2) => {
                        let Some(fragment) = part.get("text").and_then(serde_json::Value::as_str)
                        else {
                            return Err("text content part must include string text".to_string());
                        };
                        text.push_str(fragment);
                    }
                    Some("image_url") => {
                        let url = part
                            .get("image_url")
                            .and_then(|v| {
                                v.as_str().or_else(|| v.get("url").and_then(|u| u.as_str()))
                            })
                            .ok_or_else(|| {
                                "image_url content part must include a data URL".to_string()
                            })?;
                        if !url.trim_start().starts_with("data:") {
                            return Err(
                                "only inline base64 data: image URLs are allowed (remote URLs are blocked)"
                                    .to_string(),
                            );
                        }
                        let normalized = crate::worker_llama::image_data_url_from_base64(url)
                            .map_err(str::to_string)?;
                        images.push(normalized);
                    }
                    _ => {
                        return Err("only text and base64 image_url content parts are supported"
                            .to_string())
                    }
                }
            }
            text
        }
        Some(_) => {
            return Err("message content must be a string, null, or content parts".to_string())
        }
    };
    Ok(WireMessage {
        role,
        content,
        images,
        tool_calls: message.tool_calls.unwrap_or_default(),
        tool_call_id: message.tool_call_id,
        tool_name: None,
        name: message.name,
        thinking: None,
    })
}

/// Map OpenAI sampling fields onto the Ollama option names so both surfaces
/// share one allowlist and range validation (`parse_ollama_options`).
fn ollama_options(request: &OpenAiChatRequest) -> Result<Option<serde_json::Value>, String> {
    if request.max_tokens.is_some() && request.max_completion_tokens.is_some() {
        return Err("set only one of max_tokens and max_completion_tokens".to_string());
    }
    let mut options = serde_json::Map::new();
    let mut put = |key: &str, value: &Option<serde_json::Value>| {
        if let Some(value) = value.as_ref().filter(|value| !value.is_null()) {
            options.insert(key.to_string(), value.clone());
        }
    };
    put("num_predict", &request.max_tokens);
    put("num_predict", &request.max_completion_tokens);
    put("temperature", &request.temperature);
    put("top_p", &request.top_p);
    put("top_k", &request.top_k);
    put("min_p", &request.min_p);
    put("repeat_penalty", &request.repeat_penalty);
    put("seed", &request.seed);
    put("presence_penalty", &request.presence_penalty);
    put("frequency_penalty", &request.frequency_penalty);
    match &request.stop {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::String(stop)) => {
            options.insert("stop".to_string(), serde_json::json!([stop]));
        }
        Some(stop) => {
            options.insert("stop".to_string(), stop.clone());
        }
    }
    Ok((!options.is_empty()).then_some(serde_json::Value::Object(options)))
}

/// Parse and bound an OpenAI chat request into an unrouted inference spec.
pub(super) fn job_from_request(
    request: OpenAiChatRequest,
) -> Result<(String, InferenceJobSpec, bool), String> {
    if request.store == Some(true) {
        return Err("store=true is not supported by LUCID".to_string());
    }
    if request.n.is_some_and(|n| n != 1) {
        return Err("only n=1 is supported".to_string());
    }
    let (sampling, max_tokens) = parse_ollama_options(ollama_options(&request)?.as_ref())?;
    let include_usage = request
        .stream_options
        .as_ref()
        .is_some_and(|options| options.include_usage);
    let stream = request.stream.unwrap_or(false);
    if request.stream_options.is_some() && !stream {
        return Err("stream_options requires stream=true".to_string());
    }

    let messages = request
        .messages
        .into_iter()
        .map(wire_message)
        .collect::<Result<Vec<_>, _>>()?;
    let mut total_bytes = 0usize;
    for message in &messages {
        total_bytes = total_bytes.saturating_add(message.content.len());
        if total_bytes > MAX_HTTP_INPUT_BYTES {
            return Err("chat input exceeds the 1572864-byte limit".to_string());
        }
    }
    let tool_request = chat_tool_request_from_wire(
        &messages,
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
    )?;
    if tool_request.messages.is_empty() {
        return Err("messages must contain at least one message".to_string());
    }
    let job = InferenceJobSpec {
        model_cid: String::new(),
        messages: tool_request.messages,
        prompt: None,
        resume_from: None,
        sampling,
        max_tokens: Some(max_tokens),
        stream,
        // `false` is signed into the job so every executor (and the
        // requester's own check) limits the turn to one call. `true` is the
        // default and needs no field; without tools the switch is moot.
        parallel_tool_calls: (request.parallel_tool_calls == Some(false)
            && !tool_request.tools.is_empty())
        .then_some(false),
        tools: tool_request.tools,
        tool_choice: tool_request.tool_choice,
    };
    // Local bound; the router refuses a job this large for a peer.
    crate::router::tools::validate_tool_request_within(&job, MAX_HTTP_INPUT_BYTES)?;
    if job.messages.iter().any(|m| !m.images.is_empty()) {
        crate::worker_llama::validate_message_images(&job.messages)?;
    }
    Ok((request.model, job, include_usage))
}

/// Bounds that depend on where the job runs, applied before it is signed: a
/// job relayed to a network peer never asks for more than
/// [`MAX_REMOTE_MAX_TOKENS`], as on `/api/chat` and `/api/generate`.
pub(super) fn bound_job_for_route(job: &mut InferenceJobSpec, via: &RouteVia) {
    job.max_tokens = job
        .max_tokens
        .map(|tokens| max_tokens_for_route(via, tokens));
}

/// OpenAI wire shape for emitted tool calls: `arguments` stays a JSON string.
fn openai_tool_calls_json(calls: &[ToolCall], with_index: bool) -> serde_json::Value {
    serde_json::Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                let mut entry = serde_json::json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.function.name,
                        "arguments": call.function.arguments_json,
                    },
                });
                if with_index {
                    entry["index"] = serde_json::json!(index);
                }
                entry
            })
            .collect(),
    )
}

fn openai_finish_reason(terminal: &HttpTerminal) -> &'static str {
    match terminal.completion.as_ref() {
        Some(Completion::ToolCalls) => "tool_calls",
        Some(Completion::Length) => "length",
        _ => "stop",
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn sse_event(value: &serde_json::Value) -> Option<Frame<Bytes>> {
    let mut bytes = b"data: ".to_vec();
    serde_json::to_writer(&mut bytes, value).ok()?;
    bytes.extend_from_slice(b"\n\n");
    Some(Frame::data(Bytes::from(bytes)))
}

/// `POST /v1/chat/completions`.
pub(super) async fn handle_chat_completions(
    State(state): State<AppState>,
    Extension(monitor): Extension<MonitorState>,
    headers: HeaderMap,
    Json(request): Json<OpenAiChatRequest>,
) -> Response {
    let (model, mut job, include_usage) = match job_from_request(request) {
        Ok(parsed) => parsed,
        Err(error) => return bad_request(&error),
    };
    let uses_tools = job.uses_tools();
    let uses_images = job.messages.iter().any(|m| !m.images.is_empty());
    let stream_mode = job.stream;
    let telemetry_guard = monitor.telemetry.begin("chat", "resolving");
    let local_only = parse_local_only(&headers);
    let public_model =
        match chosen_public_model(&state, &headers, &model, uses_tools || uses_images) {
            Ok(public_model) => public_model,
            Err(reason) => {
                telemetry_guard.fail_unresolved("refused");
                return bad_request(reason);
            }
        };

    let (decision, cid, resolved) = if let Some(public_model) = public_model {
        let (decision, cid) = state
            .router
            .route_public_turn(
                public_model,
                parse_public_turn(&headers),
                parse_truthy_header(&headers, HEADER_PUBLIC_TURN_CONTINUES),
            )
            .await;
        (decision, cid, None)
    } else {
        let (decision, cid, resolved) =
            select_chat_route(&state, &model, local_only, uses_tools, uses_images).await;
        if matches!(&decision.via, RouteVia::PublicPool { .. }) {
            telemetry_guard.fail_unresolved("refused");
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                public_pool_refusal(&headers),
            );
        }
        (decision, cid, resolved)
    };
    if let RouteVia::Refused { reason } = &decision.via {
        telemetry_guard.fail_unresolved("refused");
        tracing::info!(model = %sanitize_for_log(&model), "router refused OpenAI model request");
        if uses_images && crate::router::is_vision_backend_refusal(reason) {
            return bad_request(VISION_BACKEND_UNSUPPORTED);
        }
        if uses_tools && crate::router::tools::is_tool_backend_refusal(reason) {
            return bad_request(TOOL_BACKEND_UNSUPPORTED);
        }
        if is_retryable_model_refusal(reason) {
            return busy_openai_error(&format!("router refused: {}", sanitize_for_log(reason)));
        }
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("router refused: {}", sanitize_for_log(reason)),
        );
    }
    let Some(cid) = cid else {
        telemetry_guard.fail_unresolved("refused");
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "router refused: model CID resolution failed",
        );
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
        "HTTP OpenAI chat route selected"
    );

    job.model_cid = cid.to_hex();
    bound_job_for_route(&mut job, &decision.via);
    let manifest = match state
        .router
        .sign_for_route(
            &decision,
            http_manifest(JobSpec::Inference(job)),
            &state.client_identity,
        )
        .await
    {
        Ok(manifest) => manifest,
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("router refused: {}", sanitize_for_log(&reason)),
            );
        }
        Err(error) => {
            tracing::error!(error = %error, "manifest signing failed (/v1/chat/completions)");
            return openai_error(StatusCode::INTERNAL_SERVER_ERROR, "manifest signing failed");
        }
    };
    let mut tool_turn = match tool_turn_for(&manifest, &state.client_identity) {
        Ok(turn) => turn,
        Err(error) => {
            tracing::error!(%error, "manifest hashing failed (/v1/chat/completions)");
            return openai_error(StatusCode::INTERNAL_SERVER_ERROR, "manifest hashing failed");
        }
    };

    // A choice by header is LUCID's own, and does not need the switch for other apps.
    let named_public = public_model.is_some() && !parse_public_only(&headers);
    let dispatched = crate::router::dispatch_named_public(named_public, || {
        state.router.execute_with_spot_check(&decision, manifest)
    })
    .await;
    let ((handle, mut job_stream, receipt_verification), spot_check) = match dispatched {
        Ok(execution) => execution,
        Err(RouterError::Worker(WorkerError::BadManifest(reason))) => {
            telemetry_guard.fail("refused");
            return bad_request(&format!("request rejected: {}", sanitize_for_log(&reason)));
        }
        Err(RouterError::Refused { reason }) => {
            telemetry_guard.fail("refused");
            if uses_images && crate::router::is_vision_backend_refusal(&reason) {
                return bad_request(VISION_BACKEND_UNSUPPORTED);
            }
            if uses_tools && crate::router::tools::is_tool_backend_refusal(&reason) {
                return bad_request(TOOL_BACKEND_UNSUPPORTED);
            }
            // The worker found the slice quorum unmet at dispatch time.
            if is_quorum_refusal(&reason) {
                return busy_openai_error(&format!(
                    "router refused: {}",
                    sanitize_for_log(&reason)
                ));
            }
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("router refused: {}", sanitize_for_log(&reason)),
            );
        }
        Err(error) if is_busy_dispatch_error(&error) => {
            tracing::info!("no free model slot or queue position (/v1/chat/completions)");
            telemetry_guard.fail("busy");
            return busy_openai_error(BUSY_RESPONSE);
        }
        Err(RouterError::RequestTooLarge { .. }) => {
            telemetry_guard.fail("refused");
            return bad_request(REMOTE_INPUT_TOO_LARGE);
        }
        Err(error) => {
            if matches!(decision.via, RouteVia::PublicPool { .. }) {
                tracing::warn!(
                    reason = "public_dispatch_error",
                    "public pool OpenAI chat dispatch failed"
                );
            } else {
                tracing::error!(error = %error, "router dispatch failed");
            }
            telemetry_guard.fail("dispatch_error");
            return openai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                public_dispatch_error(&error),
            );
        }
    };

    let job_id = handle.job_id().clone();
    let completion_id = format!("chatcmpl-{}", &hex32(&job_id.0)[..24]);
    let created = unix_now_secs();

    // ----- non-streaming: one chat.completion object -----------------------
    if !stream_mode {
        let mut content = String::new();
        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        while let Some(event) = job_stream.next().await {
            match event {
                JobEvent::Output(chunk) if terminal.output_error.is_none() => {
                    match validated_chat_chunk(&chunk, &mut next_output_seq, &mut tool_turn) {
                        Ok(Some(text)) => {
                            telemetry_guard.record_token();
                            content.push_str(text);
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
            if reason == QUEUE_WAIT_TIMEOUT_RESPONSE {
                return busy_openai_error(&reason);
            }
            let status = if finished_receipt.verification == ReceiptVerification::Local {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::BAD_GATEWAY
            };
            let mut response = openai_error(status, &reason);
            apply_result_headers(
                &mut response,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(&route_explanation),
            );
            return response;
        }

        let calls = tool_turn
            .as_ref()
            .map(|turn| turn.calls().to_vec())
            .unwrap_or_default();
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": if content.is_empty() && !calls.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(content)
            },
        });
        if !calls.is_empty() {
            message["tool_calls"] = openai_tool_calls_json(&calls, false);
        }
        let body = serde_json::json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "logprobs": null,
                "finish_reason": openai_finish_reason(&terminal),
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens.saturating_add(completion_tokens),
            },
        });
        let mut response = (StatusCode::OK, Json(body)).into_response();
        if let Some(commitment) = finished_receipt.commitment.as_ref() {
            if let Ok(value) = receipt_header_value(commitment).parse() {
                response.headers_mut().insert("X-Phase-Receipt", value);
            }
        }
        apply_result_headers(
            &mut response,
            routed_via.as_deref(),
            finished_receipt.verification,
            Some(&route_explanation),
        );
        let label =
            completed_trust_label(routed_via.as_deref(), &finished_receipt, spot_check).await;
        if let Some(label) = label {
            set_trust_label(&mut response, label);
            set_verification_header(
                &mut response,
                routed_via.as_deref(),
                finished_receipt.verification,
                Some(label),
            );
        }
        telemetry_guard.finish(
            terminal.done_reason(),
            label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        return with_resolved_model(response, resolved.as_deref());
    }

    // ----- streaming: chat.completion.chunk SSE events ----------------------
    let routed_via_for_stream = routed_via.clone();
    let chunk_base = serde_json::json!({
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
    });
    let sse = stream! {
        let chunk = |delta: serde_json::Value, finish_reason: serde_json::Value| {
            let mut value = chunk_base.clone();
            value["choices"] = serde_json::json!([{
                "index": 0,
                "delta": delta,
                "logprobs": null,
                "finish_reason": finish_reason,
            }]);
            value
        };
        if let Some(frame) = sse_event(&chunk(
            serde_json::json!({"role": "assistant", "content": ""}),
            serde_json::Value::Null,
        )) {
            yield Ok::<Frame<Bytes>, std::io::Error>(frame);
        }

        let mut terminal = HttpTerminal::default();
        let mut next_output_seq = 0u64;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        while let Some(event) = job_stream.next().await {
            match event {
                JobEvent::Output(output) if terminal.output_error.is_none() => {
                    match validated_chat_chunk(&output, &mut next_output_seq, &mut tool_turn) {
                        Ok(Some(text)) => {
                            telemetry_guard.record_token();
                            if let Some(frame) = sse_event(&chunk(
                                serde_json::json!({"content": text}),
                                serde_json::Value::Null,
                            )) {
                                yield Ok(frame);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::error!(%job_id, seq = output.seq, "invalid chat output chunk");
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
                    // Queue/preparation status as SSE comments until the
                    // first token: valid SSE that never alters the deltas.
                    if next_output_seq == 0 {
                        let progress = HttpProgress::from_event(&progress);
                        telemetry_guard.observe_progress(&progress);
                        yield Ok(progress.sse_comment());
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
        if let Some(reason) = execution_failure_reason(&terminal, finished_receipt.verification) {
            telemetry_guard.finish(terminal.done_reason(), None, Some(completion_tokens));
            let mut error = serde_json::json!({
                "error": {"message": reason, "type": "server_error", "param": null, "code": null}
            });
            if let Some(verification) = finished_receipt.verification.header_value() {
                error["x_lucid_receipt_verified"] = serde_json::json!(verification);
            }
            if let Some(frame) = sse_event(&error) {
                yield Ok(frame);
            }
            yield Ok(Frame::data(Bytes::from_static(b"data: [DONE]\n\n")));
            return;
        }

        // Tool calls are released only after the receipt verified.
        if let Some(calls) = tool_turn.as_ref().map(ToolTurn::calls).filter(|calls| !calls.is_empty()) {
            if let Some(frame) = sse_event(&chunk(
                serde_json::json!({"tool_calls": openai_tool_calls_json(calls, true)}),
                serde_json::Value::Null,
            )) {
                yield Ok(frame);
            }
        }
        let mut final_chunk = chunk(
            serde_json::json!({}),
            serde_json::json!(openai_finish_reason(&terminal)),
        );
        let label = stream_terminal_trust_label(
            routed_via_for_stream.as_deref(),
            &mut final_chunk,
            &terminal,
            &finished_receipt,
            spot_check,
        )
        .await;
        telemetry_guard.finish(
            terminal.done_reason(),
            label.map(TrustLabel::as_str),
            Some(completion_tokens),
        );
        if let Some(frame) = sse_event(&final_chunk) {
            yield Ok(frame);
        }
        if include_usage {
            let mut usage = chunk_base.clone();
            usage["choices"] = serde_json::json!([]);
            usage["usage"] = serde_json::json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens.saturating_add(completion_tokens),
            });
            if let Some(frame) = sse_event(&usage) {
                yield Ok(frame);
            }
        }
        yield Ok(Frame::data(Bytes::from_static(b"data: [DONE]\n\n")));
        if let Some(label) = label {
            yield Ok(trust_label_trailer(label));
        }
    };

    let mut response = inference_stream_response(
        sse,
        routed_via.as_deref(),
        &route_explanation,
        receipt_verification,
    );
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    with_resolved_model(response, resolved.as_deref())
}

#[derive(Deserialize)]
pub(super) struct ModelListQuery {
    model: Option<String>,
}

/// The ordinary catalog mirrors /api/tags. A model query preflights chat
/// readiness through the same selector the inference endpoints use.
pub(super) async fn handle_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ModelListQuery>,
) -> Response {
    if let Some(model) = query.model {
        if public_model_alias(&model).is_some() {
            if let Err(reason) = chosen_public_model(&state, &headers, &model, false) {
                return bad_request(reason);
            }
            let Some(caps) = public_model_for_apps(&state, &model).await else {
                return busy_openai_error(PUBLIC_MODEL_NOT_OFFERED);
            };
            let name = public_model_name(&caps);
            let data = serde_json::json!([{
                "id": name,
                "object": "model",
                "created": caps.advertised_at / 1_000,
                "owned_by": "lucid",
                "context_length": caps.context_length,
                "max_output_tokens": MAX_REMOTE_MAX_TOKENS.min(caps.context_length),
                "tools": false,
                "vision": false,
            }]);
            return Json(serde_json::json!({"object": "list", "data": data})).into_response();
        }
        if crate::registry::normalize_model_alias(&model).is_err() {
            return bad_request("invalid model name");
        }
        let local_only = parse_local_only(&headers);
        let Some(ready) = state
            .router
            .ready_chat_model(&model, local_only, false)
            .await
            .filter(|ready| !matches!(&ready.decision.via, RouteVia::PublicPool { .. }))
        else {
            return busy_openai_error(no_ready_chat_model(local_only));
        };
        let caps = ready.caps;
        let data = serde_json::json!([{
            "id": caps.model_id,
            "object": "model",
            "created": caps.advertised_at / 1_000,
            "owned_by": "lucid",
            "context_length": caps.context_length,
            "max_output_tokens": MAX_REMOTE_MAX_TOKENS.min(caps.context_length),
            "tools": crate::router::tools::backend_supports_tool_calling(&caps.backend),
            "vision": caps.supports_vision(),
        }]);
        return with_resolved_model(
            Json(serde_json::json!({"object": "list", "data": data})).into_response(),
            Some(&caps.model_id),
        );
    }
    let local_only = parse_local_only(&headers);
    let public_only = parse_public_only(&headers);
    if local_only && public_only {
        return bad_request("x-lucid-local-only and x-lucid-public-only cannot both be set");
    }
    if public_only {
        let mut data = Vec::new();
        if public_ephemeral_active(&state).await {
            let mut seen = std::collections::HashSet::new();
            for (peer, caps) in state.registry.public_pool_offers().await {
                if state.router.classify_remote_provider(&peer)
                    != Some(crate::router::PeerTier::PublicPool)
                {
                    continue;
                }
                if !seen.insert(caps.model_cid) {
                    continue;
                }
                data.push(serde_json::json!({
                    "id": caps.model_id,
                    "object": "model",
                    "created": caps.advertised_at / 1_000,
                    "owned_by": "lucid",
                    "context_length": caps.context_length.max(1),
                    "max_output_tokens": MAX_REMOTE_MAX_TOKENS.min(caps.context_length.max(1)),
                    "tools": false,
                    "vision": false,
                    "x_lucid_access": "public-pool",
                }));
            }
        }
        return Json(serde_json::json!({"object": "list", "data": data})).into_response();
    }
    let local_models = state.registry.local_models_async().await;
    let network_models = if local_only {
        Vec::new()
    } else {
        state.registry.cached_network_models().await
    };
    let mut caps_by_digest: std::collections::HashMap<String, (u32, bool, bool)> =
        std::collections::HashMap::with_capacity(local_models.len() + network_models.len());
    for entry in &network_models {
        caps_by_digest.insert(
            format!("sha256:{}", entry.caps.model_cid.to_hex()),
            (
                entry.caps.context_length.max(1),
                crate::router::tools::backend_supports_tool_calling(&entry.caps.backend),
                entry.caps.supports_vision(),
            ),
        );
    }
    for caps in &local_models {
        caps_by_digest.insert(
            format!("sha256:{}", caps.model_cid.to_hex()),
            (
                caps.context_length.max(1),
                crate::router::tools::backend_supports_tool_calling(&caps.backend),
                caps.supports_vision(),
            ),
        );
    }
    let public_context: std::collections::HashMap<String, u32> = public_models_for_apps(&state)
        .await
        .iter()
        .map(|caps| (public_model_name(caps), caps.context_length.max(1)))
        .collect();
    let Json(tags) = handle_tags(State(state)).await;
    let data = tags
        .models
        .iter()
        .filter(|model| !local_only || model.x_lucid_access.is_none())
        .map(|model| {
            let created = chrono::DateTime::parse_from_rfc3339(&model.modified_at)
                .map(|timestamp| timestamp.timestamp().max(0))
                .unwrap_or(0);
            let (mut context_length, mut tools, mut vision) = caps_by_digest
                .get(&model.digest)
                .copied()
                .unwrap_or((8192, true, false));
            if model.x_lucid_access == Some("public-pool") {
                context_length = public_context.get(&model.name).copied().unwrap_or(8192);
                tools = false;
                vision = false;
            }
            let mut entry = serde_json::json!({
                "id": model.name,
                "object": "model",
                "created": created,
                "owned_by": "lucid",
                "context_length": context_length,
                "max_output_tokens": MAX_REMOTE_MAX_TOKENS.min(context_length),
                "tools": tools,
                "vision": vision,
            });
            if let Some(access) = model.x_lucid_access {
                entry["x_lucid_access"] = serde_json::json!(access);
            }
            entry
        })
        .collect::<Vec<_>>();
    Json(serde_json::json!({"object": "list", "data": data})).into_response()
}
