// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use phase_manifest::ManifestBuilder;
use phase_protocol::{ChatMessage, ChatRole, SignedReceipt};
use sha2::{Digest as _, Sha256};

/// A `LoadedModel` handle with no real child behind it. The kill switch and
/// stop signal are inert unless a test drives them explicitly.
fn test_loaded_model(port: u16, supervisor: tokio::task::JoinHandle<()>) -> Arc<LoadedModel> {
    let (kill, _kill_rx) = watch::channel(false);
    let (_stopped_tx, stopped) = watch::channel(false);
    Arc::new(LoadedModel {
        port,
        api_key: LlamaApiKey::generate().expect("test API key"),
        last_used: Mutex::new(Instant::now()),
        failed: Arc::new(Notify::new()),
        failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        kill,
        stopped,
        supervisor,
        residency: Arc::new(Residency::healthy("test", false, false, SystemTime::now())),
        plan_fingerprint: None,
        instance: 0,
        uses_rpc_offload: false,
        rpc_attachment_probe: None,
    })
}

async fn exercise_raw_sse(body: &'static [u8]) -> (Vec<JobEvent>, SignedReceipt<JobResult>) {
    exercise_raw_sse_with(
        body,
        NATIVE_COMPLETION_ENDPOINT,
        NativeCompletionDecoder::default(),
    )
    .await
}

/// Drive the shared transport loop against a raw backend body with the
/// OpenAI chat decoder used for tool-calling jobs.
async fn exercise_raw_chat_sse(body: &'static [u8]) -> (Vec<JobEvent>, SignedReceipt<JobResult>) {
    exercise_raw_sse_with(
        body,
        CHAT_COMPLETIONS_ENDPOINT,
        ChatCompletionsDecoder::new(&[0x61; 32], weather_policy()),
    )
    .await
}

async fn exercise_raw_sse_with<D: SseFrameDecoder>(
    body: &'static [u8],
    endpoint: &'static str,
    decoder: D,
) -> (Vec<JobEvent>, SignedReceipt<JobResult>) {
    use tokio::io::AsyncWriteExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test backend");
    let port = listener.local_addr().expect("test backend address").port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept request");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = socket.read(&mut chunk).await.expect("read request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let headers = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket
            .write_all(headers.as_bytes())
            .await
            .expect("write response headers");
        socket.write_all(body).await.expect("write SSE body");
        socket.shutdown().await.expect("close response");
    });

    let model = test_loaded_model(port, tokio::spawn(std::future::pending::<()>()));
    let manifest_hash = [0x61; 32];
    let (handle, producer) = JobHandle::new(JobId(manifest_hash));
    let events = run_inference(
        reqwest::Client::new(),
        model,
        CompletionRequest {
            body: serde_json::json!({"prompt": "test", "stream": true}),
            endpoint,
        },
        manifest_hash,
        producer,
        NodeIdentity::generate(),
        InferenceTimeouts {
            first_token: Duration::from_secs(1),
            idle: Duration::from_secs(1),
        },
        decoder,
    )
    .collect::<Vec<_>>()
    .await;
    let receipt = handle.finish().await.expect("signed failure receipt");
    server.await.expect("test backend exits");
    (events, receipt)
}

fn inference_with_sampling(entries: &[(&str, &str)], max_tokens: Option<u32>) -> InferenceJobSpec {
    let mut sampling = SamplingParams::default();
    for (key, value) in entries {
        sampling
            .params
            .insert((*key).to_string(), (*value).to_string());
    }
    InferenceJobSpec {
        model_cid: "test-model".to_string(),
        messages: Vec::new(),
        prompt: Some("trusted prompt".to_string()),
        resume_from: None,
        sampling,
        max_tokens,
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    }
}

#[test]
fn loopback_rpc_server_validation_enforces_strict_loopback_and_bounds() {
    assert!(validate_loopback_rpc_servers(&["127.0.0.1:50052".to_string()]).is_ok());
    assert!(validate_loopback_rpc_servers(&["[::1]:50052".to_string()]).is_ok());
    for bad in [
        "0.0.0.0:50052",
        "192.168.1.50:50052",
        "100.124.94.123:50052",
        "127.0.0.1:0",
        "localhost:50052",
        "not-an-addr",
    ] {
        assert!(
            validate_loopback_rpc_servers(&[bad.to_string()]).is_err(),
            "non-loopback or invalid RPC endpoint must fail: {bad}"
        );
    }
    let too_many = vec!["127.0.0.1:50052".to_string(); 17];
    assert!(validate_loopback_rpc_servers(&too_many).is_err());
}

#[test]
fn tensor_split_validation_rejects_malformed_or_zero_weights() {
    assert!(validate_tensor_split("30,70").is_ok());
    assert!(validate_tensor_split("0.25, 0.75").is_ok());
    for bad in ["", "0,0", "-1,50", "NaN,50", "inf,50", "70;rm -rf /"] {
        assert!(
            validate_tensor_split(bad).is_err(),
            "invalid tensor_split must fail: {bad}"
        );
    }
}

#[test]
fn completion_request_rejects_server_owned_sampling_fields() {
    for key in ["n_predict", "prompt", "messages", "stream", "cache_prompt"] {
        let spec = inference_with_sampling(&[(key, "1")], Some(32));
        let error = build_completion_request(&spec).expect_err("reserved key must fail");
        assert!(
            error.contains("server-owned"),
            "unexpected error for {key}: {error}"
        );
    }
}

#[test]
fn completion_request_always_sets_bounded_server_n_predict() {
    let absent = inference_with_sampling(&[], None);
    let request = build_completion_request(&absent).expect("default request");
    assert_eq!(
        request.body["n_predict"],
        serde_json::json!(DEFAULT_N_PREDICT)
    );

    let oversized = inference_with_sampling(&[], Some(u32::MAX));
    let request = build_completion_request(&oversized).expect("clamped request");
    assert_eq!(request.body["n_predict"], serde_json::json!(MAX_N_PREDICT));

    let zero = inference_with_sampling(&[], Some(0));
    let request = build_completion_request(&zero).expect("minimum request");
    assert_eq!(request.body["n_predict"], serde_json::json!(1));
}

#[test]
fn completion_request_rejects_negative_oversized_and_unknown_sampling() {
    for (key, value) in [
        ("temperature", "-0.1"),
        ("temperature", "2.1"),
        ("top_p", "1.1"),
        ("min_p", "-0.1"),
        ("repetition_penalty", "0"),
        ("top_k", "-1"),
        ("top_k", "1001"),
        ("seed", "-1"),
        ("seed", "2147483648"),
        ("temperature", r#""0.7""#),
        ("top_k", "1.5"),
        ("stop", r#""END""#),
        ("future_llama_flag", "true"),
    ] {
        let spec = inference_with_sampling(&[(key, value)], Some(32));
        assert!(
            build_completion_request(&spec).is_err(),
            "expected {key}={value} to be rejected"
        );
    }
}

#[tokio::test]
async fn execute_rejects_reserved_sampling_before_model_load() {
    let spec = inference_with_sampling(&[("n_predict", "-1")], Some(u32::MAX));
    let manifest = ManifestBuilder::new(JobSpec::Inference(spec))
        .sign_with(&NodeIdentity::generate())
        .expect("sign manifest");
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());

    let error = match worker.execute(manifest).await {
        Ok(_) => panic!("reserved sampling key must fail dispatch"),
        Err(error) => error,
    };
    assert!(matches!(error, WorkerError::BadManifest(_)));
}

#[tokio::test]
async fn execute_rejects_multimodal_images_before_model_load() {
    let mut spec = inference_with_sampling(&[], Some(32));
    spec.messages.push(ChatMessage {
        role: ChatRole::User,
        content: "describe this".to_string(),
        images: vec!["not-decoded-or-forwarded".to_string()],
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
    });
    let manifest = ManifestBuilder::new(JobSpec::Inference(spec))
        .sign_with(&NodeIdentity::generate())
        .expect("sign manifest");
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());

    let error = match worker.execute(manifest).await {
        Ok(_) => panic!("multimodal input must fail before model lookup"),
        Err(error) => error,
    };
    assert!(matches!(error, WorkerError::BadManifest(message) if message.contains("multimodal")));
}

#[tokio::test]
async fn embedding_bounds_fail_before_model_load() {
    let identity = NodeIdentity::generate();
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    for input in [
        Vec::new(),
        vec![String::new()],
        vec!["x".repeat(MAX_EMBEDDING_ENTRY_CHARS + 1)],
        vec!["x".to_string(); MAX_EMBEDDING_INPUTS + 1],
        vec!["x".repeat(MAX_EMBEDDING_ENTRY_CHARS); 5],
    ] {
        let manifest = ManifestBuilder::new(JobSpec::Embedding(EmbeddingJobSpec {
            model_cid: "does-not-load".to_string(),
            input,
        }))
        .sign_with(&identity)
        .expect("sign manifest");
        let error = match worker.execute(manifest).await {
            Ok(_) => panic!("invalid embedding must fail before model lookup"),
            Err(error) => error,
        };
        assert!(matches!(error, WorkerError::BadManifest(_)));
    }

    assert!(validate_embedding_spec(&EmbeddingJobSpec {
        model_cid: "cid".to_string(),
        input: vec!["ok".to_string()],
    })
    .is_ok());
}

#[tokio::test]
async fn occupied_loopback_port_is_never_reserved_for_llama() {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("occupy loopback port");
    let port = listener.local_addr().expect("occupied address").port();
    assert!(port < u16::MAX, "ephemeral port must have a successor");
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_port_range: port..port + 1,
            ..LlamaCppConfig::default()
        },
    );

    assert!(matches!(worker.allocate_port(), Err(WorkerError::Capacity)));
    assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
}

#[tokio::test]
async fn loopback_client_refuses_backend_redirects() {
    use tokio::io::AsyncWriteExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind redirect server");
    let port = listener.local_addr().expect("redirect address").port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept request");
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.expect("read request");
        socket
            .write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://192.0.2.1/exfiltrate\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write redirect");
    });
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());

    let response = worker
        .inner
        .client
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .await
        .expect("receive redirect response");
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    server.await.expect("redirect server exits");
}

#[cfg(unix)]
#[tokio::test]
async fn loopback_client_ignores_environment_proxy() {
    use tokio::io::AsyncWriteExt as _;

    const CHILD_MARKER: &str = "LUCID_LLAMA_NO_PROXY_CHILD";
    const TARGET_URL: &str = "LUCID_LLAMA_NO_PROXY_TARGET";
    if std::env::var_os(CHILD_MARKER).is_some() {
        let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
        let response = worker
            .inner
            .client
            .get(std::env::var(TARGET_URL).expect("child target URL"))
            .send()
            .await
            .expect("direct loopback request");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        return;
    }

    let target = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind direct target");
    let target_port = target.local_addr().expect("target address").port();
    let target_task = tokio::spawn(async move {
        let (mut socket, _) = target.accept().await.expect("accept direct request");
        let mut request = [0_u8; 1024];
        let _ = socket
            .read(&mut request)
            .await
            .expect("read direct request");
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write direct response");
    });
    let hostile_proxy = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hostile proxy");
    let proxy_port = hostile_proxy.local_addr().expect("proxy address").port();
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let test_name = "worker_llama::tests::loopback_client_ignores_environment_proxy";
    let output =
        tokio::process::Command::new(std::env::current_exe().expect("current test executable"))
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .env(CHILD_MARKER, "1")
            .env(TARGET_URL, format!("http://127.0.0.1:{target_port}/health"))
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .await
            .expect("run isolated proxy child test");
    assert!(
        output.status.success(),
        "proxy child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    tokio::time::timeout(Duration::from_secs(2), target_task)
        .await
        .expect("client bypasses proxy and reaches target")
        .expect("target task exits");
    drop(hostile_proxy);
}

#[tokio::test]
async fn concurrent_cold_loads_are_serialized_before_capacity_mutation() {
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    let guard = worker.inner.load_gate.lock().await;
    let contender = worker.clone();
    let task =
        tokio::spawn(async move { contender.ensure_loaded("missing-model", false, false).await });

    assert!(tokio::time::timeout(Duration::from_millis(25), task)
        .await
        .is_err());
    drop(guard);

    // The timed-out JoinHandle was dropped, not the underlying task. A
    // second direct call proves the gate is usable and fails at the model
    // boundary rather than leaking a port reservation.
    assert!(matches!(
        worker.ensure_loaded("missing-model", false, false).await,
        Err(WorkerError::ArtifactUnavailable(_))
    ));
    assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
}

#[test]
fn completion_request_rejects_oversized_stop_sequences() {
    let too_many = serde_json::to_string(&vec!["x"; MAX_STOP_SEQUENCES + 1]).unwrap();
    let spec = inference_with_sampling(&[("stop", &too_many)], Some(32));
    assert!(build_completion_request(&spec).is_err());

    let too_long = "x".repeat(MAX_STOP_SEQUENCE_CHARS + 1);
    let encoded = serde_json::to_string(&vec![too_long]).unwrap();
    let spec = inference_with_sampling(&[("stop", &encoded)], Some(32));
    assert!(build_completion_request(&spec).is_err());
}

#[test]
fn completion_request_forwards_only_validated_sampling() {
    let spec = inference_with_sampling(
        &[
            ("temperature", "0.7"),
            ("top_p", "0.9"),
            ("top_k", "40"),
            ("min_p", "0.05"),
            ("repetition_penalty", "1.1"),
            ("seed", "42"),
            ("stop", r#"["END","STOP"]"#),
        ],
        Some(64),
    );
    let request = build_completion_request(&spec).expect("valid request");
    let body = request.body;

    assert_eq!(body["prompt"], serde_json::json!("trusted prompt"));
    assert_eq!(body["stream"], serde_json::json!(true));
    assert_eq!(body["cache_prompt"], serde_json::json!(false));
    assert_eq!(body["n_predict"], serde_json::json!(64));
    assert_eq!(body["temperature"], serde_json::json!(0.7));
    assert_eq!(body["top_p"], serde_json::json!(0.9));
    assert_eq!(body["top_k"], serde_json::json!(40));
    assert_eq!(body["min_p"], serde_json::json!(0.05));
    assert_eq!(body["repetition_penalty"], serde_json::json!(1.1));
    assert_eq!(body["seed"], serde_json::json!(42));
    assert_eq!(body["stop"], serde_json::json!(["END", "STOP"]));
}

#[test]
fn resolve_model_path_accepts_real_file_in_dir() {
    // SEC-04: a legitimate id resolves to `model_dir/<id>.gguf`.
    let dir = tempfile::tempdir().expect("tempdir");
    let model = dir.path().join("qwen3.gguf");
    std::fs::write(&model, b"gguf").expect("touch model");
    let resolved = resolve_model_path(dir.path(), "qwen3").expect("resolve ok");
    // Canonicalized on both sides — compare against the canonical file.
    assert_eq!(resolved, model.canonicalize().unwrap());
    assert!(resolved.starts_with(dir.path().canonicalize().unwrap()));
}

#[test]
fn resolve_model_path_rejects_traversal_and_separators() {
    // SEC-04: traversal / separators / absolute ids never resolve.
    let dir = tempfile::tempdir().expect("tempdir");
    for bad in [
        "../../etc/passwd",
        "..",
        "a/b",
        "a\\b",
        "/etc/passwd",
        "/tmp/x.gguf",
    ] {
        assert!(
            resolve_model_path(dir.path(), bad).is_err(),
            "expected reject for {bad:?}"
        );
    }
}

#[test]
fn resolve_model_path_rejects_leading_dash_empty_and_nul() {
    // SEC-04: leading `-` (arg injection), empty, and embedded NUL.
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(resolve_model_path(dir.path(), "--flag").is_err());
    assert!(resolve_model_path(dir.path(), "-rf").is_err());
    assert!(resolve_model_path(dir.path(), "").is_err());
    assert!(resolve_model_path(dir.path(), "x\0y").is_err());
}

#[test]
fn resolve_model_path_oracle_closed_same_client_error() {
    // SEC-04: a not-found id and a parse-/shape-rejected id collapse to
    // the SAME generic client-facing error string. `ensure_loaded` maps
    // both Err reasons to `ArtifactUnavailable("model unavailable")`.
    let dir = tempfile::tempdir().expect("tempdir");
    // Both of these are `Err(_)` at the resolver; the caller maps them
    // to one constant string, so the client cannot distinguish them.
    let not_found = resolve_model_path(dir.path(), "definitely-not-here");
    let bad_shape = resolve_model_path(dir.path(), "../escape");
    assert!(not_found.is_err());
    assert!(bad_shape.is_err());
    let client_err =
        |_: String| WorkerError::ArtifactUnavailable("model unavailable".into()).to_string();
    assert_eq!(
        client_err(not_found.unwrap_err()),
        client_err(bad_shape.unwrap_err())
    );
}

#[test]
fn strip_sse_data_prefix_handles_space() {
    let frame = b"data: {\"x\":1}";
    assert_eq!(strip_sse_data_prefix(frame), Some(&b"{\"x\":1}"[..]));
}

#[test]
fn strip_sse_data_prefix_handles_no_space() {
    let frame = b"data:{\"x\":1}";
    assert_eq!(strip_sse_data_prefix(frame), Some(&b"{\"x\":1}"[..]));
}

#[test]
fn strip_sse_data_prefix_skips_non_data() {
    let frame = b": comment";
    assert_eq!(strip_sse_data_prefix(frame), None);
}

#[test]
fn malformed_sse_data_frame_is_a_terminal_protocol_error() {
    let error = decode_completion_frame(br#"{"content":"partial","stop":tru}"#)
        .expect_err("malformed JSON must never be skipped");
    assert!(error.contains("malformed llama-server SSE data frame"));
}

#[test]
fn eof_without_explicit_stop_frame_can_never_be_success() {
    assert_eq!(validate_completion_eof(true, b""), Ok(()));

    let clean_eof = validate_completion_eof(false, b"")
        .expect_err("clean transport EOF is not a model terminal event");
    assert!(clean_eof.contains("without explicit stop:true"));

    let partial_eof = validate_completion_eof(false, br#"data: {"content":"partial"}"#)
        .expect_err("unterminated frame must fail closed");
    assert!(partial_eof.contains("unterminated byte(s)"));
    assert!(partial_eof.contains("no stop:true terminal frame"));
}

#[tokio::test]
async fn backend_eof_without_stop_emits_only_signed_error_terminal() {
    let (events, receipt) =
        exercise_raw_sse(b"data: {\"content\":\"partial\",\"stop\":false}\n\n").await;
    assert!(matches!(events.first(), Some(JobEvent::Output(_))));
    assert!(matches!(
        events.last(),
        Some(JobEvent::Final {
            result: JobResult {
                completion: Completion::Error,
                ..
            },
            error: Some(error),
        }) if error.contains("without explicit stop:true")
    ));
    assert!(!events.iter().any(|event| matches!(
        event,
        JobEvent::Final {
            result: JobResult {
                completion: Completion::Stop | Completion::Length,
                ..
            },
            ..
        }
    )));
    assert_eq!(receipt.result.completion, Completion::Error);
    let mut replay = CommitmentAccumulator::new();
    for event in &events {
        if let JobEvent::Output(chunk) = event {
            replay.update(chunk);
        }
    }
    let (commitment, count) = replay.finalize();
    assert_eq!(receipt.result.output_commitment, commitment);
    assert_eq!(receipt.result.output_chunk_count, count);
}

#[tokio::test]
async fn malformed_backend_sse_emits_only_signed_error_terminal() {
    let (events, receipt) =
        exercise_raw_sse(b"data: {\"content\":\"partial\",\"stop\":tru}\n\n").await;
    assert!(matches!(
        events.as_slice(),
        [JobEvent::Final {
            result: JobResult {
                completion: Completion::Error,
                ..
            },
            error: Some(error),
        }] if error.contains("malformed llama-server SSE data frame")
    ));
    assert_eq!(receipt.result.completion, Completion::Error);
}

#[test]
fn find_double_newline_finds_first() {
    let buf = b"hello\n\nworld\n\nbye";
    assert_eq!(crate::backend_io::find_sse_boundary(buf), Some((5, 2)));
}

#[tokio::test]
async fn ensure_loaded_warm_hit_does_not_block_on_load_gate() {
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    let loaded = test_loaded_model(18080, tokio::spawn(async {}));
    worker
        .inner
        .loaded_models
        .insert("warm-model".to_string(), Arc::clone(&loaded));

    // Simulate an unrelated model cold-start holding `load_gate`.
    let _gate = worker.inner.load_gate.lock().await;
    let hit = timeout(
        Duration::from_millis(200),
        worker.ensure_loaded("warm-model", false, false),
    )
    .await
    .expect("warm hit must not block while load_gate is held")
    .expect("warm model should return Ok");
    assert_eq!(hit.port, 18080);
}

#[test]
fn delimiter_free_oversized_sse_is_rejected_before_buffer_growth() {
    let existing = vec![b'x'; MAX_SSE_FRAME_BYTES];
    let mut buffer = BytesMut::from(existing.as_slice());

    assert_eq!(append_sse_chunk(&mut buffer, b"x"), Err(SseFrameTooLarge));
    assert_eq!(buffer.len(), MAX_SSE_FRAME_BYTES);

    let mut oversized_frame = vec![b'x'; MAX_SSE_FRAME_BYTES + 1];
    oversized_frame.extend_from_slice(b"\n\n");
    let mut empty = BytesMut::new();
    assert_eq!(
        append_sse_chunk(&mut empty, &oversized_frame),
        Err(SseFrameTooLarge)
    );
    assert!(empty.is_empty());
}

#[test]
fn limited_body_rejects_oversized_chunks_without_partial_append() {
    let mut body = BytesMut::new();
    extend_limited_body(&mut body, b"12345678", 8).expect("exact limit is accepted");
    assert_eq!(&body[..], b"12345678");

    assert_eq!(
        extend_limited_body(&mut body, b"9", 8),
        Err(BackendBodyReadError::TooLarge { limit: 8 })
    );
    assert_eq!(&body[..], b"12345678");
}

#[test]
fn child_log_text_is_control_safe_and_character_bounded() {
    let mut hostile = b"prefix\r\n\x1b[31m\0".to_vec();
    hostile.extend(std::iter::repeat_n(b'x', 128));

    let sanitized = sanitize_bounded_log_text(&hostile, 32, false);
    assert!(sanitized.chars().count() <= 32);
    assert!(sanitized.chars().all(|character| !character.is_control()));
    assert!(sanitized.ends_with("...[truncated]"));
    assert!(!sanitized.contains('\u{1b}'));
    assert!(!sanitized.contains('\n'));

    let explicitly_truncated = sanitize_bounded_log_text(b"short", 32, true);
    assert!(explicitly_truncated.ends_with("...[truncated]"));
}

#[test]
fn parse_embedding_accepts_top_level_object() {
    let raw = br#"{"embedding":[0.1,0.2,0.3]}"#;
    let v = parse_embedding_response(raw).expect("parse");
    assert_eq!(v, vec![0.1f32, 0.2, 0.3]);
}

#[test]
fn parse_embedding_accepts_array_of_objects() {
    let raw = br#"[{"embedding":[1.0,2.0],"index":0}]"#;
    let v = parse_embedding_response(raw).expect("parse");
    assert_eq!(v, vec![1.0f32, 2.0]);
}

#[test]
fn parse_embedding_accepts_data_wrapper() {
    let raw = br#"{"data":[{"embedding":[4.0,5.0,6.0]}]}"#;
    let v = parse_embedding_response(raw).expect("parse");
    assert_eq!(v, vec![4.0f32, 5.0, 6.0]);
}

#[test]
fn parse_embedding_accepts_nested_array_of_objects() {
    // The REAL llama.cpp native /embedding endpoint wraps the pooled
    // vector in an OUTER array: `[{"index":0,"embedding":[[...]]}]`. The
    // Earlier fixture coverage used a flat array and missed this; a live
    // nomic-embed run returned zero vectors until the parser descended one
    // level. Take row 0 (the pooled vector).
    let raw = br#"[{"index":0,"embedding":[[7.0,8.0,9.0]]}]"#;
    let v = parse_embedding_response(raw).expect("parse");
    assert_eq!(v, vec![7.0f32, 8.0, 9.0]);
}

#[test]
fn parse_embedding_accepts_nested_top_level_object() {
    // Same nesting under the top-level `{"embedding":[[...]]}` shape.
    let raw = br#"{"embedding":[[1.5,2.5]]}"#;
    let v = parse_embedding_response(raw).expect("parse");
    assert_eq!(v, vec![1.5f32, 2.5]);
}

#[test]
fn parse_embedding_rejects_non_numeric_and_missing() {
    assert!(parse_embedding_response(br#"{"nope":1}"#).is_none());
    assert!(parse_embedding_response(br#"{"embedding":["x"]}"#).is_none());
    assert!(parse_embedding_response(br#"{"embedding":[]}"#).is_none());
    assert!(parse_embedding_response(b"not json").is_none());
}

#[test]
fn render_prompt_empty_messages_uses_prompt() {
    let spec = InferenceJobSpec {
        model_cid: "x".to_string(),
        messages: vec![],
        prompt: Some("Hello.".to_string()),
        resume_from: None,
        sampling: Default::default(),
        max_tokens: None,
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    };
    assert_eq!(
        build_completion_request(&spec).unwrap().body["prompt"],
        "Hello."
    );
}

#[test]
fn chat_request_waits_for_loaded_model_template() {
    let spec = InferenceJobSpec {
        model_cid: "x".to_string(),
        messages: vec![
            ChatMessage {
                role: ChatRole::System,
                content: "Be helpful.".to_string(),
                images: vec![],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            },
            ChatMessage {
                role: ChatRole::User,
                content: "Hi.".to_string(),
                images: vec![],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            },
        ],
        prompt: None,
        resume_from: None,
        sampling: Default::default(),
        max_tokens: None,
        stream: true,
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
    };
    let request = build_completion_request(&spec).unwrap();
    assert_eq!(request.body["prompt"], "");
}

// ---------------------------------------------------------------------------
// Wave 1 Track A: loopback lockdown, lifecycle, and RPC guardrails
// ---------------------------------------------------------------------------

fn command_args(cmd: &Command) -> Vec<String> {
    cmd.as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn command_env(cmd: &Command, key: &str) -> Option<String> {
    cmd.as_std()
        .get_envs()
        .find(|(name, _)| *name == std::ffi::OsStr::new(key))
        .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
}

#[test]
fn api_keys_are_256_bit_hex_unique_and_redacted() {
    let first = LlamaApiKey::generate().expect("key");
    let second = LlamaApiKey::generate().expect("key");
    assert_eq!(first.as_str().len(), 64);
    assert!(first
        .as_str()
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    assert_ne!(first.as_str(), second.as_str());
    let debug = format!("{first:?}");
    assert!(!debug.contains(first.as_str()), "{debug}");
    assert!(debug.contains("redacted"));
}

#[test]
fn spawn_command_carries_key_in_env_only_and_hardening_flags() {
    let key = LlamaApiKey::generate().expect("key");
    // A configured `extra_env` entry must never be able to replace the key.
    let extra_env = vec![(LLAMA_API_KEY_ENV.to_string(), "attacker-chosen".to_string())];
    let cmd = llama_server_command(
        test_llama_binary(),
        Path::new("/models/m.gguf"),
        18080,
        &key,
        0,
        2048,
        &extra_env,
        false,
        &[],
        None,
        false,
    )
    .expect("command builds");

    assert_eq!(
        command_env(&cmd, LLAMA_API_KEY_ENV).as_deref(),
        Some(key.as_str())
    );
    let args = command_args(&cmd);
    assert!(
        args.iter().all(|arg| !arg.contains(key.as_str())),
        "API key leaked into world-readable argv: {args:?}"
    );
    assert!(!args.iter().any(|arg| arg == "--api-key"), "{args:?}");
    let joined = args.join(" ");
    assert!(
        joined.contains("--cors-origins localhost --no-cors-credentials --no-webui --no-slots"),
        "{joined}"
    );
    assert!(
        joined.contains("--no-cache-prompt --cache-ram 0 --cache-reuse 0"),
        "expected cross-tenant KV-cache isolation flags in argv: {joined}"
    );
    assert!(joined.contains("--host 127.0.0.1"), "{joined}");
    assert!(
        joined.contains("--ctx-size 2048 --parallel 1"),
        "expected single-slot full-context flag in argv: {joined}"
    );
    assert!(!joined.contains("--rpc"), "{joined}");
    assert!(
        !joined.contains("--spec-"),
        "drafting is only for models split over RPC: {joined}"
    );
    assert!(
        !joined.contains("--cache-type"),
        "the KV cache stays f16 unless q8 is requested: {joined}"
    );
}

#[test]
fn spawn_command_quantizes_the_kv_cache_only_when_asked() {
    let key = LlamaApiKey::generate().expect("key");
    let cmd = llama_server_command(
        test_llama_binary(),
        Path::new("/models/m.gguf"),
        18080,
        &key,
        0,
        131_072,
        &[],
        false,
        &[],
        None,
        true,
    )
    .expect("command builds");
    let joined = command_args(&cmd).join(" ");
    assert!(
        joined.contains("--cache-type-k q8_0 --cache-type-v q8_0"),
        "{joined}"
    );
    // The KV-cache isolation flags are unaffected.
    assert!(
        joined.contains("--no-cache-prompt --cache-ram 0 --cache-reuse 0"),
        "{joined}"
    );
    assert!(!LlamaCppConfig::default().kv_cache_q8);
}

#[test]
fn spawn_command_adds_rpc_layer_split_only_with_validated_loopback_peers() {
    let key = LlamaApiKey::generate().expect("key");
    let rpc = vec!["127.0.0.1:50052".to_string(), " [::1]:50053 ".to_string()];
    let cmd = llama_server_command(
        test_llama_binary(),
        Path::new("/models/m.gguf"),
        18080,
        &key,
        i32::MAX,
        2048,
        &[],
        false,
        &rpc,
        Some("30,70"),
        false,
    )
    .expect("command builds");
    let joined = command_args(&cmd).join(" ");
    assert!(
        joined
            .contains("--rpc 127.0.0.1:50052,[::1]:50053 --split-mode layer --tensor-split 30,70"),
        "{joined}"
    );

    // Defense in depth: the spawn path re-validates even if startup
    // validation was bypassed by a library caller.
    for (servers, split) in [
        (vec!["192.0.2.1:50052".to_string()], None),
        (Vec::new(), Some("30,70")),
    ] {
        assert!(llama_server_command(
            test_llama_binary(),
            Path::new("/models/m.gguf"),
            18080,
            &key,
            0,
            2048,
            &[],
            false,
            &servers,
            split,
            false,
        )
        .is_err());
    }
}

#[test]
fn split_chat_models_draft_only_from_their_own_request() {
    let key = LlamaApiKey::generate().expect("key");
    let rpc = vec!["127.0.0.1:50052".to_string()];
    let argv = |embeddings: bool| {
        let cmd = llama_server_command(
            test_llama_binary(),
            Path::new("/models/m.gguf"),
            18080,
            &key,
            i32::MAX,
            2048,
            &[],
            embeddings,
            &rpc,
            None,
            false,
        )
        .expect("command builds");
        command_args(&cmd).join(" ")
    };

    let chat = argv(false);
    assert!(
        chat.contains(
            "--spec-type ngram-simple --spec-ngram-simple-size-n 24 --spec-ngram-simple-size-m 48"
        ),
        "{chat}"
    );
    // These keep one n-gram store across requests, which would let one user
    // detect another user's prompt by timing.
    for shared in ["ngram-mod", "ngram-cache", "ngram-map", "--spec-default"] {
        assert!(!chat.contains(shared), "{shared} shares state: {chat}");
    }
    assert!(
        chat.contains("--no-cache-prompt --cache-ram 0 --cache-reuse 0"),
        "{chat}"
    );

    let embedding = argv(true);
    assert!(!embedding.contains("--spec-"), "{embedding}");
}

#[test]
fn rpc_offload_flags_require_rpc_servers_for_tensor_split() {
    let rpc = ["127.0.0.1:50052".to_string()];
    assert!(validate_rpc_offload_flags(&[], None).is_ok());
    assert!(validate_rpc_offload_flags(&rpc, None).is_ok());
    assert!(validate_rpc_offload_flags(&rpc, Some("30,70")).is_ok());
    let error = validate_rpc_offload_flags(&[], Some("30,70")).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires --llama-rpc-servers or --llama-rpc-peers"),
        "{error}"
    );
    assert!(validate_rpc_offload_flags(&rpc, Some("0,0")).is_err());
    assert!(validate_rpc_offload_flags(&["198.51.100.2:50052".to_string()], None).is_err());
}

#[test]
fn port_guard_releases_reservation_exactly_on_drop() {
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_port_range: 30_000..60_000,
            ..LlamaCppConfig::default()
        },
    );
    let first = worker.allocate_port().expect("a free loopback port");
    let second = worker.allocate_port().expect("a second free loopback port");
    assert_ne!(first.port(), second.port());
    {
        let pool = worker.inner.ports_in_use.lock().unwrap();
        assert!(pool.contains(&first.port()) && pool.contains(&second.port()));
    }
    let first_port = first.port();
    drop(first);
    {
        let pool = worker.inner.ports_in_use.lock().unwrap();
        assert!(!pool.contains(&first_port));
        assert!(pool.contains(&second.port()));
    }
    drop(second);
    assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());
}

fn rpc_worker(gate: Option<RpcClusterGate>) -> LlamaCppWorker {
    LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            rpc_servers: vec!["127.0.0.1:50052".to_string()],
            rpc_cluster_gate: gate,
            ..LlamaCppConfig::default()
        },
    )
}

fn inference_manifest(model: &str) -> SignedManifest<JobSpec> {
    let mut spec = inference_with_sampling(&[], Some(8));
    spec.model_cid = model.to_string();
    ManifestBuilder::new(JobSpec::Inference(spec))
        .sign_with(&NodeIdentity::generate())
        .expect("sign")
}

#[test]
fn execution_trust_label_reports_rpc_offload_honestly() {
    let local = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    assert!(!local.uses_rpc_layer_offload());
    assert_eq!(local.execution_trust_label(), "local");

    let sharded = rpc_worker(Some(RpcClusterGate::new(|| true)));
    assert!(sharded.uses_rpc_layer_offload());
    assert_eq!(sharded.execution_trust_label(), "trusted-circle-sharded");
}

#[tokio::test]
async fn rpc_offload_without_gate_or_with_closed_gate_fails_closed_before_load() {
    for gate in [None, Some(RpcClusterGate::new(|| false))] {
        let worker = rpc_worker(gate);
        let error = match worker.execute(inference_manifest("missing-model")).await {
            Ok(_) => panic!("RPC offload must be refused while cluster_enabled is off"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("cluster_enabled"), "{error}");
        assert!(worker.inner.ports_in_use.lock().unwrap().is_empty());

        let embedding = ManifestBuilder::new(JobSpec::Embedding(EmbeddingJobSpec {
            model_cid: "missing-model".into(),
            input: vec!["x".into()],
        }))
        .sign_with(&NodeIdentity::generate())
        .unwrap();
        let error = match worker.execute(embedding).await {
            Ok(_) => panic!("RPC-backed embeddings must also be refused"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("cluster_enabled"), "{error}");
    }
}

#[tokio::test]
async fn open_rpc_gate_is_the_only_extra_barrier() {
    let worker = rpc_worker(Some(RpcClusterGate::new(|| true)));
    // Past the gate, the normal model-resolution boundary applies.
    assert!(matches!(
        worker.execute(inference_manifest("missing-model")).await,
        Err(WorkerError::ArtifactUnavailable(_))
    ));
}

#[tokio::test]
async fn closing_rpc_gate_at_runtime_kills_resident_rpc_backed_children() {
    let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let gate_state = open.clone();
    let worker = rpc_worker(Some(RpcClusterGate::new(move || {
        gate_state.load(std::sync::atomic::Ordering::SeqCst)
    })));

    let (kill, mut kill_rx) = watch::channel(false);
    let (_stopped_tx, stopped) = watch::channel(false);
    let resident = Arc::new(LoadedModel {
        port: 18080,
        api_key: LlamaApiKey::generate().unwrap(),
        last_used: Mutex::new(Instant::now()),
        failed: Arc::new(Notify::new()),
        failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        kill,
        stopped,
        supervisor: tokio::spawn(std::future::pending::<()>()),
        residency: Arc::new(Residency::healthy(
            "resident",
            false,
            true,
            SystemTime::now(),
        )),
        plan_fingerprint: None,
        instance: 0,
        uses_rpc_offload: true,
        rpc_attachment_probe: None,
    });
    worker
        .inner
        .loaded_models
        .insert("resident".into(), resident.clone());

    open.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(worker
        .execute(inference_manifest("resident"))
        .await
        .is_err());
    assert!(worker.inner.loaded_models.is_empty());
    assert!(resident.is_failed());
    assert!(
        *kill_rx.borrow_and_update(),
        "supervisor must be told to kill"
    );
}

#[tokio::test]
async fn shutdown_signals_supervisor_and_wait_stopped_observes_completion() {
    let (kill, mut kill_rx) = watch::channel(false);
    let (stopped_tx, stopped) = watch::channel(false);
    let supervisor = tokio::spawn(async move {
        let _ = kill_rx.wait_for(|requested| *requested).await;
        stopped_tx.send_replace(true);
    });
    let model = LoadedModel {
        port: 18080,
        api_key: LlamaApiKey::generate().unwrap(),
        last_used: Mutex::new(Instant::now()),
        failed: Arc::new(Notify::new()),
        failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        kill,
        stopped,
        supervisor,
        residency: Arc::new(Residency::healthy("test", false, false, SystemTime::now())),
        plan_fingerprint: None,
        instance: 0,
        uses_rpc_offload: false,
        rpc_attachment_probe: None,
    };
    assert!(!model.wait_stopped(Duration::from_millis(50)).await);
    model.shutdown();
    assert!(model.is_failed());
    assert!(model.wait_stopped(Duration::from_secs(2)).await);
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_kills_reaps_and_releases_port_on_kill_signal() {
    // A real long-lived child stands in for a wedged llama-server.
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_port_range: 30_000..60_000,
            ..LlamaCppConfig::default()
        },
    );
    let guard = worker.allocate_port().expect("port");
    let port = guard.port();
    let child = Command::new("/bin/sleep")
        .arg("600")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stand-in child");
    let pid = child.id().expect("child pid");

    let (kill_tx, kill_rx) = watch::channel(false);
    let (stopped_tx, mut stopped_rx) = watch::channel(false);
    let failed = Arc::new(Notify::new());
    let failed_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task = tokio::spawn(run_supervisor(
        SupervisorInput {
            model_id: "wedged".into(),
            port_guard: guard,
            api_key: LlamaApiKey::generate().unwrap(),
            failed,
            failed_flag: failed_flag.clone(),
            kill: kill_rx,
            stopped: stopped_tx,
            client: worker.inner.client.clone(),
            config: worker.inner.config.clone(),
            model_path: PathBuf::from("/nonexistent.gguf"),
            embeddings: false,
            rpc_endpoints: Vec::new(),
            rpc_peer_proxies: None,
            residency: Arc::new(Residency::healthy(
                "stand-in",
                false,
                false,
                SystemTime::now(),
            )),
            quorum: None,
        },
        ManagedLlamaChild::unmanaged(child),
    ));

    assert!(worker.inner.ports_in_use.lock().unwrap().contains(&port));
    kill_tx.send_replace(true);
    timeout(Duration::from_secs(5), stopped_rx.wait_for(|done| *done))
        .await
        .expect("supervisor stops promptly after kill")
        .ok();
    task.await.expect("supervisor task completes");

    assert!(failed_flag.load(std::sync::atomic::Ordering::Acquire));
    assert!(
        !worker.inner.ports_in_use.lock().unwrap().contains(&port),
        "port must return to the pool once the child is reaped"
    );
    // The child was reaped (not merely signalled): its PID no longer exists.
    let alive = std::process::Command::new("/bin/kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()
        .expect("probe pid");
    assert!(!alive.success(), "stand-in child {pid} survived the kill");
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_loaded_model_handle_kills_the_supervised_child() {
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_port_range: 30_000..60_000,
            ..LlamaCppConfig::default()
        },
    );
    let guard = worker.allocate_port().expect("port");
    let port = guard.port();
    let child = Command::new("/bin/sleep")
        .arg("600")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stand-in child");
    let (kill_tx, kill_rx) = watch::channel(false);
    let (stopped_tx, mut stopped_rx) = watch::channel(false);
    let task = tokio::spawn(run_supervisor(
        SupervisorInput {
            model_id: "orphaned".into(),
            port_guard: guard,
            api_key: LlamaApiKey::generate().unwrap(),
            failed: Arc::new(Notify::new()),
            failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kill: kill_rx,
            stopped: stopped_tx,
            client: worker.inner.client.clone(),
            config: worker.inner.config.clone(),
            model_path: PathBuf::from("/nonexistent.gguf"),
            embeddings: false,
            rpc_endpoints: Vec::new(),
            rpc_peer_proxies: None,
            residency: Arc::new(Residency::healthy(
                "stand-in",
                false,
                false,
                SystemTime::now(),
            )),
            quorum: None,
        },
        ManagedLlamaChild::unmanaged(child),
    ));
    // Losing every handle to the model is the same as an explicit kill.
    drop(kill_tx);
    timeout(Duration::from_secs(5), stopped_rx.wait_for(|done| *done))
        .await
        .expect("supervisor stops when the handle disappears")
        .ok();
    task.await.unwrap();
    assert!(!worker.inner.ports_in_use.lock().unwrap().contains(&port));
}

/// A force-stopped lucidd runs no destructors, so `kill_on_drop` never fires;
/// Windows only closes its handles. Closing just the job handle here is that
/// case, and it must be enough to end `llama-server`.
#[cfg(windows)]
#[tokio::test]
async fn windows_llama_server_ends_when_lucidd_is_force_stopped() {
    let mut cmd = Command::new("ping.exe");
    cmd.args(["-n", "600", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut server = spawn_llama_child(cmd).expect("spawn stand-in child");
    let pid = server.child.id().expect("child pid");
    let job = server._job.take().expect("the child starts inside its job");
    assert!(crate::shard_worker::win_job::process_is_alive(pid));

    drop(job);
    timeout(Duration::from_secs(5), server.wait())
        .await
        .expect("closing the job ends the child")
        .expect("reap the child");
    assert!(!crate::shard_worker::win_job::process_is_alive(pid));
}

/// A `llama-server` that exits at once may be gone before it can join a job.
/// That is not a spawn error: the caller still gets it and reports why it exited.
#[cfg(windows)]
#[tokio::test]
async fn windows_llama_server_that_exits_at_once_is_still_returned() {
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/C", "exit 7"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut server = spawn_llama_child(cmd).expect("an early exit is not a spawn error");
    let status = timeout(Duration::from_secs(5), server.wait())
        .await
        .expect("the stand-in exits")
        .expect("reap the child");
    assert_eq!(status.code(), Some(7));
}

#[test]
fn residency_reports_only_a_healthy_current_child() {
    let residency = Residency::healthy("alpha", false, false, SystemTime::now());
    let since = residency.healthy_since().expect("healthy at the gate");

    // A failed periodic probe hides the model until a probe passes again;
    // recovery keeps the original readiness time.
    residency.record_probe(false);
    assert_eq!(residency.healthy_since(), None);
    residency.record_probe(true);
    assert_eq!(residency.healthy_since(), Some(since));

    // Once the child is gone, no probe result can resurrect it...
    residency.mark_down();
    residency.record_probe(true);
    assert_eq!(residency.healthy_since(), None);
    // ...only a respawn that passes `/health`, which reports its own time.
    residency.mark_healthy_now();
    assert!(residency
        .healthy_since()
        .is_some_and(|respawn| respawn >= since));
}

#[tokio::test]
async fn resident_models_skip_failed_and_unhealthy_instances_and_sort_by_model_then_kind() {
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    let insert = |key: &str, residency: Residency| {
        let mut model = test_loaded_model(18080, tokio::spawn(std::future::pending::<()>()));
        Arc::get_mut(&mut model).expect("sole handle").residency = Arc::new(residency);
        worker.inner.loaded_models.insert(key.into(), model.clone());
        model
    };
    insert(
        "zeta",
        Residency::healthy("zeta", false, true, SystemTime::now()),
    );
    insert(
        "alpha\u{0}emb",
        Residency::healthy("alpha", true, false, SystemTime::now()),
    );
    insert(
        "alpha",
        Residency::healthy("alpha", false, false, SystemTime::now()),
    );
    insert(
        "probing",
        Residency::healthy("probing", false, false, SystemTime::now()),
    )
    .residency
    .record_probe(false);
    insert(
        "respawning",
        Residency::healthy("respawning", false, false, SystemTime::now()),
    )
    .residency
    .mark_down();
    insert(
        "retired",
        Residency::healthy("retired", false, false, SystemTime::now()),
    )
    .shutdown();

    let resident = worker.resident_models();
    let summary: Vec<_> = resident
        .iter()
        .map(|model| {
            (
                model.model_id.as_str(),
                model.kind,
                model.trusted_circle_sharded,
                model.backend,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "alpha",
                ResidentModelKind::Generation,
                false,
                LLAMA_CPP_BACKEND
            ),
            (
                "alpha",
                ResidentModelKind::Embedding,
                false,
                LLAMA_CPP_BACKEND
            ),
            (
                "zeta",
                ResidentModelKind::Generation,
                true,
                LLAMA_CPP_BACKEND
            ),
        ]
    );
    assert_eq!(worker.resident_models_handle().snapshot(), resident);
    assert!(ResidentModels::none().snapshot().is_empty());
}

// ---------------------------------------------------------------------------
// Tool calling (`/v1/chat/completions` path)
// ---------------------------------------------------------------------------

fn tool_message(role: ChatRole, content: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: content.to_string(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
    }
}

fn weather_tools() -> Vec<ToolDefinition> {
    ["get_weather", "get_time"]
        .into_iter()
        .map(|name| ToolDefinition {
            r#type: "function".to_string(),
            function: phase_protocol::ToolFunctionDefinition {
                name: name.to_string(),
                description: Some(format!("{name} tool")),
                parameters_json: (name == "get_weather").then(|| {
                    r#"{"properties":{"city":{"type":"string"}},"type":"object"}"#.to_string()
                }),
            },
        })
        .collect()
}

fn tool_spec() -> InferenceJobSpec {
    let mut spec = inference_with_sampling(&[("temperature", "0.2")], Some(77));
    spec.prompt = None;
    spec.messages = vec![tool_message(ChatRole::User, "weather?")];
    spec.tools = weather_tools();
    spec
}

#[test]
fn chat_completions_request_maps_tools_history_and_server_owned_fields() {
    let mut spec = tool_spec();
    let mut assistant = tool_message(ChatRole::Assistant, "");
    assistant.tool_calls = vec![ToolCall {
        id: "call_1".into(),
        r#type: "function".into(),
        function: ToolFunctionCall {
            name: "get_weather".into(),
            arguments_json: r#"{"city":"Austin"}"#.into(),
        },
    }];
    let mut result = tool_message(ChatRole::Tool, r#"{"temp_f":71}"#);
    result.tool_call_id = Some("call_1".into());
    result.name = Some("get_weather".into());
    spec.messages.extend([assistant, result]);

    let request = build_chat_completions_request(&spec).expect("valid tool request");
    assert_eq!(request.endpoint, CHAT_COMPLETIONS_ENDPOINT);
    assert_eq!(
        request.body["stream_options"],
        serde_json::json!({"include_usage": true})
    );
    let body = &request.body;
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(body["stream"], true);
    assert_eq!(body["cache_prompt"], false);
    assert_eq!(body["max_tokens"], 77);
    assert_eq!(
        body["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("prompt").is_none() && body.get("n_predict").is_none());

    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        body["tools"][0]["function"]["parameters"]["properties"]["city"]["type"],
        "string"
    );
    // A parameterless function is spelled out as an empty object schema.
    assert_eq!(
        body["tools"][1]["function"]["parameters"],
        serde_json::json!({"type": "object", "properties": {}})
    );

    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    // OpenAI wire format: history arguments stay a JSON string.
    assert_eq!(
        messages[1]["tool_calls"][0]["function"]["arguments"],
        r#"{"city":"Austin"}"#
    );
    assert_eq!(messages[1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_1");
    assert_eq!(messages[2]["name"], "get_weather");
    assert!(messages[0].get("tool_calls").is_none());
}

#[test]
fn forced_and_disabled_tool_choices_map_to_portable_string_forms() {
    let mut forced = tool_spec();
    forced.tool_choice = Some(ToolChoice::Function {
        name: "get_time".into(),
    });
    let body = build_chat_completions_request(&forced).unwrap().body;
    assert_eq!(body["tool_choice"], "required");
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "a forced function narrows the tool list");
    assert_eq!(tools[0]["function"]["name"], "get_time");

    let mut none = tool_spec();
    none.tool_choice = Some(ToolChoice::None);
    assert_eq!(
        build_chat_completions_request(&none).unwrap().body["tool_choice"],
        "none"
    );

    let mut required = tool_spec();
    required.tool_choice = Some(ToolChoice::Required);
    let body = build_chat_completions_request(&required).unwrap().body;
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["tools"].as_array().unwrap().len(), 2);

    // History-only tool turns (no declared tools) send no tool fields.
    let mut history = tool_spec();
    history.tools.clear();
    history.messages.push(tool_message(ChatRole::Tool, "42"));
    let body = build_chat_completions_request(&history).unwrap().body;
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
}

#[test]
fn chat_completions_request_rejects_server_owned_keys_and_invalid_tools() {
    for key in CHAT_COMPLETIONS_SERVER_OWNED {
        let mut spec = tool_spec();
        spec.sampling
            .params
            .insert(key.to_string(), "1".to_string());
        let error = build_chat_completions_request(&spec).expect_err(key);
        assert!(error.contains("server-owned"), "{key}: {error}");
    }
    // Native server-owned and unknown keys stay rejected on this path too.
    for key in [
        "n_predict",
        "stream",
        "cache_prompt",
        "messages",
        "logit_bias",
    ] {
        let mut spec = tool_spec();
        spec.sampling
            .params
            .insert(key.to_string(), "1".to_string());
        assert!(build_chat_completions_request(&spec).is_err(), "{key}");
    }
    let mut prompt = tool_spec();
    prompt.prompt = Some("raw".into());
    assert!(build_chat_completions_request(&prompt).is_err());
    let mut empty = tool_spec();
    empty.messages.clear();
    assert!(build_chat_completions_request(&empty).is_err());
    let mut bad_name = tool_spec();
    bad_name.tools[0].function.name = "bad name".into();
    assert!(build_chat_completions_request(&bad_name).is_err());
}

#[tokio::test]
async fn execute_rejects_invalid_tool_requests_before_model_load() {
    let mut spec = tool_spec();
    spec.tool_choice = Some(ToolChoice::Function {
        name: "undeclared".into(),
    });
    let manifest = ManifestBuilder::new(JobSpec::Inference(spec))
        .sign_with(&NodeIdentity::generate())
        .expect("sign manifest");
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    let error = match worker.execute(manifest).await {
        Ok(_) => panic!("invalid tool request must fail before model lookup"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, WorkerError::BadManifest(message) if message.contains("invalid tool request")),
        "{error:?}"
    );
}

/// The tool contract of [`tool_spec`]: `get_weather` and `get_time`,
/// `tool_choice` unset (auto), parallel calls allowed.
fn weather_policy() -> ToolCallPolicy {
    ToolCallPolicy::for_spec(&tool_spec())
}

fn decode_all(decoder: &mut ChatCompletionsDecoder, frames: &[&str]) -> Vec<DecodedFrame> {
    frames
        .iter()
        .map(|frame| decoder.decode(frame.as_bytes()).expect(frame))
        .collect()
}

#[test]
fn chat_decoder_reassembles_parallel_tool_calls_in_index_order() {
    let mut decoder = ChatCompletionsDecoder::new(&[0xab; 32], weather_policy());
    let decoded = decode_all(
        &mut decoder,
        &[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"Checking"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"type":"function","function":{"name":"get_time","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_w","type":"function","function":{"name":"get_weather","arguments":"{\"ci"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ty\":\"Austin\"}"}},{"index":1,"function":{"arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":9}}"#,
            "[DONE]",
        ],
    );
    let texts: Vec<_> = decoded
        .iter()
        .filter_map(|frame| frame.text.clone())
        .collect();
    assert_eq!(texts, ["Checking"]);
    assert_eq!(decoded.iter().filter(|frame| frame.terminal).count(), 1);
    assert!(decoded.last().unwrap().terminal);
    let usage = &decoded[decoded.len() - 2];
    assert_eq!(
        usage.usage,
        Some(TokenUsage {
            prompt_tokens: Some(5),
            completion_tokens: Some(9),
        })
    );
    assert!(!usage.progress);

    let finished = decoder.finish().expect("clean tool-call terminal");
    assert_eq!(finished.completion, Completion::ToolCalls);
    let calls: Vec<ToolCall> = finished
        .trailing_chunks
        .iter()
        .map(|(kind, data)| {
            assert_eq!(*kind, OUTPUT_CHUNK_KIND_TOOL_CALL);
            serde_json::from_slice(data).unwrap()
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "call_w");
    assert_eq!(calls[0].function.name, "get_weather");
    assert_eq!(calls[0].function.arguments_json, r#"{"city":"Austin"}"#);
    // Missing id → deterministic `call_<manifest_hash_prefix>_<index>`;
    // empty arguments → `{}`.
    assert_eq!(calls[1].id, "call_abababababababab_1");
    assert_eq!(calls[1].function.name, "get_time");
    assert_eq!(calls[1].function.arguments_json, "{}");
}

#[test]
fn chat_decoder_maps_finish_reasons_and_rejects_unknown_ones() {
    let finish = |reason: &str| {
        let mut decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
        decoder
            .decode(
                format!(
                    r#"{{"choices":[{{"delta":{{"content":"hi"}},"finish_reason":"{reason}"}}]}}"#
                )
                .as_bytes(),
            )
            .unwrap();
        decoder.decode(b"[DONE]").unwrap();
        decoder.finish()
    };
    assert_eq!(finish("stop").unwrap().completion, Completion::Stop);
    assert_eq!(finish("length").unwrap().completion, Completion::Length);
    // A tool_calls terminal with no call is inconsistent: fail closed.
    assert!(finish("tool_calls").is_err());
    assert!(finish("content_filter").is_err());
}

/// Drive a decoder through `frames` (each a full `data:` payload) and finish.
fn finish_frames(policy: ToolCallPolicy, frames: &[String]) -> Result<FinishedStream, String> {
    let mut decoder = ChatCompletionsDecoder::new(&[7; 32], policy);
    for frame in frames {
        decoder
            .decode(frame.as_bytes())
            .map_err(|error| error.message)?;
    }
    decoder.decode(b"[DONE]").map_err(|error| error.message)?;
    decoder.finish()
}

fn call_frame(index: usize, id: &str, name: &str, arguments: &str) -> String {
    serde_json::json!({"choices": [{"delta": {"tool_calls": [{
        "index": index, "id": id, "type": "function",
        "function": {"name": name, "arguments": arguments}
    }]}}]})
    .to_string()
}

fn finish_frame(reason: &str) -> String {
    serde_json::json!({"choices": [{"delta": {}, "finish_reason": reason}]}).to_string()
}

#[test]
fn chat_decoder_signed_terminal_must_agree_with_emitted_calls() {
    let weather = call_frame(0, "c0", "get_weather", "{}");
    // Length can truncate a call mid-arguments: no buffered call is committed.
    let length =
        finish_frames(weather_policy(), &[weather.clone(), finish_frame("length")]).unwrap();
    assert_eq!(length.completion, Completion::Length);
    assert!(length.trailing_chunks.is_empty());
    // Calls with a plain stop are inconsistent.
    assert!(finish_frames(weather_policy(), &[weather.clone(), finish_frame("stop")]).is_err());
    // The consistent case commits the call.
    let ok = finish_frames(weather_policy(), &[weather, finish_frame("tool_calls")]).unwrap();
    assert_eq!(ok.completion, Completion::ToolCalls);
    assert_eq!(ok.trailing_chunks.len(), 1);
}

#[test]
fn chat_decoder_enforces_the_signed_tool_contract() {
    let policy_for = |edit: fn(&mut InferenceJobSpec)| {
        let mut spec = tool_spec();
        edit(&mut spec);
        ToolCallPolicy::for_spec(&spec)
    };
    let tool_calls = finish_frame("tool_calls");
    let weather = call_frame(0, "c0", "get_weather", "{}");
    let time = call_frame(1, "c1", "get_time", "{}");

    // Undeclared function name.
    let rogue = call_frame(0, "c0", "delete_everything", "{}");
    let error = finish_frames(weather_policy(), &[rogue, tool_calls.clone()]).unwrap_err();
    assert!(error.contains("did not declare"), "{error}");
    // Duplicate ids within the turn.
    let dup = call_frame(1, "c0", "get_time", "{}");
    let error = finish_frames(
        weather_policy(),
        &[weather.clone(), dup, tool_calls.clone()],
    )
    .unwrap_err();
    assert!(error.contains("unique"), "{error}");
    // tool_choice "none" forbids calls.
    let none = policy_for(|spec| spec.tool_choice = Some(ToolChoice::None));
    assert!(finish_frames(none.clone(), &[weather.clone(), tool_calls.clone()]).is_err());
    assert_eq!(
        finish_frames(none, &[finish_frame("stop")])
            .unwrap()
            .completion,
        Completion::Stop,
        "a text answer is fine under tool_choice none"
    );
    // A forced function must be the one called, and a call is required.
    let forced = policy_for(|spec| {
        spec.tool_choice = Some(ToolChoice::Function {
            name: "get_time".into(),
        })
    });
    assert!(finish_frames(forced.clone(), &[weather.clone(), tool_calls.clone()]).is_err());
    assert!(finish_frames(forced.clone(), &[finish_frame("stop")]).is_err());
    assert!(finish_frames(forced, &[time.clone(), tool_calls.clone()]).is_ok());
    // parallel_tool_calls=false allows a single call.
    let serial = policy_for(|spec| spec.parallel_tool_calls = Some(false));
    assert!(finish_frames(
        serial.clone(),
        &[weather.clone(), time.clone(), tool_calls.clone()]
    )
    .is_err());
    assert!(finish_frames(serial, &[weather.clone(), tool_calls.clone()]).is_ok());
    // Auto: text-only stop stays valid; parallel calls are allowed.
    assert_eq!(
        finish_frames(weather_policy(), &[finish_frame("stop")])
            .unwrap()
            .completion,
        Completion::Stop
    );
    assert_eq!(
        finish_frames(weather_policy(), &[weather, time, tool_calls])
            .unwrap()
            .trailing_chunks
            .len(),
        2
    );
}

#[test]
fn chat_decoder_accepts_llama_cpp_progressive_name_prefixes() {
    // llama.cpp b12651 re-sends the full name parsed so far on each delta.
    let grow = |name: &str| {
        serde_json::json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "function": {"name": name}
        }]}}]})
        .to_string()
    };
    let finished = finish_frames(
        weather_policy(),
        &[
            grow("get"),
            grow("get_"),
            grow("get_weather"),
            grow("get_weather"),
            call_frame(0, "c0", "get_weather", "{}"),
            finish_frame("tool_calls"),
        ],
    )
    .unwrap();
    let call: ToolCall = serde_json::from_slice(&finished.trailing_chunks[0].1).unwrap();
    assert_eq!(call.function.name, "get_weather");

    // Divergence (not a prefix extension) is a protocol violation.
    let mut decoder = ChatCompletionsDecoder::new(&[7; 32], weather_policy());
    decoder.decode(grow("get_w").as_bytes()).unwrap();
    let error = decoder.decode(grow("get_time").as_bytes()).unwrap_err();
    assert!(error.poisons_backend);
    // A prefix that never completes to a declared name fails at finish.
    assert!(finish_frames(weather_policy(), &[grow("get"), finish_frame("tool_calls")]).is_err());
}

#[test]
fn chat_completions_request_forwards_the_signed_parallel_switch() {
    let mut spec = tool_spec();
    assert_eq!(
        build_chat_completions_request(&spec).unwrap().body["parallel_tool_calls"],
        true
    );
    spec.parallel_tool_calls = Some(false);
    assert_eq!(
        build_chat_completions_request(&spec).unwrap().body["parallel_tool_calls"],
        false
    );
}

#[test]
fn presence_and_frequency_penalties_are_bounded_sampling_keys() {
    for key in ["presence_penalty", "frequency_penalty"] {
        for value in ["-2.0", "0", "1.5", "2"] {
            let spec = inference_with_sampling(&[(key, value)], Some(8));
            let body = build_completion_request(&spec).expect(value).body;
            assert!(body.get(key).is_some(), "{key}={value}");
        }
        for value in ["-2.01", "2.5", "\"x\""] {
            let spec = inference_with_sampling(&[(key, value)], Some(8));
            assert!(build_completion_request(&spec).is_err(), "{key}={value}");
        }
    }
}

#[test]
fn windows_llama_server_env_keeps_winsock_prerequisites() {
    let env = |root: Option<&str>| {
        windows_child_env(
            root.map(Into::into),
            Some(r"C:\Users\a\AppData\Local\Temp".into()),
            None,
        )
        .into_iter()
        .map(|(key, value)| (key, value.to_string_lossy().into_owned()))
        .collect::<std::collections::BTreeMap<_, _>>()
    };
    let explicit = env(Some(r"D:\Win\"));
    assert_eq!(explicit["SystemRoot"], r"D:\Win");
    assert_eq!(explicit["WINDIR"], r"D:\Win");
    assert_eq!(explicit["PATH"], r"D:\Win\System32;D:\Win");
    assert_eq!(explicit["TEMP"], r"C:\Users\a\AppData\Local\Temp");
    assert!(!explicit.contains_key("TMP"));
    for fallback in [None, Some("relative\\path")] {
        let env = env(fallback);
        assert_eq!(env["SystemRoot"], r"C:\Windows");
        assert_eq!(env["PATH"], r"C:\Windows\System32;C:\Windows");
    }
}

#[test]
fn chat_decoder_fails_closed_on_protocol_violations() {
    let protocol = |frames: &[&str]| {
        let mut decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
        for frame in &frames[..frames.len() - 1] {
            decoder.decode(frame.as_bytes()).unwrap();
        }
        let error = decoder
            .decode(frames.last().unwrap().as_bytes())
            .expect_err(frames.last().unwrap());
        assert!(error.poisons_backend, "{error:?}");
    };
    protocol(&["[DONE]"]); // terminal without finish_reason
    protocol(&["not json"]);
    protocol(&[r#"{"error":{"message":"boom"}}"#]);
    protocol(&[r#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#]);
    protocol(&[r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"x"}}]}}]}"#]); // no index
    protocol(&[r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"type":"code"}]}}]}"#]);
    protocol(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a"}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"b"}]}}]}"#,
    ]);
    protocol(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"a"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"b"}}]}}]}"#,
    ]);
    protocol(&[
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        r#"{"choices":[{"delta":{"content":"late"}}]}"#,
    ]);
    protocol(&[
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
        r#"{"choices":[]}"#,
    ]);

    let decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
    assert!(decoder.validate_eof(b"").is_err(), "EOF before [DONE]");
    assert!(decoder.finish().is_err());
}

#[test]
fn chat_decoder_enforces_tool_call_output_bounds_without_poisoning() {
    use crate::router::tools::{
        MAX_TOOL_CALLS_PER_TURN, MAX_TOOL_CALL_ARGS_BYTES, MAX_TOOL_CALL_ID_BYTES,
        MAX_TOOL_NAME_BYTES,
    };
    let bound = |frame: String| {
        let mut decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
        let error = decoder.decode(frame.as_bytes()).expect_err(&frame);
        assert!(!error.poisons_backend, "{error:?}");
    };
    bound(format!(
        r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{MAX_TOOL_CALLS_PER_TURN}}}]}}}}]}}"#
    ));
    bound(format!(
        r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"{}"}}]}}}}]}}"#,
        "i".repeat(MAX_TOOL_CALL_ID_BYTES + 1)
    ));
    bound(format!(
        r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"function":{{"name":"{}"}}}}]}}}}]}}"#,
        "n".repeat(MAX_TOOL_NAME_BYTES + 1)
    ));
    bound(format!(
        r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"function":{{"arguments":"{}"}}}}]}}}}]}}"#,
        "a".repeat(MAX_TOOL_CALL_ARGS_BYTES + 1)
    ));

    // Per-turn argument total: five near-cap calls exceed 128 KiB.
    let mut decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
    let near_cap = "a".repeat(MAX_TOOL_CALL_ARGS_BYTES - 8);
    let results: Vec<_> = (0..5)
        .map(|index| {
            decoder.decode(
                format!(
                    r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{index},"function":{{"arguments":"{near_cap}"}}}}]}}}}]}}"#
                )
                .as_bytes(),
            )
        })
        .collect();
    assert!(results[..4].iter().all(Result::is_ok));
    assert!(matches!(&results[4], Err(error) if !error.poisons_backend));
}

#[test]
fn chat_decoder_rejects_invalid_buffered_tool_calls_at_finish() {
    for (arguments, name) in [
        (r#"{\"city\": "#, "get_weather"), // truncated JSON
        ("[1,2]", "get_weather"),          // not an object
        ("{}", ""),                        // no function name
        ("{}", "bad name"),                // invalid name charset
    ] {
        let mut decoder = ChatCompletionsDecoder::new(&[1; 32], weather_policy());
        decoder
            .decode(
                format!(
                    r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"c","function":{{"name":"{name}","arguments":"{arguments}"}}}}]}}}}]}}"#
                )
                .as_bytes(),
            )
            .unwrap();
        decoder
            .decode(br#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#)
            .unwrap();
        decoder.decode(b"[DONE]").unwrap();
        let error = decoder.finish().expect_err(arguments);
        assert!(error.contains("invalid tool call"), "{error}");
    }
}

fn replay(events: &[JobEvent]) -> ([u8; 32], u64) {
    let mut acc = CommitmentAccumulator::new();
    for event in events {
        if let JobEvent::Output(chunk) = event {
            acc.update(chunk);
        }
    }
    acc.finalize()
}

#[tokio::test]
async fn chat_sse_streams_text_then_commits_tool_calls_in_signed_receipt() {
    let (events, receipt) = exercise_raw_chat_sse(concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Let me \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"check.\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_t\",\"type\":\"function\",\"function\":{\"name\":\"get_time\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"Austin\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ).as_bytes())
    .await;

    let outputs: Vec<&OutputChunk> = events
        .iter()
        .filter_map(|event| match event {
            JobEvent::Output(chunk) => Some(chunk),
            _ => None,
        })
        .collect();
    let kinds: Vec<&str> = outputs.iter().map(|chunk| chunk.kind.as_str()).collect();
    assert_eq!(kinds, ["token", "token", "tool_call", "tool_call"]);
    assert_eq!(
        outputs.iter().map(|chunk| chunk.seq).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    let first: ToolCall = serde_json::from_slice(&outputs[2].data).unwrap();
    let second: ToolCall = serde_json::from_slice(&outputs[3].data).unwrap();
    assert_eq!(
        (first.id.as_str(), first.function.name.as_str()),
        ("call_w", "get_weather")
    );
    assert_eq!(
        (second.id.as_str(), second.function.name.as_str()),
        ("call_t", "get_time")
    );

    let Some(JobEvent::Final { result, error }) = events.last() else {
        panic!("missing terminal event");
    };
    assert!(error.is_none(), "{error:?}");
    assert_eq!(result.completion, Completion::ToolCalls);
    receipt.verify().expect("signed tool-call receipt");
    assert_eq!(receipt.result.completion, Completion::ToolCalls);
    assert_eq!(
        (
            receipt.result.output_commitment,
            receipt.result.output_chunk_count
        ),
        replay(&events)
    );
}

#[tokio::test]
async fn chat_sse_invalid_tool_arguments_fail_closed_over_committed_text() {
    let (events, receipt) = exercise_raw_chat_sse(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{oops\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ).as_bytes())
    .await;
    assert!(events.iter().all(|event| !matches!(
        event,
        JobEvent::Output(chunk) if chunk.kind == OUTPUT_CHUNK_KIND_TOOL_CALL
    )));
    let Some(JobEvent::Final { result, error }) = events.last() else {
        panic!("missing terminal event");
    };
    assert_eq!(result.completion, Completion::Error);
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("invalid tool call")),
        "{error:?}"
    );
    receipt.verify().unwrap();
    assert_eq!(
        receipt.result.output_chunk_count, 1,
        "only the committed text chunk"
    );
}

#[tokio::test]
async fn chat_sse_requires_done_sentinel() {
    let (events, receipt) = exercise_raw_chat_sse(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
    )
    .await;
    let Some(JobEvent::Final { result, error }) = events.last() else {
        panic!("missing terminal event");
    };
    assert_eq!(result.completion, Completion::Error);
    assert!(
        error.as_deref().is_some_and(|e| e.contains("[DONE]")),
        "{error:?}"
    );
    assert_eq!(receipt.result.completion, Completion::Error);
}

#[tokio::test]
async fn cancellation_while_tool_calls_buffer_emits_no_partial_call() {
    use tokio::io::AsyncWriteExt as _;

    const PART_ONE: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"one\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"ci\"}}]}}]}\n\n";
    const PART_TWO: &[u8] = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"ty\\\":1}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let headers = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            PART_ONE.len() + PART_TWO.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(PART_ONE).await.unwrap();
        socket.flush().await.unwrap();
        let _ = release_rx.await;
        let _ = socket.write_all(PART_TWO).await;
        let _ = socket.shutdown().await;
    });

    let manifest_hash = [0x62; 32];
    let (handle, producer) = JobHandle::new(JobId(manifest_hash));
    let mut stream = Box::pin(run_inference(
        reqwest::Client::new(),
        test_loaded_model(port, tokio::spawn(std::future::pending::<()>())),
        CompletionRequest {
            body: serde_json::json!({"stream": true}),
            endpoint: CHAT_COMPLETIONS_ENDPOINT,
        },
        manifest_hash,
        producer,
        NodeIdentity::generate(),
        InferenceTimeouts {
            first_token: Duration::from_secs(5),
            idle: Duration::from_secs(5),
        },
        ChatCompletionsDecoder::new(&manifest_hash, weather_policy()),
    ));
    let first = stream.next().await.expect("first text chunk");
    assert!(matches!(&first, JobEvent::Output(chunk) if chunk.kind == "token"));
    handle.cancel();
    let _ = release_tx.send(());
    let rest: Vec<JobEvent> = stream.collect().await;
    assert!(
        rest.iter()
            .all(|event| !matches!(event, JobEvent::Output(_))),
        "no chunk may be committed after cancellation"
    );
    let Some(JobEvent::Final { result, .. }) = rest.last() else {
        panic!("missing terminal event");
    };
    assert_eq!(result.completion, Completion::Cancelled);
    assert_eq!(result.output_chunk_count, 1);
    let receipt = handle.finish().await.expect("cancelled receipt");
    receipt.verify().unwrap();
    server.abort();
}

/// A raw backend that waits `header_delay` before answering (llama-server
/// may hold the headers until prefill finishes), then writes each step after
/// its delay. With `hold_open` the socket then stays open and silent. The
/// body is close-delimited, so no length is needed up front.
async fn run_scripted_backend(
    header_delay: Duration,
    steps: Vec<(Duration, &'static [u8])>,
    hold_open: bool,
    timeouts: InferenceTimeouts,
) -> (Vec<JobEvent>, Arc<LoadedModel>, Duration) {
    run_scripted_backend_with(
        NATIVE_COMPLETION_ENDPOINT,
        NativeCompletionDecoder::default(),
        header_delay,
        steps,
        hold_open,
        timeouts,
    )
    .await
}

/// [`run_scripted_backend`] for either endpoint's decoder.
async fn run_scripted_backend_with<D: SseFrameDecoder>(
    endpoint: &'static str,
    decoder: D,
    header_delay: Duration,
    steps: Vec<(Duration, &'static [u8])>,
    hold_open: bool,
    timeouts: InferenceTimeouts,
) -> (Vec<JobEvent>, Arc<LoadedModel>, Duration) {
    use tokio::io::AsyncWriteExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                return;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        tokio::time::sleep(header_delay).await;
        let headers =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        if socket.write_all(headers.as_bytes()).await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        for (delay, bytes) in steps {
            tokio::time::sleep(delay).await;
            if socket.write_all(bytes).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        if hold_open {
            std::future::pending::<()>().await;
        }
        let _ = socket.shutdown().await;
    });

    let model = test_loaded_model(port, tokio::spawn(std::future::pending::<()>()));
    let manifest_hash = [0x63; 32];
    let (_handle, producer) = JobHandle::new(JobId(manifest_hash));
    let started = std::time::Instant::now();
    let events = run_inference(
        reqwest::Client::new(),
        Arc::clone(&model),
        CompletionRequest {
            body: serde_json::json!({"prompt": "long prompt", "stream": true}),
            endpoint,
        },
        manifest_hash,
        producer,
        NodeIdentity::generate(),
        timeouts,
        decoder,
    )
    .collect::<Vec<_>>()
    .await;
    let elapsed = started.elapsed();
    server.abort();
    (events, model, elapsed)
}

const SCRIPTED_TOKEN_A: &[u8] = b"data: {\"content\":\"A\",\"stop\":false}\n\n";
const SCRIPTED_TOKEN_B_STOP: &[u8] =
    b"data: {\"content\":\"B\",\"stop\":true,\"stop_type\":\"eos\"}\n\n";

fn final_of(events: &[JobEvent]) -> (&JobResult, Option<&str>) {
    match events.last() {
        Some(JobEvent::Final { result, error }) => (result, error.as_deref()),
        other => panic!("expected a terminal event, got {other:?}"),
    }
}

#[tokio::test]
async fn native_usage_comes_from_the_terminal_frame_or_defaults_to_zero() {
    const PARTIAL_WITH_USAGE: &[u8] =
        b"data: {\"content\":\"A\",\"stop\":false,\"tokens_evaluated\":999,\"tokens_predicted\":999}\n\n";
    for (terminal, prompt_tokens, completion_tokens) in [
        (
            &b"data: {\"stop\":true,\"tokens_evaluated\":15,\"tokens_predicted\":7,\"timings\":{\"prompt_n\":1,\"predicted_n\":2}}\n\n"[..],
            15, 7,
        ),
        (
            &b"data: {\"stop\":true,\"timings\":{\"prompt_n\":12,\"predicted_n\":4}}\n\n"[..],
            12, 4,
        ),
        (SCRIPTED_TOKEN_B_STOP, 0, 0),
    ] {
        let (events, _, _) = run_scripted_backend(
            Duration::ZERO,
            vec![(Duration::ZERO, PARTIAL_WITH_USAGE), (Duration::ZERO, terminal)],
            false,
            InferenceTimeouts {
                first_token: Duration::from_secs(2),
                idle: Duration::from_secs(1),
            },
        )
        .await;
        let (result, error) = final_of(&events);
        assert_eq!(error, None);
        assert_eq!(result.completion, Completion::Stop);
        assert_eq!(result.metrics.prompt_tokens, prompt_tokens);
        assert_eq!(result.metrics.completion_tokens, completion_tokens);
    }
}

#[test]
fn chat_decoder_accepts_usage_on_a_finish_chunk() {
    let mut decoder = chat_decoder();
    let frame = decoder.decode(
        br#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":21,"completion_tokens":0}}"#,
    ).unwrap();
    assert_eq!(
        frame.usage,
        Some(TokenUsage {
            prompt_tokens: Some(21),
            completion_tokens: Some(0),
        })
    );
    assert!(decoder.decode(b"[DONE]").unwrap().terminal);
    assert_eq!(decoder.finish().unwrap().completion, Completion::Stop);
}

#[test]
fn first_token_budget_defaults_and_never_undercuts_the_idle_timeout() {
    let config = LlamaCppConfig::default();
    assert_eq!(config.first_token_timeout, Duration::from_secs(180));
    assert_eq!(config.per_request_idle_timeout, Duration::from_secs(30));
    let misconfigured = InferenceTimeouts {
        first_token: Duration::from_millis(10),
        idle: Duration::from_secs(1),
    };
    assert_eq!(misconfigured.first_token_budget(), Duration::from_secs(1));
}

#[tokio::test]
async fn prefill_longer_than_the_idle_timeout_is_not_a_hang() {
    // The first token takes 3x the inter-token threshold (a long prompt),
    // then tokens flow normally: the job must succeed.
    let (events, model, _) = run_scripted_backend(
        Duration::ZERO,
        vec![
            (Duration::from_millis(600), SCRIPTED_TOKEN_A),
            (Duration::from_millis(20), SCRIPTED_TOKEN_B_STOP),
        ],
        false,
        InferenceTimeouts {
            first_token: Duration::from_secs(5),
            idle: Duration::from_millis(200),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Stop, "{error:?}");
    assert_eq!(result.output_chunk_count, 2);
    assert!(
        !*model.kill.borrow(),
        "a healthy prefill must not kill the child"
    );
}

#[tokio::test]
async fn response_headers_held_through_prefill_use_the_first_token_budget() {
    let (events, model, _) = run_scripted_backend(
        Duration::from_millis(600),
        vec![(Duration::ZERO, SCRIPTED_TOKEN_B_STOP)],
        false,
        InferenceTimeouts {
            first_token: Duration::from_secs(5),
            idle: Duration::from_millis(200),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Stop, "{error:?}");
    assert!(!*model.kill.borrow());
}

#[tokio::test]
async fn no_first_token_within_the_budget_is_a_prefill_timeout_and_kills_the_child() {
    for header_delay in [Duration::ZERO, Duration::from_secs(30)] {
        let (events, model, elapsed) = run_scripted_backend(
            header_delay,
            Vec::new(),
            true,
            InferenceTimeouts {
                first_token: Duration::from_millis(400),
                idle: Duration::from_millis(100),
            },
        )
        .await;
        let (result, error) = final_of(&events);
        assert_eq!(result.completion, Completion::Error);
        let error = error.unwrap_or_default();
        assert!(
            error.contains("prefill timeout"),
            "{header_delay:?}: {error}"
        );
        assert!(
            elapsed >= Duration::from_millis(400) && elapsed < Duration::from_secs(5),
            "{header_delay:?}: the first-token budget, not the idle timeout, decides ({elapsed:?})"
        );
        assert!(*model.kill.borrow(), "a wedged prefill must kill the child");
    }
}

#[tokio::test]
async fn a_stall_after_the_first_token_uses_the_idle_timeout() {
    let (events, model, elapsed) = run_scripted_backend(
        Duration::ZERO,
        vec![(Duration::ZERO, SCRIPTED_TOKEN_A)],
        true,
        InferenceTimeouts {
            first_token: Duration::from_secs(30),
            idle: Duration::from_millis(200),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Error);
    assert_eq!(result.output_chunk_count, 1);
    assert!(
        error.unwrap_or_default().contains("hang detected"),
        "{error:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "mid-stream hangs must not wait for the prefill budget ({elapsed:?})"
    );
    assert!(*model.kill.borrow());
}

// --- The watchdog deadline moves only on decoded generation progress -------

const NATIVE_EMPTY_FRAME: &[u8] = b"data: {\"content\":\"\",\"stop\":false}\n\n";
const SSE_COMMENT: &[u8] = b": keepalive\n\n";
const CHAT_ROLE_ONLY: &[u8] =
    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null},\"finish_reason\":null}]}\n\n";
const CHAT_EMPTY_CONTENT: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n";
const CHAT_TEXT: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
const CHAT_STOP: &[u8] =
    b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn chat_decoder() -> ChatCompletionsDecoder {
    ChatCompletionsDecoder::new(&[0x63; 32], weather_policy())
}

fn repeated(step: Duration, bytes: &'static [u8], count: usize) -> Vec<(Duration, &'static [u8])> {
    vec![(step, bytes); count]
}

#[test]
fn only_generation_progress_counts_for_the_watchdog() {
    let mut native = NativeCompletionDecoder::default();
    assert!(
        !native
            .decode(br#"{"content":"","stop":false}"#)
            .unwrap()
            .progress
    );
    assert!(
        native
            .decode(br#"{"content":"A","stop":false}"#)
            .unwrap()
            .progress
    );
    assert!(
        native
            .decode(br#"{"content":"","stop":true}"#)
            .unwrap()
            .progress
    );

    let mut chat = chat_decoder();
    for frame in [
        r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"content":""}}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":0}}"#,
    ] {
        assert!(!chat.decode(frame.as_bytes()).unwrap().progress, "{frame}");
    }
    for frame in [
        r#"{"choices":[{"delta":{"content":"x"}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"get_weather","arguments":""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        "[DONE]",
    ] {
        assert!(chat.decode(frame.as_bytes()).unwrap().progress, "{frame}");
    }
}

#[tokio::test]
async fn native_empty_frames_do_not_end_the_prefill_budget() {
    // An empty frame arrives during prefill; the first real token comes
    // 3x the idle threshold later. Before the fix the empty frame switched
    // the watchdog to the 200 ms idle timeout and killed the request.
    let (events, model, _) = run_scripted_backend(
        Duration::ZERO,
        vec![
            (Duration::ZERO, NATIVE_EMPTY_FRAME),
            (Duration::from_millis(100), NATIVE_EMPTY_FRAME),
            (Duration::from_millis(500), SCRIPTED_TOKEN_A),
            (Duration::from_millis(20), SCRIPTED_TOKEN_B_STOP),
        ],
        false,
        InferenceTimeouts {
            first_token: Duration::from_secs(5),
            idle: Duration::from_millis(200),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Stop, "{error:?}");
    assert_eq!(result.output_chunk_count, 2);
    assert!(!*model.kill.borrow());
}

#[tokio::test]
async fn chat_role_only_and_empty_chunks_do_not_end_the_prefill_budget() {
    let (events, model, _) = run_scripted_backend_with(
        CHAT_COMPLETIONS_ENDPOINT,
        chat_decoder(),
        Duration::ZERO,
        vec![
            (Duration::ZERO, CHAT_ROLE_ONLY),
            (Duration::from_millis(100), CHAT_EMPTY_CONTENT),
            (Duration::from_millis(500), CHAT_TEXT),
            (Duration::from_millis(20), CHAT_STOP),
        ],
        false,
        InferenceTimeouts {
            first_token: Duration::from_secs(5),
            idle: Duration::from_millis(200),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Stop, "{error:?}");
    assert_eq!(result.output_chunk_count, 1);
    assert!(!*model.kill.borrow());
}

#[tokio::test]
async fn comments_and_partial_bytes_never_extend_the_idle_deadline() {
    // After the first token, a backend that only trickles SSE comments or
    // the bytes of a frame that never completes must still be declared hung
    // at the idle threshold, not kept alive by every byte.
    let timeouts = InferenceTimeouts {
        first_token: Duration::from_secs(30),
        idle: Duration::from_millis(400),
    };
    let comment_trickle = [(Duration::ZERO, SCRIPTED_TOKEN_A)]
        .into_iter()
        .chain(repeated(Duration::from_millis(100), SSE_COMMENT, 40))
        .collect::<Vec<_>>();
    let partial_trickle = [
        (Duration::ZERO, SCRIPTED_TOKEN_A),
        (Duration::from_millis(50), b"data: {\"content\":\"" as &[u8]),
    ]
    .into_iter()
    .chain(repeated(Duration::from_millis(100), b"x", 40))
    .collect::<Vec<_>>();
    for (name, steps) in [("comments", comment_trickle), ("partial", partial_trickle)] {
        let (events, model, elapsed) =
            run_scripted_backend(Duration::ZERO, steps, true, timeouts).await;
        let (result, error) = final_of(&events);
        assert_eq!(result.completion, Completion::Error, "{name}");
        assert_eq!(result.output_chunk_count, 1, "{name}");
        assert!(
            error.unwrap_or_default().contains("hang detected"),
            "{name}: {error:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2_500),
            "{name}: the trickle (4 s) must not extend the 400 ms idle deadline ({elapsed:?})"
        );
        assert!(*model.kill.borrow(), "{name}");
    }

    // Same discipline on the chat endpoint.
    let chat_trickle = [(Duration::ZERO, CHAT_TEXT)]
        .into_iter()
        .chain(repeated(Duration::from_millis(100), SSE_COMMENT, 40))
        .collect::<Vec<_>>();
    let (events, _, elapsed) = run_scripted_backend_with(
        CHAT_COMPLETIONS_ENDPOINT,
        chat_decoder(),
        Duration::ZERO,
        chat_trickle,
        true,
        timeouts,
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::Error);
    assert!(
        error.unwrap_or_default().contains("hang detected"),
        "{error:?}"
    );
    assert!(elapsed < Duration::from_millis(2_500), "{elapsed:?}");
}

#[tokio::test]
async fn streamed_tool_call_deltas_count_as_progress() {
    // A tool call streamed over 1.2 s, well past the 500 ms prefill budget,
    // with each delta inside the 300 ms idle threshold: it must complete.
    const CALL_START: &[u8] = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]}}]}\n\n";
    const ARGS: [&[u8]; 4] = [
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"ci\"}}]}}]}\n\n",
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"ty\\\":\"}}]}}]}\n\n",
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Aus\"}}]}}]}\n\n",
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"tin\\\"}\"}}]}}]}\n\n",
    ];
    const FINISH: &[u8] = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    let mut steps = vec![
        (Duration::ZERO, CHAT_ROLE_ONLY),
        (Duration::from_millis(100), CALL_START),
    ];
    steps.extend(
        ARGS.into_iter()
            .map(|args| (Duration::from_millis(250), args)),
    );
    steps.push((Duration::from_millis(100), FINISH));
    let (events, model, elapsed) = run_scripted_backend_with(
        CHAT_COMPLETIONS_ENDPOINT,
        chat_decoder(),
        Duration::ZERO,
        steps,
        false,
        InferenceTimeouts {
            first_token: Duration::from_millis(500),
            idle: Duration::from_millis(300),
        },
    )
    .await;
    let (result, error) = final_of(&events);
    assert_eq!(result.completion, Completion::ToolCalls, "{error:?}");
    assert!(elapsed > Duration::from_millis(500), "{elapsed:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        JobEvent::Output(chunk) if chunk.kind == phase_protocol::OUTPUT_CHUNK_KIND_TOOL_CALL
    )));
    assert!(!*model.kill.borrow());
}

#[tokio::test]
async fn slice_planned_loads_follow_the_active_plan_and_retire_stale_instances() {
    use crate::cluster::quorum::test_support::cluster;
    use crate::cluster::quorum::{SpawnPlan, QUORUM_REFUSAL_PREFIX};

    let cid = "6262626262626262626262626262626262626262626262626262626262626262";
    let cluster = cluster(cid, 3, &[4, 4]);
    let model_dir = tempfile::tempdir().unwrap();
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            model_dir: model_dir.path().to_path_buf(),
            cluster_quorum: Some(cluster.handle.clone()),
            ..LlamaCppConfig::default()
        },
    );
    let insert = |key: String, plan: Option<[u8; 32]>| {
        let mut model = Arc::into_inner(test_loaded_model(1, tokio::spawn(async {}))).unwrap();
        model.plan_fingerprint = plan;
        worker.inner.loaded_models.insert(key, Arc::new(model));
    };

    // Quorum not met: a loaded instance of the model is retired and the
    // load refused with the retryable quorum reason, before any spawn.
    cluster.poll().await;
    insert(cid.to_string(), Some([9; 32]));
    let Err(WorkerError::Other(reason)) = worker.ensure_loaded(cid, false, false).await else {
        panic!("a model without its quorum is not loaded");
    };
    assert!(reason.starts_with(QUORUM_REFUSAL_PREFIX), "{reason}");
    assert!(!worker.inner.loaded_models.contains_key(cid));
    // Embedding instances are never sliced: they take the ordinary path
    // (here: no model file).
    let Err(error) = worker.ensure_loaded(cid, true, false).await else {
        panic!("no model file");
    };
    assert!(
        !error.to_string().contains(QUORUM_REFUSAL_PREFIX),
        "{error}"
    );

    // Quorum met: an instance of the active plan is reused; one of an older
    // plan, or of a model that is not ready, is retired by the watcher.
    cluster.poll().await;
    let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(cid) else {
        panic!("ready");
    };
    insert(cid.to_string(), Some(plan.fingerprint()));
    assert_eq!(
        worker
            .ensure_loaded(cid, false, false)
            .await
            .unwrap()
            .plan_fingerprint,
        Some(plan.fingerprint())
    );
    let other = "7".repeat(64);
    let embedding = format!("{cid}\u{0}emb");
    insert(other.clone(), Some([9; 32]));
    insert(embedding.clone(), None);
    let _watcher = worker.watch_cluster_plans().expect("slice planning is on");
    cluster.poll().await;
    for _ in 0..200 {
        if !worker.inner.loaded_models.contains_key(&other) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!worker.inner.loaded_models.contains_key(&other));
    assert!(worker.inner.loaded_models.contains_key(cid));
    assert!(worker.inner.loaded_models.contains_key(&embedding));
}

#[tokio::test]
async fn idle_model_watcher_unloads_only_unused_models_after_timeout() {
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            idle_unload_timeout: Some(Duration::from_millis(60)),
            ..LlamaCppConfig::default()
        },
    );
    let (idle_model, idle_stopped) = fake_instance(None, 1, false);
    let (busy_model, busy_stopped) = fake_instance(None, 2, true);
    // Simulate supervisor reaping immediately when killed.
    drop(idle_stopped);
    drop(busy_stopped);

    worker
        .inner
        .loaded_models
        .insert("idle-model".to_string(), idle_model);
    worker
        .inner
        .loaded_models
        .insert("busy-model".to_string(), busy_model.clone());

    let watcher = worker.watch_idle_models().expect("idle watcher enabled");

    // Wait for idle_model to be unloaded while busy_model still has an active handle.
    for _ in 0..40 {
        if !worker.inner.loaded_models.contains_key("idle-model") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        !worker.inner.loaded_models.contains_key("idle-model"),
        "unused model must unload after idle timeout"
    );
    assert!(
        worker.inner.loaded_models.contains_key("busy-model"),
        "model with active in-flight reference must not unload"
    );

    // Once the active reference finishes, busy_model unloads too.
    drop(busy_model);
    for _ in 0..40 {
        if !worker.inner.loaded_models.contains_key("busy-model") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        !worker.inner.loaded_models.contains_key("busy-model"),
        "model must unload once its active job finishes and timeout elapses"
    );
    watcher.abort();
}

/// A fake instance with the given plan, instance id and offload flag whose
/// child "stops" when `stopped` is sent `true` (or dropped).
pub(super) fn fake_instance(
    plan: Option<[u8; 32]>,
    instance: u64,
    offloads: bool,
) -> (Arc<LoadedModel>, watch::Sender<bool>) {
    let (kill, _kill_rx) = watch::channel(false);
    let (stopped_tx, stopped) = watch::channel(false);
    let model = Arc::new(LoadedModel {
        port: 1,
        api_key: LlamaApiKey::generate().expect("test API key"),
        last_used: Mutex::new(Instant::now()),
        failed: Arc::new(Notify::new()),
        failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        kill,
        stopped,
        supervisor: tokio::spawn(async {}),
        residency: Arc::new(Residency::healthy(
            "fake",
            false,
            offloads,
            SystemTime::now(),
        )),
        plan_fingerprint: plan,
        instance,
        uses_rpc_offload: offloads,
        rpc_attachment_probe: None,
    });
    (model, stopped_tx)
}

#[tokio::test]
async fn static_public_rpc_never_proves_helper_consent() {
    use crate::registry::PublicTextPlacement::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    let cid = "6262626262626262626262626262626262626262626262626262626262626262";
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
                    vec![phase_net::PeerId::random()],
                    rpc_peers::RpcPeerTunnelConfig::default(),
                )
                .unwrap(),
            ),
            rpc_cluster_gate: Some(RpcClusterGate::new(|| true)),
            ..Default::default()
        },
    );
    assert_eq!(worker.public_text_placement(cid), Unavailable);
    let attached = Arc::new(AtomicBool::new(false));
    let attached_probe = attached.clone();
    let (model, _stopped) = fake_instance(None, 1, true);
    let mut model = Arc::into_inner(model).unwrap();
    model.rpc_attachment_probe = Some(Arc::new(move || attached_probe.load(Ordering::Acquire)));
    let model = Arc::new(model);
    worker.inner.loaded_models.insert(cid.into(), model.clone());
    assert_eq!(worker.public_text_placement(cid), Unavailable);
    attached.store(true, Ordering::Release);
    assert_eq!(worker.public_text_placement(cid), Unavailable);
    assert_eq!(worker.public_text_placement("other-cid"), Unavailable);
    attached.store(false, Ordering::Release);
    assert_eq!(worker.public_text_placement(cid), Unavailable);
    attached.store(true, Ordering::Release);
    model.residency.mark_down();
    assert_eq!(worker.public_text_placement(cid), Unavailable);
}

#[tokio::test]
async fn local_only_never_loads_or_serves_on_trusted_circle_helpers() {
    use crate::cluster::quorum::test_support::cluster;
    use crate::router::LOCAL_ONLY_REFUSAL_PREFIX;

    let cid = "6363636363636363636363636363636363636363636363636363636363636363";
    let model_dir = tempfile::tempdir().unwrap();
    let worker_with = |quorum| {
        LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                model_dir: model_dir.path().to_path_buf(),
                cluster_quorum: Some(quorum),
                ..LlamaCppConfig::default()
            },
        )
    };

    // The active plan uses helpers (it may have changed since routing):
    // refused before anything is spawned.
    let sharded = cluster(cid, 3, &[4, 4]);
    sharded.poll().await;
    sharded.poll().await;
    let worker = worker_with(sharded.handle.clone());
    let Err(WorkerError::Other(reason)) = worker.ensure_loaded(cid, false, true).await else {
        panic!("a local-only load of a helper plan is refused");
    };
    assert!(reason.starts_with(LOCAL_ONLY_REFUSAL_PREFIX), "{reason}");
    assert!(worker.inner.loaded_models.is_empty());
    // The same request without the posture proceeds to load (here: no file).
    assert!(matches!(
        worker.ensure_loaded(cid, false, false).await,
        Err(WorkerError::ArtifactUnavailable(_))
    ));

    // A plan this device holds alone satisfies local-only.
    let alone = cluster(cid, 64, &[]);
    alone.poll().await;
    let worker = worker_with(alone.handle.clone());
    assert!(matches!(
        worker.ensure_loaded(cid, false, true).await,
        Err(WorkerError::ArtifactUnavailable(_))
    ));

    // Configured (unplanned) offload is refused too.
    let configured = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            model_dir: model_dir.path().to_path_buf(),
            rpc_servers: vec!["127.0.0.1:50052".to_string()],
            ..LlamaCppConfig::default()
        },
    );
    let Err(WorkerError::Other(reason)) = configured.ensure_loaded(cid, false, true).await else {
        panic!("configured offload is refused for local-only");
    };
    assert!(reason.starts_with(LOCAL_ONLY_REFUSAL_PREFIX), "{reason}");

    // And the instance that would actually serve is checked last.
    let (offloading, _stopped) = fake_instance(None, 1, true);
    assert!(require_local_instance(&offloading, true).is_err());
    assert!(require_local_instance(&offloading, false).is_ok());
    let (local, _stopped) = fake_instance(None, 2, false);
    assert!(require_local_instance(&local, true).is_ok());
}

#[tokio::test]
async fn retiring_an_old_instance_never_removes_its_replacement() {
    let worker = LlamaCppWorker::new(NodeIdentity::generate(), LlamaCppConfig::default());
    let (replacement, _stopped) = fake_instance(Some([2; 32]), 7, false);
    worker
        .inner
        .loaded_models
        .insert("model".to_string(), replacement);

    // A retirement decided for the older instance 6 finds instance 7.
    assert!(!retire_instance(&worker.inner, "model", 6));
    assert_eq!(worker.inner.loaded_models.get("model").unwrap().instance, 7);
    assert!(worker.inner.retiring.lock().unwrap().is_empty());

    assert!(retire_instance(&worker.inner, "model", 7));
    assert!(worker.inner.loaded_models.is_empty());
    assert_eq!(worker.inner.retiring.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_load_waits_for_retired_children_to_stop_before_spawning() {
    use crate::cluster::quorum::test_support::cluster;

    let cid = "6464646464646464646464646464646464646464646464646464646464646464";
    let alone = cluster(cid, 64, &[]);
    alone.poll().await;
    let model_dir = tempfile::tempdir().unwrap();
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            model_dir: model_dir.path().to_path_buf(),
            cluster_quorum: Some(alone.handle.clone()),
            ..LlamaCppConfig::default()
        },
    );
    let (old, stopped) = fake_instance(Some([1; 32]), 3, false);
    worker
        .inner
        .loaded_models
        .insert("retired".to_string(), old);
    assert!(retire_instance(&worker.inner, "retired", 3));

    let stops_after = Duration::from_millis(300);
    tokio::spawn(async move {
        tokio::time::sleep(stops_after).await;
        let _ = stopped.send(true);
    });
    let started = Instant::now();
    // The load gets as far as resolving the model file, after the retired
    // child has stopped.
    assert!(matches!(
        worker.ensure_loaded(cid, false, false).await,
        Err(WorkerError::ArtifactUnavailable(_))
    ));
    assert!(started.elapsed() >= stops_after - Duration::from_millis(50));
    assert!(worker.inner.retiring.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_generation_counts_as_in_use_until_its_stream_ends_or_drops() {
    use crate::cluster::quorum::test_support::cluster;

    let cid = "6565656565656565656565656565656565656565656565656565656565656565";
    let alone = cluster(cid, 64, &[]);
    alone.poll().await;
    let events = || -> JobStream {
        let progress = || {
            JobEvent::Progress(phase_protocol::ProgressUpdate {
                kind: "first_token".to_string(),
                fraction: None,
                message: None,
            })
        };
        Box::pin(futures::stream::iter([progress(), progress()]))
    };

    let mut stream = stream_holding_generation(events(), Some(alone.handle.begin_generation(cid)));
    assert_eq!(alone.handle.generations_in_flight(cid), 1);
    assert!(futures::StreamExt::next(&mut stream).await.is_some());
    assert_eq!(alone.handle.generations_in_flight(cid), 1, "mid-stream");
    while futures::StreamExt::next(&mut stream).await.is_some() {}
    assert_eq!(alone.handle.generations_in_flight(cid), 0, "finished");

    let stream = stream_holding_generation(events(), Some(alone.handle.begin_generation(cid)));
    assert_eq!(alone.handle.generations_in_flight(cid), 1);
    drop(stream);
    assert_eq!(alone.handle.generations_in_flight(cid), 0, "dropped");
}

/// A value left behind would keep the model from ever being repacked.
#[tokio::test]
async fn an_abandoned_load_no_longer_counts_as_loading() {
    use crate::cluster::quorum::{test_support::cluster, PublicQuorumState};

    let cid = "6767676767676767676767676767676767676767676767676767676767676767";
    let alone = cluster(cid, 64, &[]);
    alone.poll().await;
    let SpawnPlan::Ready(plan) = alone.handle.spawn_plan(cid) else {
        panic!("ready");
    };
    let state = || alone.handle.snapshot()[0].state;

    let quorum = alone.handle.clone();
    let load = tokio::spawn(async move {
        quorum.report_loading(cid, plan.fingerprint());
        let _report = QuorumLoadReport {
            quorum: quorum.clone(),
            model_cid: cid.to_string(),
            fingerprint: plan.fingerprint(),
        };
        std::future::pending::<()>().await;
    });
    while state() != PublicQuorumState::Loading {
        tokio::task::yield_now().await;
    }
    load.abort();
    assert!(load.await.unwrap_err().is_cancelled());
    assert_eq!(state(), PublicQuorumState::Ready);
}

/// An absolute stand-in llama-server path for command-building tests.
/// `/opt/...` is not absolute on Windows, so Windows needs a drive path.
fn test_llama_binary() -> &'static Path {
    if cfg!(windows) {
        Path::new(r"C:\opt\llama\llama-server.exe")
    } else {
        Path::new("/opt/llama/llama-server")
    }
}

#[test]
fn image_data_url_validates_allowed_magic_bytes_and_rejects_svg_or_mismatches() {
    // 1x1 PNG (starts with 0x89 'P' 'N' 'G' \r \n 0x1a \n)
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    assert_eq!(
        image_data_url_from_base64(png_b64).unwrap(),
        format!("data:image/png;base64,{png_b64}")
    );
    assert_eq!(
        image_data_url_from_base64(&format!("data:image/png;base64,{png_b64}")).unwrap(),
        format!("data:image/png;base64,{png_b64}")
    );
    // Declared MIME mismatch must fail closed.
    assert!(image_data_url_from_base64(&format!("data:image/jpeg;base64,{png_b64}")).is_err());

    // Valid JPEG magic (FF D8 FF E0 ...)
    let jpeg_b64 = "/9j/4AAQSkZJRgABAQEASABIAAD/";
    assert_eq!(
        image_data_url_from_base64(jpeg_b64).unwrap(),
        format!("data:image/jpeg;base64,{jpeg_b64}")
    );

    // Valid GIF89a magic
    let gif_b64 = "R0lGODlhAQABAAAAACw=";
    assert_eq!(
        image_data_url_from_base64(gif_b64).unwrap(),
        format!("data:image/gif;base64,{gif_b64}")
    );

    // WebP magic (RIFF....WEBP) must fail closed clearly because llama-server's
    // stb_image decoder does not support WebP.
    let webp_b64 = "UklGRh4AAABXRUJQVlA4";
    let webp_raw_err = image_data_url_from_base64(webp_b64).unwrap_err();
    assert!(webp_raw_err.contains("WebP"));
    let webp_url_err =
        image_data_url_from_base64(&format!("data:image/webp;base64,{webp_b64}")).unwrap_err();
    assert!(webp_url_err.contains("WebP"));

    // SVG / HTML / arbitrary text must be rejected.
    let svg_b64 = "PHN2ZyBvbmxvYWQ9YWxlcnQoMSk+PC9zdmc+";
    assert!(image_data_url_from_base64(svg_b64).is_err());
    assert!(image_data_url_from_base64(&format!("data:image/svg+xml;base64,{svg_b64}")).is_err());
    assert!(image_data_url_from_base64("not-valid-base64!!!").is_err());
}

#[test]
fn extract_llama_error_type_keeps_safe_tokens_only() {
    assert_eq!(
        extract_llama_error_type(
            br#"{"error":{"code":500,"message":"Failed to load image /tmp/secret","type":"server_error"}}"#
        )
        .as_deref(),
        Some("server_error")
    );
    assert_eq!(
        extract_llama_error_type(
            br#"{"error":{"type":"exceed_context_size_error","message":"n_ctx"}}"#
        )
        .as_deref(),
        Some("exceed_context_size_error")
    );
    // Reject spaces, paths, or overly long strings that could leak data.
    assert_eq!(
        extract_llama_error_type(br#"{"error":{"type":"bad /secret/path"}}"#),
        None
    );
    assert_eq!(extract_llama_error_type(b"not json"), None);
}

#[test]
fn openai_chat_message_encodes_multimodal_images_as_content_parts() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let msg = phase_protocol::ChatMessage {
        role: ChatRole::User,
        content: "What is in this screenshot?".to_string(),
        images: vec![png_b64.to_string()],
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
    };
    let encoded = openai_chat_message(&msg).unwrap();
    let parts = encoded["content"]
        .as_array()
        .expect("multimodal content array");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[0]["text"], "What is in this screenshot?");
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(
        parts[1]["image_url"]["url"],
        format!("data:image/png;base64,{png_b64}")
    );
}

#[test]
fn llama_server_command_attaches_companion_mmproj_or_disables_auto_download() {
    let dir = tempfile::TempDir::new().unwrap();
    let model = dir.path().join("abcdef.gguf");
    std::fs::write(&model, b"GGUF\x03\x00\x00\x00weights").unwrap();
    let key = LlamaApiKey::generate().unwrap();

    // Without companion mmproj -> passes --no-mmproj-auto
    let cmd_text = llama_server_command(
        test_llama_binary(),
        &model,
        18080,
        &key,
        99,
        8192,
        &[],
        false,
        &[],
        None,
        false,
    )
    .unwrap();
    let args_text: Vec<String> = cmd_text
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args_text.iter().any(|a| a == "--no-mmproj-auto"));
    assert!(!args_text.iter().any(|a| a == "--mmproj"));

    // With companion mmproj -> passes --mmproj <path>
    let mmproj = dir.path().join("abcdef.mmproj.gguf");
    std::fs::write(&mmproj, b"GGUF\x03\x00\x00\x00projector").unwrap();
    let cmd_vision = llama_server_command(
        test_llama_binary(),
        &model,
        18080,
        &key,
        99,
        8192,
        &[],
        false,
        &[],
        None,
        false,
    )
    .unwrap();
    let args_vision: Vec<String> = cmd_vision
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let idx = args_vision
        .iter()
        .position(|a| a == "--mmproj")
        .expect("--mmproj flag present");
    assert_eq!(args_vision[idx + 1], mmproj.to_string_lossy());
    assert!(!args_vision.iter().any(|a| a == "--no-mmproj-auto"));
}

#[tokio::test]
async fn unload_idle_other_models_preserves_target_busy_and_embeddings() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("model-a.gguf"), b"GGUF").unwrap();
    std::fs::write(dir.path().join("model-b.gguf"), b"GGUF").unwrap();
    std::fs::write(dir.path().join("model-busy.gguf"), b"GGUF").unwrap();

    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_binary_path: test_llama_binary().to_path_buf(),
            model_dir: dir.path().to_path_buf(),
            ..Default::default()
        },
    );

    let make_stop_aware = |port: u16, instance: u64, model_id: &str, emb: bool| {
        let (kill, mut kill_rx) = watch::channel(false);
        let (stopped_tx, stopped) = watch::channel(false);
        let supervisor = tokio::spawn(async move {
            let _ = kill_rx.wait_for(|v| *v).await;
            let _ = stopped_tx.send(true);
        });
        Arc::new(LoadedModel {
            port,
            api_key: LlamaApiKey::generate().expect("test API key"),
            last_used: Mutex::new(Instant::now()),
            failed: Arc::new(Notify::new()),
            failed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            kill,
            stopped,
            supervisor,
            residency: Arc::new(Residency::healthy(model_id, emb, false, SystemTime::now())),
            plan_fingerprint: None,
            instance,
            uses_rpc_offload: false,
            rpc_attachment_probe: None,
        })
    };

    let idle_a = make_stop_aware(19101, 1, "model-a", false);
    let target_b = make_stop_aware(19102, 2, "model-b", false);
    let busy_c = make_stop_aware(19103, 3, "model-busy", false);
    let emb_a = make_stop_aware(19104, 4, "model-a", true);

    worker
        .inner
        .loaded_models
        .insert("model-a".to_string(), idle_a);
    worker
        .inner
        .loaded_models
        .insert("model-b".to_string(), target_b);
    worker
        .inner
        .loaded_models
        .insert("model-busy".to_string(), busy_c.clone());
    worker
        .inner
        .loaded_models
        .insert("model-a\u{0}emb".to_string(), emb_a);

    // Activating an unavailable model must fail without evicting warm models.
    let err = worker
        .activate_model("does-not-exist", false, true)
        .await
        .expect_err("missing model should fail");
    assert!(matches!(err, WorkerError::ArtifactUnavailable(_)));
    assert!(worker.inner.loaded_models.contains_key("model-a"));

    // Activating already-warm model-b unloads idle model-a, while keeping
    // model-b, in-flight model-busy (strong_count == 2), and embedding model.
    worker
        .activate_model("model-b", false, true)
        .await
        .expect("activate already-warm model-b");
    assert!(!worker.inner.loaded_models.contains_key("model-a"));
    assert!(worker.inner.loaded_models.contains_key("model-b"));
    assert!(worker.inner.loaded_models.contains_key("model-busy"));
    assert!(worker.inner.loaded_models.contains_key("model-a\u{0}emb"));

    // Once the in-flight handle drops, unloading all idle models evicts both
    // model-b and model-busy, still leaving the embedding instance intact.
    drop(busy_c);
    let unloaded = worker.unload_idle_other_models(None).await;
    assert_eq!(unloaded, 2);
    assert!(!worker.inner.loaded_models.contains_key("model-b"));
    assert!(!worker.inner.loaded_models.contains_key("model-busy"));
    assert!(worker.inner.loaded_models.contains_key("model-a\u{0}emb"));
}

#[tokio::test]
async fn retire_conflicting_rpc_models_pre_evicts_only_other_rpc_instances() {
    let dir = tempfile::tempdir().unwrap();
    let worker = LlamaCppWorker::new(
        NodeIdentity::generate(),
        LlamaCppConfig {
            server_binary_path: test_llama_binary().to_path_buf(),
            model_dir: dir.path().to_path_buf(),
            ..Default::default()
        },
    );

    let (rpc_old, _tx1) = fake_instance(Some([1u8; 32]), 1, true);
    let (local_only, _tx2) = fake_instance(None, 2, false);
    let (rpc_unmanaged, _tx3) = fake_instance(None, 3, true);
    let (rpc_same, _tx4) = fake_instance(Some([2u8; 32]), 4, true);

    worker
        .inner
        .loaded_models
        .insert("model-old-rpc".to_string(), rpc_old.clone());
    worker
        .inner
        .loaded_models
        .insert("model-local".to_string(), local_only.clone());
    worker
        .inner
        .loaded_models
        .insert("model-unmanaged-rpc".to_string(), rpc_unmanaged.clone());
    worker
        .inner
        .loaded_models
        .insert("model-incoming".to_string(), rpc_same.clone());

    let retired = retire_conflicting_rpc_models(&worker.inner, "model-incoming", "model-incoming");
    assert_eq!(retired, 1);
    assert!(
        !worker.inner.loaded_models.contains_key("model-old-rpc"),
        "previous slice-planned RPC model must be evicted before opening new helper RPC tunnels"
    );
    assert!(rpc_old.is_failed());
    assert!(
        worker.inner.loaded_models.contains_key("model-local"),
        "non-RPC local model must remain warm"
    );
    assert!(
        worker
            .inner
            .loaded_models
            .contains_key("model-unmanaged-rpc"),
        "unmanaged static RPC model must stay governed by max_loaded_models"
    );
    assert!(worker.inner.loaded_models.contains_key("model-incoming"));
}

/// Two nodes on one host: a coordinator that shares slices and a helper that
/// hydrates from it, plus a model file with one indexed tensor per layer.
struct SliceSharingPair {
    dir: tempfile::TempDir,
    _node_gate: tokio::sync::SemaphorePermit<'static>,
    helper_net: Arc<phase_net::Discovery>,
    helper_peer: phase_net::PeerId,
    coordinator: NodeIdentity,
    offload: rpc_peers::RpcPeerOffload,
    context: SliceHydrationContext,
    model_path: PathBuf,
    model_cid: String,
    tensors: Vec<crate::shard_plan::SliceTensorEntry>,
    /// The source each manifest named, in the order the helper received them.
    sources: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

const SHARED_LAYERS: u32 = 4;

impl SliceSharingPair {
    async fn start() -> Self {
        use crate::shard_worker::shard_rpc_test_support::*;

        let node_gate = two_node_gate().await;
        let dir = tempfile::tempdir().unwrap();
        let coordinator = NodeIdentity::generate();
        let helper = NodeIdentity::generate();
        let coordinator_net = discovery_for(&coordinator);
        let helper_net = discovery_for(&helper);
        connect(&coordinator_net, &helper_net).await;
        let helper_peer = *helper_net.local_peer_id();

        // Layer tensors of uneven size, one right after the other.
        let mut file = b"GGUF\x03\0\0\0".to_vec();
        let mut tensors = Vec::new();
        for layer in 0..SHARED_LAYERS {
            let size = 200 * 1024 + 4099 * layer as usize;
            let bytes: Vec<u8> = (0..size)
                .map(|at| (at.wrapping_mul(31) ^ (layer as usize * 97) ^ (at >> 8)) as u8)
                .collect();
            tensors.push(crate::shard_plan::SliceTensorEntry {
                name: format!("blk.{layer}.ffn_down.weight"),
                layer,
                offset: file.len() as u64,
                size: size as u64,
                sha256_hex: hex::encode(Sha256::digest(&bytes)),
                fnv64_hex: None,
            });
            file.extend_from_slice(&bytes);
        }
        let model_cid = hex::encode(Sha256::digest(&file));
        let model_path = dir.path().join("model.gguf");
        std::fs::write(&model_path, &file).unwrap();
        let cache_dir = dir.path().join("coordinator-cache");
        std::fs::create_dir_all(cache_dir.join("slice-manifests")).unwrap();
        std::fs::write(
            cache_dir
                .join("slice-manifests")
                .join(format!("{model_cid}.json")),
            serde_json::to_vec(&crate::shard_plan::CachedModelTensorIndex {
                schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
                model_cid_hex: model_cid.clone(),
                file_size_bytes: file.len() as u64,
                total_layers: SHARED_LAYERS,
                tensors: tensors.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        // This model has a known download address, which must go unused here.
        record_verified_model_source_url(
            &cache_dir,
            &model_cid,
            "https://huggingface.co/ggml-org/demo/resolve/deadbeef/demo.gguf",
        );

        let engine = Arc::new(
            crate::shard_worker::ShardHydrationEngine::new(
                helper_peer,
                dir.path().join("helper-slices"),
                dir.path().join("helper-rpc"),
                None,
                false,
            )
            .with_coordinator_pull(&helper_net),
        );
        let inner = crate::shard_worker::make_shard_hydrate_handler(
            policy_enrolling(&[&coordinator]),
            cluster_config(true),
            engine,
            crate::shard_worker::RpcWorkloadGate::default(),
        );
        let sources = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = sources.clone();
        helper_net
            .set_shard_hydrate_handler(Some(phase_net::ShardHydrateHandler::new(
                move |peer, request| {
                    if let Ok(crate::shard_worker::ShardHydrateControlRequest::Start {
                        signed_manifest,
                    }) = serde_json::from_slice(&request)
                    {
                        seen.lock()
                            .unwrap()
                            .push(signed_manifest.manifest.source_url);
                    }
                    let inner = inner.clone();
                    async move { inner.respond(peer, request).await }
                },
            )))
            .unwrap();

        let offload = rpc_peers::RpcPeerOffload::new(
            coordinator_net,
            vec![helper_peer],
            rpc_peers::RpcPeerTunnelConfig::default(),
        )
        .unwrap();
        offload.serve_slices().unwrap();
        Self {
            context: SliceHydrationContext {
                cache_dir,
                node_config: cluster_config(true),
                tor_mode: false,
            },
            dir,
            _node_gate: node_gate,
            helper_net,
            helper_peer,
            coordinator,
            offload,
            model_path,
            model_cid,
            tensors,
            sources,
        }
    }

    fn helper_slice(&self, tensor: &crate::shard_plan::SliceTensorEntry) -> PathBuf {
        self.dir
            .path()
            .join("helper-slices")
            .join(&tensor.sha256_hex)
    }

    /// Hydrate the helper for layers `1..3`, as a load with that plan does.
    async fn hydrate(&self) -> Vec<String> {
        let assignment = crate::shard_plan::DeviceSliceAssignment {
            peer_id: Some(self.helper_peer.to_string()),
            slices: 1,
            layer_start: 1,
            layer_end: 3,
            layer_count: 2,
            estimated_bytes: 0,
            backend: "metal".into(),
        };
        let plan = crate::cluster::quorum::ActiveSlicePlan {
            model_cid: self.model_cid.clone(),
            plan: crate::shard_plan::SliceQuorumPlan {
                model_cid: self.model_cid.clone(),
                ctx_size: 4096,
                kv_cache_q8: false,
                required_slices: 2,
                online_slices: 2,
                slice_bytes: 0,
                coordinator_overhead_bytes: 0,
                local_slices: 1,
                state: crate::shard_plan::QuorumState::Ready,
                assignments: vec![assignment],
                tensor_split_weights: vec![2, 2],
                plan_fingerprint: [0; 32],
            },
            helpers: vec![self.helper_peer],
        };
        let (_cancel, cancel_rx) = watch::channel(false);
        let hydrated = tokio::time::timeout(
            Duration::from_secs(60),
            hydrate_plan_helpers(
                &self.context,
                &self.coordinator,
                &self.offload,
                &self.model_path,
                &self.model_cid,
                &plan,
                cancel_rx,
            ),
        )
        .await
        .expect("hydration settles")
        .unwrap();
        let mut digests: Vec<String> = hydrated
            .get(&self.helper_peer)
            .map(|digests| digests.iter().map(hex::encode).collect())
            .unwrap_or_default();
        digests.sort_unstable();
        digests
    }

    /// Ask the coordinator for a byte range of the model, as the helper.
    async fn request(&self, start: u64, end: u64) -> anyhow::Result<phase_net::BlobStreamFrame> {
        let now = u64::try_from(
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis(),
        )?;
        let mut stream = self
            .helper_net
            .open_blob_stream(
                *self.offload.discovery().local_peer_id(),
                phase_net::BlobStreamRequest {
                    schema_version: phase_net::BLOB_STREAM_SCHEMA_VERSION,
                    content_id: hex::decode(&self.model_cid)?.try_into().unwrap(),
                    offset: start,
                    deadline_unix_ms: now + 10_000,
                    idle_timeout_ms: 5_000,
                    metadata: rpc_peers::slice_request_metadata(end - start),
                },
            )
            .await?;
        stream.next_frame().await
    }

    fn whole(&self, layer: usize) -> (u64, u64) {
        let tensor = &self.tensors[layer];
        (tensor.offset, tensor.offset + tensor.size)
    }
}

fn refused(reply: anyhow::Result<phase_net::BlobStreamFrame>) -> bool {
    match reply {
        Ok(frame) => matches!(frame.kind, phase_net::BlobStreamFrameKind::Rejected { .. }),
        // With nothing shared, the stream is dropped before it is read.
        Err(_) => true,
    }
}

#[tokio::test]
async fn helpers_on_this_network_get_their_slices_from_the_coordinator() {
    let pair = SliceSharingPair::start().await;
    let digests = pair.hydrate().await;

    // Exactly the helper's layers arrived, intact, and are kept for next time.
    let mut expected: Vec<String> = pair.tensors[1..3]
        .iter()
        .map(|tensor| tensor.sha256_hex.clone())
        .collect();
    expected.sort_unstable();
    assert_eq!(digests, expected);
    for tensor in &pair.tensors[1..3] {
        let bytes = std::fs::read(pair.helper_slice(tensor)).unwrap();
        assert_eq!(hex::encode(Sha256::digest(&bytes)), tensor.sha256_hex);
    }
    assert!(!pair.helper_slice(&pair.tensors[0]).exists());
    assert!(!pair.helper_slice(&pair.tensors[3]).exists());

    // The helper was given no internet source, though one is on record.
    assert_eq!(*pair.sources.lock().unwrap(), vec![None]);
    let sent = pair.offload.traffic_tracker().snapshot()[0].tx_bytes;
    let slices: u64 = pair.tensors[1..3].iter().map(|tensor| tensor.size).sum();
    assert!(sent >= slices, "sent {sent} of {slices} bytes");

    // Permission ends with the preparation, and the next load sends nothing.
    let (start, end) = pair.whole(1);
    assert!(refused(pair.request(start, end).await));
    assert_eq!(pair.hydrate().await, expected);
    assert_eq!(
        pair.offload.traffic_tracker().snapshot()[0].tx_bytes,
        sent,
        "cached slices are not sent again"
    );
}

/// A helper from before slices came from the coordinator can only download.
/// This one also loses a slice before the load starts.
#[tokio::test]
async fn an_older_helper_gets_the_download_address_and_a_lost_slice_is_not_counted() {
    use crate::shard_worker::{ShardHydrateControlRequest, ShardHydrateControlResponse};

    let pair = SliceSharingPair::start().await;
    let sources = pair.sources.clone();
    let saved = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let on_disk = saved.clone();
    let reply = |state: &str, ready: Vec<String>, error: Option<&str>| {
        let reply = ShardHydrateControlResponse {
            model_cid_hex: String::new(),
            state: state.into(),
            ready_tensors: ready.len() as u32,
            total_tensors: 2,
            ready_bytes: 0,
            total_bytes: 0,
            bytes_per_sec: 0,
            ready_sha256s: ready,
            error: error.map(str::to_string),
            received_bytes: 0,
        };
        phase_net::ShardHydrateReply::Ok(serde_json::to_vec(&reply).unwrap())
    };
    pair.helper_net
        .set_shard_hydrate_handler(Some(phase_net::ShardHydrateHandler::new(
            move |_, request| {
                let answer = match serde_json::from_slice(&request).unwrap() {
                    ShardHydrateControlRequest::Start { signed_manifest } => {
                        let manifest = signed_manifest.manifest;
                        sources.lock().unwrap().push(manifest.source_url.clone());
                        if manifest.source_url.is_some() {
                            let ready: Vec<String> = manifest
                                .tensors
                                .into_iter()
                                .map(|tensor| tensor.sha256_hex)
                                .collect();
                            *on_disk.lock().unwrap() = ready[1..].to_vec();
                            reply("ready", ready, None)
                        } else {
                            let why = crate::shard_worker::NO_SLICE_SOURCE;
                            reply("partial", Vec::new(), Some(why))
                        }
                    }
                    _ => reply("ready", on_disk.lock().unwrap().clone(), None),
                };
                async move { answer }
            },
        )))
        .unwrap();
    let ready = pair.hydrate().await;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready, *saved.lock().unwrap());
    let sources = pair.sources.lock().unwrap().clone();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0], None);
    assert!(sources[1]
        .as_deref()
        .unwrap()
        .starts_with("https://huggingface.co/"));
}

#[tokio::test]
async fn a_helper_can_read_only_the_slices_shared_with_it() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let pair = SliceSharingPair::start().await;
    let model: [u8; 32] = hex::decode(&pair.model_cid).unwrap().try_into().unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let still_allowed = allowed.clone();
    let share = |peer, model| {
        let still_allowed = still_allowed.clone();
        pair.offload.share_slices(
            peer,
            model,
            pair.model_path.clone(),
            &pair.tensors[1..3],
            move || still_allowed.load(Ordering::Acquire),
        )
    };
    let (start, _) = pair.whole(1);
    let (_, end) = pair.whole(2);

    // Shares for another helper or another model grant this one nothing.
    let other_helper = share(phase_net::PeerId::random(), model);
    assert!(refused(pair.request(start, end).await));
    let other_model = share(pair.helper_peer, [7; 32]);
    assert!(refused(pair.request(start, end).await));
    drop((other_helper, other_model));

    let mine = share(pair.helper_peer, model);
    assert_eq!(
        pair.request(start, end).await.unwrap().kind,
        phase_net::BlobStreamFrameKind::Accepted {
            total_size: end,
            offset: start,
        }
    );
    // One byte outside the shared range on either side is refused.
    assert!(refused(pair.request(start - 1, end).await));
    assert!(refused(pair.request(start, end + 1).await));
    let (first, first_end) = pair.whole(0);
    assert!(refused(pair.request(first, first_end).await));

    // Losing enrollment or cluster mode, or ending the load, closes it.
    allowed.store(false, Ordering::Release);
    assert!(refused(pair.request(start, end).await));
    allowed.store(true, Ordering::Release);
    assert!(!refused(pair.request(start, end).await));
    drop(mine);
    assert!(refused(pair.request(start, end).await));
}

#[tokio::test]
async fn an_interrupted_or_corrupted_slice_transfer_never_reaches_the_cache() {
    use phase_net::BlobStreamFrameKind::{Accepted, Chunk, Eof};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let pair = SliceSharingPair::start().await;
    let file = Arc::new(std::fs::read(&pair.model_path).unwrap());
    let coordinator_net = pair.offload.discovery();
    let serve = |file: Arc<Vec<u8>>, cut_first: Option<usize>, requests: Arc<AtomicUsize>| {
        phase_net::BlobTransferHandler::new(
            |_| true,
            |_, _| true,
            Arc::new(move |_, request, frames| {
                let file = file.clone();
                let cut = cut_first.filter(|_| requests.fetch_add(1, Ordering::AcqRel) == 0);
                Box::pin(async move {
                    let tag = request.metadata.len() - 8;
                    let len = u64::from_le_bytes(request.metadata[tag..].try_into().unwrap());
                    let start = request.offset as usize;
                    let end = start + len as usize;
                    let id = request.content_id;
                    let accepted = Accepted {
                        total_size: end as u64,
                        offset: start as u64,
                    };
                    let _ = frames.send(crate::content::blob_frame(id, accepted)).await;
                    let stop = cut.map_or(end, |cut| start + cut);
                    let mut at = start;
                    while at < stop {
                        let next = (at + phase_net::BLOB_STREAM_MAX_CHUNK_BYTES).min(stop);
                        let chunk = Chunk {
                            offset: at as u64,
                            bytes: file[at..next].to_vec(),
                        };
                        let _ = frames.send(crate::content::blob_frame(id, chunk)).await;
                        at = next;
                    }
                    if stop == end {
                        let eof = Eof { offset: end as u64 };
                        let _ = frames.send(crate::content::blob_frame(id, eof)).await;
                    }
                })
            }),
        )
    };

    // The second layer's bytes are wrong: only the first is accepted.
    let mut corrupt = file.as_ref().clone();
    corrupt[pair.tensors[2].offset as usize + 1000] ^= 1;
    coordinator_net
        .set_blob_transfer_handler(Some(serve(
            Arc::new(corrupt),
            None,
            Arc::new(AtomicUsize::new(0)),
        )))
        .unwrap();
    assert_eq!(
        pair.hydrate().await,
        vec![pair.tensors[1].sha256_hex.clone()]
    );
    assert!(!pair.helper_slice(&pair.tensors[2]).exists());

    // A stream cut inside the second layer is picked up again from there.
    std::fs::remove_file(pair.helper_slice(&pair.tensors[1])).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let cut = pair.tensors[1].size as usize + 50_000;
    coordinator_net
        .set_blob_transfer_handler(Some(serve(file, Some(cut), requests.clone())))
        .unwrap();
    assert_eq!(pair.hydrate().await.len(), 2);
    assert_eq!(requests.load(Ordering::Acquire), 2);
    let staged = std::fs::read_dir(pair.dir.path().join("helper-slices"))
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".tmp")
        })
        .count();
    assert_eq!(staged, 0, "no partial slice is left behind");
}

#[test]
fn slice_spans_join_neighbours_and_respect_the_size_limit() {
    let tensor = |offset: u64, size: u64| crate::shard_plan::SliceTensorEntry {
        name: format!("t{offset}"),
        layer: 0,
        offset,
        size,
        sha256_hex: String::new(),
        fnv64_hex: None,
    };
    const MIB: u64 = 1024 * 1024;
    let ranges = |tensors: Vec<_>, max| {
        rpc_peers::slice_spans(tensors, max)
            .iter()
            .map(|span| rpc_peers::span_range(span))
            .collect::<Vec<_>>()
    };
    // Out of order, two that touch, one far away.
    let tensors = vec![
        tensor(20 * MIB, MIB),
        tensor(0, 2 * MIB),
        tensor(2 * MIB, 2 * MIB),
    ];
    assert_eq!(
        ranges(tensors.clone(), u64::MAX),
        vec![(0, 4 * MIB), (20 * MIB, 21 * MIB)]
    );
    assert_eq!(
        ranges(tensors, 3 * MIB),
        vec![(0, 2 * MIB), (2 * MIB, 4 * MIB), (20 * MIB, 21 * MIB)]
    );
    // A model aligned to 16 bytes can keep a tensor of another layer in the
    // smallest gap, so no gap is ever part of a range.
    assert_eq!(
        ranges(vec![tensor(0, 102_400), tensor(102_416, 102_400)], u64::MAX),
        vec![(0, 102_400), (102_416, 204_816)]
    );
    // A tensor over the limit still travels, alone.
    assert_eq!(
        ranges(vec![tensor(8, 9 * MIB)], MIB),
        vec![(8, 9 * MIB + 8)]
    );
}
