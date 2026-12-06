// SPDX-License-Identifier: Apache-2.0

//! Plasm's `phase_protocol::Worker` implementation for WASM batch jobs.
//!
//! A signed manifest selects an explicitly approved content-addressed module
//! and supplies bounded stdin. The worker rehashes the exact bytes passed to
//! Wasmtime, admits only one job per execution permit, and commits ordered
//! stdout/stderr to the signed receipt. The execution task owns its permit
//! until the runtime has returned, including when the caller's stream drops.

use std::{
    io::Read,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use async_stream::stream;
use bytes::Bytes;
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_protocol::{
    CommitmentAccumulator, Completion, JobEvent, JobHandle, JobHandleProducer, JobId, JobMetrics,
    JobResult, JobSpec, JobSpecKind, JobStream, OutputChunk, SignedManifest, Worker, WorkerError,
};
use phase_receipt::ReceiptBuilder;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::wasm::runtime::{Wasm3Runtime, WasmError, MAX_INPUT_BYTES, MAX_WASM_BYTES};

const SUPPORTED: &[JobSpecKind] = &[JobSpecKind::Wasm];
const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(300);
const DEFAULT_MAX_MEMORY: u64 = 128 * 1024 * 1024;

/// Operator-controlled worker admission policy. No signer or executable is
/// approved by default. Approval is for the exact SHA-256 module content,
/// not a path or name. A signed job cannot grant itself new permissions.
#[derive(Debug, Clone)]
pub struct WorkerSecurityConfig {
    /// Lowercase-hex Ed25519 public keys authorized to submit WASM jobs.
    pub authorized_submitters: Vec<String>,
    /// Local-development escape hatch for signer authorization only. This
    /// never bypasses module approval, content verification or resource caps.
    pub allow_unauthenticated: bool,
    /// Exact module content IDs approved by the operator for execution.
    pub approved_module_cids: Vec<BlobId>,
    /// Hard server-side ceiling on per-job guest memory.
    pub max_memory_bytes: u64,
    /// Hard server-side ceiling on guest execution duration.
    pub max_duration: Duration,
}

impl Default for WorkerSecurityConfig {
    fn default() -> Self {
        Self {
            authorized_submitters: Vec::new(),
            allow_unauthenticated: false,
            approved_module_cids: Vec::new(),
            max_memory_bytes: DEFAULT_MAX_MEMORY,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }
}

impl WorkerSecurityConfig {
    /// Authorization after signature verification. The network dispatch
    /// layer must additionally bind the signer to its authenticated PeerId,
    /// require a bounded remote manifest lifetime, and prevent replays.
    pub fn is_authorized_submitter(&self, pubkey_hex: &str) -> bool {
        self.allow_unauthenticated
            || self
                .authorized_submitters
                .iter()
                .any(|key| key.eq_ignore_ascii_case(pubkey_hex))
    }

    pub fn is_approved_module(&self, cid: &BlobId) -> bool {
        self.approved_module_cids.contains(cid)
    }
}

/// Content-addressed WASM worker. Clones share one execution semaphore.
#[derive(Clone)]
pub struct WasmtimeWorker {
    identity: NodeIdentity,
    capacity_hint: usize,
    slots: Arc<Semaphore>,
    security: WorkerSecurityConfig,
    artifacts: Option<Arc<ArtifactStore>>,
}

impl std::fmt::Debug for WasmtimeWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmtimeWorker")
            .field("capacity_hint", &self.capacity_hint)
            .field(
                "peer_id_prefix",
                &hex::encode(&self.identity.verifying_key().to_bytes()[..4]),
            )
            .finish()
    }
}

impl WasmtimeWorker {
    /// Create a default-deny worker with a single execution slot. Configure
    /// both signer and module grants and a local artifact store before use.
    pub fn new(identity: NodeIdentity) -> Self {
        Self {
            identity,
            capacity_hint: 1,
            slots: Arc::new(Semaphore::new(1)),
            security: WorkerSecurityConfig::default(),
            artifacts: None,
        }
    }

    /// Configure the hard concurrent-job limit and advertised capacity.
    /// Use this builder before distributing clones of the worker. The limit
    /// cannot exceed the number of logical CPUs on this host.
    pub fn with_capacity_hint(mut self, hint: usize) -> Self {
        let hint = hint.clamp(1, num_cpus::get().max(1));
        self.capacity_hint = hint;
        self.slots = Arc::new(Semaphore::new(hint));
        self
    }

    /// Approved content is resolved only in this operator-selected store.
    /// Receiving a job never fetches or installs a previously unknown module.
    pub fn with_artifact_store(mut self, store: Arc<ArtifactStore>) -> Self {
        self.artifacts = Some(store);
        self
    }

    pub fn with_security(mut self, security: WorkerSecurityConfig) -> Self {
        self.security = security;
        self
    }

    pub fn identity(&self) -> &NodeIdentity {
        &self.identity
    }
}

impl Worker for WasmtimeWorker {
    fn supported_kinds(&self) -> &[JobSpecKind] {
        SUPPORTED
    }

    fn capacity_hint(&self) -> usize {
        self.capacity_hint
    }

    async fn execute(
        &self,
        job: SignedManifest<JobSpec>,
    ) -> Result<(JobHandle, JobStream), WorkerError> {
        // Reject oversized input before hashing/serializing its signed
        // envelope. The transport also enforces its own outer frame limit.
        let JobSpec::Wasm(spec) = &job.payload else {
            return Err(WorkerError::Unsupported {
                kind: job.payload.kind(),
            });
        };
        if spec.input.len() > MAX_INPUT_BYTES {
            return Err(WorkerError::BadManifest("WASM input exceeds limit".into()));
        }
        let cid = BlobId::from_hex(&spec.module_cid).ok_or_else(|| {
            WorkerError::BadManifest("module_cid must be lowercase SHA-256 hex".into())
        })?;
        job.verify()
            .map_err(|_| WorkerError::BadManifest("manifest verification failed".into()))?;
        if !self.security.is_authorized_submitter(&job.signer_pubkey) {
            return Err(WorkerError::BadManifest("submitter not authorized".into()));
        }
        if !self.security.is_approved_module(&cid) {
            return Err(WorkerError::BadManifest("WASM module not approved".into()));
        }

        let timeout = spec
            .max_duration_ms
            .map(Duration::from_millis)
            .unwrap_or(self.security.max_duration)
            .min(self.security.max_duration);
        let max_memory = spec
            .max_memory_bytes
            .unwrap_or(self.security.max_memory_bytes)
            .min(self.security.max_memory_bytes);
        if timeout.is_zero() || max_memory == 0 {
            return Err(WorkerError::BadManifest("zero WASM resource budget".into()));
        }

        let manifest_hash = job
            .manifest_hash()
            .map_err(|e| WorkerError::BadManifest(e.to_string()))?;
        let store = self.artifacts.clone().ok_or_else(|| {
            WorkerError::ArtifactUnavailable("WASM module store not configured".into())
        })?;
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| WorkerError::Capacity)?;
        let load_cid = cid.clone();
        // Even if the caller drops the dispatch future during the blocking
        // read, the blocking task owns the permit until the read stops.
        let (module, permit) = tokio::task::spawn_blocking(move || {
            load_module(&store, &load_cid).map(|module| (module, permit))
        })
        .await
        .map_err(|_| WorkerError::Other("WASM module load task failed".into()))??;
        // Recheck expiry after the potentially blocking artifact load.
        job.verify()
            .map_err(|_| WorkerError::BadManifest("manifest no longer valid".into()))?;
        let JobSpec::Wasm(spec) = job.payload else {
            unreachable!("job kind checked above")
        };
        let (handle, producer) = JobHandle::new(JobId(manifest_hash));
        // A batch execution emits at most two output chunks and one terminal
        // event. A bounded queue of three fits the entire transcript even
        // if the caller waits for its receipt before polling the stream.
        let (tx, mut rx) = mpsc::channel(3);
        tokio::spawn(
            AcceptedJob {
                identity: self.identity.clone(),
                manifest_hash,
                cid,
                module,
                input: spec.input,
                timeout,
                max_memory,
                permit,
            }
            .run(tx, producer),
        );
        let stream: JobStream = Box::pin(stream! {
            while let Some(event) = rx.recv().await {
                yield event;
            }
        });
        Ok((handle, stream))
    }
}

/// Read the exact bytes that will be passed to Wasmtime. A verified store
/// installation is not sufficient by itself: on-disk blobs may have been
/// overwritten since installation. No verification/hash cache participates.
fn load_module(store: &ArtifactStore, cid: &BlobId) -> Result<Vec<u8>, WorkerError> {
    let unavailable = || WorkerError::ArtifactUnavailable("WASM module unavailable".into());
    let path = store.get_blob_path(cid).ok_or_else(unavailable)?;
    let root = store.base_dir().canonicalize().map_err(|_| unavailable())?;
    let expected_path = root.join(cid.relative_path());
    // Disallow a symlinked blob or bucket that resolves elsewhere, even if
    // the target happens to contain bytes matching the CID.
    if path.canonicalize().map_err(|_| unavailable())? != expected_path {
        return Err(unavailable());
    }
    let mut file = std::fs::File::open(expected_path).map_err(|_| unavailable())?;
    let meta = file.metadata().map_err(|_| unavailable())?;
    if !meta.is_file() || meta.len() > MAX_WASM_BYTES as u64 {
        return Err(WorkerError::ArtifactUnavailable(
            "WASM module is not a bounded regular file".into(),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(MAX_WASM_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())?;
    if bytes.len() > MAX_WASM_BYTES || BlobId::from_content(&bytes) != *cid {
        return Err(WorkerError::ArtifactUnavailable(
            "WASM module content verification failed".into(),
        ));
    }
    Ok(bytes)
}

struct AcceptedJob {
    identity: NodeIdentity,
    manifest_hash: [u8; 32],
    cid: BlobId,
    module: Vec<u8>,
    input: Vec<u8>,
    timeout: Duration,
    max_memory: u64,
    // The permit lives in the task until its execution future is joined,
    // not in the client-facing stream which could be dropped at any point.
    permit: OwnedSemaphorePermit,
}

impl AcceptedJob {
    async fn run(self, tx: mpsc::Sender<JobEvent>, mut producer: JobHandleProducer) {
        let started = Instant::now();
        let cancelled = Arc::new(AtomicBool::new(false));
        let runtime = Wasm3Runtime::new().with_memory_limit(self.max_memory);
        let execution = runtime.execute_bounded(
            &self.module,
            &[],
            &self.input,
            self.timeout,
            cancelled.clone(),
        );
        tokio::pin!(execution);
        // Cancellation requests stop the guest but do not abandon its
        // blocking execution task or release our execution permit early.
        // JobHandleProducer::cancelled also treats dropping every handle
        // as cancellation; PLASM requires a live control handle while the
        // caller reads its stream.
        let result = tokio::select! {
            biased;
            _ = producer.cancelled() => {
                cancelled.store(true, Ordering::Release);
                execution.await
            }
            _ = tx.closed() => {
                cancelled.store(true, Ordering::Release);
                execution.await
            }
            result = &mut execution => result,
        };
        let mut acc = CommitmentAccumulator::new();
        let mut metrics = JobMetrics {
            total_duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            ..JobMetrics::default()
        };
        metrics
            .extra
            .insert("module_hash".into(), format!("sha256:{}", self.cid));
        let (mut completion, mut error) = if cancelled.load(Ordering::Acquire) {
            (Completion::Cancelled, None)
        } else {
            match result {
                Ok(run) => {
                    metrics
                        .extra
                        .insert("exit_code".into(), run.exit_code.to_string());
                    let mut publication_error = None;
                    for (seq, (kind, output)) in [("stdout", run.stdout), ("stderr", run.stderr)]
                        .into_iter()
                        .enumerate()
                    {
                        let chunk = OutputChunk {
                            kind: kind.into(),
                            data: Bytes::from(output.into_bytes()),
                            seq: seq as u64,
                        };
                        match tx.try_send(JobEvent::Output(chunk.clone())) {
                            Ok(()) => acc.update(&chunk),
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                publication_error = Some((Completion::Cancelled, None));
                                break;
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // This cannot occur with the three-event batch
                                // queue, but never sign partial success if that
                                // structural invariant is changed later.
                                publication_error = Some((
                                    Completion::Error,
                                    Some("WASM result queue capacity exceeded".into()),
                                ));
                                break;
                            }
                        }
                    }
                    if let Some(error) = publication_error {
                        error
                    } else if run.exit_code == 0 {
                        (Completion::Stop, None)
                    } else {
                        (
                            Completion::Error,
                            Some(format!("wasm exit_code={}", run.exit_code)),
                        )
                    }
                }
                Err(error) => classify_execution_error(&error, &mut metrics),
            }
        };
        // If cancellation arrives while publishing output, preserve only the
        // committed prefix and sign a cancellation receipt, not success.
        if tx.is_closed() || producer.is_cancelled() {
            completion = Completion::Cancelled;
            error = None;
            metrics.extra.remove("limit_reason");
        }
        // Execution is joined; release capacity before publishing the terminal
        // result so receipt consumers can immediately submit another job.
        drop(self.permit);
        let (output_commitment, output_chunk_count) = acc.finalize();
        let result = JobResult {
            job_spec_hash: self.manifest_hash,
            output_commitment,
            output_chunk_count,
            completion,
            resumption: None,
            metrics,
        };
        if let Ok(receipt) =
            ReceiptBuilder::new(result.clone(), self.manifest_hash).sign_with(&self.identity)
        {
            producer.deliver_receipt(receipt);
            let _ = tx.try_send(JobEvent::Final { result, error });
        }
    }
}

/// Workload-budget exhaustion is a signed incomplete result, never success
/// or a generic backend error. Distinguish it from invalid requests/modules.
/// Metadata contains only a fixed reason code, not guest trap details.
fn classify_execution_error(
    error: &anyhow::Error,
    metrics: &mut JobMetrics,
) -> (Completion, Option<String>) {
    let limit_reason = match error.downcast_ref::<WasmError>() {
        Some(WasmError::TimeoutError(_)) => "deadline",
        Some(WasmError::LimitExceeded("fuel")) => "fuel",
        Some(WasmError::OutputLimit) => "output",
        Some(WasmError::Cancelled) => return (Completion::Cancelled, None),
        _ => return (Completion::Error, Some("WASM execution failed".into())),
    };
    metrics
        .extra
        .insert("limit_reason".into(), limit_reason.into());
    (Completion::Length, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use phase_manifest::ManifestBuilder;
    use phase_protocol::WasmJobSpec;
    use tempfile::TempDir;

    fn tiny_wasm() -> Vec<u8> {
        // Valid header, but no _start entry point. Runtime must reject it.
        vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]
    }

    fn write_both_wasm() -> Vec<u8> {
        wat::parse_str(
            r#"
            (module
              (import "wasi_snapshot_preview1" "fd_write"
                (func $write (param i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 16) "stdout")
              (data (i32.const 32) "stderr")
              (func (export "_start")
                (i32.store (i32.const 0) (i32.const 16))
                (i32.store (i32.const 4) (i32.const 6))
                (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
                (i32.store (i32.const 0) (i32.const 32))
                (drop (call $write (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))))
        "#,
        )
        .unwrap()
    }

    fn build_job(identity: &NodeIdentity, cid: &BlobId, input: Vec<u8>) -> SignedManifest<JobSpec> {
        build_job_with_caps(
            identity,
            cid.as_str(),
            input,
            Some(5_000),
            Some(64 * 1024 * 1024),
        )
    }

    fn build_job_with_caps(
        identity: &NodeIdentity,
        cid: &str,
        input: Vec<u8>,
        max_duration_ms: Option<u64>,
        max_memory_bytes: Option<u64>,
    ) -> SignedManifest<JobSpec> {
        ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
            module_cid: cid.into(),
            input,
            max_duration_ms,
            max_memory_bytes,
        }))
        .sign_with(identity)
        .unwrap()
    }

    fn stored_module(bytes: &[u8]) -> (TempDir, Arc<ArtifactStore>, BlobId) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(dir.path().to_path_buf()).unwrap());
        let cid = store.add_blob(bytes).unwrap();
        (dir, store, cid)
    }

    // Tests simulate invalid local replacements of immutable store objects.
    // Windows refuses deleting readonly files even in a private tempdir;
    // only clear the attribute for this test fixture, never production blobs.
    fn remove_test_blob(path: &std::path::Path) {
        #[cfg(windows)]
        {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    fn approved_worker(
        node: &NodeIdentity,
        client: &NodeIdentity,
        store: Arc<ArtifactStore>,
        cid: &BlobId,
    ) -> WasmtimeWorker {
        WasmtimeWorker::new(node.clone())
            .with_artifact_store(store)
            .with_security(WorkerSecurityConfig {
                authorized_submitters: vec![hex::encode(client.verifying_key().to_bytes())],
                approved_module_cids: vec![cid.clone()],
                ..WorkerSecurityConfig::default()
            })
    }

    async fn verified_transcript(
        handle: JobHandle,
        mut stream: JobStream,
    ) -> (Vec<OutputChunk>, JobResult) {
        let mut chunks = Vec::new();
        let mut acc = CommitmentAccumulator::new();
        let result = loop {
            match stream.next().await.expect("event before Final") {
                JobEvent::Output(chunk) => {
                    assert_eq!(chunk.seq, chunks.len() as u64);
                    acc.update(&chunk);
                    chunks.push(chunk);
                }
                JobEvent::Final { result, .. } => break result,
                _ => {}
            }
        };
        assert!(stream.next().await.is_none());
        let receipt = handle.finish().await.expect("signed receipt");
        receipt.verify().unwrap();
        assert_eq!(receipt.result, result);
        assert_eq!(receipt.job_id, hex::encode(result.job_spec_hash));
        assert_eq!(
            acc.finalize(),
            (result.output_commitment, result.output_chunk_count)
        );
        (chunks, result)
    }

    #[test]
    fn supported_kinds_and_default_capacity() {
        let worker = WasmtimeWorker::new(NodeIdentity::generate());
        assert_eq!(worker.supported_kinds(), &[JobSpecKind::Wasm]);
        assert_eq!(worker.capacity_hint(), 1);
    }

    #[tokio::test]
    async fn invalid_wasm_yields_signed_error_without_placeholder_output() {
        let id = NodeIdentity::generate();
        let (_dir, store, cid) = stored_module(&tiny_wasm());
        let worker = approved_worker(&id, &id, store, &cid);
        let (handle, stream) = worker.execute(build_job(&id, &cid, vec![])).await.unwrap();
        let (chunks, result) = verified_transcript(handle, stream).await;
        assert_eq!(result.completion, Completion::Error);
        assert!(chunks.is_empty());
    }

    #[tokio::test]
    async fn stdout_stderr_commit_real_bytes_in_order() {
        let id = NodeIdentity::generate();
        let (_dir, store, cid) = stored_module(&write_both_wasm());
        let worker = approved_worker(&id, &id, store, &cid);
        let job = build_job(&id, &cid, vec![]);
        let hash = job.manifest_hash().unwrap();
        let (handle, stream) = worker.execute(job).await.unwrap();
        let (chunks, result) = verified_transcript(handle, stream).await;
        assert_eq!(result.completion, Completion::Stop);
        assert_eq!(result.job_spec_hash, hash);
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            (&*chunks[0].kind, &chunks[0].data[..]),
            ("stdout", &b"stdout"[..])
        );
        assert_eq!(
            (&*chunks[1].kind, &chunks[1].data[..]),
            ("stderr", &b"stderr"[..])
        );
    }

    #[tokio::test]
    async fn manifest_input_is_stdin_not_executable_bytes() {
        let id = NodeIdentity::generate();
        // Compile a deterministic test-only WASI echo module in memory: no
        // dependency on a generated hello.wasm or prebuilt target directory.
        let module = wat::parse_str(
            r#"(module
                (import "wasi_snapshot_preview1" "fd_read"
                    (func $read (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $write (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (func (export "_start")
                    (i32.store (i32.const 0) (i32.const 16))
                    (i32.store (i32.const 4) (i32.const 64))
                    (if (call $read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8))
                        (then unreachable))
                    (i32.store (i32.const 4) (i32.load (i32.const 8)))
                    (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 12))
                        (then unreachable))))"#,
        )
        .unwrap();
        let (_dir, store, cid) = stored_module(&module);
        let worker = approved_worker(&id, &id, store, &cid);
        let (handle, stream) = worker
            .execute(build_job(&id, &cid, b"Hello, World".to_vec()))
            .await
            .unwrap();
        let (chunks, result) = verified_transcript(handle, stream).await;
        assert_eq!(result.completion, Completion::Stop);
        assert_eq!(chunks.len(), 2);
        assert_eq!(&chunks[0].data[..], b"Hello, World");
        assert!(chunks[1].data.is_empty());
    }

    #[tokio::test]
    async fn unauthorized_signer_and_unapproved_module_are_rejected() {
        let node = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let other = NodeIdentity::generate();
        let (_dir, store, cid) = stored_module(&tiny_wasm());
        let worker = approved_worker(&node, &client, store.clone(), &cid);
        assert!(
            matches!(worker.execute(build_job(&other, &cid, vec![])).await,
            Err(WorkerError::BadManifest(message)) if message.contains("submitter not authorized"))
        );
        let other_cid = store.add_blob(&write_both_wasm()).unwrap();
        assert!(
            matches!(worker.execute(build_job(&client, &other_cid, vec![])).await,
            Err(WorkerError::BadManifest(message)) if message.contains("not approved"))
        );
        // The old local-development signer flag does not grant module access.
        let open_worker = WasmtimeWorker::new(node)
            .with_artifact_store(store)
            .with_security(WorkerSecurityConfig {
                allow_unauthenticated: true,
                ..WorkerSecurityConfig::default()
            });
        assert!(
            matches!(open_worker.execute(build_job(&client, &cid, vec![])).await,
            Err(WorkerError::BadManifest(message)) if message.contains("not approved"))
        );
    }

    #[tokio::test]
    async fn inline_invalid_missing_or_tampered_cids_fail_closed() {
        let id = NodeIdentity::generate();
        let (_dir, store, cid) = stored_module(&tiny_wasm());
        let worker = approved_worker(&id, &id, store.clone(), &cid);
        let inline = build_job_with_caps(&id, "inline", tiny_wasm(), None, None);
        assert!(matches!(
            worker.execute(inline).await,
            Err(WorkerError::BadManifest(_))
        ));
        let missing = std::fs::read(store.get_blob_path(&cid).unwrap()).unwrap();
        let path = store.get_blob_path(&cid).unwrap();
        remove_test_blob(&path);
        assert!(matches!(
            worker.execute(build_job(&id, &cid, missing)).await,
            Err(WorkerError::ArtifactUnavailable(_))
        ));
        std::fs::write(path, write_both_wasm()).unwrap();
        assert!(matches!(
            worker.execute(build_job(&id, &cid, vec![])).await,
            Err(WorkerError::ArtifactUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn oversize_module_and_input_are_rejected() {
        let id = NodeIdentity::generate();
        let (_dir, store, cid) = stored_module(&tiny_wasm());
        let worker = approved_worker(&id, &id, store.clone(), &cid);
        assert!(matches!(
            worker
                .execute(build_job(&id, &cid, vec![0; MAX_INPUT_BYTES + 1]))
                .await,
            Err(WorkerError::BadManifest(_))
        ));
        // ArtifactStore intentionally marks verified final files readonly.
        // Simulate a corrupted replacement via an owned test-only path;
        // don't weaken those permissions to construct this regression case.
        let path = store.get_blob_path(&cid).unwrap();
        remove_test_blob(&path);
        std::fs::File::create(path)
            .unwrap()
            .set_len(MAX_WASM_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(
            worker.execute(build_job(&id, &cid, vec![])).await,
            Err(WorkerError::ArtifactUnavailable(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn module_symlink_is_rejected_even_with_matching_bytes() {
        let id = NodeIdentity::generate();
        let (dir, store, cid) = stored_module(&tiny_wasm());
        let worker = approved_worker(&id, &id, store.clone(), &cid);
        let path = store.get_blob_path(&cid).unwrap();
        let other = dir.path().join("outside.bin");
        std::fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(other, path).unwrap();
        assert!(matches!(
            worker.execute(build_job(&id, &cid, vec![])).await,
            Err(WorkerError::ArtifactUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn resource_caps_are_clamped_and_zero_is_refused() {
        let id = NodeIdentity::generate();
        let wasm = wat::parse_str("(module (memory 2) (func (export \"_start\")))").unwrap();
        let (_dir, store, cid) = stored_module(&wasm);
        let worker = WasmtimeWorker::new(id.clone())
            .with_artifact_store(store)
            .with_security(WorkerSecurityConfig {
                authorized_submitters: vec![hex::encode(id.verifying_key().to_bytes())],
                approved_module_cids: vec![cid.clone()],
                max_memory_bytes: 65_536,
                max_duration: Duration::from_secs(5),
                ..WorkerSecurityConfig::default()
            });
        let job = build_job_with_caps(&id, cid.as_str(), vec![], Some(u64::MAX), Some(u64::MAX));
        let (handle, stream) = worker.execute(job).await.unwrap();
        assert_eq!(
            verified_transcript(handle, stream).await.1.completion,
            Completion::Error
        );
        let zero = build_job_with_caps(&id, cid.as_str(), vec![], Some(0), None);
        assert!(matches!(
            worker.execute(zero).await,
            Err(WorkerError::BadManifest(_))
        ));
    }

    #[tokio::test]
    async fn stream_drop_cancels_and_releases_shared_capacity() {
        let id = NodeIdentity::generate();
        // A long-running computational job: ensure the slot is occupied until
        // the cancellation reaches the runtime, even with no stream polling.
        let wasm =
            wat::parse_str("(module (func (export \"_start\") (loop $repeat (br $repeat))))")
                .unwrap();
        let (_dir, store, cid) = stored_module(&wasm);
        let worker = approved_worker(&id, &id, store, &cid);
        let (handle, stream) = worker
            .execute(build_job_with_caps(
                &id,
                cid.as_str(),
                vec![],
                Some(300_000),
                None,
            ))
            .await
            .unwrap();
        assert!(matches!(
            worker.clone().execute(build_job(&id, &cid, vec![])).await,
            Err(WorkerError::Capacity)
        ));
        drop(stream);
        let receipt = tokio::time::timeout(Duration::from_secs(5), handle.finish())
            .await
            .unwrap()
            .unwrap();
        receipt.verify().unwrap();
        assert_eq!(receipt.result.completion, Completion::Cancelled);
        // The receipt is delivered just before task exit releases the slot.
        // Wait for that bounded cleanup, rather than racing it.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if worker.slots.available_permits() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn handle_cancel_produces_signed_terminal_event() {
        let id = NodeIdentity::generate();
        let wasm =
            wat::parse_str("(module (func (export \"_start\") (loop $repeat (br $repeat))))")
                .unwrap();
        let (_dir, store, cid) = stored_module(&wasm);
        let worker = approved_worker(&id, &id, store, &cid);
        let (handle, stream) = worker
            .execute(build_job_with_caps(
                &id,
                cid.as_str(),
                vec![],
                Some(300_000),
                None,
            ))
            .await
            .unwrap();
        handle.cancel();
        let (chunks, result) =
            tokio::time::timeout(Duration::from_secs(5), verified_transcript(handle, stream))
                .await
                .unwrap();
        assert_eq!(result.completion, Completion::Cancelled);
        assert!(chunks.is_empty());
    }

    #[test]
    fn resource_exhaustion_is_length_not_success_or_generic_error() {
        for (error, reason) in [
            (WasmError::LimitExceeded("fuel"), "fuel"),
            (WasmError::TimeoutError(1), "deadline"),
            (WasmError::OutputLimit, "output"),
        ] {
            let mut metrics = JobMetrics::default();
            assert_eq!(
                classify_execution_error(&error.into(), &mut metrics),
                (Completion::Length, None)
            );
            assert_eq!(
                metrics.extra.get("limit_reason").map(String::as_str),
                Some(reason)
            );
        }
        let mut metrics = JobMetrics::default();
        assert_eq!(
            classify_execution_error(&WasmError::Cancelled.into(), &mut metrics),
            (Completion::Cancelled, None)
        );
        assert_eq!(
            classify_execution_error(&WasmError::LimitExceeded("stdin size").into(), &mut metrics)
                .0,
            Completion::Error
        );
        assert!(!metrics.extra.contains_key("limit_reason"));
    }

    #[tokio::test]
    async fn dropping_last_handle_cancels_even_with_undropped_event_stream() {
        let id = NodeIdentity::generate();
        let wasm =
            wat::parse_str("(module (func (export \"_start\") (loop $repeat (br $repeat))))")
                .unwrap();
        let (_dir, store, cid) = stored_module(&wasm);
        let worker = approved_worker(&id, &id, store, &cid);
        let (handle, mut stream) = worker
            .execute(build_job_with_caps(
                &id,
                cid.as_str(),
                vec![],
                Some(300_000),
                None,
            ))
            .await
            .unwrap();
        drop(handle);
        let terminal = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap();
        assert!(
            matches!(terminal, Some(JobEvent::Final{ result, error: None }) if result.completion == Completion::Cancelled && result.output_chunk_count == 0)
        );
        assert!(stream.next().await.is_none());
        assert_eq!(worker.slots.available_permits(), 1);
    }

    #[test]
    fn defaults_deny_every_signer_and_module() {
        let cfg = WorkerSecurityConfig::default();
        assert!(!cfg.allow_unauthenticated);
        assert!(!cfg.is_authorized_submitter(&"ab".repeat(32)));
        assert!(!cfg.is_approved_module(&BlobId::from_content(&tiny_wasm())));
    }
}
