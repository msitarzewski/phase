// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test-only protocol fixture for `worker_llama` integration tests.
//!
//! This file is included as a module of `tests/llama_worker.rs`; it is not
//! declared as a Cargo binary target. The integration-test executable
//! re-enters a single ignored harness entrypoint when a worker subprocess is
//! needed, which keeps this fixture out of `cargo install` and release bins.
//!
//! Mirrors just enough of the llama-server surface that `LlamaCppWorker`
//! can drive it end-to-end:
//!
//! - Receives the worker's parsed `--port` and `--host` through the temporary
//!   launcher; other llama-server arguments are intentionally ignored there.
//! - Serves `GET /health` → `{"status":"ok"}` (or 503 for a configurable
//!   warmup period).
//! - Serves `POST /completion` returning SSE frames the worker can decode.
//! - Serves `POST /v1/chat/completions` (the tool-calling path) with real
//!   OpenAI streaming frames: `delta.content`, fragmented parallel
//!   `delta.tool_calls`, `finish_reason`, and `data: [DONE]`. It returns 400
//!   unless the worker sent its server-owned fields (`stream`, `cache_prompt`,
//!   `max_tokens`, `chat_template_kwargs`, `stream_options.include_usage`)
//!   and never `prompt`/`n_predict`.
//!   With `tools` declared it calls `get_weather` and `get_time`; after a
//!   `role: "tool"` turn it answers with text that quotes the tool result.
//!
//! Behaviour knobs (env vars, picked up at fixture spawn time):
//!
//! | env var | effect |
//! | --- | --- |
//! | `FAKE_LLAMA_TOKENS=a,b,c` | Tokens to emit (default `Hello,, ,world`). |
//! | `FAKE_LLAMA_DELAY_MS=20` | Inter-token delay. |
//! | `FAKE_LLAMA_WARMUP_MS=0` | Return 503 from `/health` for this long. |
//! | `FAKE_LLAMA_HANG_AFTER=N` | Stop emitting after N tokens, hold socket. |
//! | `FAKE_LLAMA_CRASH_AFTER_MS=N` | `std::process::exit(2)` after N ms. |
//! | `FAKE_LLAMA_FAIL_HEALTH=1` | Always return 500 from `/health`. |
//! | `FAKE_LLAMA_FAIL_HEALTH_FOR_MODEL=stem` | Return 500 from `/health` only when `--model` has this file stem. |
//! | `FAKE_LLAMA_TOOL_MODE=invalid_json` | Emit a tool call whose arguments are not valid JSON. |
//! | `FAKE_LLAMA_TOOL_MODE=prefix_names` | Stream growing full-name prefixes (`"get"` → `"get_weather"`), as llama.cpp b12651 does. |
//!
//! Like the real `llama-server` started with `LLAMA_API_KEY`, the fixture
//! refuses to start without a key in its environment and answers every
//! endpoint except `GET /health` with `401` unless the request carries
//! `Authorization: Bearer <key>`.
//!
//! The worker only ever cares about the SSE chunk shape and the `/health`
//! semantics, so the fixture stays small.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// These model token counts intentionally differ from character and SSE frame counts.
pub(crate) const NATIVE_PROMPT_TOKENS: u64 = 17;
pub(crate) const NATIVE_COMPLETION_TOKENS: u64 = 9;
pub(crate) const CHAT_PROMPT_TOKENS: u64 = 38;
pub(crate) const CHAT_COMPLETION_TOKENS: u64 = 19;

#[derive(Clone)]
struct Config {
    tokens: Vec<String>,
    delay: Duration,
    warmup: Duration,
    hang_after: Option<usize>,
    fail_health: bool,
    boot_at: std::time::Instant,
    template_mode: String,
    tool_mode: String,
    required_prompt: Option<String>,
    api_key: String,
}

pub(crate) fn run() -> ! {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build fixture runtime");
    runtime.block_on(run_server())
}

async fn run_server() -> ! {
    let port: u16 = std::env::var("PHASE_FAKE_LLAMA_PORT")
        .expect("fixture wrapper must set PHASE_FAKE_LLAMA_PORT")
        .parse()
        .expect("fixture port must be a u16");
    let host = std::env::var("PHASE_FAKE_LLAMA_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    // Mirror llama-server's `LLAMA_API_KEY` contract. A worker that forgets
    // to pass the key must fail loudly rather than serve unauthenticated.
    let api_key = match std::env::var("LLAMA_API_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => {
            eprintln!("fake-llama-server: LLAMA_API_KEY missing from environment");
            std::process::exit(64);
        }
    };
    let model_stem = std::env::var("PHASE_FAKE_LLAMA_MODEL")
        .ok()
        .and_then(|model| {
            std::path::Path::new(&model)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_default();

    let cfg = Config {
        tokens: std::env::var("FAKE_LLAMA_TOKENS")
            .ok()
            .map(|s| s.split(',').map(|t| t.to_string()).collect())
            .unwrap_or_else(|| {
                vec![
                    "Hello".to_string(),
                    ",".to_string(),
                    " ".to_string(),
                    "world".to_string(),
                    "!".to_string(),
                ]
            }),
        delay: Duration::from_millis(
            std::env::var("FAKE_LLAMA_DELAY_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(20),
        ),
        warmup: Duration::from_millis(
            std::env::var("FAKE_LLAMA_WARMUP_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        ),
        hang_after: std::env::var("FAKE_LLAMA_HANG_AFTER")
            .ok()
            .and_then(|s| s.parse().ok()),
        fail_health: std::env::var("FAKE_LLAMA_FAIL_HEALTH").is_ok()
            || std::env::var("FAKE_LLAMA_FAIL_HEALTH_FOR_MODEL")
                .is_ok_and(|stem| !stem.is_empty() && stem == model_stem),
        boot_at: std::time::Instant::now(),
        template_mode: std::env::var("FAKE_LLAMA_TEMPLATE_MODE").unwrap_or_default(),
        tool_mode: std::env::var("FAKE_LLAMA_TOOL_MODE").unwrap_or_default(),
        required_prompt: std::env::var("FAKE_LLAMA_REQUIRED_PROMPT").ok(),
        api_key,
    };

    // Optional self-destruct used to simulate a crash mid-stream.
    if let Some(ms) = std::env::var("FAKE_LLAMA_CRASH_AFTER_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            // Non-zero exit so the supervisor sees `code != 0` and treats
            // the child as crashed rather than cleanly exited.
            std::process::exit(2);
        });
    }

    let cfg = Arc::new(cfg);
    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/completion", post(handle_completion))
        .route("/apply-template", post(handle_apply_template))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/embedding", post(handle_embedding))
        .route("/slots", get(handle_health))
        .layer(middleware::from_fn_with_state(cfg.clone(), require_api_key))
        .with_state(cfg);

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("valid host:port from args");
    // When a worker evicts a previous fixture on the same port and immediately
    // spawns a replacement, the OS may need a few milliseconds to finish
    // reaping the killed child's listening FD. Retry AddrInUse briefly so
    // parallel/repeated test runs do not flake on transient teardown races.
    let mut listener = None;
    let mut last_err = None;
    for attempt in 0..10 {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 9 => {
                last_err = Some(e);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => {
            eprintln!(
                "fake-llama-server bind {addr} failed: {}",
                last_err.unwrap_or_else(|| std::io::Error::other("unknown bind failure"))
            );
            std::process::exit(1);
        }
    };
    eprintln!("fake-llama-server listening on {addr}");
    if let Err(error) = axum::serve(listener, app).await {
        eprintln!("fake-llama-server stopped: {error}");
        std::process::exit(1);
    }
    std::process::exit(0)
}

/// `llama-server` exempts only its health endpoints from API-key checks.
async fn require_api_key(State(cfg): State<Arc<Config>>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| presented == cfg.api_key);
    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": {"code": 401, "message": "Invalid API Key", "type": "authentication_error"}
            })),
        )
            .into_response()
    }
}

async fn handle_health(State(cfg): State<Arc<Config>>) -> Response {
    if cfg.fail_health {
        return (StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
    }
    if cfg.boot_at.elapsed() < cfg.warmup {
        return (StatusCode::SERVICE_UNAVAILABLE, "loading model").into_response();
    }
    Json(serde_json::json!({"status": "ok"})).into_response()
}

async fn handle_apply_template(
    State(cfg): State<Arc<Config>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    if request["add_generation_prompt"] != true
        || request["chat_template_kwargs"]["enable_thinking"] != false
        || !request["messages"].is_array()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match cfg.template_mode.as_str() {
        "invalid" => return Json(serde_json::json!({"prompt": 17})).into_response(),
        "oversize" => {
            return Json(serde_json::json!({"prompt": "x".repeat(4 * 1024 * 1024 + 1)}))
                .into_response()
        }
        "hang" => tokio::time::sleep(Duration::from_secs(600)).await,
        _ => {}
    }
    Json(serde_json::json!({"prompt": format!(
        "<fixture-template>{}</fixture-template>", request["messages"]
    )}))
    .into_response()
}

#[derive(Deserialize)]
struct CompletionRequest {
    #[serde(default)]
    #[allow(dead_code)]
    prompt: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    stream: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    n_predict: Option<i32>,
    #[serde(default)]
    #[allow(dead_code)]
    messages: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct CompletionChunk<'a> {
    content: &'a str,
    stop: bool,
}

#[derive(Serialize)]
struct FinalCompletionChunk<'a> {
    content: &'a str,
    stop: bool,
    stop_type: &'a str,
    tokens_predicted: u64,
    tokens_evaluated: u64,
}

#[derive(Deserialize)]
struct EmbeddingRequest {
    #[serde(default)]
    #[allow(dead_code)]
    content: Option<String>,
}

/// Canned `/embedding` handler. The worker only cares about extracting a
/// `Vec<f32>` from one of the accepted response shapes, so we return the
/// top-level `{"embedding": [...]}` form with a fixed short vector. That's
/// enough to exercise `run_embedding` end-to-end (chunk emission, ordering,
/// commitment, receipt) without a real model.
async fn handle_embedding(
    State(_cfg): State<Arc<Config>>,
    Json(_req): Json<EmbeddingRequest>,
) -> Response {
    Json(serde_json::json!({ "embedding": [0.1f32, 0.2, 0.3, 0.4] })).into_response()
}

async fn handle_completion(
    State(cfg): State<Arc<Config>>,
    Json(req): Json<CompletionRequest>,
) -> Response {
    let cfg = cfg.clone();
    if cfg
        .required_prompt
        .as_ref()
        .is_some_and(|expected| req.prompt.as_ref() != Some(expected))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let stream = async_stream::stream! {
        for (idx, tok) in cfg.tokens.iter().enumerate() {
            // Hang test: stop emitting but keep socket open. The worker's
            // hang detector should notice and abort.
            if let Some(hang) = cfg.hang_after {
                if idx >= hang {
                    // Sleep "forever" so the worker has to time out.
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    return;
                }
            }
            let chunk = CompletionChunk { content: tok, stop: false };
            let mut frame = b"data: ".to_vec();
            frame.extend_from_slice(&serde_json::to_vec(&chunk).unwrap());
            frame.extend_from_slice(b"\n\n");
            yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
            tokio::time::sleep(cfg.delay).await;
        }
        let final_chunk = FinalCompletionChunk {
            content: "",
            stop: true,
            stop_type: "eos",
            tokens_predicted: NATIVE_COMPLETION_TOKENS,
            tokens_evaluated: NATIVE_PROMPT_TOKENS,
        };
        let mut frame = b"data: ".to_vec();
        frame.extend_from_slice(&serde_json::to_vec(&final_chunk).unwrap());
        frame.extend_from_slice(b"\n\n");
        yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn sse_frame(value: &serde_json::Value) -> Bytes {
    let mut frame = b"data: ".to_vec();
    frame.extend_from_slice(&serde_json::to_vec(value).unwrap());
    frame.extend_from_slice(b"\n\n");
    Bytes::from(frame)
}

fn chat_delta(delta: serde_json::Value, finish_reason: Option<&str>) -> Bytes {
    sse_frame(&serde_json::json!({
        "id": "chatcmpl-fixture",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    }))
}

/// OpenAI-compatible streaming chat, as `llama-server --jinja` serves it.
async fn handle_chat_completions(
    State(cfg): State<Arc<Config>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    // The worker owns these fields; refusing anything else proves the
    // request builder inserted them (and never the native-path fields).
    if request["stream"] != true
        || request["stream_options"]["include_usage"] != true
        || request["cache_prompt"] != false
        || !request["max_tokens"].is_u64()
        || request["chat_template_kwargs"]["enable_thinking"] != false
        || request.get("prompt").is_some()
        || request.get("n_predict").is_some()
        || !request["messages"].is_array()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.last().cloned().unwrap_or_default();
    let declares_tools = request["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());

    let mut frames = vec![chat_delta(
        serde_json::json!({"role": "assistant", "content": null}),
        None,
    )];
    if last["role"] == "tool" {
        // Follow-up turn: answer from the tool result the worker forwarded.
        if last["tool_call_id"].as_str().is_none_or(str::is_empty) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let answer = format!("tool said {}", last["content"].as_str().unwrap_or_default());
        for piece in answer.split_inclusive(' ') {
            frames.push(chat_delta(serde_json::json!({"content": piece}), None));
        }
        frames.push(chat_delta(serde_json::json!({}), Some("stop")));
    } else if declares_tools {
        frames.push(chat_delta(
            serde_json::json!({"content": "Checking."}),
            None,
        ));
        let arguments = if cfg.tool_mode == "invalid_json" {
            ["{\"city\":", "oops"]
        } else {
            ["{\"city\":", "\"Austin\"}"]
        };
        if cfg.tool_mode == "prefix_names" {
            for prefix in ["get", "get_wea"] {
                frames.push(chat_delta(
                    serde_json::json!({"tool_calls": [{"index": 0, "id": "call_fixture_0", "type": "function",
                        "function": {"name": prefix}}]}),
                    None,
                ));
            }
        }
        // Parallel calls, interleaved and fragmented; index 1 has no id.
        frames.push(chat_delta(
            serde_json::json!({"tool_calls": [{"index": 0, "id": "call_fixture_0", "type": "function",
                "function": {"name": "get_weather", "arguments": arguments[0]}}]}),
            None,
        ));
        frames.push(chat_delta(
            serde_json::json!({"tool_calls": [{"index": 1, "type": "function",
                "function": {"name": "get_time", "arguments": ""}}]}),
            None,
        ));
        frames.push(chat_delta(
            serde_json::json!({"tool_calls": [{"index": 0, "function": {"arguments": arguments[1]}}]}),
            None,
        ));
        frames.push(chat_delta(serde_json::json!({}), Some("tool_calls")));
    } else {
        for token in &cfg.tokens {
            frames.push(chat_delta(serde_json::json!({"content": token}), None));
        }
        frames.push(chat_delta(serde_json::json!({}), Some("stop")));
    }
    frames.push(sse_frame(&serde_json::json!({
        "choices": [],
        "usage": {
            "prompt_tokens": CHAT_PROMPT_TOKENS,
            "completion_tokens": CHAT_COMPLETION_TOKENS,
            "total_tokens": CHAT_PROMPT_TOKENS + CHAT_COMPLETION_TOKENS,
        },
    })));
    frames.push(Bytes::from_static(b"data: [DONE]\n\n"));

    let delay = cfg.delay;
    let stream = async_stream::stream! {
        for frame in frames {
            yield Ok::<Bytes, std::io::Error>(frame);
            tokio::time::sleep(delay).await;
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}
