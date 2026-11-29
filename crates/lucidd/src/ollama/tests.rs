// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

fn output_chunk(seq: u64, kind: &str, data: impl Into<Bytes>) -> OutputChunk {
    OutputChunk {
        kind: kind.to_string(),
        data: data.into(),
        seq,
    }
}

#[test]
fn http_manifest_is_short_lived_and_remote_valid() {
    let identity = NodeIdentity::generate();
    let job_spec = JobSpec::Embedding(phase_protocol::EmbeddingJobSpec {
        model_cid: "test-model".to_string(),
        input: vec!["hello".to_string()],
    });
    let manifest = http_manifest(job_spec)
        .sign_with(&identity)
        .expect("sign HTTP manifest");

    manifest
        .verify_for_remote_execution()
        .expect("HTTP manifest meets remote policy");
    let ttl = manifest
        .expires_at
        .expect("HTTP manifest has expiry")
        .signed_duration_since(manifest.created_at);
    assert!(ttl > chrono::Duration::minutes(4));
    assert!(ttl <= chrono::Duration::minutes(5));
}

#[test]
fn registry_metadata_uses_real_capabilities_without_fake_zero_fields() {
    let cid = crate::registry::ModelCid([9u8; 32]);
    let mut caps =
        crate::registry::ModelCapabilities::now("qwen3", cid, "Q4_K_M", 32_768, 2, "llama.cpp");
    caps.advertised_at = 0;

    let listing = serde_json::to_value(tag_model_from_caps_with_size(None, &caps))
        .expect("serialize registry-backed tag");
    assert_eq!(listing["name"], "qwen3:latest");
    assert_eq!(listing["model"], "qwen3:latest");
    assert_eq!(listing["digest"], format!("sha256:{}", cid.to_hex()));
    assert_ne!(listing["digest"], format!("sha256:{}", "0".repeat(64)));
    assert_eq!(listing["modified_at"], "1970-01-01T00:00:00.000000000Z");
    assert!(
        listing.get("size").is_none(),
        "unknown size must be omitted"
    );
    assert_eq!(listing["details"]["format"], "gguf");
    assert_eq!(listing["details"]["quantization_level"], "Q4_K_M");

    let shown = serde_json::to_value(show_response_from_caps(&caps))
        .expect("serialize registry-backed show response");
    assert_eq!(shown["model_info"]["phase.model_cid"], cid.to_hex());
    assert_eq!(shown["model_info"]["phase.context_length"], 32_768);
    assert!(shown.get("modelfile").is_none());
    assert!(shown.get("template").is_none());
    assert!(shown.get("parameters").is_none());
}

#[test]
fn show_merges_verified_install_metadata_with_loaded_capabilities() {
    let cid = crate::registry::ModelCid([17u8; 32]);
    let installed = crate::registry::InstalledModel {
        model_id: "qwen3".to_string(),
        model_cid: cid,
        format: "gguf".to_string(),
        size_bytes: 42_000,
        installed_at: 123,
    };
    let caps =
        crate::registry::ModelCapabilities::now("qwen3", cid, "Q4_K_M", 32_768, 2, "llama.cpp");

    let shown = serde_json::to_value(show_response_from_installed_and_caps(
        &installed,
        Some(&caps),
    ))
    .expect("serialize merged show response");
    assert_eq!(shown["model_info"]["phase.model_cid"], cid.to_hex());
    assert_eq!(
        shown["model_info"]["phase.verification"],
        "content_verified"
    );
    assert_eq!(shown["model_info"]["phase.size_bytes"], 42_000);
    assert_eq!(shown["model_info"]["phase.backend"], "llama.cpp");
    assert_eq!(shown["model_info"]["phase.context_length"], 32_768);
    assert_eq!(shown["details"]["format"], "gguf");
    assert_eq!(shown["details"]["quantization_level"], "Q4_K_M");
    // llama.cpp executes tool calls; clients (Open WebUI) key native
    // function calling off this capability list.
    assert_eq!(
        shown["capabilities"],
        serde_json::json!(["completion", "tools"])
    );
}

#[test]
fn show_advertises_tools_only_for_llama_cpp_backends() {
    let cid = crate::registry::ModelCid([18u8; 32]);
    for (backend, expected) in [
        ("llama.cpp", serde_json::json!(["completion", "tools"])),
        ("mlx", serde_json::json!(["completion"])),
        ("echo", serde_json::json!(["completion"])),
    ] {
        let caps = crate::registry::ModelCapabilities::now("m", cid, "Q4", 4096, 1, backend);
        let shown = serde_json::to_value(show_response_from_caps(&caps)).unwrap();
        assert_eq!(shown["capabilities"], expected, "{backend}");
    }
}

#[test]
fn ollama_latest_suffix_routes_to_verified_base_alias() {
    assert_eq!(ollama_routing_model_name("echo:latest"), "echo");
    assert_eq!(ollama_routing_model_name("QWEN3:latest"), "qwen3");
    assert_eq!(ollama_routing_model_name("qwen3:q4"), "qwen3:q4");
}

#[test]
fn dedupe_peer_connections_collapses_duplicate_peer_ids_keeping_best_path() {
    let peer_a = PeerId::random();
    let peer_b = PeerId::random();
    let peer_c = PeerId::random();
    let raw = vec![
        ReachabilityConnection {
            peer_id: peer_a,
            path: ReachabilityPath::Relayed,
        },
        ReachabilityConnection {
            peer_id: peer_a,
            path: ReachabilityPath::Direct,
        },
        ReachabilityConnection {
            peer_id: peer_a,
            path: ReachabilityPath::Dcutr,
        },
        ReachabilityConnection {
            peer_id: peer_b,
            path: ReachabilityPath::Unknown,
        },
        ReachabilityConnection {
            peer_id: peer_b,
            path: ReachabilityPath::Dcutr,
        },
        ReachabilityConnection {
            peer_id: peer_c,
            path: ReachabilityPath::Relayed,
        },
        ReachabilityConnection {
            peer_id: peer_c,
            path: ReachabilityPath::Relayed,
        },
    ];

    let deduped = dedupe_peer_connections(raw);
    assert_eq!(
        deduped.len(),
        3,
        "7 raw connections across 3 peers must collapse to 3"
    );
    let by_peer: std::collections::HashMap<_, _> =
        deduped.into_iter().map(|c| (c.peer_id, c.path)).collect();
    assert_eq!(by_peer.get(&peer_a), Some(&ReachabilityPath::Direct));
    assert_eq!(by_peer.get(&peer_b), Some(&ReachabilityPath::Dcutr));
    assert_eq!(by_peer.get(&peer_c), Some(&ReachabilityPath::Relayed));
}

#[tokio::test]
async fn loopback_host_guard_requires_one_host_header() {
    use tower::ServiceExt as _;

    let app = Router::new()
        .route("/", get(|| async { StatusCode::OK }))
        .layer(middleware::from_fn(require_loopback_host));
    for hosts in [Vec::new(), vec!["localhost", "127.0.0.1"]] {
        let mut request = Request::new(Body::empty());
        for host in hosts {
            request
                .headers_mut()
                .append(header::HOST, HeaderValue::from_static(host));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn loopback_host_guard_allows_docker_host_alias_only_on_ollama_routes() {
    use tower::ServiceExt as _;

    let app = Router::new()
        .route("/api/tags", get(|| async { StatusCode::OK }))
        .route("/api/lucid/status", get(|| async { StatusCode::OK }))
        .layer(middleware::from_fn(require_loopback_host));

    // Docker host alias works on Ollama `/api/*` endpoints.
    let req = Request::builder()
        .uri("/api/tags")
        .header(header::HOST, "host.docker.internal:11435")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );

    // Control plane (`/api/lucid/*`) remains strictly loopback-only.
    let req = Request::builder()
        .uri("/api/lucid/status")
        .header(header::HOST, "host.docker.internal:11435")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // Arbitrary hostnames remain rejected everywhere.
    let req = Request::builder()
        .uri("/api/tags")
        .header(header::HOST, "evil.example:11435")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn ps_does_not_invent_runtime_residency_records() {
    let Json(response) = handle_ps(State(None)).await;
    assert!(response.models.is_empty());
}

#[tokio::test]
async fn ps_omits_residency_fields_the_worker_does_not_report() {
    let provider: ResidentModelsProvider = Arc::new(|| {
        Box::pin(async {
            vec![ResidentModel {
                name: "qwen3:latest".to_string(),
                model: "qwen3:latest".to_string(),
                digest: None,
                size: None,
                size_vram: None,
                expires_at: None,
            }]
        })
    });
    let Json(response) = handle_ps(State(Some(provider))).await;
    let listing = serde_json::to_value(response).unwrap();
    assert_eq!(
        listing,
        serde_json::json!({
            "models": [{ "name": "qwen3:latest", "model": "qwen3:latest" }]
        })
    );
}

#[test]
fn unknown_show_and_unconfigured_pull_are_explicit_errors() {
    assert_eq!(
        unknown_model_response("not-loaded").status(),
        StatusCode::NOT_FOUND
    );

    for streaming in [false, true] {
        let response = pull_unavailable_response("model store not configured", streaming);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        if streaming {
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some("application/x-ndjson")
            );
        }
    }
}

#[test]
fn live_peer_verification_stays_pending_until_receipt_arrives() {
    assert_eq!(ReceiptVerification::Pending.header_value(), Some("pending"));
    assert_eq!(
        finalized_receipt_verification(ReceiptVerification::Pending, true),
        ReceiptVerification::Verified
    );
    assert_eq!(
        finalized_receipt_verification(ReceiptVerification::Pending, false),
        ReceiptVerification::Failed
    );
    assert_eq!(
        finalized_receipt_verification(ReceiptVerification::Verified, false),
        ReceiptVerification::Failed,
        "a pre-verified route still must surface its delivered receipt"
    );
}

#[test]
fn terminal_error_and_missing_final_are_http_failures() {
    let missing = HttpTerminal::default();
    assert!(missing
        .failure_reason()
        .expect("missing Final fails")
        .contains("without a terminal"));

    let mut errored = HttpTerminal::default();
    errored.observe(Completion::Error, Some("backend exploded".to_string()));
    assert_eq!(
        execution_failure_reason(&errored, ReceiptVerification::Verified).as_deref(),
        Some("model execution failed")
    );

    let mut duplicate = HttpTerminal::default();
    duplicate.observe(Completion::Stop, None);
    duplicate.observe(Completion::Stop, None);
    assert!(duplicate
        .failure_reason()
        .expect("duplicate Final fails")
        .contains("multiple terminal"));
}

#[test]
fn model_api_keeps_peer_addresses_and_backend_paths_private() {
    let detail = "dial /ip4/203.0.113.17/tcp/4001/p2p/private-peer at /private/operator/model.gguf";
    let error = RouterError::Relay(detail.to_string());
    let public = public_dispatch_error(&error);
    assert!(!public.contains("203.0.113.17"));
    assert!(!public.contains("private-peer"));
    let mut terminal = HttpTerminal::default();
    terminal.observe(Completion::Error, Some(detail.to_string()));
    assert_eq!(
        execution_failure_reason(&terminal, ReceiptVerification::Verified).as_deref(),
        Some("model execution failed")
    );
    let decision = RouteDecision {
        via: RouteVia::Peer {
            peer_id: PeerId::random(),
        },
        model_id: "gemma".into(),
        fallback_peers: Vec::new(),
        explanation: String::new(),
    };
    assert_eq!(public_routed_via(&decision).as_deref(), Some("peer"));
}

#[test]
fn remote_model_picker_dispatches_exact_cid_without_claiming_installation_or_access() {
    let caps = crate::registry::ModelCapabilities::now(
        "gemma",
        crate::registry::ModelCid([7; 32]),
        "Q4_K_M",
        2048,
        1,
        "llama.cpp",
    );
    let entry = crate::registry::NetworkModel {
        caps,
        size_bytes: None,
        format: Some("gguf".into()),
        providers: vec![PeerId::random()],
    };
    let tag = serde_json::to_value(tag_model_from_network(&entry, "access_not_confirmed")).unwrap();
    assert_eq!(tag["name"], "gemma:latest");
    assert_eq!(tag["model"], entry.caps.model_cid.to_hex());
    assert_eq!(tag["x_lucid_access"], "access_not_confirmed");
    assert!(tag.get("size").is_none());
    assert!(tag.get("providers").is_none());
    assert!(tag.get("host").is_none());
}

#[test]
fn peer_failure_response_is_non_success_with_truthful_header() {
    for (verification, expected_header) in [
        (ReceiptVerification::Failed, "false"),
        (ReceiptVerification::Unverifiable, "unverifiable"),
    ] {
        let response = execution_failure_response(
            "untrusted peer result".to_string(),
            Some("peer:test"),
            verification,
            Some("bounded route summary"),
        );
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response
                .headers()
                .get(HEADER_RECEIPT_VERIFIED)
                .and_then(|value| value.to_str().ok()),
            Some(expected_header)
        );
        assert!(!response.headers().contains_key("x-phase-receipt"));
    }

    let verified_error = execution_failure_response(
        "verified worker failure".to_string(),
        Some("peer:test"),
        ReceiptVerification::Verified,
        None,
    );
    assert_eq!(verified_error.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        verified_error
            .headers()
            .get(HEADER_RECEIPT_VERIFIED)
            .and_then(|value| value.to_str().ok()),
        Some("true"),
        "receipt validity and execution success are distinct"
    );
}

#[test]
fn stream_terminal_carries_final_verification_or_error() {
    let mut successful_terminal = HttpTerminal::default();
    successful_terminal.observe(Completion::Stop, None);
    let verified_receipt = FinishedReceipt {
        verification: ReceiptVerification::Verified,
        commitment: Some([7u8; 32]),
    };
    let mut successful = serde_json::json!({ "done": true, "done_reason": "stop" });
    annotate_stream_terminal(&mut successful, &successful_terminal, &verified_receipt);
    assert_eq!(successful["x_lucid_receipt_verified"], "true");
    assert_eq!(successful["x_phase_commitment"], hex32(&[7u8; 32]));
    assert!(successful.get("error").is_none());

    let failed_receipt = FinishedReceipt {
        verification: ReceiptVerification::Failed,
        commitment: None,
    };
    let mut failed = serde_json::json!({ "done": true, "done_reason": "stop" });
    annotate_stream_terminal(&mut failed, &successful_terminal, &failed_receipt);
    assert_eq!(failed["x_lucid_receipt_verified"], "false");
    assert_eq!(failed["done_reason"], "error");
    assert!(failed["error"].as_str().unwrap().contains("receipt"));
    assert!(failed.get("x_phase_commitment").is_none());

    let mut errored_terminal = HttpTerminal::default();
    errored_terminal.observe(Completion::Error, Some("worker failed".to_string()));
    let mut verified_error = serde_json::json!({ "done": true, "done_reason": "error" });
    annotate_stream_terminal(&mut verified_error, &errored_terminal, &verified_receipt);
    assert_eq!(verified_error["x_lucid_receipt_verified"], "true");
    assert_eq!(verified_error["error"], "model execution failed");
    assert!(verified_error.get("x_phase_commitment").is_none());
}

#[tokio::test(start_paused = true)]
async fn remote_trust_label_requires_a_matching_and_completed_spot_check() {
    let mut terminal = HttpTerminal::default();
    terminal.observe(Completion::Stop, None);
    let receipt = FinishedReceipt {
        verification: ReceiptVerification::Verified,
        commitment: Some([7; 32]),
    };
    let initial = inference_stream_response(
        futures::stream::empty(),
        Some("peer"),
        "test route",
        ReceiptVerification::Pending,
    );
    assert_eq!(initial.headers()[HEADER_TRUST_LABEL], "remote-pending");
    assert_eq!(initial.headers()[header::TRAILER], HEADER_TRUST_LABEL);

    for (result, expected) in [
        (
            RedundantCheckResult::Agreement {
                commitment: [7; 32],
            },
            TrustLabel::RemoteSpotChecked,
        ),
        (
            RedundantCheckResult::Agreement {
                commitment: [8; 32],
            },
            TrustLabel::RemoteReceiptVerified,
        ),
        (
            RedundantCheckResult::Disagreement {
                primary_commitment: [7; 32],
                duplicate_commitment: [8; 32],
            },
            TrustLabel::RemoteReceiptVerified,
        ),
    ] {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(result).unwrap();
        let mut payload = serde_json::json!({"done": true});
        assert_eq!(
            stream_terminal_trust_label(Some("peer"), &mut payload, &terminal, &receipt, Some(rx))
                .await,
            Some(expected)
        );
        assert_eq!(payload[TERMINAL_TRUST_LABEL], expected.as_str());
        let trailer = trust_label_trailer(expected).into_trailers().unwrap();
        assert_eq!(trailer[HEADER_TRUST_LABEL], expected.as_str());
    }

    let (_tx, slow_check) = tokio::sync::oneshot::channel();
    assert_eq!(
        completed_trust_label(Some("peer"), &receipt, Some(slow_check)).await,
        Some(TrustLabel::RemoteReceiptVerified)
    );
    let local_sharded = FinishedReceipt {
        verification: ReceiptVerification::Local,
        commitment: Some([9; 32]),
    };
    assert_eq!(
        completed_trust_label(Some("trusted-circle-sharded"), &local_sharded, None).await,
        Some(TrustLabel::TrustedCircleSharded)
    );
    assert_eq!(
        completed_trust_label(Some("local"), &local_sharded, None).await,
        Some(TrustLabel::Local)
    );
    let invalid = FinishedReceipt {
        verification: ReceiptVerification::Failed,
        commitment: None,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(RedundantCheckResult::Agreement {
        commitment: [7; 32],
    })
    .unwrap();
    let mut payload = serde_json::json!({"done": true});
    assert_eq!(
        stream_terminal_trust_label(Some("peer"), &mut payload, &terminal, &invalid, Some(rx))
            .await,
        None
    );
    assert!(payload.get(TERMINAL_TRUST_LABEL).is_none());
}

#[test]
fn sanitize_strips_crlf_and_ansi() {
    // SEC-10: CRLF (log forging) and ESC/CSI (ANSI abuse) are dropped,
    // yielding a single-line, escape-free string.
    let evil = "/api/\r\nFAKE-LOG-LINE\x1b[31mred\x1b[0m\x00\x7f";
    let s = sanitize_for_log(evil);
    assert!(!s.contains('\r'));
    assert!(!s.contains('\n'));
    assert!(!s.contains('\x1b'));
    assert!(!s.contains('\x00'));
    assert!(!s.contains('\x7f'));
    // Visible content survives.
    assert!(s.contains("/api/"));
    assert!(s.contains("FAKE-LOG-LINE"));
    assert!(s.contains("red"));
}

#[test]
fn sanitize_caps_length() {
    // SEC-10: a 10 KB path is capped at LOG_FIELD_CAP (+ ellipsis).
    let huge = "/".to_string() + &"a".repeat(10_000);
    let s = sanitize_for_log(&huge);
    // chars(): cap content chars plus the trailing ellipsis marker.
    assert!(s.chars().count() <= LOG_FIELD_CAP + 1);
    assert!(s.ends_with('…'));
}

#[test]
fn sanitize_passes_clean_path_through() {
    // SEC-10: a normal path is unchanged.
    let clean = "/api/chat";
    assert_eq!(sanitize_for_log(clean), clean);
}

#[test]
fn embed_input_accepts_single_string() {
    // Ollama's `/api/embed` allows `input` as a bare string; the
    // `untagged` enum should pick `One` and normalize to a 1-element vec.
    let req: EmbedRequest =
        serde_json::from_str(r#"{"model":"m","input":"hello"}"#).expect("parse single");
    let inputs = req.input.expect("input present").into_vec();
    assert_eq!(inputs, vec!["hello".to_string()]);
}

#[test]
fn embed_input_accepts_array_of_strings() {
    // …and as an array; the same enum should pick `Many` and pass it
    // through unchanged, preserving order.
    let req: EmbedRequest =
        serde_json::from_str(r#"{"model":"m","input":["x","y"]}"#).expect("parse array");
    let inputs = req.input.expect("input present").into_vec();
    assert_eq!(inputs, vec!["x".to_string(), "y".to_string()]);
}

#[test]
fn embed_input_refuses_unknown_fields() {
    let parsed = serde_json::from_str::<EmbedRequest>(
        r#"{"model":"m","input":"z","future_backend_knob":true}"#,
    );
    assert!(parsed.is_err());
}

#[test]
fn nested_messages_and_legacy_embeddings_refuse_unknown_fields() {
    assert!(serde_json::from_str::<WireMessage>(
        r#"{"role":"user","content":"x","future_field":true}"#
    )
    .is_err());
    assert!(serde_json::from_str::<EmbeddingsRequest>(
        r#"{"model":"m","prompt":"x","future_field":true}"#
    )
    .is_err());
}

#[test]
fn text_output_requires_token_kind_contiguous_sequence_and_utf8() {
    let mut next = 0;
    let first = output_chunk(0, "token", Bytes::from_static(b"hello"));
    assert_eq!(validated_text_chunk(&first, &mut next).unwrap(), "hello");
    assert_eq!(next, 1);

    let wrong_kind = output_chunk(1, "embedding", Bytes::from_static(b"[]"));
    assert!(validated_text_chunk(&wrong_kind, &mut next)
        .unwrap_err()
        .contains("non-token"));

    let wrong_seq = output_chunk(2, "token", Bytes::from_static(b"later"));
    assert!(validated_text_chunk(&wrong_seq, &mut next)
        .unwrap_err()
        .contains("out-of-sequence"));

    let non_utf8 = output_chunk(1, "token", Bytes::from_static(&[0xff, 0xfe]));
    assert!(validated_text_chunk(&non_utf8, &mut next)
        .unwrap_err()
        .contains("non-UTF-8"));
    assert_eq!(next, 1, "invalid chunks must not advance the sequence");
}

#[test]
fn embedding_collector_preserves_input_order_and_exact_count() {
    let mut collector = EmbeddingCollector::new(2);
    collector.observe(&output_chunk(
        1,
        "embedding",
        Bytes::from_static(br#"[3.0,4.0]"#),
    ));
    collector.observe(&output_chunk(
        0,
        "embedding",
        Bytes::from_static(br#"[1.0,2.0]"#),
    ));
    assert_eq!(
        collector.finish().unwrap(),
        vec![vec![1.0, 2.0], vec![3.0, 4.0]]
    );

    let missing = EmbeddingCollector::new(1);
    assert!(missing.finish().unwrap_err().contains("fewer"));

    let mut extra = EmbeddingCollector::new(1);
    extra.observe(&output_chunk(
        1,
        "embedding",
        Bytes::from_static(br#"[1.0]"#),
    ));
    assert!(extra.finish().unwrap_err().contains("extra"));

    let mut duplicate = EmbeddingCollector::new(1);
    let vector = output_chunk(0, "embedding", Bytes::from_static(br#"[1.0]"#));
    duplicate.observe(&vector);
    duplicate.observe(&vector);
    assert!(duplicate.finish().unwrap_err().contains("duplicate"));
}

#[test]
fn embedding_collector_rejects_wrong_kind_malformed_and_invalid_vectors() {
    for (chunk, expected) in [
        (
            output_chunk(0, "token", Bytes::from_static(b"text")),
            "non-embedding",
        ),
        (
            output_chunk(0, "embedding", Bytes::from_static(b"not-json")),
            "malformed",
        ),
        (
            output_chunk(0, "embedding", Bytes::from_static(b"[]")),
            "dimension",
        ),
    ] {
        let mut collector = EmbeddingCollector::new(1);
        collector.observe(&chunk);
        assert!(collector.finish().unwrap_err().contains(expected));
    }

    let mut inconsistent = EmbeddingCollector::new(2);
    inconsistent.observe(&output_chunk(
        0,
        "embedding",
        Bytes::from_static(br#"[1.0]"#),
    ));
    inconsistent.observe(&output_chunk(
        1,
        "embedding",
        Bytes::from_static(br#"[1.0,2.0]"#),
    ));
    assert!(inconsistent.finish().unwrap_err().contains("inconsistent"));

    assert!(validate_embedding_values(&[f32::NAN])
        .unwrap_err()
        .contains("non-finite"));
    assert!(validate_embedding_values(&[f32::INFINITY])
        .unwrap_err()
        .contains("non-finite"));
}

#[test]
fn route_explanation_is_bounded_control_safe_and_identifier_redacted() {
    let peer_shaped = "A".repeat(52);
    let raw = format!(
        "local evidence\r\nselected {peer_shaped} \u{1b}[31m{}",
        "x".repeat(400)
    );
    let public = public_route_explanation(&raw);
    assert!(public.is_ascii());
    assert!(public.len() <= MAX_ROUTE_EXPLANATION_BYTES);
    assert!(!public.contains('\r'));
    assert!(!public.contains('\n'));
    assert!(!public.contains('\u{1b}'));
    assert!(!public.contains(&peer_shaped));
    assert!(public.contains("[redacted]"));
    assert!(HeaderValue::from_str(&public).is_ok());
}

#[test]
fn ollama_options_are_bounded_and_signed_into_sampling() {
    let options = serde_json::json!({
        "temperature": 0.7,
        "top_p": 0.9,
        "repeat_penalty": 1.1,
        "seed": 42,
        "stop": ["END"],
        "num_predict": 128,
    });
    let (sampling, max_tokens) = parse_ollama_options(Some(&options)).unwrap();
    assert_eq!(max_tokens, 128);
    assert_eq!(sampling.params["temperature"], "0.7");
    assert_eq!(sampling.params["repetition_penalty"], "1.1");
    assert_eq!(sampling.params["stop"], r#"["END"]"#);
}

#[test]
fn ollama_options_refuse_unknown_unbounded_and_duplicate_controls() {
    for options in [
        serde_json::json!({"future_backend_knob": true}),
        serde_json::json!({"num_predict": 0}),
        serde_json::json!({"num_predict": 8193}),
        serde_json::json!({"repeat_penalty": 1.1, "repetition_penalty": 1.2}),
        serde_json::json!(["not", "an", "object"]),
    ] {
        assert!(
            parse_ollama_options(Some(&options)).is_err(),
            "expected options to be refused: {options}"
        );
    }
}

#[test]
fn request_validators_refuse_ignored_controls_and_unbounded_inputs() {
    for (field, value, expected) in [
        (
            "keep_alive",
            serde_json::json!("5m"),
            "keep_alive is not supported; contributor policy controls model residency",
        ),
        (
            "format",
            serde_json::json!("json"),
            "structured format is not supported",
        ),
    ] {
        let mut value_object = serde_json::json!({"model":"m","messages":[]});
        value_object[field] = value;
        let request: ChatRequest = serde_json::from_value(value_object).unwrap();
        assert_eq!(validate_chat_request(&request), Err(expected));
    }
    let chat: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "alien", "content": "x"}],
    }))
    .unwrap();
    assert!(validate_chat_request(&chat).is_err());

    let chat_with_image: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "x", "images": ["abc"]}],
    }))
    .unwrap();
    assert!(validate_chat_request(&chat_with_image).is_err());

    let generate: GenerateRequest = serde_json::from_value(serde_json::json!({
        "model": "m", "prompt": "x", "template": "ignored-before-this-fix"
    }))
    .unwrap();
    assert!(validate_generate_request(&generate).is_err());

    assert!(validate_embedding_input(&vec!["x".to_string(); MAX_EMBED_INPUTS + 1]).is_err());
    assert!(validate_embedding_input(&["x".repeat(MAX_HTTP_INPUT_CHARS + 1)]).is_err());
}

#[test]
fn pull_name_hygiene_accepts_plain_names() {
    // Ordinary model names (the only thing that can resolve to a local
    // GGUF) pass the guard.
    for name in ["qwen3", "llama3.1", "nomic-embed-text", "gpt-oss"] {
        assert!(pull_name_is_safe(name), "expected {name:?} to be allowed");
    }
}

#[test]
fn pull_name_hygiene_rejects_traversal_and_flags() {
    // SEC-04 parity with worker_llama::resolve_model_path: separators,
    // `..`, leading `-`, and empty are all rejected before the filesystem
    // is ever touched.
    for name in [
        "",
        "../etc/passwd",
        "..",
        "foo/bar",
        "foo\\bar",
        "-rf",
        "--flag",
        "a/../b",
    ] {
        assert!(!pull_name_is_safe(name), "expected {name:?} to be rejected");
    }
}

#[test]
fn pull_selection_parses_exact_cid_and_publisher_pins_strictly() {
    let cid = crate::registry::ModelCid([0x7a; 32]);
    let publisher = PeerId::random();
    assert_eq!(
        parse_pull_selection(Some(&cid.to_hex()), Some(&publisher.to_string())).unwrap(),
        PullSelection {
            exact_cid: Some(cid),
            publisher: Some(publisher),
        }
    );
    assert!(parse_pull_selection(Some("sha256:not-canonical"), None).is_err());
    assert!(parse_pull_selection(None, Some("not-a-peer-id")).is_err());
}

#[test]
fn public_pull_progress_and_errors_hide_provider_and_backend_details() {
    let progress = pull_progress_line(PullProgress::Downloading {
        cid: crate::registry::ModelCid([0x7a; 32]).to_hex(),
        completed: 5,
        total: 10,
        provider: "private-host-peer".into(),
    });
    let value: serde_json::Value = serde_json::from_slice(&progress).unwrap();
    assert_eq!(value["completed"], 5);
    assert_eq!(value["total"], 10);
    assert!(value.get("provider").is_none());
    for error in [
        ContentError::Transfer("/ip4/192.0.2.10/tcp/4001 private-host-peer".into()),
        ContentError::ProvidersExhausted {
            attempts: 2,
            last_error: "private-host-peer".into(),
        },
        ContentError::Verification("/private/model/path".into()),
    ] {
        let public = public_content_error(&error);
        assert!(!public.contains("private"));
        assert!(!public.contains("192.0.2.10"));
    }
}

#[test]
fn chat_validator_accepts_empty_tools_array_for_open_webui() {
    let chat_empty_tools: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [],
    }))
    .unwrap();
    assert!(validate_chat_request(&chat_empty_tools).is_ok());
}

#[test]
fn telemetry_tracker_records_metadata_only_and_computes_slice_percentages() {
    let tracker = Arc::new(TelemetryTracker::default());
    let guard = tracker.begin("chat", "resolving");
    guard.set_routed(
        "gemma-4-12b-it-qat-q4_0",
        Some("trusted-circle-sharded"),
        Some("trusted-circle-sharded"),
    );
    guard.record_token();
    guard.record_token();

    let (active, recent) = tracker.snapshot();
    assert_eq!(active.len(), 1);
    assert!(recent.is_empty());
    assert_eq!(active[0].model, "gemma-4-12b-it-qat-q4_0");
    assert_eq!(active[0].phase, "streaming");
    assert_eq!(active[0].tokens, 2);
    assert!(active[0].ttft_ms.is_some());

    guard.finish("stop", Some("trusted-circle-sharded"), Some(12));
    let (active, recent) = tracker.snapshot();
    assert!(active.is_empty());
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].phase, "done");
    assert_eq!(recent[0].tokens, 12);
    assert_eq!(recent[0].done_reason.as_deref(), Some("stop"));

    // Unresolved/refused requests never export arbitrary caller-supplied text.
    let refused = tracker.begin("chat", "resolving");
    refused.fail_unresolved("refused");
    let (_, recent) = tracker.snapshot();
    assert_eq!(recent[0].model, "unmatched");
    assert_eq!(recent[0].done_reason.as_deref(), Some("refused"));

    // Privacy check: serialized snapshot contains zero prompt/reply/peer fields.
    let serialized = serde_json::to_string(&recent).unwrap();
    assert!(!serialized.contains("prompt"));
    assert!(!serialized.contains("content"));
    assert!(!serialized.contains("peer_id"));

    let (helpers, local) = compute_slice_percentages(Some("10,10,80"), 2);
    assert_eq!(helpers, vec![Some(10.0), Some(10.0)]);
    assert_eq!(local, Some(80.0));
}

// ---------------------------------------------------------------------------
// Tool calling: wire translation
// ---------------------------------------------------------------------------

fn wire_messages(value: serde_json::Value) -> Vec<WireMessage> {
    serde_json::from_value(value).expect("wire messages")
}

#[test]
fn chat_tool_translation_accepts_ollama_and_openai_shapes() {
    let messages = wire_messages(serde_json::json!([
        {"role": "user", "content": "weather?"},
        // Ollama: arguments as an object, null content.
        {"role": "assistant", "content": null, "tool_calls": [
            {"function": {"index": 0, "name": "get_weather", "arguments": {"city": "Austin"}}}
        ]},
        {"role": "tool", "content": "{\"temp_f\":71}", "tool_name": "get_weather"},
        // OpenAI: arguments as a JSON string, explicit id/type.
        {"role": "assistant", "tool_calls": [
            {"id": "call_t", "type": "function", "function": {"name": "get_time", "arguments": "{\"tz\":\"UTC\"}"}}
        ]},
        {"role": "tool", "content": "12:00", "tool_call_id": "call_t", "name": "get_time"},
    ]));
    let tools = serde_json::json!([
        {"type": "function", "function": {
            "name": "get_weather",
            "description": "Weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }},
        {"type": "function", "function": {"name": "get_time", "strict": false}},
    ]);
    let choice = serde_json::json!({"type": "function", "function": {"name": "get_time"}});
    let request = chat_tool_request_from_wire(&messages, Some(&tools), Some(&choice)).unwrap();

    assert_eq!(request.tools.len(), 2);
    assert_eq!(
        request.tools[0].function.parameters_json.as_deref(),
        Some(r#"{"properties":{"city":{"type":"string"}},"type":"object"}"#),
        "schemas are canonicalized (sorted keys, compact)"
    );
    assert_eq!(request.tools[1].function.parameters_json, None);
    assert_eq!(
        request.tool_choice,
        Some(ToolChoice::Function {
            name: "get_time".into()
        })
    );
    assert_eq!(request.messages[1].content, "");
    let history = &request.messages[1].tool_calls[0];
    assert_eq!(history.id, "");
    assert_eq!(history.r#type, "function");
    assert_eq!(history.function.arguments_json, r#"{"city":"Austin"}"#);
    assert_eq!(request.messages[2].name.as_deref(), Some("get_weather"));
    assert_eq!(
        request.messages[3].tool_calls[0].function.arguments_json,
        r#"{"tz":"UTC"}"#
    );
    assert_eq!(request.messages[4].tool_call_id.as_deref(), Some("call_t"));

    let mut spec = InferenceJobSpec {
        model_cid: String::new(),
        messages: request.messages,
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(8),
        stream: true,
        tools: request.tools,
        tool_choice: request.tool_choice,
    };
    assert!(spec.uses_tools());
    assert!(crate::router::tools::validate_tool_request(&spec).is_ok());
    spec.tool_choice = Some(ToolChoice::Function {
        name: "missing".into(),
    });
    assert!(crate::router::tools::validate_tool_request(&spec).is_err());
}

#[test]
fn chat_tool_translation_treats_null_and_empty_tools_as_plain_chat() {
    let messages = wire_messages(serde_json::json!([{"role": "user", "content": "hi"}]));
    for tools in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!([])),
    ] {
        let request = chat_tool_request_from_wire(&messages, tools.as_ref(), None).unwrap();
        assert!(request.tools.is_empty() && request.tool_choice.is_none());
        let spec = InferenceJobSpec {
            model_cid: String::new(),
            messages: request.messages,
            prompt: None,
            resume_from: None,
            sampling: SamplingParams::default(),
            max_tokens: Some(8),
            stream: true,
            tools: request.tools,
            tool_choice: None,
        };
        assert!(!spec.uses_tools());
    }
}

#[test]
fn chat_tool_translation_rejects_malformed_tool_inputs() {
    let user = wire_messages(serde_json::json!([{"role": "user", "content": "hi"}]));
    for tools in [
        serde_json::json!({"type": "function"}),
        serde_json::json!([{"type": "function"}]),
        serde_json::json!([{"type": "function", "function": {"name": "a", "future": 1}}]),
        serde_json::json!([{"type": "function", "function": {"name": "a", "strict": true}}]),
    ] {
        assert!(
            chat_tool_request_from_wire(&user, Some(&tools), None).is_err(),
            "{tools}"
        );
    }
    for choice in [
        serde_json::json!("sometimes"),
        serde_json::json!(3),
        serde_json::json!({"type": "function"}),
        serde_json::json!({"type": "function", "function": {"name": "a", "x": 1}}),
    ] {
        assert!(
            chat_tool_request_from_wire(&user, None, Some(&choice)).is_err(),
            "{choice}"
        );
    }
    let numeric_args = wire_messages(serde_json::json!([
        {"role": "assistant", "tool_calls": [{"function": {"name": "a", "arguments": 7}}]}
    ]));
    assert!(chat_tool_request_from_wire(&numeric_args, None, None).is_err());
    let disagreeing_names = wire_messages(serde_json::json!([
        {"role": "tool", "content": "x", "tool_name": "a", "name": "b"}
    ]));
    assert!(chat_tool_request_from_wire(&disagreeing_names, None, None).is_err());
    assert!(
        serde_json::from_value::<Vec<WireMessage>>(serde_json::json!([
            {"role": "assistant", "tool_calls": [{"function": {"name": "a"}, "future": 1}]}
        ]))
        .is_err()
    );
}

#[test]
fn chat_chunks_accept_tool_calls_only_for_tool_requests_and_after_text() {
    let call = crate::router::tools::test_support::call("call_1", "get_weather", "{}");
    let call_chunk = |seq| {
        output_chunk(
            seq,
            OUTPUT_CHUNK_KIND_TOOL_CALL,
            serde_json::to_vec(&call).unwrap(),
        )
    };

    let mut seq = 0;
    let mut calls = Some(Vec::new());
    assert_eq!(
        validated_chat_chunk(&output_chunk(0, "token", "hi"), &mut seq, &mut calls),
        Ok(Some("hi"))
    );
    assert_eq!(
        validated_chat_chunk(&call_chunk(1), &mut seq, &mut calls),
        Ok(None)
    );
    assert_eq!(calls.as_deref(), Some(&[call.clone()][..]));
    assert!(validated_chat_chunk(&output_chunk(2, "token", "late"), &mut seq, &mut calls).is_err());

    let mut seq = 0;
    assert!(validated_chat_chunk(&call_chunk(0), &mut seq, &mut None).is_err());
    assert!(validated_chat_chunk(&call_chunk(1), &mut 0, &mut Some(Vec::new())).is_err());
    for data in [
        b"not json".to_vec(),
        serde_json::to_vec(&crate::router::tools::test_support::call("", "a", "{}")).unwrap(),
        serde_json::to_vec(&crate::router::tools::test_support::call("c", "a", "[1]")).unwrap(),
    ] {
        let chunk = output_chunk(0, OUTPUT_CHUNK_KIND_TOOL_CALL, data);
        assert!(validated_chat_chunk(&chunk, &mut 0, &mut Some(Vec::new())).is_err());
    }
    let mut full = Some(vec![
        call.clone();
        crate::router::tools::MAX_TOOL_CALLS_PER_TURN
    ]);
    assert!(validated_chat_chunk(&call_chunk(0), &mut 0, &mut full).is_err());
}

#[test]
fn ollama_tool_calls_render_object_arguments_with_function_index() {
    let rendered = ollama_tool_calls_json(&[
        crate::router::tools::test_support::call("call_a", "get_weather", r#"{"city":"Austin"}"#),
        crate::router::tools::test_support::call("call_b", "get_time", "{}"),
    ]);
    assert_eq!(
        rendered,
        serde_json::json!([
            {"id": "call_a", "function": {"index": 0, "name": "get_weather", "arguments": {"city": "Austin"}}},
            {"id": "call_b", "function": {"index": 1, "name": "get_time", "arguments": {}}},
        ])
    );
}

#[test]
fn tool_calls_terminal_maps_to_stop_done_reason_and_needs_a_tool_request() {
    let mut terminal = HttpTerminal::default();
    terminal.observe(Completion::ToolCalls, None);
    assert_eq!(terminal.done_reason(), "stop");
    terminal.require_tool_calls_only_for_tool_requests(true);
    assert!(terminal.failure_reason().is_none());
    terminal.require_tool_calls_only_for_tool_requests(false);
    assert!(terminal.failure_reason().is_some());
}

// ---------------------------------------------------------------------------
// Tool calling: in-process HTTP end-to-end (Ollama + OpenAI surfaces)
// ---------------------------------------------------------------------------

const TOOL_MODEL: &str = "toolmodel";

async fn tool_test_app(
    worker: Arc<dyn phase_protocol::DynWorker>,
    backend: &str,
) -> (Router, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let transport: Arc<dyn crate::registry::DhtTransport> =
        Arc::new(crate::router::tools::test_support::MemoryDht::default());
    let registry = Arc::new(crate::registry::ModelRegistry::new(
        identity.clone(),
        transport.clone(),
    ));
    registry
        .advertise_loaded(crate::registry::ModelCapabilities::now(
            TOOL_MODEL,
            crate::registry::ModelCid([42; 32]),
            "Q4_K_M",
            8192,
            2,
            backend,
        ))
        .await
        .unwrap();
    let discovery = Arc::new(
        phase_net::Discovery::new(phase_net::DiscoveryConfig {
            identity: Some(identity.clone()),
            ..phase_net::DiscoveryConfig::default()
        })
        .unwrap(),
    );
    let policy = Arc::new(
        crate::policy::PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        transport,
        policy.clone(),
        temp.path().join("grants.json"),
        temp.path().join("control.token"),
    )
    .unwrap();
    let state = AppState {
        router: Arc::new(LucidRouter::new(
            Some(worker),
            registry.clone(),
            policy.clone(),
            identity.clone(),
            discovery.clone(),
        )),
        client_identity: identity,
        registry,
        model_dir: None,
        artifact_store: None,
        verified_model_dir: None,
        content_plane: None,
        consumer,
        discovery,
        policy,
        node_config: crate::node_config::NodeConfigStore::load_or_default(Some(
            temp.path().join("node.toml"),
        ))
        .unwrap(),
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
    };
    (router(state, false), temp)
}

fn scripted_tool_worker() -> Arc<dyn phase_protocol::DynWorker> {
    Arc::new(
        crate::router::tools::test_support::ScriptedToolWorker::weather(NodeIdentity::generate()),
    )
}

struct CollectedResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    trailers: Option<HeaderMap>,
}

impl CollectedResponse {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("JSON body")
    }

    fn lines(&self) -> Vec<serde_json::Value> {
        self.body
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).expect("NDJSON line"))
            .collect()
    }

    /// SSE `data:` payloads; the `[DONE]` sentinel is returned as a string.
    fn sse(&self) -> Vec<serde_json::Value> {
        std::str::from_utf8(&self.body)
            .unwrap()
            .split("\n\n")
            .filter(|event| !event.is_empty())
            .map(|event| {
                let data = event.strip_prefix("data: ").expect("SSE data event");
                if data == "[DONE]" {
                    serde_json::Value::String(data.to_string())
                } else {
                    serde_json::from_str(data).expect("SSE JSON")
                }
            })
            .collect()
    }
}

async fn post_json(app: &Router, path: &str, body: serde_json::Value) -> CollectedResponse {
    use tower::ServiceExt as _;
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = std::pin::pin!(response.into_body());
    let mut data = Vec::new();
    let mut trailers = None;
    while let Some(frame) =
        std::future::poll_fn(|cx| axum::body::HttpBody::poll_frame(body.as_mut(), cx)).await
    {
        let frame = frame.expect("body frame");
        match frame.into_data() {
            Ok(bytes) => data.extend_from_slice(&bytes),
            Err(frame) => trailers = frame.into_trailers().ok(),
        }
    }
    CollectedResponse {
        status,
        headers,
        body: data,
        trailers,
    }
}

fn weather_tools_json() -> serde_json::Value {
    serde_json::json!([
        {"type": "function", "function": {
            "name": "get_weather",
            "description": "Current weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }},
        {"type": "function", "function": {"name": "get_time"}}
    ])
}

#[tokio::test]
async fn ollama_chat_returns_tool_calls_with_object_arguments_non_streaming() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let response = post_json(
        &app,
        "/api/chat",
        serde_json::json!({
            "model": TOOL_MODEL,
            "stream": false,
            "messages": [{"role": "user", "content": "weather and time?"}],
            "tools": weather_tools_json(),
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.json());
    let body = response.json();
    assert_eq!(body["done"], true);
    assert_eq!(body["done_reason"], "stop");
    assert_eq!(body["message"]["content"], "Let me check.");
    let calls = body["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_a");
    assert_eq!(calls[0]["function"]["index"], 0);
    assert_eq!(calls[0]["function"]["name"], "get_weather");
    assert_eq!(
        calls[0]["function"]["arguments"],
        serde_json::json!({"city": "Austin"})
    );
    assert_eq!(calls[1]["function"]["index"], 1);
    assert_eq!(response.headers[HEADER_TRUST_LABEL], "local");
    assert!(response.headers.contains_key("X-Phase-Receipt"));
}

#[tokio::test]
async fn ollama_chat_streams_text_then_verified_tool_calls_then_done() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let response = post_json(
        &app,
        "/api/chat",
        serde_json::json!({
            "model": TOOL_MODEL,
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"function": {"name": "get_weather", "arguments": {"city": "Austin"}}}
                ]},
                {"role": "tool", "content": "{\"temp_f\":71}", "tool_name": "get_weather"},
            ],
            "tools": weather_tools_json(),
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let lines = response.lines();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(lines[0]["message"]["content"], "Let me ");
    assert_eq!(lines[1]["message"]["content"], "check.");
    assert_eq!(lines[2]["done"], false);
    let calls = lines[2]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["function"]["arguments"]["city"], "Austin");
    assert_eq!(calls[1]["function"]["name"], "get_time");
    assert_eq!(lines[3]["done"], true);
    assert_eq!(lines[3]["done_reason"], "stop");
    assert_eq!(lines[3][TERMINAL_TRUST_LABEL], "local");
    assert!(lines[3].get("x_phase_commitment").is_some());
    assert_eq!(
        response.trailers.as_ref().unwrap()[HEADER_TRUST_LABEL],
        "local"
    );
}

#[tokio::test]
async fn openai_chat_completions_returns_string_arguments_and_tool_calls_finish() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let response = post_json(
        &app,
        "/v1/chat/completions",
        serde_json::json!({
            "model": TOOL_MODEL,
            "messages": [{"role": "developer", "content": "be brief"}, {"role": "user", "content": [{"type": "text", "text": "weather?"}]}],
            "tools": weather_tools_json(),
            "tool_choice": "auto",
            "temperature": 0.1,
            "max_tokens": 64,
            "user": "ignored",
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.json());
    let body = response.json();
    assert_eq!(body["object"], "chat.completion");
    assert!(body["id"].as_str().unwrap().starts_with("chatcmpl-"));
    let choice = &body["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(choice["message"]["content"], "Let me check.");
    let calls = choice["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(calls[0]["type"], "function");
    assert_eq!(calls[0]["id"], "call_a");
    assert_eq!(calls[0]["function"]["arguments"], r#"{"city":"Austin"}"#);
    assert_eq!(body["usage"]["prompt_tokens"], 7);
    assert_eq!(response.headers[HEADER_TRUST_LABEL], "local");
}

#[tokio::test]
async fn openai_chat_completions_streams_sse_with_tool_call_deltas_and_done() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let response = post_json(
        &app,
        "/v1/chat/completions",
        serde_json::json!({
            "model": TOOL_MODEL,
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": "weather?"}],
            "tools": weather_tools_json(),
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers[header::CONTENT_TYPE], "text/event-stream");
    let events = response.sse();
    assert_eq!(events.last().unwrap(), "[DONE]");
    assert_eq!(events[0]["choices"][0]["delta"]["role"], "assistant");
    let text: String = events
        .iter()
        .filter_map(|event| event["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "Let me check.");
    let tool_event = events
        .iter()
        .find(|event| event["choices"][0]["delta"].get("tool_calls").is_some())
        .expect("tool-call delta");
    let calls = tool_event["choices"][0]["delta"]["tool_calls"]
        .as_array()
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["index"], 0);
    assert_eq!(calls[1]["index"], 1);
    assert_eq!(
        calls[1]["function"]["arguments"],
        r#"{"tz":"America/Chicago"}"#
    );
    let finish = events
        .iter()
        .find(|event| event["choices"][0]["finish_reason"].is_string())
        .expect("finish chunk");
    assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(finish[TERMINAL_TRUST_LABEL], "local");
    let usage = &events[events.len() - 2];
    assert_eq!(usage["choices"], serde_json::json!([]));
    assert_eq!(usage["usage"]["completion_tokens"], 2);
    assert_eq!(
        response.trailers.as_ref().unwrap()[HEADER_TRUST_LABEL],
        "local"
    );
}

#[tokio::test]
async fn openai_models_lists_the_tags_catalog() {
    use tower::ServiceExt as _;
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["object"], "list");
    assert!(body["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|model| model["id"] == "toolmodel:latest" && model["object"] == "model"));
}

#[tokio::test]
async fn tool_requests_fail_with_clean_400s() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    let too_many: Vec<_> = (0..=crate::router::tools::MAX_TOOLS_PER_REQUEST)
        .map(|i| serde_json::json!({"type": "function", "function": {"name": format!("t{i}")}}))
        .collect();
    let user = serde_json::json!([{"role": "user", "content": "hi"}]);
    for (path, body) in [
        (
            "/api/chat",
            serde_json::json!({"model": TOOL_MODEL, "messages": user, "tools": too_many}),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({"model": TOOL_MODEL, "messages": user, "tools": too_many}),
        ),
        (
            "/api/chat",
            serde_json::json!({"model": TOOL_MODEL, "messages": user, "tools": weather_tools_json(), "tool_choice": {"type": "function", "function": {"name": "nope"}}}),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({"model": TOOL_MODEL, "messages": user, "tool_choice": "required"}),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({"model": TOOL_MODEL, "messages": user, "n": 2}),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({"model": TOOL_MODEL, "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}]}),
        ),
    ] {
        let response = post_json(&app, path, body.clone()).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{path} {body}");
        let error = response.json();
        if path.starts_with("/v1") {
            assert_eq!(error["error"]["type"], "invalid_request_error");
        } else {
            assert!(error["error"].is_string());
        }
    }
}

#[tokio::test]
async fn tool_requests_to_non_llama_backends_are_clean_400s() {
    // Router-level: the only executor advertises a non-tool backend.
    let (app, _temp) = tool_test_app(Arc::new(crate::echo::EchoWorker::new()), "echo").await;
    for path in ["/api/chat", "/v1/chat/completions"] {
        let response = post_json(
            &app,
            path,
            serde_json::json!({
                "model": TOOL_MODEL,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": weather_tools_json(),
            }),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(
            response.json().to_string().contains("llama.cpp backend"),
            "{path}: {:?}",
            response.json()
        );
    }

    // Worker-level: the advertisement claims llama.cpp but the worker
    // refuses with `BadManifest` — still a client error, not a 500.
    let (app, _temp) = tool_test_app(Arc::new(crate::echo::EchoWorker::new()), "llama.cpp").await;
    for path in ["/api/chat", "/v1/chat/completions"] {
        let response = post_json(
            &app,
            path,
            serde_json::json!({
                "model": TOOL_MODEL,
                "stream": false,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": weather_tools_json(),
            }),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(response
            .json()
            .to_string()
            .contains("not supported by the echo backend"));
    }
}

#[tokio::test]
async fn tool_call_output_for_a_plain_chat_request_fails_closed() {
    let (app, _temp) = tool_test_app(scripted_tool_worker(), "llama.cpp").await;
    for (path, body) in [
        (
            "/api/chat",
            serde_json::json!({"model": TOOL_MODEL, "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({"model": TOOL_MODEL, "messages": [{"role": "user", "content": "hi"}]}),
        ),
    ] {
        let response = post_json(&app, path, body).await;
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert!(
            response.json().to_string().contains("without tools"),
            "{path}"
        );
    }
}
