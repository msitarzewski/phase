// SPDX-License-Identifier: Apache-2.0
//
// Boundary test: prove a `SignedReceipt<JobResult>` produced by the M7
// WasmtimeWorker round-trips through the PHP SDK's canonical-JSON
// verification path. The companion PHP-side check lives in
// `examples/php_compat_receipt_check.php`; this test produces the JSON
// envelope on disk that the PHP script then verifies, so a CI / local run
// can drive the full Rust → PHP path end-to-end.

use std::{path::PathBuf, sync::Arc};

use phase_artifact_server::ArtifactStore;

use futures_util::StreamExt;
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_protocol::{JobEvent, JobSpec, WasmJobSpec, Worker};
use plasm::worker::{WasmtimeWorker, WorkerSecurityConfig};

#[tokio::test]
async fn wasm_worker_emits_php_verifiable_receipt() {
    let id = NodeIdentity::generate();
    // SEC-01: worker is deny-all by default. This boundary test signs with
    // `id` and submits to itself; allowlist that key so the job dispatches.
    let dir = tempfile::tempdir().expect("temporary artifact store");
    let store = Arc::new(ArtifactStore::new(dir.path().to_path_buf()).expect("store"));
    let module = wat::parse_str("(module (func (export \"_start\")))").expect("WASM fixture");
    let cid = store.add_blob(&module).expect("install verified module");
    let worker = WasmtimeWorker::new(id.clone())
        .with_artifact_store(store)
        .with_security(WorkerSecurityConfig {
            authorized_submitters: vec![hex::encode(id.verifying_key().to_bytes())],
            approved_module_cids: vec![cid.clone()],
            ..WorkerSecurityConfig::default()
        });

    let payload = JobSpec::Wasm(WasmJobSpec {
        module_cid: cid.as_str().to_string(),
        input: Vec::new(),
        max_duration_ms: Some(5_000),
        max_memory_bytes: Some(64 * 1024 * 1024),
    });
    let manifest = ManifestBuilder::new(payload)
        .sign_with(&id)
        .expect("sign manifest");

    let (handle, mut stream) = worker.execute(manifest).await.expect("dispatch");
    while let Some(event) = stream.next().await {
        if matches!(event, JobEvent::Final { .. }) {
            break;
        }
    }
    let receipt = handle.finish().await.expect("receipt");
    receipt.verify().expect("rust-side verify");

    // Write the JSON envelope to a path the PHP script can read. The path
    // is intentionally outside `target/` so a manual run is easy.
    let json = serde_json::to_string_pretty(&receipt).expect("serialize");
    let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("phase-m7-php-compat");
    std::fs::create_dir_all(&out_dir).expect("mkdir");
    let out_path = out_dir.join("receipt.json");
    std::fs::write(&out_path, &json).expect("write");

    // The signing public key, hex-encoded — what the PHP verifier pins to.
    let pk_path = out_dir.join("worker_pubkey.hex");
    let pk_hex = receipt.worker_pubkey.clone();
    std::fs::write(&pk_path, &pk_hex).expect("write pk");

    // Smoke check: every field the PHP SDK reads is present.
    assert!(!receipt.signature.is_empty());
    assert!(!receipt.worker_pubkey.is_empty());
    assert!(!receipt.job_id.is_empty());
    assert_eq!(receipt.schema_version, 1);
}
