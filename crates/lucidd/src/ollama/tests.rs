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
    assert!(ttl > chrono::Duration::minutes(9));
    // `verify_for_remote_execution` above also bounds the TTL, so HTTP
    // manifests stay relayable to peers.
    assert!(ttl <= chrono::Duration::minutes(10));
}

#[test]
fn registry_metadata_uses_real_capabilities_and_ollama_unknown_values() {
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
    assert_eq!(listing["size"].as_u64(), Some(0));
    assert_eq!(listing["details"]["parameter_size"], "");
    assert_eq!(listing["details"]["format"], "gguf");
    assert_eq!(listing["details"]["quantization_level"], "Q4_K_M");

    let shown = serde_json::to_value(show_response_from_caps(&caps))
        .expect("serialize registry-backed show response");
    assert_eq!(shown["model_info"]["phase.model_cid"], cid.to_hex());
    assert_eq!(shown["model_info"]["phase.context_length"], 32_768);
    assert_eq!(shown["details"]["parameter_size"], "");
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
    assert_eq!(shown["details"]["parameter_size"], "");
    assert_eq!(shown["details"]["quantization_level"], "Q4_K_M");
    let tag = serde_json::to_value(tag_model_from_installed(&installed)).unwrap();
    assert_eq!(tag["size"].as_u64(), Some(42_000));
    assert_eq!(tag["details"]["parameter_size"], "");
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
async fn readiness_challenge_proves_control_token_without_bearer_only_on_loopback() {
    use hmac::{Hmac, KeyInit, Mac};
    use tower::ServiceExt as _;

    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |r| r, true).await;
    let token = std::fs::read(temp.path().join("control.token")).unwrap();
    let nonce = "0123456789abcdefABCDEF0123456789";
    let path = "/api/lucid/challenge";
    for value in [nonce.to_owned(), nonce.repeat(2)] {
        let uri = format!("{path}?nonce={value}");
        let response = send_with_bearer(&app, Method::GET, &uri, None, None).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
        let mut mac = Hmac::<sha2_11::Sha256>::new_from_slice(&token).unwrap();
        mac.update(b"phase-lucid-ready-v1:");
        mac.update(value.as_bytes());
        let expected = hex::encode(mac.finalize().into_bytes());
        assert_eq!(response.json(), serde_json::json!({"hmac": expected}));
    }
    for query in [
        String::new(),
        format!("?nonce={}", &nonce[..31]),
        format!("?nonce={}0", nonce.repeat(2)),
        format!("?nonce={nonce}G"),
        format!("?nonce={nonce}%C3%A9"),
        format!("?nonce={nonce}&nonce={nonce}"),
    ] {
        let uri = format!("{path}{query}");
        let response = send_with_bearer(&app, Method::GET, &uri, None, None).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{uri}");
    }
    let uri = format!("{path}?nonce={nonce}");
    let request = Request::builder()
        .uri(&uri)
        .header(header::HOST, "host.docker.internal")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let (public, _temp) = test_app_with_bind(|_| None, "llama.cpp", None, |r| r, false).await;
    let response = send_with_bearer(&public, Method::GET, &uri, None, None).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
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
fn chat_errors_say_whether_a_helper_is_in_use_or_did_not_connect() {
    use crate::worker_llama::{HELPER_IN_USE_REFUSAL, HELPER_NOT_CONNECTED_REFUSAL};
    let shown = |detail: &str| {
        // The same load can fail here or on the computer that serves the chat.
        let local = RouterError::Worker(WorkerError::Other(detail.to_string()));
        let remote = RouterError::Relay(format!("worker error: {detail}"));
        let message = public_dispatch_error(&local);
        assert_eq!(message, public_dispatch_error(&remote));
        message
    };
    assert!(shown(HELPER_IN_USE_REFUSAL).contains("in use by another computer"));
    assert!(shown(HELPER_NOT_CONNECTED_REFUSAL).contains("did not attach in time"));
    let older_node = RouterError::Relay(
        "worker error: trusted-circle RPC layer offload did not attach every enrolled peer".into(),
    );
    assert!(public_dispatch_error(&older_node).contains("did not attach in time"));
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
        local_only: false,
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
    assert_eq!(tag["size"].as_u64(), Some(0));
    assert_eq!(tag["details"]["parameter_size"], "");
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
        receipt: None,
    };
    let mut successful = serde_json::json!({ "done": true, "done_reason": "stop" });
    annotate_stream_terminal(&mut successful, &successful_terminal, &verified_receipt);
    assert_eq!(successful["x_lucid_receipt_verified"], "true");
    assert_eq!(successful["x_phase_commitment"], hex32(&[7u8; 32]));
    assert!(successful.get("error").is_none());

    let failed_receipt = FinishedReceipt {
        verification: ReceiptVerification::Failed,
        commitment: None,
        receipt: None,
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
        receipt: None,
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
        receipt: None,
    };
    assert_eq!(
        completed_trust_label(Some("trusted-circle-sharded"), &local_sharded, None).await,
        Some(TrustLabel::TrustedCircleSharded)
    );
    assert_eq!(
        verification_state_for_result(
            crate::public_guard::RouteClass::TrustedCircleSharded,
            ReceiptVerification::Local,
            Some(TrustLabel::TrustedCircleSharded),
        ),
        crate::public_guard::VerificationState::Local
    );
    assert_eq!(
        verification_state_for_result(
            crate::public_guard::RouteClass::TrustedCircleSharded,
            ReceiptVerification::Failed,
            Some(TrustLabel::TrustedCircleSharded),
        ),
        crate::public_guard::VerificationState::Unknown
    );
    assert_eq!(
        verification_state_for_result(
            crate::public_guard::RouteClass::TrustedCircleSharded,
            ReceiptVerification::Pending,
            Some(TrustLabel::TrustedCircleSharded),
        ),
        crate::public_guard::VerificationState::Unknown
    );
    assert_eq!(
        verification_state_for_result(
            crate::public_guard::RouteClass::TrustedCircleSharded,
            ReceiptVerification::Verified,
            Some(TrustLabel::TrustedCircleSharded),
        ),
        crate::public_guard::VerificationState::ReceiptVerified
    );
    assert_eq!(
        completed_trust_label(Some("local"), &local_sharded, None).await,
        Some(TrustLabel::Local)
    );
    let invalid = FinishedReceipt {
        verification: ReceiptVerification::Failed,
        commitment: None,
        receipt: None,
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
fn local_requests_may_ask_for_long_replies_but_peer_manifests_stay_bounded() {
    let (_, max_tokens) =
        parse_ollama_options(Some(&serde_json::json!({"num_predict": 16384}))).unwrap();
    assert_eq!(max_tokens, 16384);
    let error = parse_ollama_options(Some(&serde_json::json!({"num_predict": 16385}))).unwrap_err();
    assert_eq!(
        error,
        "options.num_predict must be an integer within 1..=16384"
    );

    for via in [RouteVia::Local, RouteVia::TrustedCircleSharded] {
        assert_eq!(max_tokens_for_route(&via, 16384), 16384);
        assert_eq!(max_tokens_for_route(&via, 4096), 4096);
    }
    let peer = RouteVia::Peer {
        peer_id: PeerId::random(),
    };
    assert_eq!(max_tokens_for_route(&peer, 16384), MAX_REMOTE_MAX_TOKENS);
    assert_eq!(max_tokens_for_route(&peer, 8192), 8192);
    assert_eq!(max_tokens_for_route(&peer, 1024), 1024);
    // The bound peers enforce on inbound manifests.
    assert_eq!(
        crate::policy::PolicyConfig::default().remote_max_tokens_ceiling(),
        MAX_REMOTE_MAX_TOKENS
    );
}

#[test]
fn openai_requests_for_a_peer_are_capped_before_signing() {
    for field in ["max_tokens", "max_completion_tokens"] {
        let request: openai::OpenAiChatRequest = serde_json::from_value(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "write a long report"}],
            field: 16384,
        }))
        .unwrap();
        let (_, job, _) = openai::job_from_request(request).unwrap();
        assert_eq!(job.max_tokens, Some(16384), "{field}");

        for via in [RouteVia::Local, RouteVia::TrustedCircleSharded] {
            let mut local = job.clone();
            openai::bound_job_for_route(&mut local, &via);
            assert_eq!(local.max_tokens, Some(16384), "{field} local");
        }
        let mut remote = job.clone();
        openai::bound_job_for_route(
            &mut remote,
            &RouteVia::Peer {
                peer_id: PeerId::random(),
            },
        );
        assert_eq!(
            remote.max_tokens,
            Some(MAX_REMOTE_MAX_TOKENS),
            "{field} peer"
        );
    }
}

#[test]
fn ollama_options_refuse_unknown_unbounded_and_duplicate_controls() {
    for options in [
        serde_json::json!({"future_backend_knob": true}),
        serde_json::json!({"num_predict": 0}),
        serde_json::json!({"num_predict": 16385}),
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
    assert!(validate_embedding_input(&["x".repeat(MAX_HTTP_INPUT_BYTES + 1)]).is_err());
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
        parallel_tool_calls: None,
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
            parallel_tool_calls: None,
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
    let turn = || {
        Some(ToolTurn::new(
            &tool_turn_spec(),
            [9; 32],
            &NodeIdentity::generate(),
        ))
    };

    let mut seq = 0;
    let mut tool_turn = turn();
    assert_eq!(
        validated_chat_chunk(&output_chunk(0, "token", "hi"), &mut seq, &mut tool_turn),
        Ok(Some("hi"))
    );
    assert_eq!(
        validated_chat_chunk(&call_chunk(1), &mut seq, &mut tool_turn),
        Ok(None)
    );
    assert_eq!(tool_turn.as_ref().unwrap().calls(), &[call.clone()][..]);
    assert!(
        validated_chat_chunk(&output_chunk(2, "token", "late"), &mut seq, &mut tool_turn).is_err()
    );

    let mut seq = 0;
    assert!(validated_chat_chunk(&call_chunk(0), &mut seq, &mut None).is_err());
    assert!(validated_chat_chunk(&call_chunk(1), &mut 0, &mut turn()).is_err());
    for data in [
        b"not json".to_vec(),
        serde_json::to_vec(&crate::router::tools::test_support::call("", "a", "{}")).unwrap(),
        serde_json::to_vec(&crate::router::tools::test_support::call("c", "a", "[1]")).unwrap(),
    ] {
        let chunk = output_chunk(0, OUTPUT_CHUNK_KIND_TOOL_CALL, data);
        assert!(validated_chat_chunk(&chunk, &mut 0, &mut turn()).is_err());
    }

    // Per-turn count cap.
    let mut tool_turn = turn();
    let mut seq = 0;
    for index in 0..crate::router::tools::MAX_TOOL_CALLS_PER_TURN {
        let call =
            crate::router::tools::test_support::call(&format!("c{index}"), "get_weather", "{}");
        let chunk = output_chunk(
            seq,
            OUTPUT_CHUNK_KIND_TOOL_CALL,
            serde_json::to_vec(&call).unwrap(),
        );
        validated_chat_chunk(&chunk, &mut seq, &mut tool_turn).unwrap();
    }
    assert!(validated_chat_chunk(&call_chunk(seq), &mut seq, &mut tool_turn).is_err());

    // Aggregate argument cap (128 KiB per turn), even though each call is
    // within its own 32 KiB bound.
    let near_cap = format!(
        r#"{{"k":"{}"}}"#,
        "v".repeat(crate::router::tools::MAX_TOOL_CALL_ARGS_BYTES - 16)
    );
    let mut tool_turn = turn();
    let mut seq = 0;
    let results: Vec<_> = (0..5)
        .map(|index| {
            let call = crate::router::tools::test_support::call(
                &format!("c{index}"),
                "get_weather",
                &near_cap,
            );
            let chunk = output_chunk(
                seq,
                OUTPUT_CHUNK_KIND_TOOL_CALL,
                serde_json::to_vec(&call).unwrap(),
            );
            validated_chat_chunk(&chunk, &mut seq, &mut tool_turn).map(|_| ())
        })
        .collect();
    assert!(results[..4].iter().all(Result::is_ok));
    assert!(results[4]
        .as_ref()
        .is_err_and(|error| error.contains("per turn")));
}

/// A tool-calling spec declaring `get_weather` and `get_time`.
fn tool_turn_spec() -> InferenceJobSpec {
    let messages = wire_messages(serde_json::json!([{"role": "user", "content": "weather?"}]));
    let request =
        chat_tool_request_from_wire(&messages, Some(&weather_tools_json()), None).unwrap();
    InferenceJobSpec {
        model_cid: "ab".repeat(32),
        messages: request.messages,
        prompt: None,
        resume_from: None,
        sampling: SamplingParams::default(),
        max_tokens: Some(16),
        stream: true,
        tools: request.tools,
        tool_choice: None,
        parallel_tool_calls: None,
    }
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

/// An in-process app whose local worker is built by `make_worker` from this
/// node's identity (as `main.rs` does), so local receipts are verifiable.
async fn tool_test_app(
    make_worker: impl FnOnce(&NodeIdentity) -> Arc<dyn phase_protocol::DynWorker>,
    backend: &str,
) -> (Router, tempfile::TempDir) {
    test_app_with(
        |identity| Some(make_worker(identity)),
        backend,
        None,
        |router| router,
    )
    .await
}

/// [`tool_test_app`] with an optional worker (`None` = consume-only), an
/// optional foreign node that also advertises `TOOL_MODEL`, and a hook to
/// configure the router (slot queue, open-peer access).
async fn test_app_with(
    make_worker: impl FnOnce(&NodeIdentity) -> Option<Arc<dyn phase_protocol::DynWorker>>,
    backend: &str,
    foreign_advertiser: Option<&NodeIdentity>,
    configure: impl FnOnce(LucidRouter) -> LucidRouter,
) -> (Router, tempfile::TempDir) {
    test_app_with_bind(make_worker, backend, foreign_advertiser, configure, false).await
}

async fn test_app_with_bind(
    make_worker: impl FnOnce(&NodeIdentity) -> Option<Arc<dyn phase_protocol::DynWorker>>,
    backend: &str,
    foreign_advertiser: Option<&NodeIdentity>,
    configure: impl FnOnce(LucidRouter) -> LucidRouter,
    loopback_bind: bool,
) -> (Router, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let worker = make_worker(&identity);
    let transport: Arc<dyn crate::registry::DhtTransport> =
        Arc::new(crate::router::tools::test_support::MemoryDht::default());
    let registry = Arc::new(crate::registry::ModelRegistry::new(
        identity.clone(),
        transport.clone(),
    ));
    let caps = crate::registry::ModelCapabilities::now(
        TOOL_MODEL,
        crate::registry::ModelCid([42; 32]),
        "Q4_K_M",
        8192,
        2,
        backend,
    );
    registry.advertise_loaded(caps.clone()).await.unwrap();
    if let Some(foreign) = foreign_advertiser {
        let ad = crate::registry::SignedModelAdvertisement::sign(caps.clone(), foreign).unwrap();
        transport
            .put_record(caps.model_cid.dht_key(), ad.encode().unwrap())
            .await
            .unwrap();
    }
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
        router: Arc::new(configure(LucidRouter::new(
            worker,
            registry.clone(),
            policy.clone(),
            identity.clone(),
            discovery.clone(),
        ))),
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
        tor_socks5_proxy: None,
    };
    (router(state, loopback_bind), temp)
}

fn scripted_tool_worker(identity: &NodeIdentity) -> Arc<dyn phase_protocol::DynWorker> {
    Arc::new(crate::router::tools::test_support::ScriptedToolWorker::weather(identity.clone()))
}

struct CollectedResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    trailers: Option<HeaderMap>,
}

impl CollectedResponse {
    fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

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
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    assert_eq!(body["prompt_eval_count"], 7);
    assert_eq!(body["eval_count"], 2);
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
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    assert_eq!(lines[3]["prompt_eval_count"], 7);
    assert_eq!(lines[3]["eval_count"], 2);
    assert_eq!(lines[3]["done_reason"], "stop");
    assert_eq!(lines[3][TERMINAL_TRUST_LABEL], "local");
    assert!(lines[3].get("x_phase_commitment").is_some());
    assert_eq!(
        response.trailers.as_ref().unwrap()[HEADER_TRUST_LABEL],
        "local"
    );
}

#[tokio::test]
async fn openai_chat_accepts_pi_no_store_payload_and_rejects_store_true() {
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
    // Pi 1.6.1 openai-completions sends these fields with its default
    // usage and store compatibility flags.
    let mut request = serde_json::json!({
        "model": TOOL_MODEL,
        "messages": [
            {"role": "developer", "content": "Be concise."},
            {"role": "user", "content": "What is the weather?"}
        ],
        "stream": true,
        "stream_options": {"include_usage": true},
        "store": false,
        "max_completion_tokens": 64,
        "tools": weather_tools_json(),
    });
    let response = post_json(&app, "/v1/chat/completions", request.clone()).await;
    assert_eq!(response.status, StatusCode::OK);
    let events = response.sse();
    assert_eq!(events.last().unwrap(), "[DONE]");
    assert_eq!(
        events[events.len() - 2]["usage"],
        serde_json::json!({
            "prompt_tokens": 7,
            "completion_tokens": 2,
            "total_tokens": 9,
        })
    );

    request["store"] = serde_json::json!(true);
    let response = post_json(&app, "/v1/chat/completions", request).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json()["error"]["message"],
        "store=true is not supported by LUCID"
    );
}

#[tokio::test]
async fn openai_chat_completions_returns_string_arguments_and_tool_calls_finish() {
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    assert_eq!(
        body["usage"],
        serde_json::json!({
            "prompt_tokens": 7,
            "completion_tokens": 2,
            "total_tokens": 9,
        })
    );
    assert_eq!(response.headers[HEADER_TRUST_LABEL], "local");
}

#[tokio::test]
async fn openai_chat_completions_streams_sse_with_tool_call_deltas_and_done() {
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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
    let (app, _temp) = tool_test_app(|_| Arc::new(crate::echo::EchoWorker::new()), "echo").await;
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
    let (app, _temp) =
        tool_test_app(|_| Arc::new(crate::echo::EchoWorker::new()), "llama.cpp").await;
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
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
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

// ---------------------------------------------------------------------------
// Tool calling: release only verified, contract-compliant calls
// ---------------------------------------------------------------------------

fn scripted_with(
    edit: impl FnOnce(&mut crate::router::tools::test_support::ScriptedToolWorker) + 'static,
) -> impl FnOnce(&NodeIdentity) -> Arc<dyn phase_protocol::DynWorker> {
    move |identity| {
        let mut script =
            crate::router::tools::test_support::ScriptedToolWorker::weather(identity.clone());
        edit(&mut script);
        Arc::new(script)
    }
}

fn tool_chat_body(path: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": TOOL_MODEL,
        "stream": stream,
        "messages": [{"role": "user", "content": if path.starts_with("/v1") { "weather? (openai)" } else { "weather?" }}],
        "tools": weather_tools_json(),
    })
}

/// No tool call is visible anywhere in a (failed) response body.
fn assert_no_released_tool_calls(response: &CollectedResponse) {
    let text = String::from_utf8_lossy(&response.body);
    assert!(!text.contains("\"tool_calls\":"), "{text}");
    assert!(!text.contains("get_weather"), "{text}");
}

#[tokio::test]
async fn local_tool_calls_require_a_verified_local_receipt() {
    use crate::router::tools::test_support::ScriptedReceipt;
    for (mode, expected) in [
        (ScriptedReceipt::Missing, "no signed receipt"),
        (ScriptedReceipt::ForeignSigner, "not signed by this node"),
        (
            ScriptedReceipt::Tampered,
            "does not match the terminal result",
        ),
    ] {
        for path in ["/api/chat", "/v1/chat/completions"] {
            for stream in [false, true] {
                let (app, _temp) = tool_test_app(
                    scripted_with(move |script| script.receipt = mode),
                    "llama.cpp",
                )
                .await;
                let response = post_json(&app, path, tool_chat_body(path, stream)).await;
                let text = String::from_utf8_lossy(&response.body).into_owned();
                if stream {
                    // Text may already have streamed; the tool calls must not.
                    assert_eq!(response.status, StatusCode::OK, "{mode:?} {path}");
                    assert!(
                        !text.contains("\"tool_calls\":["),
                        "{mode:?} {path}: {text}"
                    );
                    assert!(text.contains(expected), "{mode:?} {path}: {text}");
                } else {
                    assert_eq!(
                        response.status,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "{mode:?} {path}: {text}"
                    );
                    assert!(text.contains(expected), "{mode:?} {path}: {text}");
                    assert_no_released_tool_calls(&response);
                }
            }
        }
    }
}

#[tokio::test]
async fn tool_calls_violating_the_request_contract_are_never_released() {
    use crate::router::tools::test_support::call;
    type ScriptEdit = Box<dyn FnOnce(&mut crate::router::tools::test_support::ScriptedToolWorker)>;
    let cases: Vec<(&str, ScriptEdit, serde_json::Value)> = vec![
        (
            "did not declare",
            Box::new(|script| script.calls = vec![call("c1", "delete_everything", "{}")]),
            serde_json::json!({}),
        ),
        (
            "at least one tool call",
            Box::new(|script| script.calls.clear()),
            serde_json::json!({}),
        ),
        (
            "unique",
            Box::new(|script| {
                script.calls = vec![
                    call("c1", "get_weather", "{}"),
                    call("c1", "get_time", "{}"),
                ]
            }),
            serde_json::json!({}),
        ),
        (
            "forbids tool calls",
            Box::new(|_| {}),
            serde_json::json!({"tool_choice": "none"}),
        ),
        (
            "forced function",
            Box::new(|_| {}),
            serde_json::json!({"tool_choice": {"type": "function", "function": {"name": "get_time"}}}),
        ),
        (
            "only valid with a tool_calls terminal",
            Box::new(|script| script.completion = Completion::Stop),
            serde_json::json!({}),
        ),
    ];
    for (expected, edit, extra) in cases {
        let (app, _temp) = tool_test_app(scripted_with(edit), "llama.cpp").await;
        for path in ["/api/chat", "/v1/chat/completions"] {
            let mut body = tool_chat_body(path, false);
            for (key, value) in extra.as_object().unwrap() {
                body[key] = value.clone();
            }
            let response = post_json(&app, path, body).await;
            let text = String::from_utf8_lossy(&response.body).into_owned();
            assert_eq!(
                response.status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{path}: {text}"
            );
            assert!(text.contains(expected), "{expected} {path}: {text}");
            assert_no_released_tool_calls(&response);
        }
    }
}

#[tokio::test]
async fn openai_parallel_tool_calls_false_is_signed_and_enforced() {
    // Two calls under parallel_tool_calls=false violate the signed contract.
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
    let mut body = tool_chat_body("/v1/chat/completions", false);
    body["parallel_tool_calls"] = serde_json::json!(false);
    let response = post_json(&app, "/v1/chat/completions", body.clone()).await;
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(String::from_utf8_lossy(&response.body).contains("the request allows"));

    // One call is fine.
    let (app, _temp) = tool_test_app(
        scripted_with(|script| script.calls.truncate(1)),
        "llama.cpp",
    )
    .await;
    let response = post_json(&app, "/v1/chat/completions", body).await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.json());
    assert_eq!(
        response.json()["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The switch is signed into the job only when tools are declared.
    let parse = |value: serde_json::Value| {
        let request: openai::OpenAiChatRequest = serde_json::from_value(value).unwrap();
        openai::job_from_request(request).map(|(_, job, _)| job)
    };
    let job = parse(serde_json::json!({
        "model": "m", "messages": [{"role": "user", "content": "hi"}],
        "tools": weather_tools_json(), "parallel_tool_calls": false,
    }))
    .unwrap();
    assert_eq!(job.parallel_tool_calls, Some(false));
    let job = parse(serde_json::json!({
        "model": "m", "messages": [{"role": "user", "content": "hi"}],
        "parallel_tool_calls": false,
    }))
    .unwrap();
    assert_eq!(job.parallel_tool_calls, None);
    assert!(!job.uses_tools());
}

// ---------------------------------------------------------------------------
// Open WebUI v0.12.3 request shapes
// ---------------------------------------------------------------------------
//
// Reconstructed from the Open WebUI v0.12.3 source (not live captures):
// `utils/payload.py` (`apply_model_params_to_body_ollama`: `think` forwarded
// verbatim at the root; temperature/presence_penalty/frequency_penalty/
// num_predict moved under `options`; `convert_messages_openai_to_ollama`:
// tool calls as `{index, id, function: {name, arguments: <object>}}` with
// `content: ""`), `routers/ollama.py` (`ChatMessage` passes `thinking` and
// `tool_call_id` through) and `utils/misc.py` (`convert_output_to_messages`:
// OpenAI assistant turns `{content: "", tool_calls: [{id, type, function:
// {name, arguments: <string>}}]}` and tool turns `{role, tool_call_id,
// content}` without `name`).

fn open_webui_ollama_chat(think: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "model": TOOL_MODEL,
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "What's the weather and time in Austin?"},
            {
                "role": "assistant",
                "content": "",
                "thinking": "The user wants weather; call the tool.",
                "tool_calls": [
                    {"index": 0, "id": "call_0123456789abcdef01234567", "function": {
                        "name": "get_weather", "arguments": {"city": "Austin"}
                    }},
                    {"index": 1, "id": null, "function": {
                        "name": "get_time", "arguments": {}
                    }}
                ]
            },
            {"role": "tool", "tool_call_id": "call_0123456789abcdef01234567", "content": "{\"temp_f\": 71}"},
            {"role": "user", "content": "And tomorrow?"}
        ],
        "stream": true,
        "options": {
            "temperature": 0.8,
            "top_p": 0.9,
            "presence_penalty": 0.5,
            "frequency_penalty": 0.25,
            "num_predict": 256,
            "seed": 42,
            "stop": ["</answer>"]
        },
        "tools": weather_tools_json(),
        "think": think,
    })
}

fn open_webui_openai_chat() -> serde_json::Value {
    serde_json::json!({
        "model": TOOL_MODEL,
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "What's the weather in Austin?"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "call_0123456789abcdef01234567", "type": "function", "function": {
                    "name": "get_weather", "arguments": "{\"city\": \"Austin\"}"
                }}
            ]},
            {"role": "tool", "tool_call_id": "call_0123456789abcdef01234567", "content": "{\"temp_f\": 71}"},
            {"role": "user", "content": "And the time?"}
        ],
        "stream": true,
        "stream_options": {"include_usage": true},
        "tools": weather_tools_json(),
        "temperature": 0.7,
        "top_p": 0.9,
        "max_tokens": 512,
        "presence_penalty": 0.3,
        "frequency_penalty": 0.1,
        "seed": 7,
        "stop": ["</answer>"]
    })
}

#[test]
fn open_webui_ollama_shape_parses_and_signs_without_losing_tool_history() {
    for think in [
        serde_json::Value::Null,
        serde_json::json!(false),
        serde_json::json!(true),
        serde_json::json!("low"),
    ] {
        let body = open_webui_ollama_chat(think.clone());
        let request: ChatRequest = serde_json::from_value(body).expect("Open WebUI shape decodes");
        assert_eq!(validate_chat_request(&request), Ok(()), "{think}");
        let translated = chat_tool_request_from_wire(
            &request.messages,
            request.tools.as_ref(),
            request.tool_choice.as_ref(),
        )
        .unwrap();
        let assistant = &translated.messages[2];
        assert_eq!(assistant.tool_calls.len(), 2);
        assert_eq!(
            assistant.tool_calls[0].function.arguments_json,
            r#"{"city":"Austin"}"#
        );
        assert_eq!(
            assistant.tool_calls[1].id, "",
            "null ids are allowed in history"
        );
        assert_eq!(assistant.tool_calls[1].function.arguments_json, "{}");
        // `thinking` is not part of the conversation forwarded to the model.
        assert!(!serde_json::to_string(assistant)
            .unwrap()
            .contains("call the tool"));
        assert_eq!(
            translated.messages[3].tool_call_id.as_deref(),
            Some("call_0123456789abcdef01234567")
        );
        let (sampling, max_tokens) = parse_ollama_options(request.options.as_ref()).unwrap();
        assert_eq!(max_tokens, 256);
        assert_eq!(sampling.params["presence_penalty"], "0.5");
        assert_eq!(sampling.params["frequency_penalty"], "0.25");
    }
    for bad_think in [serde_json::json!("extreme"), serde_json::json!(3)] {
        let request: ChatRequest =
            serde_json::from_value(open_webui_ollama_chat(bad_think)).unwrap();
        assert!(validate_chat_request(&request).is_err());
    }
    for penalty in [-2.5, 2.01] {
        let options = serde_json::json!({"presence_penalty": penalty});
        assert!(parse_ollama_options(Some(&options)).is_err(), "{penalty}");
    }
}

#[test]
fn open_webui_openai_shape_parses_into_a_signed_tool_job() {
    let request: openai::OpenAiChatRequest =
        serde_json::from_value(open_webui_openai_chat()).expect("Open WebUI shape decodes");
    let (model, job, include_usage) = openai::job_from_request(request).unwrap();
    assert_eq!(model, TOOL_MODEL);
    assert!(include_usage && job.stream && job.uses_tools());
    assert_eq!(job.max_tokens, Some(512));
    assert_eq!(job.sampling.params["presence_penalty"], "0.3");
    assert_eq!(job.sampling.params["frequency_penalty"], "0.1");
    assert_eq!(
        job.messages[2].tool_calls[0].function.arguments_json,
        r#"{"city": "Austin"}"#
    );
    assert_eq!(job.messages[3].role, PhaseChatRole::Tool);
    assert!(job.messages[3].name.is_none());

    for (key, value) in [("presence_penalty", 2.5), ("frequency_penalty", -3.0)] {
        let mut body = open_webui_openai_chat();
        body[key] = serde_json::json!(value);
        let request: openai::OpenAiChatRequest = serde_json::from_value(body).unwrap();
        assert!(openai::job_from_request(request).is_err(), "{key}");
    }
}

#[tokio::test]
async fn open_webui_requests_are_served_end_to_end_on_both_surfaces() {
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;

    let response = post_json(
        &app,
        "/api/chat",
        open_webui_ollama_chat(serde_json::json!(false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let lines = response.lines();
    let calls = lines
        .iter()
        .find_map(|line| line["message"]["tool_calls"].as_array())
        .expect("tool calls released after verification");
    assert_eq!(calls[0]["function"]["index"], 0);
    assert_eq!(
        calls[0]["function"]["arguments"],
        serde_json::json!({"city": "Austin"})
    );
    assert_eq!(lines.last().unwrap()["done_reason"], "stop");

    let response = post_json(&app, "/v1/chat/completions", open_webui_openai_chat()).await;
    assert_eq!(response.status, StatusCode::OK);
    let events = response.sse();
    assert_eq!(events.last().unwrap(), "[DONE]");
    assert!(events
        .iter()
        .any(|event| event["choices"][0]["finish_reason"] == "tool_calls"));
}

// ---------------------------------------------------------------------------
// Slot queue: streamed status, busy refusals, telemetry, input caps
// ---------------------------------------------------------------------------

use crate::router::queue::test_support::HeldWorker;
use crate::router::queue::{SlotQueue, SlotQueueConfig};
use std::time::Duration;

async fn queued_test_app(
    worker: &HeldWorker,
    config: SlotQueueConfig,
) -> (Router, tempfile::TempDir, Arc<SlotQueue>) {
    let queue = SlotQueue::new(config, || 4);
    let worker = worker.clone();
    let configured = Arc::clone(&queue);
    let (app, temp) = test_app_with(
        move |_| Some(Arc::new(worker) as Arc<dyn phase_protocol::DynWorker>),
        "llama.cpp",
        None,
        move |router| router.with_slot_queue(configured),
    )
    .await;
    (app, temp, queue)
}

async fn get_with_bearer(app: &Router, path: &str, token: &str) -> CollectedResponse {
    use tower::ServiceExt as _;
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    CollectedResponse {
        status,
        headers,
        body,
        trailers: None,
    }
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn chat_body(stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": TOOL_MODEL,
        "messages": [{"role": "user", "content": "hi"}],
        "stream": stream,
    })
}

/// Occupy the only slot with a non-streaming chat the worker holds.
async fn occupy_slot(
    app: &Router,
    queue: &Arc<SlotQueue>,
) -> tokio::task::JoinHandle<CollectedResponse> {
    let app = app.clone();
    let running = tokio::spawn(async move { post_json(&app, "/api/chat", chat_body(false)).await });
    let queue = Arc::clone(queue);
    wait_until("the slot to be taken", move || {
        queue.stats().active_slots == 1
    })
    .await;
    running
}

fn status_of(line: &serde_json::Value) -> Option<&serde_json::Value> {
    line.get("x_lucid_status")
}

#[tokio::test]
async fn queued_chat_streams_status_frames_before_the_reply_and_reports_telemetry() {
    let worker = HeldWorker::new();
    let (app, temp, queue) = queued_test_app(&worker, SlotQueueConfig::default()).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let running = occupy_slot(&app, &queue).await;

    let waiting = {
        let app = app.clone();
        tokio::spawn(async move { post_json(&app, "/api/chat", chat_body(true)).await })
    };
    // While queued, telemetry shows the position and the aggregate queue,
    // metadata only.
    let telemetry = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let telemetry = get_with_bearer(&app, "/api/lucid/telemetry", &token).await;
            assert_eq!(telemetry.status, StatusCode::OK);
            let value = telemetry.json();
            if value["active_requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|request| request["phase"] == "queued")
            {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queued phase in telemetry");
    assert_eq!(
        telemetry["queue"],
        serde_json::json!({"active_slots": 1, "max_slots": 1, "queued": 1, "max_queue_depth": 16})
    );
    let queued = telemetry["active_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["phase"] == "queued")
        .unwrap();
    assert_eq!(queued["queue_position"], 1);
    assert_eq!(queued["queue_depth"], 1);
    let serialized = telemetry.to_string();
    assert!(!serialized.contains("hi\""), "no prompt text in telemetry");
    assert!(!serialized.contains("peer_id"));

    worker.release_one();
    worker.release_one();
    assert_eq!(running.await.unwrap().status, StatusCode::OK);
    let response = waiting.await.unwrap();
    assert_eq!(response.status, StatusCode::OK);
    let lines = response.lines();
    assert_eq!(
        status_of(&lines[0]),
        Some(&serde_json::json!({
            "phase": "queued",
            "position": 1,
            "depth": 1,
            "message": "Waiting for an open slot (position 1 of 1)",
        }))
    );
    let first_text = lines
        .iter()
        .position(|line| line["message"]["content"] != "")
        .expect("reply text");
    for line in &lines[..first_text] {
        // Status frames never carry reply text and never end the stream.
        assert_eq!(
            line["message"],
            serde_json::json!({"role": "assistant", "content": ""})
        );
        assert_eq!(line["done"], false);
        assert!(status_of(line).is_some());
    }
    assert!(lines[..first_text]
        .iter()
        .any(|line| status_of(line).unwrap()["phase"] == "loading"));
    let reply: String = lines
        .iter()
        .filter_map(|line| line["message"]["content"].as_str())
        .collect();
    assert_eq!(reply, "ih");
    assert!(lines[first_text..]
        .iter()
        .all(|line| status_of(line).is_none()));
    let last = lines.last().unwrap();
    assert_eq!(last["done"], true);
    assert_eq!(last["done_reason"], "stop");

    let telemetry = get_with_bearer(&app, "/api/lucid/telemetry", &token)
        .await
        .json();
    assert_eq!(telemetry["queue"]["queued"], 0);
    assert_eq!(telemetry["queue"]["active_slots"], 0);
    assert!(telemetry["recent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .all(|request| request["queue_position"].is_null()));
}

#[tokio::test]
async fn queued_generate_status_frames_carry_an_empty_response() {
    let worker = HeldWorker::new();
    let (app, _temp, queue) = queued_test_app(&worker, SlotQueueConfig::default()).await;
    let running = occupy_slot(&app, &queue).await;
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            post_json(
                &app,
                "/api/generate",
                serde_json::json!({"model": TOOL_MODEL, "prompt": "hi", "stream": true}),
            )
            .await
        })
    };
    wait_until("the generate request to queue", {
        let queue = Arc::clone(&queue);
        move || queue.stats().queued == 1
    })
    .await;
    worker.release_one();
    worker.release_one();
    running.await.unwrap();
    let lines = waiting.await.unwrap().lines();
    assert_eq!(status_of(&lines[0]).unwrap()["phase"], "queued");
    assert_eq!(lines[0]["response"], "");
    assert!(lines[0].get("message").is_none());
    let reply: String = lines
        .iter()
        .filter_map(|line| line["response"].as_str())
        .collect();
    assert_eq!(reply, "ih");
}

#[tokio::test]
async fn queued_openai_stream_reports_status_as_sse_comments() {
    let worker = HeldWorker::new();
    let (app, _temp, queue) = queued_test_app(&worker, SlotQueueConfig::default()).await;
    let running = occupy_slot(&app, &queue).await;
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            post_json(
                &app,
                "/v1/chat/completions",
                serde_json::json!({
                    "model": TOOL_MODEL,
                    "messages": [{"role": "user", "content": "hi"}],
                    "stream": true,
                }),
            )
            .await
        })
    };
    wait_until("the OpenAI request to queue", {
        let queue = Arc::clone(&queue);
        move || queue.stats().queued == 1
    })
    .await;
    worker.release_one();
    worker.release_one();
    running.await.unwrap();
    let response = waiting.await.unwrap();
    assert_eq!(response.status, StatusCode::OK);
    let body = std::str::from_utf8(&response.body).unwrap();
    assert!(
        body.contains(": lucid-status queued position=1 depth=1\n\n"),
        "{body}"
    );
    assert!(body.contains(": lucid-status loading\n\n"), "{body}");
    // Every non-comment event is still a well-formed data event.
    let data: Vec<&str> = body
        .split("\n\n")
        .filter(|event| !event.is_empty() && !event.starts_with(':'))
        .collect();
    let mut content = String::new();
    for event in &data {
        let payload = event.strip_prefix("data: ").expect("data event");
        if payload == "[DONE]" {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(payload).unwrap();
        if let Some(text) = value["choices"][0]["delta"]["content"].as_str() {
            content.push_str(text);
        }
    }
    assert_eq!(content, "ih");
    assert_eq!(data.last(), Some(&"data: [DONE]"));
}

#[tokio::test]
async fn a_full_queue_is_503_with_retry_after_on_every_surface() {
    let worker = HeldWorker::new();
    let (app, _temp, queue) = queued_test_app(
        &worker,
        SlotQueueConfig {
            max_queue_depth: 0,
            ..SlotQueueConfig::default()
        },
    )
    .await;
    let running = occupy_slot(&app, &queue).await;

    let chat = post_json(&app, "/api/chat", chat_body(true)).await;
    assert_eq!(chat.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(chat.headers.get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(std::str::from_utf8(&chat.body).unwrap(), BUSY_RESPONSE);
    assert!(BUSY_RESPONSE.starts_with("router busy:"));

    let generate = post_json(
        &app,
        "/api/generate",
        serde_json::json!({"model": TOOL_MODEL, "prompt": "hi", "stream": false}),
    )
    .await;
    assert_eq!(generate.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(generate.headers.get(header::RETRY_AFTER).unwrap(), "5");

    let openai = post_json(
        &app,
        "/v1/chat/completions",
        serde_json::json!({"model": TOOL_MODEL, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(openai.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(openai.headers.get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(openai.json()["error"]["message"], BUSY_RESPONSE);
    assert_eq!(worker.calls(), 1);

    worker.release_one();
    assert_eq!(running.await.unwrap().status, StatusCode::OK);
}

#[tokio::test]
async fn giving_up_in_the_queue_is_a_busy_failure_not_a_server_error() {
    let worker = HeldWorker::new();
    let (app, _temp, queue) = queued_test_app(
        &worker,
        SlotQueueConfig {
            max_queue_wait: Duration::from_millis(200),
            ..SlotQueueConfig::default()
        },
    )
    .await;
    let running = occupy_slot(&app, &queue).await;

    let blocking = post_json(&app, "/api/chat", chat_body(false)).await;
    assert_eq!(blocking.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(blocking.headers.get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(blocking.json()["error"], QUEUE_WAIT_TIMEOUT_RESPONSE);

    let streamed = post_json(&app, "/api/chat", chat_body(true)).await;
    assert_eq!(streamed.status, StatusCode::OK);
    let lines = streamed.lines();
    assert_eq!(status_of(&lines[0]).unwrap()["phase"], "queued");
    let last = lines.last().unwrap();
    assert_eq!(last["done"], true);
    assert_eq!(last["done_reason"], "error");
    assert_eq!(last["error"], QUEUE_WAIT_TIMEOUT_RESPONSE);

    let openai = post_json(
        &app,
        "/v1/chat/completions",
        serde_json::json!({"model": TOOL_MODEL, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(openai.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(openai.headers.get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(worker.calls(), 1);

    worker.release_one();
    assert_eq!(running.await.unwrap().status, StatusCode::OK);
    assert_eq!(queue.stats().queued, 0);
}

#[test]
fn queue_progress_is_rendered_only_from_strictly_parsed_fields() {
    let queued = HttpProgress::from_event(&crate::router::queue::queued_progress(
        crate::router::queue::QueueStatus {
            position: 2,
            depth: 5,
        },
    ));
    assert_eq!(
        queued.status_json(),
        serde_json::json!({
            "phase": "queued",
            "position": 2,
            "depth": 5,
            "message": "Waiting for an open slot (position 2 of 5)",
        })
    );
    // A peer's free text never reaches a client.
    let hostile = HttpProgress::from_event(&phase_protocol::ProgressUpdate {
        kind: "queued".to_string(),
        fraction: None,
        message: Some("visit https://example.invalid now".to_string()),
    });
    assert_eq!(
        hostile.status_json(),
        serde_json::json!({
            "phase": "queued",
            "position": null,
            "depth": null,
            "message": "Waiting for an open slot",
        })
    );
    let loading = HttpProgress::from_event(&phase_protocol::ProgressUpdate {
        kind: "model_load".to_string(),
        fraction: Some(0.5),
        message: Some("anything".to_string()),
    });
    assert_eq!(loading.status_json()["phase"], "loading");
    assert_eq!(loading.status_json()["message"], "Preparing the model");
}

#[test]
fn telemetry_tracks_queue_position_until_the_first_token() {
    let tracker = Arc::new(TelemetryTracker::default());
    let guard = tracker.begin("chat", "resolving");
    guard.set_routed("m", Some("local"), Some("local"));
    guard.observe_progress(&HttpProgress {
        phase: HttpProgressPhase::Queued,
        queue: Some(crate::router::queue::QueueStatus {
            position: 3,
            depth: 4,
        }),
    });
    let (active, _) = tracker.snapshot();
    assert_eq!(active[0].phase, "queued");
    assert_eq!(active[0].queue_position, Some(3));
    assert_eq!(active[0].queue_depth, Some(4));

    guard.observe_progress(&HttpProgress {
        phase: HttpProgressPhase::Loading,
        queue: None,
    });
    let (active, _) = tracker.snapshot();
    assert_eq!(active[0].phase, "loading");
    assert_eq!(active[0].queue_position, None);

    guard.record_token();
    // A late queue report cannot move a streaming request back.
    guard.observe_progress(&HttpProgress {
        phase: HttpProgressPhase::Queued,
        queue: None,
    });
    let (active, _) = tracker.snapshot();
    assert_eq!(active[0].phase, "streaming");
    guard.finish("stop", Some("local"), Some(1));
    let (_, recent) = tracker.snapshot();
    let value = serde_json::to_value(&recent[0]).unwrap();
    assert!(value["queue_position"].is_null());
    assert!(value["queue_depth"].is_null());
}

#[test]
fn local_http_accepts_long_contexts_up_to_one_and_a_half_mib() {
    assert_eq!(MAX_HTTP_INPUT_BYTES, 1536 * 1024);
    assert_eq!(MAX_HTTP_BODY_BYTES, 4 * 1024 * 1024);
    let at_cap: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "x".repeat(MAX_HTTP_INPUT_BYTES)}],
    }))
    .unwrap();
    assert_eq!(validate_chat_request(&at_cap), Ok(()));
    let over: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "x".repeat(MAX_HTTP_INPUT_BYTES + 1)}],
    }))
    .unwrap();
    assert_eq!(
        validate_chat_request(&over),
        Err("chat input exceeds the 1572864-byte limit")
    );
    let generate: GenerateRequest = serde_json::from_value(serde_json::json!({
        "model": "m", "prompt": "x".repeat(MAX_HTTP_INPUT_BYTES + 1),
    }))
    .unwrap();
    assert_eq!(
        validate_generate_request(&generate),
        Err("generate input exceeds the 1572864-byte limit")
    );
    // Measured in bytes: multi-byte text counts at its UTF-8 size, the same
    // unit the tool validator and the relay bounds use.
    let multibyte: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "é".repeat(MAX_HTTP_INPUT_BYTES / 2 + 1)}],
    }))
    .unwrap();
    assert_eq!(
        validate_chat_request(&multibyte),
        Err("chat input exceeds the 1572864-byte limit")
    );
    let openai: openai::OpenAiChatRequest = serde_json::from_value(serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "x".repeat(MAX_HTTP_INPUT_BYTES + 1)}],
    }))
    .unwrap();
    assert_eq!(
        openai::job_from_request(openai).err().as_deref(),
        Some("chat input exceeds the 1572864-byte limit")
    );
}

#[tokio::test]
async fn http_body_cap_admits_long_contexts_and_still_bounds_the_body() {
    let (app, _temp) = test_app_with(|_| None, "llama.cpp", None, |router| router).await;
    // ~1.4 MB of input passes the body limit and the input cap, reaching
    // routing (which refuses: this node has no worker and no peers).
    let long = serde_json::json!({
        "model": "not-installed",
        "messages": [{"role": "user", "content": "x".repeat(1_400_000)}],
        "stream": false,
    });
    let response = post_json(&app, "/api/chat", long).await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(std::str::from_utf8(&response.body)
        .unwrap()
        .starts_with("router refused:"));
    let too_big = serde_json::json!({
        "model": "not-installed",
        "messages": [{"role": "user", "content": "x".repeat(MAX_HTTP_BODY_BYTES)}],
    });
    let response = post_json(&app, "/api/chat", too_big).await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn long_input_for_a_network_peer_is_a_clean_400() {
    let foreign = NodeIdentity::generate();
    // Consume-only node: the model is only reachable through a peer.
    let (app, _temp) = test_app_with(
        |_| None,
        "llama.cpp",
        Some(&foreign),
        |router| router.with_remote_access(None, true),
    )
    .await;
    let content = "x".repeat(300 * 1024);
    let chat = post_json(
        &app,
        "/api/chat",
        serde_json::json!({
            "model": TOOL_MODEL,
            "messages": [{"role": "user", "content": content}],
            "stream": true,
        }),
    )
    .await;
    assert_eq!(
        chat.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        chat.body.len()
    );
    assert_eq!(chat.json()["error"], REMOTE_INPUT_TOO_LARGE);

    let openai = post_json(
        &app,
        "/v1/chat/completions",
        serde_json::json!({
            "model": TOOL_MODEL,
            "messages": [{"role": "user", "content": content}],
        }),
    )
    .await;
    assert_eq!(openai.status, StatusCode::BAD_REQUEST);
    assert_eq!(openai.json()["error"]["message"], REMOTE_INPUT_TOO_LARGE);
}

#[tokio::test]
async fn local_tool_requests_accept_long_contexts_beyond_the_relay_bound() {
    let (app, _temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
    // A coding-agent turn with tools well past the 256 KiB relay bound.
    let history = "x".repeat(crate::router::tools::MAX_COMBINED_INPUT_BYTES * 2);
    for (path, body) in [
        (
            "/api/chat",
            serde_json::json!({
                "model": TOOL_MODEL,
                "stream": false,
                "messages": [{"role": "user", "content": history}],
                "tools": weather_tools_json(),
            }),
        ),
        (
            "/v1/chat/completions",
            serde_json::json!({
                "model": TOOL_MODEL,
                "messages": [{"role": "user", "content": history}],
                "tools": weather_tools_json(),
            }),
        ),
    ] {
        let response = post_json(&app, path, body).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{path}: {:?}",
            response.json()
        );
    }
    // The local bound still applies.
    let too_long = post_json(
        &app,
        "/api/chat",
        serde_json::json!({
            "model": TOOL_MODEL,
            "stream": false,
            "messages": [{"role": "user", "content": "x".repeat(MAX_HTTP_INPUT_BYTES)}],
            "tools": weather_tools_json(),
        }),
    )
    .await;
    assert_eq!(too_long.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn long_tool_requests_bound_for_a_peer_are_a_clean_400() {
    let foreign = NodeIdentity::generate();
    let (app, _temp) = test_app_with(
        |_| None,
        "llama.cpp",
        Some(&foreign),
        |router| router.with_remote_access(None, true),
    )
    .await;
    let response = post_json(
        &app,
        "/api/chat",
        serde_json::json!({
            "model": TOOL_MODEL,
            "stream": false,
            "messages": [{"role": "user", "content": "x".repeat(300 * 1024)}],
            "tools": weather_tools_json(),
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.json()["error"], REMOTE_INPUT_TOO_LARGE);
}

// ---------------------------------------------------------------------------
// Slice quorum: hidden models, retryable refusals, cluster status, settings
// ---------------------------------------------------------------------------

async fn send_with_bearer(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> CollectedResponse {
    use tower::ServiceExt as _;
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    CollectedResponse {
        status,
        headers,
        body,
        trailers: None,
    }
}

fn lists_tool_model(response: &CollectedResponse) -> bool {
    String::from_utf8_lossy(&response.body).contains(TOOL_MODEL)
}

#[tokio::test]
async fn a_model_waiting_for_its_slices_is_hidden_refused_with_retry_after_and_reported() {
    use crate::cluster::quorum::test_support::{cluster, Cluster};

    let cid = crate::registry::ModelCid([42; 32]).to_hex();
    let cluster = cluster(&cid, 3, &[4, 4]);
    let quorum = cluster.handle.clone();
    let (app, temp) = test_app_with(
        |identity| {
            Some(Arc::new(crate::echo::EchoWorker {
                token_delay: Duration::from_millis(0),
                identity: identity.clone(),
            }) as Arc<dyn phase_protocol::DynWorker>)
        },
        "llama.cpp",
        None,
        move |router| router.with_cluster_quorum(quorum),
    )
    .await;
    let token_text = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let token = Some(token_text.as_str());
    let chat = || {
        serde_json::json!({
            "model": TOOL_MODEL,
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false,
        })
    };

    // Helpers seen once: not counted yet.
    cluster.poll().await;
    let required = cluster.layout.required_slices;
    for path in ["/api/tags", "/v1/models"] {
        let listed = send_with_bearer(&app, Method::GET, path, None, None).await;
        assert_eq!(listed.status, StatusCode::OK);
        assert!(!lists_tool_model(&listed), "{path} hides a waiting model");
    }
    let expected = format!("cluster quorum not met: 3/{required} slices online");
    for path in ["/api/chat", "/v1/chat/completions"] {
        let refused = post_json(&app, path, chat()).await;
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(refused.headers[header::RETRY_AFTER], "5", "{path}");
        let body = String::from_utf8_lossy(&refused.body);
        assert!(body.contains(&expected), "{path}: {body}");
    }

    let status = send_with_bearer(&app, Method::GET, "/api/lucid/cluster", token, None).await;
    assert_eq!(status.status, StatusCode::OK);
    let status = status.json();
    assert_eq!(status["cluster_auto_split"], true);
    assert!(status["cluster_helper_budget_bytes"].is_null());
    let entry = &status["quorum"][0];
    // The alias the engine's model source reports.
    assert_eq!(entry["model"], "big-model");
    assert_eq!(entry["model_cid"], cid);
    assert_eq!(entry["state"], "waiting");
    assert_eq!(entry["required_slices"], required);
    assert_eq!(entry["online_slices"], 3);
    assert_eq!(entry["local_slices"], 3);
    assert_eq!(entry["helpers"].as_array().unwrap().len(), 2);
    assert_eq!(entry["helpers"][1]["label"], "Helper 2");
    assert_eq!(entry["helpers"][1]["status"], "stale");

    let telemetry = get_with_bearer(&app, "/api/lucid/telemetry", &token_text)
        .await
        .json();
    assert_eq!(
        telemetry["cluster"]["quorum"],
        serde_json::json!({"required": required, "online": 3, "state": "waiting"})
    );
    assert_eq!(telemetry["cluster"]["local_slices"], 3);
    let serialized = telemetry.to_string();
    for helper in &cluster.helpers {
        assert!(!serialized.contains(&helper.to_string()), "no PeerIds");
    }

    // Second offer: every slice online, so the model is listed and served.
    cluster.poll().await;
    assert!(lists_tool_model(
        &send_with_bearer(&app, Method::GET, "/api/tags", None, None).await
    ));
    let served = post_json(&app, "/api/chat", chat()).await;
    assert_eq!(
        served.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&served.body)
    );
    assert_eq!(
        served.headers[HEADER_ROUTED_VIA], "trusted-circle-sharded",
        "the plan uses helpers"
    );
    assert_eq!(
        served.headers[HEADER_ROUTE], "trusted-circle-sharded",
        "sharded route header matches"
    );
    assert_eq!(
        served.headers[HEADER_VERIFICATION], "local",
        "locally coordinated sharded run emits local verification instead of unknown"
    );

    // Rebalance needs the control token and returns the cluster status.
    let Cluster { engine, .. } = cluster;
    let _engine = engine.spawn();
    let path = "/api/lucid/cluster/rebalance";
    let unauthorized = send_with_bearer(&app, Method::POST, path, None, None).await;
    assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
    let rebalanced = send_with_bearer(&app, Method::POST, path, token, None).await;
    assert_eq!(rebalanced.status, StatusCode::OK);
    assert_eq!(rebalanced.json()["quorum"][0]["state"], "ready");
}

#[tokio::test]
async fn cluster_settings_round_trip_and_rebalance_needs_slice_planning() {
    let (app, temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let token = Some(token.as_str());
    let settings = |body: serde_json::Value| {
        let app = app.clone();
        async move {
            send_with_bearer(&app, Method::POST, "/api/lucid/settings", token, Some(body)).await
        }
    };
    let cid = "ab".repeat(32);

    // Cluster mode decides whether slice planning runs at all, helpers or
    // not: flipping it needs a restart even with no helpers configured.
    let enabled = settings(serde_json::json!({"cluster_enabled": true}))
        .await
        .json();
    assert_eq!(enabled["restart_required"], true);
    let unchanged = settings(serde_json::json!({"cluster_enabled": true}))
        .await
        .json();
    assert_eq!(unchanged["restart_required"], false);

    let set = settings(serde_json::json!({
        "cluster_helper_budget_bytes": 8_u64 << 30,
        "cluster_slice_overrides": {cid.clone(): 4},
    }))
    .await;
    assert_eq!(
        set.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&set.body)
    );
    let set = set.json();
    assert_eq!(set["cluster_helper_budget_bytes"], 8_u64 << 30);
    assert_eq!(set["cluster_slice_overrides"][&cid], 4);
    assert_eq!(set["cluster_auto_split"], true);
    assert_eq!(
        set["restart_required"], false,
        "budget and overrides apply live"
    );

    // Omitted leaves the budget; null and 0 both return to the measured one.
    let unchanged = settings(serde_json::json!({"onboarding_completed": true}))
        .await
        .json();
    assert_eq!(unchanged["cluster_helper_budget_bytes"], 8_u64 << 30);
    for clear in [serde_json::Value::Null, serde_json::json!(0)] {
        settings(serde_json::json!({"cluster_helper_budget_bytes": 8_u64 << 30})).await;
        let cleared = settings(serde_json::json!({"cluster_helper_budget_bytes": clear}))
            .await
            .json();
        assert!(
            cleared["cluster_helper_budget_bytes"].is_null(),
            "{cleared}"
        );
    }
    for invalid in [
        serde_json::json!({"cluster_helper_budget_bytes": 1024}),
        serde_json::json!({"cluster_slice_overrides": {cid.clone(): 1}}),
        serde_json::json!({"cluster_slice_overrides": {"not-a-cid": 4}}),
    ] {
        let refused = settings(invalid.clone()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{invalid}");
    }

    // A manual split turns automatic planning off; turning it back on
    // clears the manual split. Both need a restart.
    let manual = settings(serde_json::json!({
        "cluster_rpc_peers": [phase_net::PeerId::random().to_string()],
        "cluster_tensor_split": "30,70",
    }))
    .await;
    assert_eq!(
        manual.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&manual.body)
    );
    let manual = manual.json();
    assert_eq!(manual["cluster_auto_split"], false);
    assert_eq!(manual["restart_required"], true);
    // An explicit null clears the saved manual split (helpers kept).
    let cleared = settings(serde_json::json!({"cluster_tensor_split": null}))
        .await
        .json();
    assert!(cleared["cluster_tensor_split"].is_null(), "{cleared}");
    assert_eq!(cleared["cluster_auto_split"], false);
    assert_eq!(cleared["cluster_rpc_peers"].as_array().unwrap().len(), 1);
    assert_eq!(cleared["restart_required"], true);
    let omitted = settings(serde_json::json!({
        "cluster_tensor_split": "30,70",
    }))
    .await
    .json();
    assert_eq!(omitted["cluster_tensor_split"], "30,70");
    let kept = settings(serde_json::json!({"onboarding_completed": true}))
        .await
        .json();
    assert_eq!(kept["cluster_tensor_split"], "30,70", "omitted leaves it");
    let auto = settings(serde_json::json!({"cluster_auto_split": true}))
        .await
        .json();
    assert_eq!(auto["cluster_auto_split"], true);
    assert!(auto["cluster_tensor_split"].is_null());

    let status = send_with_bearer(&app, Method::GET, "/api/lucid/cluster", token, None)
        .await
        .json();
    assert_eq!(status["quorum"], serde_json::json!([]));
    assert_eq!(status["cluster_slice_overrides"][&cid], 4);
    assert_eq!(status["cluster_auto_split"], true);

    // Without slice planning there is nothing to rebalance.
    let path = "/api/lucid/cluster/rebalance";
    let conflict = send_with_bearer(&app, Method::POST, path, token, None).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    // The endpoint takes no body; one sent is never read.
    let with_body = send_with_bearer(
        &app,
        Method::POST,
        path,
        token,
        Some(serde_json::json!({"padding": "x".repeat(2048)})),
    )
    .await;
    assert_eq!(with_body.status, StatusCode::CONFLICT);
}

/// A local worker that finds the slice quorum unmet at dispatch time (the
/// plan changed after routing).
struct QuorumLostAtDispatch;

impl phase_protocol::Worker for QuorumLostAtDispatch {
    fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
        &[phase_protocol::JobSpecKind::Inference]
    }

    async fn execute(
        &self,
        _job: phase_protocol::SignedManifest<phase_protocol::JobSpec>,
    ) -> Result<(phase_protocol::JobHandle, phase_protocol::JobStream), WorkerError> {
        Err(WorkerError::Other(
            "cluster quorum not met: this model's slice plan changed while it was loading"
                .to_string(),
        ))
    }
}

#[tokio::test]
async fn a_quorum_lost_between_routing_and_dispatch_is_a_retryable_refusal() {
    let (app, _temp) = test_app_with(
        |_| Some(Arc::new(QuorumLostAtDispatch) as Arc<dyn phase_protocol::DynWorker>),
        "llama.cpp",
        None,
        |router| router,
    )
    .await;
    let chat = serde_json::json!({
        "model": TOOL_MODEL,
        "messages": [{"role": "user", "content": "hi"}],
        "stream": false,
    });
    for path in ["/api/chat", "/v1/chat/completions"] {
        let refused = post_json(&app, path, chat.clone()).await;
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(refused.headers[header::RETRY_AFTER], "5", "{path}");
        let body = String::from_utf8_lossy(&refused.body);
        assert!(body.contains("slice plan changed"), "{path}: {body}");
    }
}

#[tokio::test]
async fn virtual_alias_reports_real_model_on_every_chat_surface() {
    use serde_json::json;

    let (app, _temp) = tool_test_app(
        |identity| {
            Arc::new(crate::echo::EchoWorker {
                token_delay: Duration::ZERO,
                identity: identity.clone(),
            })
        },
        "llama.cpp",
    )
    .await;
    for stream in [false, true] {
        for (path, request) in [
            (
                "/api/chat",
                json!({
                    "model": "auto", "stream": stream,
                    "messages": [{"role": "user", "content": "hello"}]
                }),
            ),
            (
                "/api/generate",
                json!({"model": "lucid", "stream": stream, "prompt": "hello"}),
            ),
            (
                "/v1/chat/completions",
                json!({
                    "model": "lucid", "stream": stream,
                    "messages": [{"role": "user", "content": "hello"}]
                }),
            ),
        ] {
            let response = post_json(&app, path, request).await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert_eq!(response.headers[HEADER_RESOLVED_MODEL], TOOL_MODEL);
            let frames = match (stream, path) {
                (false, _) => vec![response.json()],
                (true, "/v1/chat/completions") => response
                    .sse()
                    .into_iter()
                    .filter(|frame| frame != "[DONE]")
                    .collect(),
                (true, _) => response.lines(),
            };
            assert!(!frames.is_empty(), "{path}");
            for frame in frames {
                assert_eq!(frame["model"], TOOL_MODEL, "{path}");
            }
        }
    }
    let show = post_json(&app, "/api/show", json!({"model": "auto"})).await;
    assert_eq!(show.status, StatusCode::OK);
    assert_eq!(show.headers[HEADER_RESOLVED_MODEL], TOOL_MODEL);
    assert_eq!(show.json()["model"], TOOL_MODEL);
    assert_eq!(show.json()["capabilities"], json!(["completion", "tools"]));
    let ready = send_with_bearer(&app, Method::GET, "/v1/models?model=lucid", None, None).await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(ready.headers[HEADER_RESOLVED_MODEL], TOOL_MODEL);
    assert_eq!(ready.json()["data"][0]["id"], TOOL_MODEL);
    assert_eq!(ready.json()["data"][0]["context_length"], 8192);
}

#[tokio::test]
async fn virtual_alias_refuses_unavailable_or_privacy_ineligible_models() {
    use serde_json::json;
    use tower::ServiceExt as _;

    let (app, _temp) = test_app_with(
        |_| Some(Arc::new(crate::echo::EchoWorker::new())),
        "llama.cpp",
        None,
        |router| router.with_local_rpc_offload(true),
    )
    .await;
    let (unserved, _unserved_temp) =
        test_app_with(|_| None, "llama.cpp", None, |router| router).await;
    for (path, body) in [
        (
            "/api/chat",
            json!({"model": "auto", "messages": [{"role": "user", "content": "private"}]}),
        ),
        (
            "/api/generate",
            json!({"model": "auto", "prompt": "private"}),
        ),
        (
            "/v1/chat/completions",
            json!({"model": "lucid", "messages": [{"role": "user", "content": "private"}]}),
        ),
        ("/api/show", json!({"model": "lucid"})),
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HEADER_LOCAL_ONLY, "true")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        assert!(response.headers().get(HEADER_RESOLVED_MODEL).is_none());
        let no_model = post_json(&unserved, path, body).await;
        assert_eq!(no_model.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(no_model.headers[header::RETRY_AFTER], "5");
    }
    let request = Request::builder()
        .uri("/v1/models?model=auto")
        .header(HEADER_LOCAL_ONLY, "true")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "5");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tor_socks5_mode_reports_status_and_blocks_clearnet_downloads_and_providing() {
    use crate::registry::DhtTransport;
    use crate::{ModelRegistry, PhaseNetDhtTransport, PolicyEngine};
    use phase_net::{Discovery, DiscoveryConfig, ReachabilityConfig, TorSocks5Config};
    use serde_json::json;
    use tower::ServiceExt as _;

    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let tor_cfg = TorSocks5Config::new("127.0.0.1:9050".parse().unwrap());
    let discovery = Arc::new(
        Discovery::new_with_reachability(
            DiscoveryConfig {
                identity: Some(identity.clone()),
                ..DiscoveryConfig::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                tor_socks5: Some(tor_cfg),
                ..ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    let transport: Arc<dyn DhtTransport> = Arc::new(PhaseNetDhtTransport::new(discovery.clone()));
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let policy = Arc::new(
        PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    let token_path = temp.path().join("control.token");
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        transport,
        policy.clone(),
        temp.path().join("grants.json"),
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    let node_config =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap();
    let state = AppState {
        router: Arc::new(LucidRouter::new(
            None,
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
        node_config,
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
        tor_socks5_proxy: Some("127.0.0.1:9050".to_string()),
    };
    let app = router(state, true);

    // 1. /api/lucid/status exposes Tor SOCKS5 active + proxy and forces providing/cluster false.
    let status_req = Request::builder()
        .uri("/api/lucid/status")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let status_resp = app.clone().oneshot(status_req).await.unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(status_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let status_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(status_json["tor_socks5_active"], json!(true));
    assert_eq!(status_json["tor_socks5_proxy"], json!("127.0.0.1:9050"));
    assert_eq!(status_json["providing_enabled"], json!(false));
    assert_eq!(status_json["cluster_enabled"], json!(false));

    // 2. Clearnet runtime download is refused fail-closed with 403 Forbidden.
    let dl_req = Request::builder()
        .method(Method::POST)
        .uri("/api/lucid/runtime/setup")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"action": "download_pinned", "confirm_permission": true}).to_string(),
        ))
        .unwrap();
    let dl_resp = app.clone().oneshot(dl_req).await.unwrap();
    assert_eq!(dl_resp.status(), StatusCode::FORBIDDEN);

    // LUMEN's entire image API fails before engine access (including a
    // consented managed download and an attempted distributed generation).
    for (method, uri, payload) in [
        (Method::GET, "/api/lucid/images", json!(null)),
        (
            Method::POST,
            "/api/lucid/images",
            json!({"action":"install_managed_runtime","confirm_permission":true}),
        ),
        (
            Method::POST,
            "/api/lucid/images/generate",
            json!({"execution":"distributed"}),
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:11434")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    assert!(!temp.path().join("lumen-runtime").exists());

    // 3. Enabling providing or cluster sharing is refused fail-closed with 409 Conflict.
    let settings_req = Request::builder()
        .method(Method::POST)
        .uri("/api/lucid/settings")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"providing_enabled": true, "cluster_enabled": true}).to_string(),
        ))
        .unwrap();
    let settings_resp = app.oneshot(settings_req).await.unwrap();
    assert_eq!(settings_resp.status(), StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_summary_query_skips_disk_model_scan_and_returns_immediately() {
    use crate::registry::DhtTransport;
    use crate::{ModelRegistry, PhaseNetDhtTransport, PolicyEngine};
    use phase_net::{Discovery, DiscoveryConfig, ReachabilityConfig};
    use serde_json::json;
    use tower::ServiceExt as _;

    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let discovery = Arc::new(
        Discovery::new_with_reachability(
            DiscoveryConfig {
                identity: Some(identity.clone()),
                ..DiscoveryConfig::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                ..ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    let transport: Arc<dyn DhtTransport> = Arc::new(PhaseNetDhtTransport::new(discovery.clone()));
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let policy = Arc::new(
        PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    let token_path = temp.path().join("control.token");
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        transport,
        policy.clone(),
        temp.path().join("grants.json"),
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    let node_config =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap();
    let state = AppState {
        router: Arc::new(LucidRouter::new(
            None,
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
        node_config,
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
        tor_socks5_proxy: None,
    };
    let app = router(state, true);

    let req = Request::builder()
        .uri("/api/lucid/cluster?summary=1")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["models"], json!([]));
    assert!(body["quorum"].is_array());
    assert!(body["local_node"]["device_name"].is_string());
}

#[tokio::test]
async fn settings_that_could_not_be_saved_leave_the_running_plan_alone() {
    use crate::cluster::quorum::{test_support::cluster, SpawnPlan};

    let cid = crate::registry::ModelCid([42; 32]).to_hex();
    // About 9 slices: 6 fit here, so the first helper in the order is used.
    let cluster = cluster(&cid, 6, &[4, 4]);
    let quorum = cluster.handle.clone();
    let (app, temp) = test_app_with(
        |_| None,
        "llama.cpp",
        None,
        move |router| router.with_cluster_quorum(quorum),
    )
    .await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    cluster.poll().await;
    cluster.poll().await;
    let planned = || {
        let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(&cid) else {
            panic!("ready");
        };
        plan.helpers
    };
    let before = planned();
    let other = *cluster
        .helpers
        .iter()
        .find(|peer| !before.contains(peer))
        .unwrap();
    let save = || {
        send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/settings",
            Some(token.as_str()),
            Some(serde_json::json!({
                "cluster_gpu_order": ["local", other.to_string()]
            })),
        )
    };

    // node.toml saves, policy.toml cannot: the change is taken back.
    let policy_path = temp.path().join("policy.toml");
    let _ = std::fs::remove_file(&policy_path);
    std::fs::create_dir(&policy_path).unwrap();
    assert_eq!(save().await.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(planned(), before);
    cluster.poll().await;
    assert_eq!(planned(), before);

    std::fs::remove_dir(&policy_path).unwrap();
    assert_eq!(save().await.status, StatusCode::OK);
    assert_eq!(planned(), [other]);
}

#[tokio::test]
async fn settings_and_pool_aware_models_expose_spread_mode_relayed_guard_and_fits_pool() {
    use crate::cluster::quorum::test_support::cluster;

    let cid = crate::registry::ModelCid([42; 32]).to_hex();
    // Coordinator holds 3 slices (~10 GiB), helpers hold 4 + 4 slices (~26 GiB).
    // Fixture model needs ~9 slices, so it does NOT fit locally, DOES fit in pool.
    let cluster = cluster(&cid, 3, &[4, 4]);
    let quorum = cluster.handle.clone();
    let (app, temp) = test_app_with(
        |identity| {
            Some(Arc::new(crate::echo::EchoWorker {
                token_delay: Duration::from_millis(0),
                identity: identity.clone(),
            }) as Arc<dyn phase_protocol::DynWorker>)
        },
        "llama.cpp",
        None,
        move |router| router.with_cluster_quorum(quorum),
    )
    .await;
    let token_text = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let token = Some(token_text.as_str());

    // 1. After 1 poll, helpers are warming -> model needs_memory (doesn't fit local or pool yet).
    cluster.poll().await;
    let models_warming = send_with_bearer(&app, Method::GET, "/api/lucid/models", token, None)
        .await
        .json();
    assert_eq!(models_warming["pool"]["spread_mode"], "local_first");
    assert_eq!(models_warming["pool"]["pause_on_relayed"], false);
    assert_eq!(
        models_warming["pool"]["online_helpers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        models_warming["pool"]["online_helpers"][0]["state"],
        "warming"
    );
    let warming_entry = models_warming["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["cid"] == cid)
        .expect("tool model present in /api/lucid/models");
    assert_eq!(warming_entry["fits_local"], false);
    assert_eq!(warming_entry["fits_pool"], false);
    assert_eq!(warming_entry["fits_hardware"], false);
    assert_eq!(warming_entry["pool_mode"], "needs_memory");
    assert_eq!(
        warming_entry["required_slices"],
        cluster.layout.required_slices
    );
    assert_eq!(warming_entry["online_slices"], 3);
    assert!(warming_entry["shortfall_bytes"].as_u64().unwrap() > 0);

    // 2. After 2nd poll, helpers are counted -> model fits_pool == true, pool_mode == "sharded".
    cluster.poll().await;
    let models_ready = send_with_bearer(&app, Method::GET, "/api/lucid/models", token, None)
        .await
        .json();
    let pool = &models_ready["pool"];
    assert_eq!(pool["online_helpers"][0]["state"], "counted");
    assert_eq!(pool["online_helpers"][1]["state"], "counted");
    assert!(
        pool["total_pool_bytes"].as_u64().unwrap() > pool["local_usable_bytes"].as_u64().unwrap()
    );
    let ready_entry = models_ready["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["cid"] == cid)
        .unwrap();
    assert_eq!(ready_entry["fits_local"], false);
    assert_eq!(ready_entry["fits_pool"], true);
    assert_eq!(ready_entry["fits_hardware"], true);
    assert_eq!(ready_entry["pool_mode"], "sharded");
    assert_eq!(ready_entry["online_slices"], cluster.layout.required_slices);
    assert_eq!(ready_entry["shortfall_bytes"], 0);

    // 3. POST /api/lucid/settings updates spread_mode & pause_on_relayed live (zero restart).
    cluster.transport.set_path(cluster.helpers[0], "relayed");
    cluster.poll().await;
    let gpu_order = serde_json::json!([cluster.helpers[0].to_string(), "local"]);
    let updated = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        token,
        Some(serde_json::json!({
            "cluster_spread_mode": "spread",
            "cluster_pause_on_relayed": true,
            "cluster_gpu_order": gpu_order,
        })),
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK);
    let updated = updated.json();
    assert_eq!(updated["cluster_spread_mode"], "spread");
    assert_eq!(updated["cluster_pause_on_relayed"], true);
    assert_eq!(updated["cluster_gpu_order"], gpu_order);
    assert_eq!(updated["restart_required"], false);

    // Both GET /api/lucid/status and GET /api/lucid/cluster expose the updated fields.
    let status = send_with_bearer(&app, Method::GET, "/api/lucid/status", token, None)
        .await
        .json();
    assert_eq!(status["cluster_spread_mode"], "spread");
    assert_eq!(status["cluster_pause_on_relayed"], true);

    let cluster_resp = send_with_bearer(&app, Method::GET, "/api/lucid/cluster", token, None)
        .await
        .json();
    assert_eq!(cluster_resp["cluster_spread_mode"], "spread");
    assert_eq!(cluster_resp["cluster_pause_on_relayed"], true);
    assert_eq!(cluster_resp["cluster_gpu_order"], gpu_order);

    // Relayed helper is now marked "paused_relayed" in /api/lucid/models pool summary!
    let models_paused = send_with_bearer(&app, Method::GET, "/api/lucid/models", token, None)
        .await
        .json();
    assert_eq!(models_paused["pool"]["spread_mode"], "spread");
    assert_eq!(models_paused["pool"]["pause_on_relayed"], true);
    assert_eq!(
        models_paused["pool"]["online_helpers"][0]["state"],
        "paused_relayed"
    );
    assert_eq!(
        models_paused["pool"]["online_helpers"][1]["state"],
        "counted"
    );
    let paused_entry = models_paused["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["cid"] == cid)
        .unwrap();
    assert_eq!(paused_entry["fits_pool"], false);
    assert_eq!(paused_entry["pool_mode"], "needs_memory");
}

#[tokio::test]
async fn models_endpoint_falls_back_to_local_probe_when_quorum_is_inactive() {
    let (app, temp) = tool_test_app(scripted_tool_worker, "llama.cpp").await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let resp = send_with_bearer(
        &app,
        Method::GET,
        "/api/lucid/models",
        Some(token.as_str()),
        None,
    )
    .await;
    assert_eq!(resp.status, StatusCode::OK);
    let body = resp.json();
    assert_eq!(body["pool"]["cluster_enabled"], false);
    assert_eq!(body["pool"]["spread_mode"], "local_first");
    assert_eq!(body["pool"]["pause_on_relayed"], false);
    assert_eq!(
        body["pool"]["local_usable_bytes"],
        body["pool"]["total_pool_bytes"]
    );
    assert_eq!(body["pool"]["online_helpers"], serde_json::json!([]));
    let entry = &body["models"][0];
    assert_eq!(entry["fits_local"], true);
    assert_eq!(entry["fits_pool"], true);
    assert_eq!(entry["fits_hardware"], true);
    assert_eq!(entry["pool_mode"], "local");
    assert!(entry["required_slices"].is_null());
    assert!(entry["online_slices"].is_null());
    assert_eq!(entry["shortfall_bytes"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn circle_peers_exposed_in_peers_cluster_and_metadata_only_telemetry() {
    use crate::registry::DhtTransport;
    use crate::{ModelRegistry, PhaseNetDhtTransport, PolicyEngine};
    use phase_net::{Discovery, DiscoveryConfig, ReachabilityConfig};

    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let remote_identity = NodeIdentity::generate();
    let remote_pubkey_hex = hex::encode(remote_identity.peer_id_bytes());
    let remote_peer_id =
        crate::registry::peer_id_from_ed25519_pubkey(&remote_identity.peer_id_bytes())
            .unwrap()
            .to_string();

    let discovery = Arc::new(
        Discovery::new_with_reachability(
            DiscoveryConfig {
                identity: Some(identity.clone()),
                ..DiscoveryConfig::default()
            },
            ReachabilityConfig {
                outbound_only: true,
                ..ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    let transport: Arc<dyn DhtTransport> = Arc::new(PhaseNetDhtTransport::new(discovery.clone()));
    let registry = Arc::new(ModelRegistry::new(identity.clone(), transport.clone()));
    let policy = Arc::new(
        PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    policy
        .update_config(|pol| {
            pol.authorized_submitters.push(remote_pubkey_hex.clone());
        })
        .unwrap();
    let token_path = temp.path().join("control.token");
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        transport,
        policy.clone(),
        temp.path().join("grants.json"),
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    let node_config =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap();
    node_config
        .update(|cfg| {
            cfg.peer_labels
                .insert(remote_peer_id.clone(), "Studio Mac".to_string());
            Ok(())
        })
        .unwrap();
    let state = AppState {
        router: Arc::new(LucidRouter::new(
            None,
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
        node_config,
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
        tor_socks5_proxy: None,
    };
    let app = router(state, false);

    let peers_resp =
        send_with_bearer(&app, Method::GET, "/api/lucid/peers", Some(&token), None).await;
    assert_eq!(peers_resp.status, StatusCode::OK);
    let peers_body = peers_resp.json();
    assert_eq!(
        peers_body["enrolled_peers"],
        serde_json::json!([remote_peer_id])
    );

    let cluster_resp = send_with_bearer(
        &app,
        Method::GET,
        "/api/lucid/cluster?summary=1",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(cluster_resp.status, StatusCode::OK);
    let cluster_body = cluster_resp.json();
    assert_eq!(
        cluster_body["enrolled_peers"],
        serde_json::json!([remote_peer_id])
    );

    let telemetry_resp = send_with_bearer(
        &app,
        Method::GET,
        "/api/lucid/telemetry",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(telemetry_resp.status, StatusCode::OK);
    let telemetry_raw = String::from_utf8(telemetry_resp.body.clone()).unwrap();
    assert!(
        !telemetry_raw.contains(&remote_peer_id),
        "telemetry must remain metadata-only and never expose PeerIds"
    );
    let telemetry_body = telemetry_resp.json();
    assert_eq!(
        telemetry_body["cluster"]["circle_peers"],
        serde_json::json!([{
            "label": "Studio Mac",
            "path": "offline",
            "online": false,
        }])
    );
}

async fn make_wasm_test_app(
    enable_wasm: bool,
    tor_socks5_proxy: Option<String>,
    loopback_bind: bool,
) -> (
    tempfile::TempDir,
    Router,
    String,
    Option<String>,
    Arc<crate::PolicyEngine>,
    Arc<crate::router::queue::SlotQueue>,
    Arc<crate::public_guard::EphemeralPublicTransport>,
) {
    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let policy = Arc::new(
        crate::PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    let dht = Arc::new(crate::router::tools::test_support::MemoryDht::default());
    let registry = Arc::new(crate::ModelRegistry::new(identity.clone(), dht.clone()));
    let discovery = Arc::new(
        phase_net::Discovery::new_with_reachability(
            phase_net::DiscoveryConfig {
                identity: Some(identity.clone()),
                ..phase_net::DiscoveryConfig::default()
            },
            phase_net::ReachabilityConfig {
                outbound_only: true,
                ..phase_net::ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    let token_path = temp.path().join("control.token");
    let enrollment_path = temp.path().join("enrollments.json");
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        dht,
        policy.clone(),
        enrollment_path,
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    let node_config =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap();
    let gpu_queue = crate::router::queue::SlotQueue::with_policy(
        crate::router::queue::SlotQueueConfig::default(),
        policy.clone(),
    );
    let public_transport = Arc::new(if tor_socks5_proxy.is_some() {
        crate::public_guard::EphemeralPublicTransport::disabled()
    } else {
        crate::public_guard::EphemeralPublicTransport::dedicated(*discovery.local_peer_id())
    });
    let lucid_router = Arc::new(
        LucidRouter::new(
            None,
            registry.clone(),
            policy.clone(),
            identity.clone(),
            discovery.clone(),
        )
        .with_slot_queue(gpu_queue.clone())
        .with_public_config(node_config.clone())
        .with_public_transport(public_transport.clone()),
    );

    let (wasm_engine, approved_cid) = if enable_wasm {
        let artifacts_dir = temp.path().join("wasm-artifacts");
        crate::node_config::ensure_private_dir(&artifacts_dir).unwrap();
        let store = phase_artifact_server::ArtifactStore::new(artifacts_dir.clone()).unwrap();
        let cid = store
            .add_blob(&crate::wasm_engine::tests::sum_two_ints_wasm())
            .unwrap();
        let cfg = plasm::config::Config {
            provide_wasm_enabled: true,
            authorized_submitters: vec![hex::encode(identity.verifying_key().to_bytes())],
            approved_module_cids: vec![cid.to_string()],
            max_concurrent_jobs: 2,
            limits: plasm::config::ExecutionLimits {
                max_memory_bytes: 32 * 1024 * 1024,
                max_cpu_cores: 1,
                max_timeout_seconds: 30,
            },
            ..plasm::config::Config::default()
        };
        let cfg_path = temp.path().join("plasm.json");
        cfg.save(&cfg_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let engine = crate::wasm_engine::WasmEngine::from_operator_paths(
            &cfg_path,
            &artifacts_dir,
            identity.clone(),
            policy.clone(),
        )
        .unwrap()
        .expect("wasm engine enabled");
        (Some(Arc::new(engine)), Some(cid.to_string()))
    } else {
        (None, None)
    };

    let state = AppState {
        router: lucid_router,
        client_identity: identity,
        registry,
        model_dir: None,
        artifact_store: None,
        verified_model_dir: None,
        content_plane: None,
        consumer,
        discovery,
        policy: policy.clone(),
        node_config,
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
        tor_socks5_proxy,
    };
    let app = router_with_wasm(state, loopback_bind, wasm_engine);
    (
        temp,
        app,
        token,
        approved_cid,
        policy,
        gpu_queue,
        public_transport,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_wasm_api_enforces_auth_default_disabled_and_tor_fail_closed() {
    use tower::ServiceExt as _;

    // 1. Default disabled + loopback Host + bearer auth enforcement.
    let (_temp, app, token, _cid, _policy, _gpu, _) = make_wasm_test_app(false, None, true).await;

    // Missing bearer token -> 401 Unauthorized on both endpoints.
    for (method, uri) in [
        (Method::GET, "/api/lucid/wasm"),
        (Method::POST, "/api/lucid/wasm/execute"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:11434")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    // Non-loopback Host header -> 403 Forbidden even with valid bearer.
    let bad_host_req = Request::builder()
        .method(Method::GET)
        .uri("/api/lucid/wasm")
        .header(header::HOST, "evil.example:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let bad_host_resp = app.clone().oneshot(bad_host_req).await.unwrap();
    assert_eq!(bad_host_resp.status(), StatusCode::FORBIDDEN);

    // Valid loopback + bearer while disabled -> status reports disabled, execute returns 503.
    let status_req = Request::builder()
        .method(Method::GET)
        .uri("/api/lucid/wasm")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let status_resp = app.clone().oneshot(status_req).await.unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(status_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status_body["enabled"], serde_json::json!(false));
    assert_eq!(status_body["tor_disabled"], serde_json::json!(false));
    assert_eq!(status_body["approved_module_cids"], serde_json::json!([]));

    let exec_req = Request::builder()
        .method(Method::POST)
        .uri("/api/lucid/wasm/execute")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"module_cid": "ab".repeat(32)}).to_string(),
        ))
        .unwrap();
    let exec_resp = app.clone().oneshot(exec_req).await.unwrap();
    assert_eq!(exec_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 2. Tor active fails closed even if a WasmEngine instance is present.
    let (_tor_temp, tor_app, tor_token, tor_cid, _tor_policy, _tor_gpu, _) =
        make_wasm_test_app(true, Some("127.0.0.1:9050".to_string()), false).await;
    let tor_status = send_with_bearer(
        &tor_app,
        Method::GET,
        "/api/lucid/wasm",
        Some(&tor_token),
        None,
    )
    .await;
    assert_eq!(tor_status.status, StatusCode::OK);
    assert_eq!(tor_status.json()["enabled"], serde_json::json!(false));
    assert_eq!(tor_status.json()["tor_disabled"], serde_json::json!(true));

    let tor_exec = send_with_bearer(
        &tor_app,
        Method::POST,
        "/api/lucid/wasm/execute",
        Some(&tor_token),
        Some(serde_json::json!({
            "module_cid": tor_cid.unwrap(),
            "input_utf8": "1 2"
        })),
    )
    .await;
    assert_eq!(tor_exec.status, StatusCode::SERVICE_UNAVAILABLE);

    let tor_tel = send_with_bearer(
        &tor_app,
        Method::GET,
        "/api/lucid/telemetry",
        Some(&tor_token),
        None,
    )
    .await;
    assert_eq!(tor_tel.status, StatusCode::OK);
    assert_eq!(
        tor_tel.json()["wasm_activity"]["enabled"],
        serde_json::json!(false)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_wasm_api_executes_approved_numerical_module_with_verified_receipt_and_gpu_isolation()
{
    use base64::Engine as _;

    let (_temp, app, token, approved_cid, policy, gpu_queue, _) =
        make_wasm_test_app(true, None, false).await;
    let approved_cid = approved_cid.expect("approved cid");

    // Status exposes approved CID and bounds without leaking filesystem paths.
    let status = send_with_bearer(&app, Method::GET, "/api/lucid/wasm", Some(&token), None).await;
    assert_eq!(status.status, StatusCode::OK);
    let status_json = status.json();
    assert_eq!(status_json["enabled"], serde_json::json!(true));
    assert_eq!(
        status_json["execution_mode"],
        serde_json::json!("local_only")
    );
    assert_eq!(
        status_json["approved_module_cids"],
        serde_json::json!([approved_cid])
    );

    // Hold the single GPU slot exclusively; CPU PLASM compute must remain unaffected.
    let _gpu_permit = gpu_queue
        .try_acquire(crate::router::queue::QueueCaller::Local)
        .expect("occupy sole GPU slot");
    assert_eq!(gpu_queue.stats().active_slots, 1);

    let ok_utf8 = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/wasm/execute",
        Some(&token),
        Some(serde_json::json!({
            "module_cid": approved_cid,
            "input_utf8": "17 25\n",
            "max_duration_ms": 5000,
            "max_memory_bytes": 16 * 1024 * 1024
        })),
    )
    .await;
    assert_eq!(ok_utf8.status, StatusCode::OK);
    assert_eq!(
        ok_utf8
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = ok_utf8.json();
    assert_eq!(body["execution"], serde_json::json!("local"));
    assert_eq!(body["completion"], serde_json::json!("stop"));
    assert_eq!(body["exit_code"], serde_json::json!(0));
    assert_eq!(body["stdout"], serde_json::json!("42"));
    assert_eq!(body["stderr"], serde_json::json!(""));
    assert_eq!(body["receipt_verified"], serde_json::json!(true));
    assert_eq!(body["trust_label"], serde_json::json!("local"));

    // Independently verify the returned signed receipt and commitment chain.
    let receipt: phase_protocol::SignedReceipt<phase_protocol::JobResult> =
        serde_json::from_value(body["receipt"].clone()).unwrap();
    receipt.verify().expect("returned receipt verifies");
    let mut acc = phase_protocol::CommitmentAccumulator::new();
    acc.update(&output_chunk(0, "stdout", b"42".as_slice()));
    acc.update(&output_chunk(1, "stderr", b"".as_slice()));
    assert_eq!(
        acc.finalize(),
        (
            receipt.result.output_commitment,
            receipt.result.output_chunk_count
        )
    );

    // Base64 input path works identically while GPU slot is still occupied.
    let ok_b64 = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/wasm/execute",
        Some(&token),
        Some(serde_json::json!({
            "module_cid": approved_cid,
            "input_base64": base64::engine::general_purpose::STANDARD.encode(b"100 23\n")
        })),
    )
    .await;
    assert_eq!(ok_b64.status, StatusCode::OK);
    assert_eq!(ok_b64.json()["stdout"], serde_json::json!("123"));

    // Refusals: unapproved CID (403), invalid CID / unknown field / dual input / bad cap (400).
    let unapproved = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/wasm/execute",
        Some(&token),
        Some(serde_json::json!({
            "module_cid": phase_artifact_server::BlobId::from_content(b"unapproved").to_string()
        })),
    )
    .await;
    assert_eq!(unapproved.status, StatusCode::FORBIDDEN);

    for bad_body in [
        serde_json::json!({"module_cid": "inline"}),
        serde_json::json!({"module_cid": "../etc/passwd"}),
        serde_json::json!({"module_cid": approved_cid, "wasm_bytes": "AA=="}),
        serde_json::json!({"module_cid": approved_cid, "input_utf8": "1 2", "input_base64": "MQ=="}),
        serde_json::json!({"module_cid": approved_cid, "max_duration_ms": 0}),
        serde_json::json!({"module_cid": approved_cid, "max_memory_bytes": 1024 * 1024 * 1024}),
    ] {
        let resp = send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/wasm/execute",
            Some(&token),
            Some(bad_body),
        )
        .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    }

    // Anonymous telemetry reports counts only: never module CID, stdin, or stdout.
    let telemetry = send_with_bearer(
        &app,
        Method::GET,
        "/api/lucid/telemetry",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(telemetry.status, StatusCode::OK);
    let raw_tel = String::from_utf8(telemetry.body.clone()).unwrap();
    assert!(!raw_tel.contains(&approved_cid));
    assert!(!raw_tel.contains("17 25"));
    let tel_json = telemetry.json();
    assert_eq!(
        tel_json["wasm_activity"]["enabled"],
        serde_json::json!(true)
    );
    assert_eq!(
        tel_json["wasm_activity"]["completed_jobs"],
        serde_json::json!(2)
    );
    assert_eq!(
        tel_json["wasm_activity"]["active_jobs"],
        serde_json::json!(0)
    );

    // Manual pause blocks local WASM compute fail-closed with 503.
    policy.set_manual_pause(true).await;
    let paused = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/wasm/execute",
        Some(&token),
        Some(serde_json::json!({
            "module_cid": approved_cid,
            "input_utf8": "1 2"
        })),
    )
    .await;
    assert_eq!(paused.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_pool_settings_and_headers_fail_closed() {
    use tower::ServiceExt as _;

    let (_temp, app, token, _approved_cid, _policy, _gpu_queue, _) =
        make_wasm_test_app(false, None, false).await;

    // Default-off: both public pool flags start false on /api/lucid/status.
    let status = send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(status.status, StatusCode::OK);
    let status_json = status.json();
    assert_eq!(
        status_json["public_consume_enabled"],
        serde_json::json!(false)
    );
    assert_eq!(status_json["public_ephemeral_active"], false);
    assert_eq!(
        status_json["public_donate_enabled"],
        serde_json::json!(false)
    );

    assert_eq!(
        status_json["public_donate_cluster_models"],
        serde_json::json!(false)
    );

    assert_eq!(status_json["public_donate_bridged_capabilities"], false);

    // Independent opt-in updates persist via /api/lucid/settings.
    let updated = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({
            "public_consume_enabled": true,
            "public_donate_enabled": true,
            "public_donate_cluster_models": true,
            "public_donate_bridged_capabilities": true
        })),
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK);
    let updated_json = updated.json();
    assert_eq!(
        updated_json["public_consume_enabled"],
        serde_json::json!(true)
    );
    assert_eq!(
        updated_json["public_donate_enabled"],
        serde_json::json!(true)
    );

    assert_eq!(
        updated_json["public_donate_cluster_models"],
        serde_json::json!(true)
    );

    assert_eq!(updated_json["public_donate_bridged_capabilities"], true);

    // Tor mode refuses public_donate_enabled: true with 409 Conflict.
    let (_tor_temp, tor_app, tor_token, _, _, _, _) =
        make_wasm_test_app(false, Some("127.0.0.1:9050".to_string()), false).await;
    let tor_donate = send_with_bearer(
        &tor_app,
        Method::POST,
        "/api/lucid/settings",
        Some(&tor_token),
        Some(serde_json::json!({ "public_donate_enabled": true })),
    )
    .await;
    assert_eq!(tor_donate.status, StatusCode::CONFLICT);
    let tor_cluster = send_with_bearer(
        &tor_app,
        Method::POST,
        "/api/lucid/settings",
        Some(&tor_token),
        Some(serde_json::json!({"public_donate_cluster_models": true})),
    )
    .await;
    assert_eq!(tor_cluster.status, StatusCode::CONFLICT);
    let tor_bridge = send_with_bearer(
        &tor_app,
        Method::POST,
        "/api/lucid/settings",
        Some(&tor_token),
        Some(serde_json::json!({"public_donate_bridged_capabilities": true})),
    )
    .await;
    assert_eq!(tor_bridge.status, StatusCode::CONFLICT);

    // X-Lucid-Local-Only + X-Lucid-Public-Only fails closed with 400.
    let conflict_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::CONTENT_TYPE, "application/json")
        .header(HEADER_LOCAL_ONLY, "true")
        .header(HEADER_PUBLIC_ONLY, "true")
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "echo",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let conflict_resp = app.clone().oneshot(conflict_req).await.unwrap();
    assert_eq!(conflict_resp.status(), StatusCode::BAD_REQUEST);

    // X-Lucid-Public-Only refuses local fallback (even when echo exists locally) with 503.
    let public_only_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::CONTENT_TYPE, "application/json")
        .header(HEADER_PUBLIC_ONLY, "true")
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "echo",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        ))
        .unwrap();
    let public_only_resp = app.clone().oneshot(public_only_req).await.unwrap();
    assert_eq!(public_only_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // X-Lucid-Public-Only rejects tools with 400.
    let public_tools_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::CONTENT_TYPE, "application/json")
        .header(HEADER_PUBLIC_ONLY, "true")
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "echo",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": "ping",
                        "description": "test",
                        "parameters": {"type": "object"}
                    }
                }]
            }))
            .unwrap(),
        ))
        .unwrap();
    let public_tools_resp = app.clone().oneshot(public_tools_req).await.unwrap();
    assert_eq!(public_tools_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_identity_control_requires_loopback_auth_and_rotates_without_exposing_id() {
    use tower::ServiceExt as _;

    const ROTATE: &str = "/api/lucid/public-identity/rotate";
    const STATUS: &str = "/api/lucid/status";
    const SETTINGS: &str = "/api/lucid/settings";
    let (_temp, app, token, _, _, _, transport) = make_wasm_test_app(false, None, true).await;
    let unauth = send_with_bearer(&app, Method::POST, ROTATE, None, None).await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    let disabled = send_with_bearer(&app, Method::POST, ROTATE, Some(&token), None).await;
    assert_eq!(disabled.status, StatusCode::CONFLICT);
    let enable = send_with_bearer(
        &app,
        Method::POST,
        SETTINGS,
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled": true})),
    )
    .await;
    assert_eq!(enable.status, StatusCode::OK);
    let first = *transport.acquire().await.unwrap().discovery.local_peer_id();
    let status = send_with_bearer(&app, Method::GET, STATUS, Some(&token), None).await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["public_ephemeral_active"], true);
    assert!(!String::from_utf8_lossy(&status.body).contains(&first.to_string()));

    let wrong_host = Request::builder()
        .method(Method::POST)
        .uri(ROTATE)
        .header(header::HOST, "not-local.example")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(wrong_host).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let rotated = send_with_bearer(&app, Method::POST, ROTATE, Some(&token), None).await;
    assert_eq!(rotated.status, StatusCode::OK);
    assert_eq!(
        rotated.json(),
        serde_json::json!({"public_ephemeral_active": true})
    );
    let second = *transport.acquire().await.unwrap().discovery.local_peer_id();
    assert_ne!(first, second);
    let limited = send_with_bearer(&app, Method::POST, ROTATE, Some(&token), None).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        *transport.acquire().await.unwrap().discovery.local_peer_id(),
        second
    );
    let status = send_with_bearer(&app, Method::GET, STATUS, Some(&token), None).await;
    assert_eq!(status.json()["public_ephemeral_active"], true);
    assert!(!String::from_utf8_lossy(&status.body).contains(&second.to_string()));

    let disable = send_with_bearer(
        &app,
        Method::POST,
        SETTINGS,
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled": false})),
    )
    .await;
    assert_eq!(disable.status, StatusCode::OK);
    assert!(transport.acquire().await.is_err());
    let status = send_with_bearer(&app, Method::GET, STATUS, Some(&token), None).await;
    assert_eq!(status.json()["public_ephemeral_active"], false);

    let (_remote_temp, remote_app, remote_token, _, _, _, _) =
        make_wasm_test_app(false, None, false).await;
    let non_loopback =
        send_with_bearer(&remote_app, Method::POST, ROTATE, Some(&remote_token), None).await;
    assert_eq!(non_loopback.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn public_identity_rotate_start_failure_returns_503_without_stopping_previous() {
    let (_temp, app, token, _, _, _, transport) = make_wasm_test_app(false, None, true).await;
    let enable = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled": true})),
    )
    .await;
    assert_eq!(enable.status, StatusCode::OK);
    let old = transport.snapshot().await.unwrap();
    transport.fail_next_start();
    let failure = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/public-identity/rotate",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(failure.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        failure.json()["error"],
        "Public Pool ephemeral transport is unavailable"
    );
    let current = transport.snapshot().await.unwrap();
    assert_eq!(old.generation(), current.generation());
    assert!(Arc::ptr_eq(&old.discovery, &current.discovery));
    assert!(old.discovery.is_active());
    let status = send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(status.json()["public_ephemeral_active"], true);
    transport.shutdown().await;
}

#[tokio::test]
async fn unavailable_public_transport_does_not_persist_failed_opt_in() {
    for tor_proxy in [None, Some("127.0.0.1:9050".to_string())] {
        let (temp, app, token, _, policy, _, transport) =
            make_wasm_test_app(false, tor_proxy.clone(), true).await;
        let baseline = send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/settings",
            Some(&token),
            Some(serde_json::json!({"device_name":"Before", "manual_pause":false})),
        )
        .await;
        assert_eq!(baseline.status, StatusCode::OK);
        let node_path = temp.path().join("node.toml");
        let policy_path = temp.path().join("policy.toml");
        let node_before = std::fs::read(&node_path).unwrap();
        let policy_before = std::fs::read(&policy_path).unwrap();
        // Test both permanent runtime shutdown and a genuinely disabled Tor
        // controller, which must never create a clearnet swarm.
        if tor_proxy.is_none() {
            transport.shutdown().await;
        }
        let attempt = send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/settings",
            Some(&token),
            Some(serde_json::json!({
                "public_consume_enabled":true,
                "device_name":"Changed",
                "manual_pause":true
            })),
        )
        .await;
        assert_eq!(attempt.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            attempt.json()["error"],
            "Public Pool ephemeral transport is unavailable"
        );
        let status =
            send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
        let snapshot = status.json();
        assert_eq!(snapshot["public_consume_enabled"], false);
        assert_eq!(snapshot["public_ephemeral_active"], false);
        assert_eq!(snapshot["device_name"], "Before");
        assert!(!policy.config().manual_pause);
        assert_eq!(std::fs::read(&node_path).unwrap(), node_before);
        assert_eq!(std::fs::read(&policy_path).unwrap(), policy_before);
        assert!(!transport.active().await);
    }
}

#[tokio::test]
async fn settings_validation_or_persistence_failure_discards_prepared_public_transport() {
    let (temp, app, token, _, _, _, transport) = make_wasm_test_app(false, None, true).await;
    let path = "/api/lucid/settings";
    let baseline = send_with_bearer(
        &app,
        Method::POST,
        path,
        Some(&token),
        Some(serde_json::json!({"device_name":"Before"})),
    )
    .await;
    assert_eq!(baseline.status, StatusCode::OK);
    let node_path = temp.path().join("node.toml");
    let node_before = std::fs::read(&node_path).unwrap();
    let invalid = send_with_bearer(
        &app,
        Method::POST,
        path,
        Some(&token),
        Some(serde_json::json!({
            "public_consume_enabled":true,
            "cluster_slice_overrides":{"invalid":1}
        })),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert!(!transport.active().await);
    assert_eq!(std::fs::read(&node_path).unwrap(), node_before);

    // Force an actual policy file rename failure independently of chmod/root.
    let policy_path = temp.path().join("policy.toml");
    std::fs::remove_file(&policy_path).unwrap();
    std::fs::create_dir(&policy_path).unwrap();
    let failed = send_with_bearer(
        &app,
        Method::POST,
        path,
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled":true})),
    )
    .await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!transport.active().await);
    assert_eq!(std::fs::read(&node_path).unwrap(), node_before);
    let status = send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(status.json()["public_consume_enabled"], false);

    // A later valid request with working persistence can still opt in.
    std::fs::remove_dir(&policy_path).unwrap();
    let enabled = send_with_bearer(
        &app,
        Method::POST,
        path,
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled":true})),
    )
    .await;
    assert_eq!(enabled.status, StatusCode::OK);
    assert!(transport.active().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_pool_models_reach_other_apps_only_by_name_and_with_consent() {
    use crate::registry::{DhtTransport, ModelCapabilities, ModelCid, ModelRegistry};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tower::ServiceExt as _;

    struct CatalogMemoryDht {
        records: Mutex<HashMap<Vec<u8>, Vec<Vec<u8>>>>,
        providers: Mutex<HashMap<Vec<u8>, Vec<phase_net::PeerId>>>,
        publisher_peer: phase_net::PeerId,
    }

    #[async_trait::async_trait]
    impl DhtTransport for CatalogMemoryDht {
        async fn put_record(&self, key: Vec<u8>, value: Vec<u8>) -> anyhow::Result<()> {
            self.records
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .push(value);
            Ok(())
        }

        async fn get_record(&self, key: Vec<u8>) -> anyhow::Result<Vec<Vec<u8>>> {
            Ok(self
                .records
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default())
        }

        async fn start_providing_key(&self, key: Vec<u8>) -> anyhow::Result<()> {
            let mut map = self.providers.lock().unwrap();
            let list = map.entry(key).or_default();
            if !list.contains(&self.publisher_peer) {
                list.push(self.publisher_peer);
            }
            Ok(())
        }

        async fn get_provider_peers(&self, key: Vec<u8>) -> anyhow::Result<Vec<phase_net::PeerId>> {
            Ok(self
                .providers
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default())
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let identity = NodeIdentity::generate();
    let policy = Arc::new(
        crate::PolicyEngine::load_or_default(Some(temp.path().join("policy.toml")))
            .await
            .unwrap(),
    );
    let provider_id = NodeIdentity::generate();
    let provider_peer =
        crate::registry::peer_id_from_ed25519_pubkey(&provider_id.verifying_key().to_bytes())
            .unwrap();
    let dht = Arc::new(CatalogMemoryDht {
        records: Mutex::new(HashMap::new()),
        providers: Mutex::new(HashMap::new()),
        publisher_peer: provider_peer,
    });
    let registry = Arc::new(ModelRegistry::new(identity.clone(), dht.clone()));
    let discovery = Arc::new(
        phase_net::Discovery::new_with_reachability(
            phase_net::DiscoveryConfig {
                identity: Some(identity.clone()),
                ..phase_net::DiscoveryConfig::default()
            },
            phase_net::ReachabilityConfig {
                outbound_only: true,
                ..phase_net::ReachabilityConfig::default()
            },
        )
        .unwrap(),
    );
    let token_path = temp.path().join("control.token");
    let enrollment_path = temp.path().join("enrollments.json");
    let consumer = crate::consumer::ConsumerControl::open(
        identity.clone(),
        dht.clone(),
        policy.clone(),
        enrollment_path,
        token_path.clone(),
    )
    .unwrap();
    let token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    let node_config =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap();
    let public_transport = Arc::new(crate::public_guard::EphemeralPublicTransport::dedicated(
        *discovery.local_peer_id(),
    ));
    let lucid_router = Arc::new(
        LucidRouter::new(
            None,
            registry.clone(),
            policy.clone(),
            identity.clone(),
            discovery.clone(),
        )
        .with_public_config(node_config.clone())
        .with_public_transport(public_transport.clone()),
    );

    // Seed a remote Public Pool provider (NOT in Trusted Circle) that advertises
    // TWO models in the persistent Kademlia DHT (`private-dht-only` and `public-shared`),
    // but ONLY approves `public-shared` for the Public Pool catalog.
    let provider_registry = ModelRegistry::new(provider_id.clone(), dht.clone());
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let sample_caps = |name: &str, seed: u8| ModelCapabilities {
        model_id: name.to_string(),
        model_cid: ModelCid([seed; 32]),
        backend: "llama.cpp".to_string(),
        quantization: "Q4_K_M".to_string(),
        context_length: 8192,
        max_concurrent: 1,
        advertised_at: now_ms,
        valid_until: now_ms + 300_000,
    };
    let own_registry = registry.clone();
    let private_caps = sample_caps("private-dht-only:latest", 71);
    let public_caps = ModelCapabilities {
        context_length: 32_768,
        ..sample_caps("public-shared:latest", 72)
    };
    provider_registry
        .advertise_loaded(private_caps.clone())
        .await
        .unwrap();
    provider_registry
        .advertise_loaded(public_caps.clone())
        .await
        .unwrap();
    assert!(provider_registry
        .publish_public_catalog(&crate::node_config::NodeConfig {
            public_donate_enabled: true,
            approved_provide_models: vec![public_caps.model_id.clone()],
            ..Default::default()
        })
        .await
        .unwrap());
    // Ensure the persistent DHT catalog record is present and cached on the consumer.
    let discovered = registry.discover_network_models().await.unwrap();
    assert!(
        discovered
            .iter()
            .any(|m| m.caps.model_id == private_caps.model_id),
        "test setup must include the provider's private DHT model"
    );
    assert!(
        discovered
            .iter()
            .any(|m| m.caps.model_id == public_caps.model_id),
        "test setup must include the provider's public model in DHT too"
    );
    // And seed the same provider via public-pool rendezvous.
    registry
        .refresh_public_pool_peers(
            phase_net::PeerId::random(),
            vec![phase_net::discovery::RendezvousPeer {
                namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                peer_id: provider_peer,
                addresses: vec!["/ip4/127.0.0.1/tcp/12345".parse().unwrap()],
                ttl_seconds: 120,
            }],
        )
        .await;

    let state = AppState {
        router: lucid_router,
        client_identity: identity,
        registry,
        model_dir: None,
        artifact_store: None,
        verified_model_dir: None,
        content_plane: None,
        consumer,
        discovery,
        policy,
        node_config,
        cached_probe: Default::default(),
        runtime_lock: Default::default(),
        started_at: tokio::time::Instant::now(),
        shard_stage_bridge_port: None,
        tor_socks5_proxy: None,
    };
    let app = router_with_wasm(state, true, None);

    // Enable Public Pool consumption (just like a brand-new Desktop user).
    let enabled = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"public_consume_enabled": true})),
    )
    .await;
    assert_eq!(enabled.status, StatusCode::OK);

    // 1. /api/lucid/models must NOT expose `private-dht-only:latest` as requestable,
    //    and MUST expose `public-shared:latest` with source="public_pool" and public_pool=true
    //    (never shadowed as source="network" with public_pool=null).
    let models_resp =
        send_with_bearer(&app, Method::GET, "/api/lucid/models", Some(&token), None).await;
    assert_eq!(models_resp.status, StatusCode::OK);
    let models = models_resp.json()["models"].as_array().unwrap().clone();

    assert!(
        !models.iter().any(|m| {
            m["name"].as_str() == Some("private-dht-only:latest")
                && (m["can_request"].as_bool() == Some(true)
                    || m["available_locally"].as_bool() == Some(true))
        }),
        "private DHT model from a public-pool peer must never be marked requestable: {models:?}"
    );
    let public_entry = models
        .iter()
        .find(|m| m["name"].as_str() == Some("public-shared:latest"))
        .expect("public-shared:latest must be listed in /api/lucid/models");
    assert_eq!(
        public_entry["source"],
        serde_json::json!("public_pool"),
        "public model must not be shadowed by DHT loop as source=network: {public_entry:?}"
    );
    assert_eq!(public_entry["public_pool"], serde_json::json!(true));
    assert_eq!(public_entry["can_request"], serde_json::json!(true));

    // 2. Other apps see no Public Pool model, and reach none, until the user lets them.
    let names = |list: &CollectedResponse, key: &str, name: &str| {
        list.json()[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m[name].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let tags = send_with_bearer(&app, Method::GET, "/api/tags", None, None).await;
    assert_eq!(names(&tags, "models", "name"), Vec::<String>::new());
    let list = send_with_bearer(&app, Method::GET, "/v1/models", None, None).await;
    assert_eq!(names(&list, "data", "id"), Vec::<String>::new());

    let chat = |path: &'static str, model: &str, extra: serde_json::Value| {
        let mut body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "private words"}],
            "stream": false,
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let app = app.clone();
        async move { send_with_bearer(&app, Method::POST, path, None, Some(body)).await }
    };
    let none = serde_json::json!({});
    let public_name = "public-pool/public-shared:latest";
    let chats = ["/api/chat", "/v1/chat/completions"];
    let cid = public_caps.model_cid.to_hex();
    for path in chats {
        let reply = chat(path, public_name, none.clone()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(reply.text().contains("turned off for other apps"));
        // A plain name, an exact ID or "auto" never falls back to a stranger.
        for model in ["public-shared:latest", "auto", cid.as_str()] {
            let reply = chat(path, model, none.clone()).await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{model}");
            assert!(
                reply.text().contains("did not choose it"),
                "{path} {model}: {}",
                reply.text()
            );
        }
    }

    let enabled = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"public_consume_apps_enabled": true})),
    )
    .await;
    assert_eq!(enabled.status, StatusCode::OK);
    assert_eq!(enabled.json()["public_consume_apps_enabled"], true);

    // 3. Now both lists name it as public, and never leak the private DHT model.
    let tags = send_with_bearer(&app, Method::GET, "/api/tags", None, None).await;
    assert_eq!(names(&tags, "models", "name"), [public_name]);
    assert_eq!(names(&tags, "models", "model"), [public_name]);
    assert_eq!(tags.json()["models"][0]["x_lucid_access"], "public-pool");
    let list = send_with_bearer(&app, Method::GET, "/v1/models", None, None).await;
    assert_eq!(names(&list, "data", "id"), [public_name]);
    let entry = &list.json()["data"][0];
    assert_eq!(entry["context_length"], 32_768);
    assert_eq!(entry["tools"], false);
    let show = send_with_bearer(
        &app,
        Method::POST,
        "/api/show",
        None,
        Some(serde_json::json!({"model": public_name})),
    )
    .await;
    assert_eq!(show.status, StatusCode::OK);
    assert_eq!(
        show.json()["capabilities"],
        serde_json::json!(["completion"])
    );

    // 4. The switch does not bring the fallback back, and tools get a clear answer.
    let tools = serde_json::json!({"tools": [{
        "type": "function",
        "function": {"name": "read_file", "parameters": {"type": "object", "properties": {}}},
    }]});
    for path in chats {
        for model in ["public-shared:latest", "auto", cid.as_str()] {
            let reply = chat(path, model, none.clone()).await;
            assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{model}");
            assert!(
                reply.text().contains("did not choose it"),
                "{}",
                reply.text()
            );
        }
        let reply = chat(path, public_name, tools.clone()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(reply.text().contains("Turn off tools"), "{}", reply.text());
        // Chosen by name, it is routed to the volunteer (unreachable here).
        let reply = chat(path, public_name, none.clone()).await;
        assert!(reply.status.is_server_error());
        assert!(
            !reply.text().contains("did not choose it"),
            "{}",
            reply.text()
        );
    }
    for (path, body) in [
        (
            "/api/generate",
            serde_json::json!({"model": public_name, "prompt": "hi"}),
        ),
        (
            "/api/embed",
            serde_json::json!({"model": public_name, "input": "hi"}),
        ),
    ] {
        let reply = send_with_bearer(&app, Method::POST, path, None, Some(body)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(reply.text().contains("chat requests only"));
    }
    let reply = send_with_bearer(
        &app,
        Method::POST,
        "/api/generate",
        None,
        Some(serde_json::json!({"model": "public-shared:latest", "prompt": "hi"})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(reply.text().contains("did not choose it"));
    let path = format!("/v1/models?model={public_name}");
    let ready = send_with_bearer(&app, Method::GET, &path, None, None).await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(names(&ready, "data", "id"), [public_name]);
    assert_eq!(ready.json()["data"][0]["context_length"], 32_768);
    assert_eq!(ready.json()["data"][0]["tools"], false);
    let path = "/v1/models?model=public-pool/not-offered";
    let ready = send_with_bearer(&app, Method::GET, path, None, None).await;
    assert_eq!(ready.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(ready.text().contains("No volunteer offers"));
    let ready = send_with_bearer(&app, Method::GET, "/v1/models?model=auto", None, None).await;
    assert_eq!(ready.status, StatusCode::SERVICE_UNAVAILABLE);
    // An Ollama client finds the reason in `error`.
    let reply = chat("/api/chat", "auto", none.clone()).await;
    let error = reply.json()["error"].as_str().unwrap().to_owned();
    assert!(error.contains("did not choose it"), "{error}");

    // 5. A request marked private stays private, whatever else it asks for.
    for path in chats {
        for (model, choice) in [
            (public_name, None),
            (public_name, Some(HEADER_PUBLIC_ONLY)),
            ("public-shared:latest", Some(HEADER_PUBLIC_ONLY)),
        ] {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::HOST, "127.0.0.1:11434")
                .header(header::CONTENT_TYPE, "application/json")
                .header(HEADER_NO_PUBLIC_FALLBACK, "true");
            if let Some(choice) = choice {
                request = request.header(choice, "true");
            }
            let body = serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "private words"}],
            });
            let reply = app
                .clone()
                .oneshot(request.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::BAD_REQUEST, "{path} {model}");
        }
    }

    // 6. Another volunteer offers the same model with less context: either may
    //    answer, so the smaller one is shown. A different model under the same
    //    name takes the name off the list, as the router refuses it.
    let same_model = ModelCapabilities {
        context_length: 4096,
        ..public_caps.clone()
    };
    let other_model = sample_caps("public-shared:latest", 73);
    let mut volunteers = vec![provider_peer];
    for (caps, listed) in [(same_model, true), (other_model, false)] {
        let volunteer = NodeIdentity::generate();
        let volunteer_registry = ModelRegistry::new(volunteer.clone(), dht.clone());
        volunteer_registry.set_dht_publish_enabled(false);
        volunteer_registry
            .advertise_loaded(caps.clone())
            .await
            .unwrap();
        assert!(volunteer_registry
            .publish_public_catalog(&crate::node_config::NodeConfig {
                public_donate_enabled: true,
                approved_provide_models: vec![caps.model_id.clone()],
                ..Default::default()
            })
            .await
            .unwrap());
        volunteers.push(
            crate::registry::peer_id_from_ed25519_pubkey(&volunteer.verifying_key().to_bytes())
                .unwrap(),
        );
        own_registry
            .refresh_public_pool_peers(
                phase_net::PeerId::random(),
                volunteers
                    .iter()
                    .map(|peer_id| phase_net::discovery::RendezvousPeer {
                        namespace: phase_net::discovery::PUBLIC_POOL_NAMESPACE.into(),
                        peer_id: *peer_id,
                        addresses: vec!["/ip4/127.0.0.1/tcp/12345".parse().unwrap()],
                        ttl_seconds: 120,
                    })
                    .collect(),
            )
            .await;
        assert_eq!(
            own_registry.public_pool_offers().await.len(),
            volunteers.len()
        );
        let list = send_with_bearer(&app, Method::GET, "/v1/models", None, None).await;
        let tags = send_with_bearer(&app, Method::GET, "/api/tags", None, None).await;
        let path = format!("/v1/models?model={public_name}");
        let ready = send_with_bearer(&app, Method::GET, &path, None, None).await;
        if listed {
            assert_eq!(names(&list, "data", "id"), [public_name]);
            assert_eq!(names(&tags, "models", "name"), [public_name]);
            assert_eq!(list.json()["data"][0]["context_length"], 4096);
            assert_eq!(ready.json()["data"][0]["context_length"], 4096);
        } else {
            let public = |names: Vec<String>| names.iter().any(|name| name == public_name);
            assert!(!public(names(&list, "data", "id")));
            assert!(!public(names(&tags, "models", "name")));
            assert_eq!(ready.status, StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}

#[test]
fn a_public_model_name_is_recognised_only_by_its_prefix() {
    assert_eq!(
        public_model_alias("public-pool/qwen:latest"),
        Some("qwen:latest")
    );
    assert_eq!(public_model_alias("Public-Pool/qwen"), Some("qwen"));
    for model in [
        "qwen",
        "public-pool",
        "public-pool-qwen",
        "auto",
        "",
        "é/qwen",
    ] {
        assert_eq!(public_model_alias(model), None, "{model}");
    }
    // No real model can take such a name.
    assert!(crate::registry::normalize_model_alias("public-pool/qwen").is_err());
}

#[tokio::test]
async fn capability_preflight_transport_loss_returns_503_not_invalid_input() {
    use crate::router::CapabilityPreflightError;

    // The controller was active during the earlier HTTP gate but was lost
    // while signing the public preflight. This is not an invalid payload.
    let response =
        capability_preflight_eligible(Err(CapabilityPreflightError::TransportUnavailable))
            .expect_err("transport loss must not be swallowed as invalid capability input");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        body["error"],
        "Public Pool ephemeral transport is unavailable"
    );
    assert!(!capability_preflight_eligible(Err(CapabilityPreflightError::InvalidInput)).unwrap());
    assert!(capability_preflight_eligible(Ok(())).unwrap());
}

#[tokio::test]
async fn capability_public_fallback_requires_explicit_consent() {
    let mut request: phase_protocol::CapabilityRequest =
        serde_json::from_value(serde_json::json!({
            "capability_id":"image.generate", "params":{"prompt":"private"}
        }))
        .unwrap();
    let response = public_capability_approval(&request, 2).expect("approval required");
    assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
    let value: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "ok":false,"error":"public_pool_approval_required","public_fallback_available":true,
            "capability_id":"image.generate","provider_count":2
        })
    );
    assert!(public_capability_approval(&request, 0).is_none());
    request.allow_public_pool = Some(true);
    assert!(public_capability_approval(&request, 2).is_none());
    request.allow_public_pool = Some(false);
    assert_eq!(
        public_capability_approval(&request, 2).unwrap().status(),
        StatusCode::PRECONDITION_REQUIRED
    );
}

#[test]
fn restrictive_routing_headers_fail_closed_on_ambiguous_values() {
    for (name, parse) in [
        (
            HEADER_LOCAL_ONLY,
            parse_local_only as fn(&HeaderMap) -> bool,
        ),
        (HEADER_NO_PUBLIC_FALLBACK, parse_no_public_fallback),
    ] {
        let mut headers = HeaderMap::new();
        assert!(!parse(&headers));
        headers.insert(name, HeaderValue::from_static("false"));
        assert!(!parse(&headers));
        headers.append(name, HeaderValue::from_static("false"));
        assert!(parse(&headers));
        for value in ["true", "false, true", "unknown", ""] {
            headers.insert(name, HeaderValue::from_static(value));
            assert!(parse(&headers), "{name}: {value}");
        }
        headers.insert(name, HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(parse(&headers));
    }
}

async fn capability_http_request(
    app: &Router,
    token: &str,
    method: Method,
    path: &str,
    payload: serde_json::Value,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    use tower::ServiceExt as _;
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:11434")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(HEADER_NO_PUBLIC_FALLBACK, "true")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let data = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let value = serde_json::from_slice(&data).unwrap();
    (parts.status, parts.headers, value)
}

#[tokio::test]
async fn capability_catalog_and_native_invocation_reuse_local_chat() {
    let (app, temp) = test_app_with_bind(
        |identity| {
            Some(Arc::new(crate::echo::EchoWorker {
                identity: identity.clone(),
                token_delay: std::time::Duration::ZERO,
            }))
        },
        "llama.cpp",
        None,
        |router| router,
        true,
    )
    .await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let (status, _, catalog) = capability_http_request(
        &app,
        token.trim(),
        Method::GET,
        "/api/lucid/capabilities",
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["capabilities"][0]["capability_id"], "text.generate");
    assert_eq!(catalog["capabilities"][0]["route"], "local");
    assert_eq!(catalog["capabilities"][0]["source"], "native");
    let (status, headers, result) = capability_http_request(
        &app,
        token.trim(),
        Method::POST,
        "/api/lucid/capabilities/invoke",
        serde_json::json!({
            "capability_id":"text.generate", "model_id": TOOL_MODEL, "params":{"prompt":"hello"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["output_text"], "olleh");
    assert_eq!(result["verification"], "local");
    assert_eq!(result["route"], "local");
    assert_eq!(headers[HEADER_ROUTE], "local");
    assert_eq!(headers[HEADER_VERIFICATION], "local");
    use sha2::Digest as _;
    assert_eq!(
        result["artifact_sha256"],
        hex::encode(sha2::Sha256::digest(b"olleh"))
    );
}

#[tokio::test]
async fn capability_http_routes_local_bridge_and_validates_output() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let worker = Router::new().route("/v1/bridge/invoke", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer callback-secret");
        assert_eq!(body["capability_id"], "text.translate");
        assert_eq!(body["params"]["text"], "hello");
        Json(serde_json::json!({"ok":true,"output_mime":"text/plain","output_text":"bonjour","latency_ms":10}))
    }));
    let server = tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap();
    });
    let (app, temp) = test_app_with_bind(
        |_| None,
        "llama.cpp",
        None,
        |router| router.with_slot_queue(SlotQueue::new(Default::default(), || 4)),
        true,
    )
    .await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let token = token.trim();
    let (status, _, _) = capability_http_request(&app, token, Method::POST, "/api/lucid/bridge/register", serde_json::json!({
        "provider_id":"worker-a", "provider_name":"Racksworth", "callback_url":format!("http://{address}"), "callback_token":"callback-secret",
        "capabilities":[{"capability_id":"text.translate","model_id":"translate-v1","display_name":"Translator","input_mimes":[],"output_mime":"text/plain","max_input_bytes":4096,"max_output_bytes":4096,"estimated_memory_mib":100,"public_share_eligible":false,"share_scope":"local_only"}]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, catalog) = capability_http_request(
        &app,
        token,
        Method::GET,
        "/api/lucid/capabilities",
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["bridged_providers"][0]["provider_id"], "worker-a");
    assert_eq!(catalog["capabilities"][0]["model_id"], "translate-v1");
    assert_eq!(catalog["capabilities"][0]["source"], "bridge");
    assert!(!catalog.to_string().contains("callback-secret"));
    let (status, headers, value) = capability_http_request(&app, token, Method::POST, "/api/lucid/capabilities/invoke", serde_json::json!({"capability_id":"text.translate","params":{"text":"hello","src":"en","dst":"fr"}})).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["output_text"], "bonjour");
    assert_eq!(value["provider_name"], "Racksworth");
    assert_eq!(headers[HEADER_ROUTE], "local");
    assert_eq!(headers[HEADER_VERIFICATION], "local");
    server.abort();
}

#[tokio::test]
async fn invite_join_and_inspect_routes_are_private_and_round_trip_mutual_links() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let control = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let secret = "lucid://join/private-seed-must-not-leak";
    for (path, body) in [
        ("/api/lucid/invite", serde_json::json!({"mutual": true})),
        (
            "/api/lucid/invite/inspect",
            serde_json::json!({"invitation": secret}),
        ),
        (
            "/api/lucid/join",
            serde_json::json!({"invitation": secret, "accept_mutual": true}),
        ),
    ] {
        for token in [None, Some("0".repeat(64))] {
            let response = send_with_bearer(
                &app,
                Method::POST,
                path,
                token.as_deref(),
                Some(body.clone()),
            )
            .await;
            assert_eq!(response.status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(response.headers["cache-control"], "no-store", "{path}");
            assert!(!String::from_utf8_lossy(&response.body).contains("private-seed"));
        }
    }

    let created = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/invite",
        Some(&control),
        Some(serde_json::json!({"ttl_seconds": 300, "mutual": true})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.headers["cache-control"], "no-store");
    let invite = created.json();
    assert_eq!(invite["mutual"], true);
    let link = invite["invitation"].as_str().unwrap();
    let token = link.strip_prefix("lucid://join/").unwrap();
    assert_eq!(
        invite["universal_url"],
        format!("https://phasebased.net/join#{token}")
    );
    assert!(invite["grant_expires_at"].as_u64() > invite["expires_at"].as_u64());

    // Omitted `mutual` stays one-way on both route names.
    for path in ["/api/lucid/invite", "/api/lucid/invitations"] {
        let one_way = send_with_bearer(
            &app,
            Method::POST,
            path,
            Some(&control),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(one_way.status, StatusCode::CREATED, "{path}");
        assert_eq!(one_way.json()["mutual"], false, "{path}");
    }

    for form in [
        link.to_string(),
        invite["universal_url"].as_str().unwrap().to_string(),
        format!("https://phasebased.net/join/#{token}"),
        format!("https://phasebased.net/join.html#{token}"),
    ] {
        let inspected = send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/invite/inspect",
            Some(&control),
            Some(serde_json::json!({"invitation": form})),
        )
        .await;
        assert_eq!(inspected.status, StatusCode::OK, "{form}");
        assert_eq!(inspected.headers["cache-control"], "no-store");
        let value = inspected.json();
        assert_eq!(value["valid"], true, "{value}");
        assert_eq!(value["error"], serde_json::Value::Null);
        assert_eq!(value["mutual"], true);
        assert_eq!(value["expires_at"], invite["expires_at"]);
        let fingerprint = value["issuer_fingerprint"].as_str().unwrap();
        assert_eq!(fingerprint.len(), 8);
        assert!(fingerprint
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(!String::from_utf8_lossy(&inspected.body).contains(token));
    }

    let invalid = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/invite/inspect",
        Some(&control),
        Some(serde_json::json!({"invitation": secret})),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::OK);
    let value = invalid.json();
    assert_eq!(value["valid"], false);
    assert!(value["error"].is_string());
    assert_eq!(value["issuer_fingerprint"], serde_json::Value::Null);
    assert!(!String::from_utf8_lossy(&invalid.body).contains("private-seed"));

    let rejected = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/join",
        Some(&control),
        Some(serde_json::json!({"invitation": secret, "accept_mutual": true})),
    )
    .await;
    assert_eq!(rejected.status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected.headers["cache-control"], "no-store");
    assert!(!String::from_utf8_lossy(&rejected.body).contains("private-seed"));
    for body in [
        serde_json::json!({"invitation": link, "accept_mutual": "yes"}),
        serde_json::json!({"invitation": link, "unexpected": true}),
    ] {
        let response = send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/join",
            Some(&control),
            Some(body),
        )
        .await;
        assert!(response.status.is_client_error(), "{}", response.status);
        assert_ne!(response.status, StatusCode::ACCEPTED);
    }

    let peers = send_with_bearer(&app, Method::GET, "/api/lucid/peers", Some(&control), None).await;
    assert_eq!(peers.status, StatusCode::OK);
    assert_eq!(peers.json()["recent_joins"], serde_json::json!([]));
}

#[tokio::test]
async fn scoped_bridge_tokens_are_rejected_outside_bridge_and_require_loopback() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let bridge = std::fs::read_to_string(temp.path().join("bridge.token")).unwrap();
    let control = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    assert_ne!(bridge, control);
    assert_eq!(bridge.len(), 64);
    assert!(bridge.bytes().all(|byte| byte.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(temp.path().join("bridge.token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    for (method, path) in [
        (Method::POST, "/api/lucid/invites"),
        (Method::POST, "/api/lucid/invitations"),
        (Method::POST, "/api/lucid/invite"),
        (Method::POST, "/api/lucid/invite/inspect"),
        (Method::POST, "/api/lucid/join"),
        (Method::POST, "/api/lucid/policy"),
        (Method::POST, "/api/lucid/config"),
        (Method::POST, "/api/lucid/settings"),
        (Method::POST, "/api/chat"),
        (Method::GET, "/api/tags"),
        (Method::GET, "/api/lucid/capabilities"),
        (Method::POST, "/api/lucid/capabilities/invoke"),
    ] {
        let response = send_with_bearer(
            &app,
            method,
            path,
            Some(&bridge),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
    }
    let denied = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&bridge),
        Some(serde_json::json!({"public_donate_bridged_capabilities": true})),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let status =
        send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&control), None).await;
    assert_eq!(status.json()["public_donate_bridged_capabilities"], false);
    let body = serde_json::json!({
        "provider_id": "racksworth",
        "provider_name": "Racksworth",
        "callback_url": "http://127.0.0.1:1234",
        "callback_token": "local-secret",
        "capabilities": [{
            "capability_id": "image.generate", "model_id": "model", "display_name": "Image",
            "input_mimes": [], "output_mime": "image/png", "max_input_bytes": 0,
            "max_output_bytes": 32, "estimated_memory_mib": 16,
            "public_share_eligible": false, "share_scope": "local_only"
        }]
    });
    let register = "/api/lucid/bridge/register";
    use tower::ServiceExt as _;
    for (path, credentials, expected) in [
        (
            register,
            vec![format!("Bearer {control}"), format!("Bearer {bridge}")],
            StatusCode::UNAUTHORIZED,
        ),
        (
            "/api/chat",
            vec![format!("Bearer {control}"), format!("Bearer {bridge}")],
            StatusCode::FORBIDDEN,
        ),
        (
            "/api/chat",
            vec![format!("bearer   {bridge}")],
            StatusCode::FORBIDDEN,
        ),
        (
            "/api/chat",
            vec![format!("Bearer {control}, Bearer {bridge}")],
            StatusCode::FORBIDDEN,
        ),
    ] {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, "127.0.0.1")
            .header(header::CONTENT_TYPE, "application/json");
        for credential in credentials {
            request = request.header(header::AUTHORIZATION, credential);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
    }
    let bad_host = Request::builder()
        .method(Method::POST)
        .uri(register)
        .header(header::HOST, "nonloopback.example")
        .header(header::AUTHORIZATION, format!("Bearer {bridge}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(bad_host).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_with_bearer(&app, Method::POST, register, None, Some(body.clone()))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send_with_bearer(
            &app,
            Method::POST,
            register,
            Some(&bridge),
            Some(body.clone())
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/bridge/heartbeat",
            Some(&control),
            Some(serde_json::json!({"provider_id":"racksworth"}))
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/bridge/unregister",
            Some(&bridge),
            Some(serde_json::json!({"provider_id":"racksworth"}))
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        send_with_bearer(
            &app,
            Method::POST,
            "/api/lucid/bridge/heartbeat",
            Some(&bridge),
            Some(serde_json::json!({"provider_id":"racksworth"}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    let mut nonloopback = body.clone();
    nonloopback["callback_url"] = serde_json::json!("http://localhost:1234");
    assert_eq!(
        send_with_bearer(
            &app,
            Method::POST,
            register,
            Some(&control),
            Some(nonloopback)
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    let mut public = body.clone();
    public["capabilities"][0]["share_scope"] = serde_json::json!("public_pool");
    assert_eq!(
        send_with_bearer(&app, Method::POST, register, Some(&control), Some(public))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    let (unbound, unbound_temp) = test_app_with(|_| None, "llama.cpp", None, |router| router).await;
    let token = std::fs::read_to_string(unbound_temp.path().join("bridge.token")).unwrap();
    assert_eq!(
        send_with_bearer(&unbound, Method::POST, register, Some(&token), Some(body))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn capability_http_disconnect_cancels_bridge_job_and_recycles_slot() {
    use crate::router::queue::QueueCaller;
    use axum::{extract::Path, routing::delete};
    use std::time::Duration;
    use tokio::{io::AsyncWriteExt, sync::mpsc};

    let (started_tx, mut started_rx) = mpsc::unbounded_channel::<String>();
    let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<String>();
    let worker = Router::new()
        .route(
            "/v1/bridge/invoke",
            post(
                move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                    let started_tx = started_tx.clone();
                    async move {
                        assert_eq!(headers[header::AUTHORIZATION], "Bearer callback-secret");
                        started_tx
                            .send(body["job_id"].as_str().unwrap().to_owned())
                            .unwrap();
                        std::future::pending::<StatusCode>().await
                    }
                },
            ),
        )
        .route(
            "/v1/bridge/jobs/:id",
            delete(move |headers: HeaderMap, Path(id): Path<String>| {
                let cancel_tx = cancel_tx.clone();
                async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer callback-secret");
                    cancel_tx.send(id).unwrap();
                    StatusCode::NOT_FOUND
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_address = listener.local_addr().unwrap();
    let worker_task = tokio::spawn(async move {
        axum::serve(listener, worker).await.unwrap();
    });
    let queue = SlotQueue::new(Default::default(), || 1);
    let app_queue = queue.clone();
    let (app, temp) = test_app_with_bind(
        |_| None,
        "llama.cpp",
        None,
        |router| router.with_slot_queue(app_queue),
        true,
    )
    .await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let token = token.trim();
    let (status, _, _) = capability_http_request(&app, token, Method::POST, "/api/lucid/bridge/register", serde_json::json!({
        "provider_id":"worker-a", "provider_name":"Racksworth", "callback_url":format!("http://{worker_address}"), "callback_token":"callback-secret",
        "capabilities":[{"capability_id":"text.translate","model_id":"translate-v1","display_name":"Translator","input_mimes":[],"output_mime":"text/plain","max_input_bytes":4096,"max_output_bytes":4096,"estimated_memory_mib":100,"public_share_eligible":false,"share_scope":"local_only"}]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let daemon_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    // Drop an actual HTTP/1.1 TCP client after the callback begins, not just
    // an invocation future, mirroring Desktop Stop while awaiting the reply.
    let body =
        serde_json::json!({"capability_id":"text.translate","params":{"text":"hello"}}).to_string();
    let request = format!(
        "POST /api/lucid/capabilities/invoke HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let timeout = Duration::from_secs(5);
    let started = tokio::time::timeout(timeout, started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queue.stats().active_slots, 1);
    drop(stream);
    let cancelled = tokio::time::timeout(timeout, cancel_rx.recv())
        .await
        .expect("HTTP disconnect must trigger DELETE")
        .unwrap();
    assert_eq!(cancelled, started);
    let _permit = tokio::time::timeout(timeout, async {
        loop {
            if let Some(permit) = queue.try_acquire(QueueCaller::Local) {
                break permit;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("404 cancellation acknowledgement must release the slot");
    daemon_task.abort();
    worker_task.abort();
}

#[tokio::test]
async fn pairing_http_routes_require_the_native_loopback_bearer() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let bridge = std::fs::read_to_string(temp.path().join("bridge.token")).unwrap();
    let (nonlocal, nonlocal_temp) =
        test_app_with_bind(|_| None, "llama.cpp", None, |router| router, false).await;
    let nonlocal_token =
        std::fs::read_to_string(nonlocal_temp.path().join("control.token")).unwrap();

    for (method, path, body) in [
        (Method::GET, "/api/lucid/pair/nearby?discoverable=1", None),
        (Method::GET, "/api/lucid/pair/pending", None),
        (
            Method::POST,
            "/api/lucid/pair/nearby/start",
            Some(serde_json::json!({"peer_id": "bad", "mutual": true})),
        ),
        (
            Method::POST,
            "/api/lucid/pair/confirm",
            Some(serde_json::json!({"session_id": "id", "approve": true, "accept_mutual": true})),
        ),
        (
            Method::POST,
            "/api/lucid/pair/code/create",
            Some(serde_json::json!({"mutual": true})),
        ),
        (
            Method::POST,
            "/api/lucid/pair/code/join",
            Some(serde_json::json!({"code": "742-coral-pine", "accept_mutual": true})),
        ),
        (
            Method::POST,
            "/api/lucid/pair/cancel",
            Some(serde_json::json!({"session_id": "id"})),
        ),
    ] {
        for (router, token, expected) in [
            (&app, None, StatusCode::UNAUTHORIZED),
            (&app, Some("bad"), StatusCode::UNAUTHORIZED),
            (&app, Some(bridge.as_str()), StatusCode::FORBIDDEN),
            (
                &nonlocal,
                Some(nonlocal_token.as_str()),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response =
                send_with_bearer(router, method.clone(), path, token, body.clone()).await;
            assert_eq!(response.status, expected, "{path}");
            assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
            assert!(!String::from_utf8_lossy(&response.body).contains("coral"));
        }
    }
}

#[tokio::test]
async fn pairing_http_shapes_and_discoverability_round_trip() {
    use serde_json::json;

    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let pending_path = "/api/lucid/pair/pending";
    let request = |method, path, body| send_with_bearer(&app, method, path, Some(&token), body);
    let response = request(Method::GET, pending_path, None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json(), json!({"sessions": []}));

    let nearby_path = "/api/lucid/pair/nearby";
    let response = request(Method::GET, nearby_path, None).await;
    assert_eq!(response.status, StatusCode::OK);
    let nearby = response.json();
    assert_eq!(nearby.as_object().unwrap().len(), 5);
    assert_eq!(nearby["available"], true);
    assert!(nearby["reason"].is_null());
    assert!(nearby["discoverable_until"].is_null());
    assert!(nearby["local_label"]
        .as_str()
        .is_some_and(|label| label.starts_with("LUCID · ")));
    assert!(nearby["peers"].is_array());
    let response = request(Method::GET, "/api/lucid/pair/nearby?discoverable=1", None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(
        response.json()["discoverable_until"].as_u64().unwrap() > crate::consumer::unix_seconds()
    );
    assert_eq!(
        request(Method::GET, "/api/lucid/pair/nearby?discoverable=2", None)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    let response = request(Method::GET, "/api/lucid/pair/nearby?discoverable=0", None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.json()["discoverable_until"].is_null());

    let response = request(
        Method::POST,
        "/api/lucid/pair/code/create",
        Some(json!({"mutual": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.json());
    assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
    let created = response.json();
    let keys: std::collections::BTreeSet<_> = created
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "session_id",
            "mode",
            "role",
            "state",
            "peer_id",
            "peer_fingerprint",
            "peer_label",
            "sas_code",
            "code",
            "mutual_requested",
            "mutual_granted",
            "attempts_remaining",
            "expires_at",
            "message",
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(created["state"], "waiting_peer");
    assert_eq!(created["mode"], "pake");
    assert_eq!(created["mutual_requested"], true);
    assert_eq!(created["attempts_remaining"], 3);
    let code = created["code"].as_str().unwrap();
    assert!(crate::pairing::normalize_spoken_code(code).is_ok());
    let snapshot = request(Method::GET, pending_path, None).await;
    assert_eq!(snapshot.json(), json!({"sessions": [created.clone()]}));

    let session = &created["session_id"];
    let response = request(
        Method::POST,
        "/api/lucid/pair/confirm",
        Some(json!({"session_id": session, "approve": true, "accept_mutual": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    let response = request(
        Method::POST,
        "/api/lucid/pair/code/join",
        Some(json!({"code": "not-a-spoken-code", "accept_mutual": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(!String::from_utf8_lossy(&response.body).contains("not-a-spoken-code"));
    let response = request(
        Method::POST,
        "/api/lucid/pair/nearby/start",
        Some(json!({"peer_id": "invalid", "mutual": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    let response = request(
        Method::POST,
        "/api/lucid/pair/cancel",
        Some(json!({"session_id": session})),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json(), json!({"ok": true}));
    let snapshot = request(Method::GET, pending_path, None).await.json();
    assert_eq!(snapshot["sessions"][0]["state"], "cancelled");
    assert!(snapshot["sessions"][0]["code"].is_null());
}

#[test]
fn purge_cached_model_artifacts_removes_only_lucid_owned_files() {
    let tmp = tempfile::tempdir().unwrap();
    let artifacts = tmp.path().join("artifacts");
    let store = phase_artifact_server::ArtifactStore::new(artifacts.clone()).unwrap();
    let verified_dir = artifacts.join("verified-models");
    let manifests_dir = artifacts.join("slice-manifests");
    let sources_dir = artifacts.join("model-sources");
    std::fs::create_dir_all(&verified_dir).unwrap();
    std::fs::create_dir_all(&manifests_dir).unwrap();
    std::fs::create_dir_all(&sources_dir).unwrap();

    // Original user model file outside artifacts/ must remain untouched.
    let external_orig = tmp.path().join("Original-LMStudio.gguf");
    std::fs::write(&external_orig, b"original-weights").unwrap();

    let payload = b"GGUF\x03\x00\x00\x00test-model-bytes-for-cache-purge";
    let blob_id = store.add_blob(payload).unwrap();
    let cid_hex = blob_id.as_str().to_owned();
    std::fs::write(verified_dir.join(format!("{cid_hex}.gguf")), payload).unwrap();
    std::fs::write(
        verified_dir.join(format!("{cid_hex}.mmproj.gguf")),
        b"mmproj",
    )
    .unwrap();
    std::fs::write(manifests_dir.join(format!("{cid_hex}.json")), b"{}").unwrap();
    std::fs::write(sources_dir.join(format!("{cid_hex}.json")), b"{}").unwrap();

    let freed = purge_cached_model_artifacts(&cid_hex, Some(&store), Some(&verified_dir)).unwrap();
    assert!(freed >= (payload.len() + b"mmproj".len()) as u64);
    assert!(store.get_blob_path(&blob_id).is_none());
    assert!(!verified_dir.join(format!("{cid_hex}.gguf")).exists());
    assert!(!verified_dir.join(format!("{cid_hex}.mmproj.gguf")).exists());
    assert!(!manifests_dir.join(format!("{cid_hex}.json")).exists());
    assert!(!sources_dir.join(format!("{cid_hex}.json")).exists());
    assert!(
        external_orig.exists(),
        "original user model outside artifacts/ must never be touched"
    );
}

#[tokio::test]
async fn control_provide_stop_matches_mixed_case_models_case_insensitively() {
    use serde_json::json;

    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();

    // Enable MixedCase model (as discovered from LM Studio).
    let enable_resp = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/provide",
        Some(&token),
        Some(json!({
            "model_name": "Qwen3.6-35B-A3B-Q4_K_M",
            "enable": true,
            "confirm_permission": true,
            "make_available_locally": true,
        })),
    )
    .await;
    assert_eq!(enable_resp.status, StatusCode::OK);
    let enabled_body = enable_resp.json();
    assert_eq!(enabled_body["providing_enabled"], true);
    assert_eq!(
        enabled_body["approved_provide_models"],
        json!(["Qwen3.6-35B-A3B-Q4_K_M"])
    );

    // Stop providing using the worker's canonical lowercase model_id.
    let stop_resp = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/provide",
        Some(&token),
        Some(json!({
            "model_name": "qwen3.6-35b-a3b-q4_k_m",
            "enable": false,
            "confirm_permission": false,
            "make_available_locally": true,
        })),
    )
    .await;
    assert_eq!(stop_resp.status, StatusCode::OK);
    let stopped_body = stop_resp.json();
    assert_eq!(
        stopped_body["approved_provide_models"],
        json!([]),
        "MixedCase model must be removed when stopped with lowercase canonical name"
    );
    assert_eq!(stopped_body["providing_enabled"], false);

    // Persisted node.toml must not contain lowercase duplicate in approved_local_models.
    let persisted =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap()
            .snapshot();
    assert!(persisted.approved_provide_models.is_empty());
    assert_eq!(persisted.approved_local_models.len(), 1);
}

// ---------------------------------------------------------------------------
// Keep Warm: POST /api/lucid/cluster/pin
// ---------------------------------------------------------------------------

const CLUSTER_PIN: &str = "/api/lucid/cluster/pin";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_pin_requires_local_authorized_control_and_valid_bodies() {
    let (_temp, app, token, _, _, _, _) = make_wasm_test_app(false, None, true).await;
    let body = serde_json::json!({"model": "qwen3", "pinned": true});

    let unauthorized =
        send_with_bearer(&app, Method::POST, CLUSTER_PIN, None, Some(body.clone())).await;
    assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
    let wrong = send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some("nope"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);

    for bad in [
        serde_json::json!({"model": "qwen3"}),
        serde_json::json!({"model": "qwen3", "pinned": "yes"}),
        serde_json::json!({"model": "qwen3", "pinned": true, "extra": 1}),
    ] {
        let response =
            send_with_bearer(&app, Method::POST, CLUSTER_PIN, Some(&token), Some(bad)).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
    }
    for model in ["", "bad model!", "../escape", &"x".repeat(200)] {
        let response = send_with_bearer(
            &app,
            Method::POST,
            CLUSTER_PIN,
            Some(&token),
            Some(serde_json::json!({"model": model, "pinned": true})),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{model}");
        assert_eq!(response.json()["error"], "Invalid model name.");
    }

    // A non-loopback listener never accepts the control mutation.
    let (_remote_temp, remote_app, remote_token, _, _, _, _) =
        make_wasm_test_app(false, None, false).await;
    let remote = send_with_bearer(
        &remote_app,
        Method::POST,
        CLUSTER_PIN,
        Some(&remote_token),
        Some(body),
    )
    .await;
    assert_eq!(remote.status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_pin_persists_dedupes_enforces_the_cap_and_shows_in_status() {
    let (temp, app, token, _, _, _, _) = make_wasm_test_app(false, None, true).await;
    let pin = |model: &str, pinned: bool| {
        let app = app.clone();
        let token = token.clone();
        let body = serde_json::json!({"model": model, "pinned": pinned});
        async move { send_with_bearer(&app, Method::POST, CLUSTER_PIN, Some(&token), Some(body)).await }
    };

    let first = pin(" Qwen3:latest ", true).await;
    assert_eq!(first.status, StatusCode::OK);
    let first = first.json();
    assert_eq!(first["pinned"], true);
    assert_eq!(first["changed"], true);
    assert_eq!(
        first["pinned_cluster_models"],
        serde_json::json!(["qwen3:latest"])
    );
    // Providing and cluster are off: the pin is saved but not yet effective.
    assert_eq!(first["keep_warm_active"], false);

    // Another spelling of the same model is the same pin.
    let again = pin("qwen3", true).await.json();
    assert_eq!(again["changed"], false);
    assert_eq!(
        again["pinned_cluster_models"],
        serde_json::json!(["qwen3:latest"])
    );

    let status = send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(
        status.json()["pinned_cluster_models"],
        serde_json::json!(["qwen3:latest"])
    );

    for i in 1..crate::node_config::MAX_PINNED_CLUSTER_MODELS {
        assert_eq!(
            pin(&format!("model-{i}"), true).await.status,
            StatusCode::OK
        );
    }
    let over = pin("one-too-many", true).await;
    assert_eq!(over.status, StatusCode::CONFLICT);
    assert!(over.json()["error"].as_str().unwrap().contains("kept warm"));

    let persisted =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap()
            .snapshot();
    assert_eq!(
        persisted.pinned_cluster_models.len(),
        crate::node_config::MAX_PINNED_CLUSTER_MODELS
    );
    assert!(!persisted.is_cluster_model_pinned("one-too-many"));

    // Unpinning by another spelling frees a slot and persists.
    let unpinned = pin("QWEN3", false).await;
    assert_eq!(unpinned.status, StatusCode::OK);
    assert_eq!(unpinned.json()["pinned"], false);
    assert_eq!(pin("one-too-many", true).await.status, StatusCode::OK);
    let persisted =
        crate::node_config::NodeConfigStore::load_or_default(Some(temp.path().join("node.toml")))
            .unwrap()
            .snapshot();
    assert!(!persisted.is_cluster_model_pinned("qwen3"));
    assert!(persisted.is_cluster_model_pinned("one-too-many"));

    // With providing and the cluster on, the pins take effect.
    let settings = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"providing_enabled": true, "cluster_enabled": true})),
    )
    .await;
    assert_eq!(settings.status, StatusCode::OK);
    assert_eq!(pin("model-1", true).await.json()["keep_warm_active"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_pin_is_refused_under_tor_but_unpinning_still_works() {
    let (_temp, app, token, _, _, _, _) =
        make_wasm_test_app(false, Some("127.0.0.1:9050".to_string()), true).await;
    let pin = send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some(&token),
        Some(serde_json::json!({"model": "qwen3", "pinned": true})),
    )
    .await;
    assert_eq!(pin.status, StatusCode::CONFLICT);
    let unpin = send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some(&token),
        Some(serde_json::json!({"model": "qwen3", "pinned": false})),
    )
    .await;
    assert_eq!(unpin.status, StatusCode::OK);
    assert_eq!(unpin.json()["keep_warm_active"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_models_report_the_keep_warm_pin_per_model() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let pinned_flag = |models: &serde_json::Value| {
        models["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == TOOL_MODEL)
            .map(|m| m["pinned"].clone())
            .expect("tool model listed")
    };

    let before = send_with_bearer(&app, Method::GET, "/api/lucid/models", Some(&token), None).await;
    assert_eq!(before.status, StatusCode::OK);
    assert_eq!(pinned_flag(&before.json()), false);

    let pinned = send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some(&token),
        Some(serde_json::json!({"model": TOOL_MODEL, "pinned": true})),
    )
    .await;
    assert_eq!(pinned.status, StatusCode::OK);
    let after = send_with_bearer(&app, Method::GET, "/api/lucid/models", Some(&token), None).await;
    assert_eq!(pinned_flag(&after.json()), true);

    // A pin by content address marks the same entry.
    send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some(&token),
        Some(serde_json::json!({"model": TOOL_MODEL, "pinned": false})),
    )
    .await;
    let cid = crate::registry::ModelCid([42; 32]).to_hex();
    send_with_bearer(
        &app,
        Method::POST,
        CLUSTER_PIN,
        Some(&token),
        Some(serde_json::json!({"model": cid, "pinned": true})),
    )
    .await;
    let by_cid = send_with_bearer(&app, Method::GET, "/api/lucid/models", Some(&token), None).await;
    assert_eq!(pinned_flag(&by_cid.json()), true);
}

#[tokio::test]
async fn a_null_thermal_limit_turns_it_off_and_an_omitted_one_changes_nothing() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();
    let limit_after = |body: serde_json::Value| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let path = "/api/lucid/settings";
            let saved = send_with_bearer(&app, Method::POST, path, Some(&token), Some(body)).await;
            assert_eq!(saved.status, StatusCode::OK);
            saved.json()["policy"]["thermal_limit_c"].clone()
        }
    };
    let omitted = serde_json::json!({"auto_pause_on_battery": true});
    let set = serde_json::json!({"thermal_limit_c": 82.5});
    assert_eq!(limit_after(set).await, 82.5);
    assert_eq!(limit_after(omitted.clone()).await, 82.5);
    let off = serde_json::json!({"thermal_limit_c": null});
    assert!(limit_after(off).await.is_null());
    assert!(limit_after(omitted).await.is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_discover_local_models_defaults_false_and_toggles_via_settings() {
    let (app, temp) = test_app_with_bind(|_| None, "llama.cpp", None, |router| router, true).await;
    let token = std::fs::read_to_string(temp.path().join("control.token")).unwrap();

    let status_before =
        send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(status_before.status, StatusCode::OK);
    assert_eq!(status_before.json()["auto_discover_local_models"], false);

    let probe_before =
        send_with_bearer(&app, Method::GET, "/api/lucid/probe", Some(&token), None).await;
    assert_eq!(probe_before.status, StatusCode::OK);
    assert_eq!(
        probe_before.json()["existing_inference"]["auto_discover_enabled"],
        false
    );

    let enabled = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"auto_discover_local_models": true})),
    )
    .await;
    assert_eq!(enabled.status, StatusCode::OK);
    assert_eq!(enabled.json()["auto_discover_local_models"], true);

    let status_after =
        send_with_bearer(&app, Method::GET, "/api/lucid/status", Some(&token), None).await;
    assert_eq!(status_after.status, StatusCode::OK);
    assert_eq!(status_after.json()["auto_discover_local_models"], true);

    let probe_after =
        send_with_bearer(&app, Method::GET, "/api/lucid/probe", Some(&token), None).await;
    assert_eq!(probe_after.status, StatusCode::OK);
    assert_eq!(
        probe_after.json()["existing_inference"]["auto_discover_enabled"],
        true
    );
    assert!(probe_after.json()["existing_inference"]["detected_engines"].is_array());

    // Turning it back off invalidates the cached probe and persists to node.toml.
    let disabled = send_with_bearer(
        &app,
        Method::POST,
        "/api/lucid/settings",
        Some(&token),
        Some(serde_json::json!({"auto_discover_local_models": false})),
    )
    .await;
    assert_eq!(disabled.status, StatusCode::OK);
    assert_eq!(disabled.json()["auto_discover_local_models"], false);

    let probe_off =
        send_with_bearer(&app, Method::GET, "/api/lucid/probe", Some(&token), None).await;
    assert_eq!(probe_off.status, StatusCode::OK);
    assert_eq!(
        probe_off.json()["existing_inference"]["auto_discover_enabled"],
        false
    );
}
