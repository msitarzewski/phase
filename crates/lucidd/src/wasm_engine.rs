// SPDX-License-Identifier: AGPL-3.0-or-later

//! Local-only, explicitly opted-in PLASM numerical compute engine owned by
//! `lucidd`.
//!
//! Security boundaries:
//! - Default disabled: constructed only when the operator explicitly supplies
//!   both a private validated `plasm` config file (`provide_wasm_enabled: true`)
//!   and an existing private pre-populated local [`ArtifactStore`] directory.
//! - Local-only: signs manifests solely with this node's [`NodeIdentity`] and
//!   requires that exact local key to be explicitly listed in the operator's
//!   `authorized_submitters`. No remote dispatch, no network listeners, no
//!   module fetching, no executable uploads, and no runtime permission edits.
//! - Independent CPU pool: uses [`WasmtimeWorker`]'s own bounded CPU permit
//!   pool, completely decoupled from LUCID's GPU `SlotQueue` and text/cluster
//!   workers.
//! - Cancellation on drop: dropping the execution future signals
//!   [`JobHandle::cancel`] immediately; `WasmtimeWorker` retains its CPU permit
//!   until the Wasmtime guest has actually stopped.
//! - Receipt + commitment verification: every output chunk is replayed through
//!   [`CommitmentAccumulator`] and bound to the local worker's verified
//!   [`SignedReceipt<JobResult>`] before any output is exposed.
//! - Privacy hygiene: guest `stdin`, `stdout`, `stderr`, and guest trap details
//!   are never logged or surfaced through `/api/lucid/telemetry`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use futures_util::StreamExt;
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_net::PeerId;
use phase_protocol::{
    Completion, JobEvent, JobHandle, JobResult, JobSpec, SignedReceipt, WasmJobSpec, Worker,
    WorkerError,
};
use plasm::config::Config as PlasmConfig;
use plasm::network::execution::{WasmLimit, WasmOutcome, WasmReceiptVerifier};
use plasm::wasm::runtime::{MAX_INPUT_BYTES, MAX_OUTPUT_BYTES};
use plasm::worker::{WasmtimeWorker, WorkerSecurityConfig};
use serde::{Deserialize, Serialize};

use crate::policy::{PolicyDecision, PolicyEngine};

/// Hard HTTP request body cap for `POST /api/lucid/wasm/execute`: fits a full
/// `MAX_INPUT_BYTES` payload encoded as base64 plus bounded JSON fields.
pub const MAX_WASM_HTTP_BODY_BYTES: usize = MAX_INPUT_BYTES.div_ceil(3) * 4 + 8 * 1024;

/// Narrow local execution request accepted by `POST /api/lucid/wasm/execute`.
/// Unknown fields are rejected fail-closed so callers cannot supply paths,
/// URLs, remote peers, or override flags.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmExecuteRequest {
    /// Exact lowercase 64-hex SHA-256 CID of an operator-preapproved module.
    pub module_cid: String,
    /// Optional UTF-8 stdin passed to the guest (mutually exclusive with
    /// `input_base64`).
    #[serde(default)]
    pub input_utf8: Option<String>,
    /// Optional standard base64 stdin passed to the guest (mutually exclusive
    /// with `input_utf8`).
    #[serde(default)]
    pub input_base64: Option<String>,
    /// Optional per-job wall-clock bound (ms); must be positive and within the
    /// operator's configured ceiling.
    #[serde(default)]
    pub max_duration_ms: Option<u64>,
    /// Optional per-job guest memory bound (bytes); must be positive and within
    /// the operator's configured ceiling.
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
}

/// Read-only status returned by `GET /api/lucid/wasm`. Never exposes host
/// filesystem paths or PeerIds.
#[derive(Debug, Clone, Serialize)]
pub struct WasmStatusResponse {
    pub enabled: bool,
    pub tor_disabled: bool,
    pub execution_mode: &'static str,
    pub approved_module_cids: Vec<String>,
    pub max_concurrent_jobs: usize,
    pub active_jobs: usize,
    pub max_memory_bytes: u64,
    pub max_duration_ms: u64,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
}

impl WasmStatusResponse {
    pub fn disabled(tor_disabled: bool) -> Self {
        Self {
            enabled: false,
            tor_disabled,
            execution_mode: "local_only",
            approved_module_cids: Vec::new(),
            max_concurrent_jobs: 0,
            active_jobs: 0,
            max_memory_bytes: 0,
            max_duration_ms: 0,
            max_input_bytes: 0,
            max_output_bytes: 0,
        }
    }
}

/// Metadata-only anonymous CPU pool telemetry exposed on `/api/lucid/telemetry`.
/// Never records module CIDs, stdin/stdout, paths, or PeerIds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WasmActivitySnapshot {
    pub enabled: bool,
    pub active_jobs: usize,
    pub max_slots: usize,
    pub completed_jobs: u64,
    pub failed_jobs: u64,
}

impl WasmActivitySnapshot {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            active_jobs: 0,
            max_slots: 0,
            completed_jobs: 0,
            failed_jobs: 0,
        }
    }
}

/// Verified execution response returned by `POST /api/lucid/wasm/execute`.
#[derive(Debug, Clone, Serialize)]
pub struct WasmExecuteResponse {
    pub job_id: String,
    pub module_cid: String,
    pub execution: &'static str,
    pub completion: Completion,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_reason: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub receipt_verified: bool,
    pub trust_label: &'static str,
    pub output_commitment: String,
    pub receipt: SignedReceipt<JobResult>,
}

/// Structured, static-message errors safe to return over the loopback control
/// API and safe to log (never echo guest input, output, or host paths).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WasmEngineError {
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("Requested WASM module is not approved by the operator.")]
    ModuleNotApproved,
    #[error("Local WASM compute is paused by operator policy.")]
    Paused,
    #[error("Local WASM CPU slots are busy; try again shortly.")]
    Capacity,
    #[error("Approved WASM module artifact is unavailable or failed verification.")]
    ArtifactUnavailable,
    #[error("WASM execution was cancelled.")]
    Cancelled,
    #[error("WASM receipt or output commitment verification failed.")]
    ReceiptVerificationFailed,
    #[error("Local WASM execution failed.")]
    Internal,
}

/// RAII guard that cancels the in-flight [`WasmtimeWorker`] job if the caller's
/// HTTP future is dropped mid-execution.
struct CancelOnDrop {
    handle: Option<JobHandle>,
}

impl CancelOnDrop {
    fn new(handle: JobHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    fn take(&mut self) -> Option<JobHandle> {
        self.handle.take()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.cancel();
        }
    }
}

/// RAII guard tracking anonymous active/completed/failed counters.
struct ActiveJobCounter<'a> {
    engine: &'a WasmEngine,
    recorded_outcome: bool,
}

impl<'a> ActiveJobCounter<'a> {
    fn start(engine: &'a WasmEngine) -> Self {
        engine.active_jobs.fetch_add(1, Ordering::AcqRel);
        Self {
            engine,
            recorded_outcome: false,
        }
    }

    fn record_success(&mut self) {
        if !self.recorded_outcome {
            self.engine.completed_jobs.fetch_add(1, Ordering::Relaxed);
            self.recorded_outcome = true;
        }
    }

    fn record_failure(&mut self) {
        if !self.recorded_outcome {
            self.engine.failed_jobs.fetch_add(1, Ordering::Relaxed);
            self.recorded_outcome = true;
        }
    }
}

impl Drop for ActiveJobCounter<'_> {
    fn drop(&mut self) {
        if !self.recorded_outcome {
            self.engine.failed_jobs.fetch_add(1, Ordering::Relaxed);
        }
        self.engine.active_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Local-only PLASM numerical compute engine.
pub struct WasmEngine {
    identity: NodeIdentity,
    local_peer_id: PeerId,
    policy: Arc<PolicyEngine>,
    worker: WasmtimeWorker,
    approved_cids_sorted: Vec<String>,
    approved_cids: HashSet<BlobId>,
    max_concurrent_jobs: usize,
    max_memory_bytes: u64,
    max_duration: Duration,
    active_jobs: AtomicUsize,
    completed_jobs: AtomicU64,
    failed_jobs: AtomicU64,
}

impl WasmEngine {
    /// Load operator-selected local PLASM configuration and private artifact
    /// store. Returns `Ok(None)` when `provide_wasm_enabled` is `false`
    /// (default-deny). Fails closed on symlinks, non-private permissions,
    /// malformed config, or missing explicit local identity authorization.
    pub fn from_operator_paths(
        config_path: &Path,
        artifacts_dir: &Path,
        identity: NodeIdentity,
        policy: Arc<PolicyEngine>,
    ) -> Result<Option<Self>> {
        validate_private_regular_file(config_path, "WASM config")?;
        let canonical_artifacts = validate_private_artifact_store(artifacts_dir)?;
        let config = PlasmConfig::load(config_path).context("load local PLASM config")?;
        Self::from_validated_config(config, canonical_artifacts, identity, policy)
    }

    fn from_validated_config(
        config: PlasmConfig,
        canonical_artifacts: PathBuf,
        identity: NodeIdentity,
        policy: Arc<PolicyEngine>,
    ) -> Result<Option<Self>> {
        let Some(security) = config.wasm_worker_security()? else {
            return Ok(None);
        };
        let local_pubkey_bytes = identity.verifying_key().to_bytes();
        let local_pubkey_hex = hex::encode(local_pubkey_bytes);
        let local_peer_id = crate::registry::peer_id_from_ed25519_pubkey(&local_pubkey_bytes)
            .context("derive local libp2p PeerId from node identity")?;
        ensure!(
            security
                .authorized_submitters
                .iter()
                .any(|key| key.eq_ignore_ascii_case(&local_pubkey_hex)),
            "local node public key must be explicitly listed in WASM config authorized_submitters"
        );

        let store = Arc::new(
            ArtifactStore::new(canonical_artifacts).context("open operator WASM artifact store")?,
        );
        let available_cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let max_concurrent_jobs = config.max_concurrent_jobs.clamp(1, available_cpus);
        let max_memory_bytes = security.max_memory_bytes;
        let max_duration = security.max_duration;

        let mut approved_cids_sorted: Vec<String> = security
            .approved_module_cids
            .iter()
            .map(ToString::to_string)
            .collect();
        approved_cids_sorted.sort();
        let approved_cids: HashSet<BlobId> =
            security.approved_module_cids.iter().cloned().collect();

        // Scope the embedded local worker strictly to this node's own signing
        // identity and operator-approved CIDs; never honor unauthenticated mode.
        let local_security = WorkerSecurityConfig {
            authorized_submitters: vec![local_pubkey_hex.clone()],
            allow_unauthenticated: false,
            approved_module_cids: security.approved_module_cids,
            max_memory_bytes,
            max_duration,
        };
        let worker = WasmtimeWorker::new(identity.clone())
            .with_capacity_hint(max_concurrent_jobs)
            .with_artifact_store(store)
            .with_security(local_security);

        Ok(Some(Self {
            identity,
            local_peer_id,
            policy,
            worker,
            approved_cids_sorted,
            approved_cids,
            max_concurrent_jobs,
            max_memory_bytes,
            max_duration,
            active_jobs: AtomicUsize::new(0),
            completed_jobs: AtomicU64::new(0),
            failed_jobs: AtomicU64::new(0),
        }))
    }

    /// Read-only status summary for `GET /api/lucid/wasm`.
    pub fn status(&self) -> WasmStatusResponse {
        WasmStatusResponse {
            enabled: true,
            tor_disabled: false,
            execution_mode: "local_only",
            approved_module_cids: self.approved_cids_sorted.clone(),
            max_concurrent_jobs: self.max_concurrent_jobs,
            active_jobs: self.active_jobs.load(Ordering::Acquire),
            max_memory_bytes: self.max_memory_bytes,
            max_duration_ms: self.max_duration.as_millis().min(u128::from(u64::MAX)) as u64,
            max_input_bytes: MAX_INPUT_BYTES,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }

    /// Metadata-only anonymous CPU pool activity for `/api/lucid/telemetry`.
    pub fn activity(&self) -> WasmActivitySnapshot {
        WasmActivitySnapshot {
            enabled: true,
            active_jobs: self.active_jobs.load(Ordering::Acquire),
            max_slots: self.max_concurrent_jobs,
            completed_jobs: self.completed_jobs.load(Ordering::Relaxed),
            failed_jobs: self.failed_jobs.load(Ordering::Relaxed),
        }
    }

    /// Execute one preapproved local WASM module on the independent CPU pool,
    /// cancelling the guest if this future is dropped, and verifying the signed
    /// receipt and exact chunk commitment before returning.
    pub async fn execute(
        &self,
        request: WasmExecuteRequest,
    ) -> std::result::Result<WasmExecuteResponse, WasmEngineError> {
        if !matches!(self.policy.should_serve_self("wasm"), PolicyDecision::Allow) {
            return Err(WasmEngineError::Paused);
        }

        let cid = BlobId::from_hex(&request.module_cid).ok_or(WasmEngineError::BadRequest(
            "module_cid must be lowercase 64-character SHA-256 hex.",
        ))?;
        if !self.approved_cids.contains(&cid) {
            return Err(WasmEngineError::ModuleNotApproved);
        }

        let input = decode_bounded_input(request.input_utf8, request.input_base64)?;
        let (max_duration_ms, max_memory_bytes) =
            self.validate_budgets(request.max_duration_ms, request.max_memory_bytes)?;

        let job = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
            module_cid: cid.to_string(),
            input,
            max_duration_ms: Some(max_duration_ms),
            max_memory_bytes: Some(max_memory_bytes),
        }))
        .sign_with(&self.identity)
        .map_err(|_| WasmEngineError::Internal)?;
        let manifest_hash = job.manifest_hash().map_err(|_| WasmEngineError::Internal)?;

        let (handle, mut stream) = self.worker.execute(job).await.map_err(map_worker_error)?;
        if handle.job_id().0 != manifest_hash {
            handle.cancel();
            return Err(WasmEngineError::ReceiptVerificationFailed);
        }

        let mut cancel_guard = CancelOnDrop::new(handle);
        let mut active_guard = ActiveJobCounter::start(self);

        // Batch WASM emits at most two output chunks (stdout, stderr) plus one
        // terminal Final event; cap collection at 3 events before verification.
        let mut events = Vec::with_capacity(3);
        let mut saw_final = false;
        while let Some(event) = stream.next().await {
            if saw_final || events.len() >= 3 {
                return Err(WasmEngineError::ReceiptVerificationFailed);
            }
            match &event {
                JobEvent::Output(chunk) if chunk.data.len() > MAX_OUTPUT_BYTES => {
                    return Err(WasmEngineError::ReceiptVerificationFailed);
                }
                JobEvent::Final { .. } => saw_final = true,
                _ => {}
            }
            events.push(event);
        }
        if !saw_final {
            return Err(WasmEngineError::ReceiptVerificationFailed);
        }

        let handle = cancel_guard
            .take()
            .ok_or(WasmEngineError::ReceiptVerificationFailed)?;
        let receipt = handle
            .finish()
            .await
            .map_err(|_| WasmEngineError::ReceiptVerificationFailed)?;

        let verified = WasmReceiptVerifier::default()
            .verify_receipt(&self.local_peer_id, manifest_hash, &events, receipt)
            .map_err(|_| WasmEngineError::ReceiptVerificationFailed)?;

        let (stdout, stderr, exit_code, limit_reason) = match verified.outcome() {
            WasmOutcome::Succeeded => {
                let stdout_bytes = verified
                    .stdout()
                    .ok_or(WasmEngineError::ReceiptVerificationFailed)?;
                let stderr_bytes = verified
                    .stderr()
                    .ok_or(WasmEngineError::ReceiptVerificationFailed)?;
                let stdout = std::str::from_utf8(stdout_bytes)
                    .map_err(|_| WasmEngineError::ReceiptVerificationFailed)?
                    .to_string();
                let stderr = std::str::from_utf8(stderr_bytes)
                    .map_err(|_| WasmEngineError::ReceiptVerificationFailed)?
                    .to_string();
                active_guard.record_success();
                (stdout, stderr, Some(0), None)
            }
            WasmOutcome::Failed { exit_code } => {
                active_guard.record_failure();
                (String::new(), String::new(), exit_code, None)
            }
            WasmOutcome::LimitReached(limit) => {
                active_guard.record_failure();
                let reason = match limit {
                    WasmLimit::Deadline => "deadline",
                    WasmLimit::Fuel => "fuel",
                    WasmLimit::Output => "output",
                    _ => return Err(WasmEngineError::ReceiptVerificationFailed),
                };
                (String::new(), String::new(), None, Some(reason.to_string()))
            }
            WasmOutcome::Cancelled => {
                active_guard.record_failure();
                return Err(WasmEngineError::Cancelled);
            }
            _ => {
                active_guard.record_failure();
                return Err(WasmEngineError::ReceiptVerificationFailed);
            }
        };

        let receipt = verified.into_receipt();
        let completion = receipt.result.completion.clone();
        let duration_ms = receipt.result.metrics.total_duration_ms;
        let output_commitment = hex::encode(receipt.result.output_commitment);

        Ok(WasmExecuteResponse {
            job_id: hex::encode(manifest_hash),
            module_cid: cid.to_string(),
            execution: "local",
            completion,
            exit_code,
            limit_reason,
            stdout,
            stderr,
            duration_ms,
            receipt_verified: true,
            trust_label: "local",
            output_commitment,
            receipt,
        })
    }

    fn validate_budgets(
        &self,
        requested_duration_ms: Option<u64>,
        requested_memory_bytes: Option<u64>,
    ) -> std::result::Result<(u64, u64), WasmEngineError> {
        let ceiling_ms = self.max_duration.as_millis().min(u128::from(u64::MAX)) as u64;
        let max_duration_ms = match requested_duration_ms {
            None => ceiling_ms,
            Some(ms) if ms > 0 && ms <= ceiling_ms => ms,
            Some(_) => {
                return Err(WasmEngineError::BadRequest(
                    "max_duration_ms must be positive and within operator policy.",
                ));
            }
        };
        let max_memory_bytes = match requested_memory_bytes {
            None => self.max_memory_bytes,
            Some(bytes) if bytes > 0 && bytes <= self.max_memory_bytes => bytes,
            Some(_) => {
                return Err(WasmEngineError::BadRequest(
                    "max_memory_bytes must be positive and within operator policy.",
                ));
            }
        };
        Ok((max_duration_ms, max_memory_bytes))
    }
}

fn decode_bounded_input(
    input_utf8: Option<String>,
    input_base64: Option<String>,
) -> std::result::Result<Vec<u8>, WasmEngineError> {
    match (input_utf8, input_base64) {
        (Some(_), Some(_)) => Err(WasmEngineError::BadRequest(
            "Provide at most one of input_utf8 or input_base64.",
        )),
        (None, None) => Ok(Vec::new()),
        (Some(text), None) => {
            if text.len() > MAX_INPUT_BYTES {
                return Err(WasmEngineError::BadRequest(
                    "WASM input exceeds size limit.",
                ));
            }
            Ok(text.into_bytes())
        }
        (None, Some(encoded)) => {
            let max_encoded = MAX_INPUT_BYTES.div_ceil(3) * 4;
            if encoded.len() > max_encoded {
                return Err(WasmEngineError::BadRequest(
                    "WASM input exceeds size limit.",
                ));
            }
            let decoded = BASE64_STANDARD
                .decode(encoded.as_bytes())
                .map_err(|_| WasmEngineError::BadRequest("input_base64 is not valid base64."))?;
            if decoded.len() > MAX_INPUT_BYTES {
                return Err(WasmEngineError::BadRequest(
                    "WASM input exceeds size limit.",
                ));
            }
            Ok(decoded)
        }
    }
}

fn map_worker_error(err: WorkerError) -> WasmEngineError {
    match err {
        WorkerError::Capacity => WasmEngineError::Capacity,
        WorkerError::ArtifactUnavailable(_) => WasmEngineError::ArtifactUnavailable,
        WorkerError::BadManifest(ref msg) if msg.contains("not approved") => {
            WasmEngineError::ModuleNotApproved
        }
        WorkerError::BadManifest(_) => WasmEngineError::BadRequest("Invalid WASM job request."),
        WorkerError::Unsupported { .. }
        | WorkerError::DeadlineExceeded
        | WorkerError::Dropped
        | WorkerError::Other(_) => WasmEngineError::Internal,
    }
}

fn validate_private_regular_file(path: &Path, label: &str) -> Result<()> {
    ensure!(path.is_absolute(), "{label} path must be absolute");
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("inspect {label} file"))?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_file(),
        "{label} must be a regular non-symlink file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        ensure!(
            mode & 0o077 == 0,
            "{label} must have private permissions (0600); refusing group/world-accessible file"
        );
    }
    Ok(())
}

fn validate_private_artifact_store(dir: &Path) -> Result<PathBuf> {
    ensure!(
        dir.is_absolute(),
        "WASM artifact store path must be absolute"
    );
    let meta = std::fs::symlink_metadata(dir).context("inspect WASM artifact store directory")?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_dir(),
        "WASM artifact store must be an existing non-symlink directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        ensure!(
            mode & 0o077 == 0,
            "WASM artifact store must have private permissions (0700); refusing group/world-accessible directory"
        );
    }
    let canonical = dir
        .canonicalize()
        .context("canonicalize WASM artifact store directory")?;
    // Refuse symlinked internal buckets before handing the directory to ArtifactStore.
    for sub in [
        canonical.join("blobs"),
        canonical.join("blobs").join(".staging"),
    ] {
        match std::fs::symlink_metadata(&sub) {
            Ok(sub_meta) => {
                if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
                    bail!("WASM artifact store contains a non-directory or symlink");
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(canonical)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use plasm::config::ExecutionLimits;
    use tempfile::TempDir;

    /// Benign deterministic numerical WASI module: reads two decimal integers
    /// separated by whitespace from stdin (`a b`) and writes `a + b` as decimal
    /// to stdout. Uses zero host filesystem/network/env capabilities.
    pub(crate) fn sum_two_ints_wasm() -> Vec<u8> {
        wat::parse_str(
            r#"(module
                (import "wasi_snapshot_preview1" "fd_read"
                    (func $fd_read (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $fd_write (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                ;; iov at 0..8, nread/nwritten at 8..12, input buf at 64..192, output buf at 256..320
                (func $parse_int (param $pos i32) (param $end i32) (result i32 i32)
                    (local $val i32)
                    (local $c i32)
                    ;; skip spaces/newlines
                    (block $done_ws
                        (loop $ws
                            (br_if $done_ws (i32.ge_u (local.get $pos) (local.get $end)))
                            (local.set $c (i32.load8_u (local.get $pos)))
                            (br_if $done_ws
                                (i32.and
                                    (i32.ge_u (local.get $c) (i32.const 48))
                                    (i32.le_u (local.get $c) (i32.const 57))))
                            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
                            (br $ws)))
                    ;; parse ASCII digits
                    (block $done_num
                        (loop $num
                            (br_if $done_num (i32.ge_u (local.get $pos) (local.get $end)))
                            (local.set $c (i32.load8_u (local.get $pos)))
                            (br_if $done_num
                                (i32.or
                                    (i32.lt_u (local.get $c) (i32.const 48))
                                    (i32.gt_u (local.get $c) (i32.const 57))))
                            (local.set $val
                                (i32.add
                                    (i32.mul (local.get $val) (i32.const 10))
                                    (i32.sub (local.get $c) (i32.const 48))))
                            (local.set $pos (i32.add (local.get $pos) (i32.const 1)))
                            (br $num)))
                    (local.get $val)
                    (local.get $pos))
                (func (export "_start")
                    (local $nread i32)
                    (local $end i32)
                    (local $a i32)
                    (local $b i32)
                    (local $pos i32)
                    (local $sum i32)
                    (local $out i32)
                    (i32.store (i32.const 0) (i32.const 64))
                    (i32.store (i32.const 4) (i32.const 128))
                    (if (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8))
                        (then unreachable))
                    (local.set $nread (i32.load (i32.const 8)))
                    (local.set $end (i32.add (i32.const 64) (local.get $nread)))
                    (call $parse_int (i32.const 64) (local.get $end))
                    (local.set $pos)
                    (local.set $a)
                    (call $parse_int (local.get $pos) (local.get $end))
                    (drop)
                    (local.set $b)
                    (local.set $sum (i32.add (local.get $a) (local.get $b)))
                    ;; write digits backwards ending at offset 300
                    (local.set $out (i32.const 300))
                    (if (i32.eqz (local.get $sum))
                        (then
                            (local.set $out (i32.sub (local.get $out) (i32.const 1)))
                            (i32.store8 (local.get $out) (i32.const 48)))
                        (else
                            (block $done_fmt
                                (loop $fmt
                                    (br_if $done_fmt (i32.eqz (local.get $sum)))
                                    (local.set $out (i32.sub (local.get $out) (i32.const 1)))
                                    (i32.store8
                                        (local.get $out)
                                        (i32.add (i32.rem_u (local.get $sum) (i32.const 10)) (i32.const 48)))
                                    (local.set $sum (i32.div_u (local.get $sum) (i32.const 10)))
                                    (br $fmt)))))
                    (i32.store (i32.const 0) (local.get $out))
                    (i32.store (i32.const 4) (i32.sub (i32.const 300) (local.get $out)))
                    (if (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8))
                        (then unreachable))))"#,
        )
        .expect("benign sum_two_ints WAT compiles")
    }

    fn spin_loop_wasm() -> Vec<u8> {
        wat::parse_str(r#"(module (func (export "_start") (loop $l (br $l))))"#)
            .expect("spin WAT compiles")
    }

    fn write_private_config(dir: &Path, config: &PlasmConfig) -> PathBuf {
        let path = dir.join("plasm-config.json");
        config.save(&path).expect("save config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
        path
    }

    async fn setup_engine(
        modules: &[&[u8]],
        max_concurrent_jobs: usize,
        provide_wasm_enabled: bool,
    ) -> (TempDir, NodeIdentity, Vec<BlobId>, Option<WasmEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let artifacts_dir = dir.path().join("artifacts");
        crate::node_config::ensure_private_dir(&artifacts_dir).expect("private artifact dir");
        let store = ArtifactStore::new(artifacts_dir.clone()).expect("artifact store");
        let mut cids = Vec::new();
        for bytes in modules {
            cids.push(store.add_blob(bytes).expect("add blob"));
        }
        let identity = NodeIdentity::generate();
        let pubkey = hex::encode(identity.verifying_key().to_bytes());
        let config = PlasmConfig {
            provide_wasm_enabled,
            authorized_submitters: if provide_wasm_enabled {
                vec![pubkey]
            } else {
                vec![]
            },
            approved_module_cids: if provide_wasm_enabled {
                cids.iter().map(ToString::to_string).collect()
            } else {
                vec![]
            },
            max_concurrent_jobs,
            limits: ExecutionLimits {
                max_memory_bytes: 32 * 1024 * 1024,
                max_cpu_cores: 1,
                max_timeout_seconds: 30,
            },
            ..PlasmConfig::default()
        };
        let config_path = write_private_config(dir.path(), &config);
        let policy = Arc::new(
            PolicyEngine::load_or_default(Some(dir.path().join("policy.toml")))
                .await
                .expect("policy"),
        );
        let engine =
            WasmEngine::from_operator_paths(&config_path, &artifacts_dir, identity.clone(), policy)
                .expect("load engine");
        (dir, identity, cids, engine)
    }

    #[tokio::test]
    async fn disabled_config_returns_none_by_default() {
        let wasm = sum_two_ints_wasm();
        let (_dir, _id, _cids, engine) = setup_engine(&[&wasm], 1, false).await;
        assert!(engine.is_none());
    }

    #[tokio::test]
    async fn rejects_config_without_explicit_local_identity_grant() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts_dir = dir.path().join("artifacts");
        crate::node_config::ensure_private_dir(&artifacts_dir).unwrap();
        let store = ArtifactStore::new(artifacts_dir.clone()).unwrap();
        let cid = store.add_blob(&sum_two_ints_wasm()).unwrap();
        let other = NodeIdentity::generate();
        let local = NodeIdentity::generate();
        let config = PlasmConfig {
            provide_wasm_enabled: true,
            authorized_submitters: vec![hex::encode(other.verifying_key().to_bytes())],
            approved_module_cids: vec![cid.to_string()],
            max_concurrent_jobs: 1,
            ..PlasmConfig::default()
        };
        let config_path = write_private_config(dir.path(), &config);
        let policy = Arc::new(
            PolicyEngine::load_or_default(Some(dir.path().join("policy.toml")))
                .await
                .unwrap(),
        );
        let err = match WasmEngine::from_operator_paths(&config_path, &artifacts_dir, local, policy)
        {
            Ok(_) => panic!("missing local key grant must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("authorized_submitters"));
    }

    #[tokio::test]
    async fn executes_approved_numerical_fixture_and_verifies_receipt() {
        let wasm = sum_two_ints_wasm();
        let (_dir, _id, cids, engine) = setup_engine(&[&wasm], 1, true).await;
        let engine = engine.expect("engine enabled");
        let resp = engine
            .execute(WasmExecuteRequest {
                module_cid: cids[0].to_string(),
                input_utf8: Some("19 23\n".to_string()),
                input_base64: None,
                max_duration_ms: Some(5_000),
                max_memory_bytes: Some(16 * 1024 * 1024),
            })
            .await
            .expect("numerical wasm executes");
        assert_eq!(resp.completion, Completion::Stop);
        assert_eq!(resp.exit_code, Some(0));
        assert_eq!(resp.stdout, "42");
        assert_eq!(resp.stderr, "");
        assert!(resp.receipt_verified);
        assert_eq!(resp.trust_label, "local");
        resp.receipt.verify().expect("returned receipt verifies");
        assert_eq!(engine.activity().completed_jobs, 1);
        assert_eq!(engine.activity().active_jobs, 0);
    }

    #[tokio::test]
    async fn refuses_unapproved_cid_and_out_of_policy_budgets() {
        let wasm = sum_two_ints_wasm();
        let (_dir, _id, cids, engine) = setup_engine(&[&wasm], 1, true).await;
        let engine = engine.expect("engine enabled");

        let unapproved = BlobId::from_content(b"other module").to_string();
        assert_eq!(
            engine
                .execute(WasmExecuteRequest {
                    module_cid: unapproved,
                    input_utf8: None,
                    input_base64: None,
                    max_duration_ms: None,
                    max_memory_bytes: None,
                })
                .await
                .unwrap_err(),
            WasmEngineError::ModuleNotApproved
        );

        assert!(matches!(
            engine
                .execute(WasmExecuteRequest {
                    module_cid: cids[0].to_string(),
                    input_utf8: None,
                    input_base64: None,
                    max_duration_ms: Some(0),
                    max_memory_bytes: None,
                })
                .await
                .unwrap_err(),
            WasmEngineError::BadRequest(_)
        ));
        assert!(matches!(
            engine
                .execute(WasmExecuteRequest {
                    module_cid: cids[0].to_string(),
                    input_utf8: None,
                    input_base64: None,
                    max_duration_ms: Some(60_000),
                    max_memory_bytes: None,
                })
                .await
                .unwrap_err(),
            WasmEngineError::BadRequest(_)
        ));
    }

    #[tokio::test]
    async fn dropping_execute_future_cancels_guest_and_frees_slot() {
        let spin = spin_loop_wasm();
        let sum = sum_two_ints_wasm();
        let (_dir, _id, cids, engine) = setup_engine(&[&spin, &sum], 1, true).await;
        let engine = Arc::new(engine.expect("engine enabled"));

        let running = {
            let engine = Arc::clone(&engine);
            let cid = cids[0].to_string();
            tokio::spawn(async move {
                engine
                    .execute(WasmExecuteRequest {
                        module_cid: cid,
                        input_utf8: None,
                        input_base64: None,
                        max_duration_ms: Some(25_000),
                        max_memory_bytes: None,
                    })
                    .await
            })
        };

        // Wait until the spin job occupies the single CPU slot.
        tokio::time::timeout(Duration::from_secs(3), async {
            while engine.activity().active_jobs == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("spin job started");

        // Second concurrent job must see Capacity while slot is occupied.
        assert_eq!(
            engine
                .execute(WasmExecuteRequest {
                    module_cid: cids[1].to_string(),
                    input_utf8: Some("1 2".into()),
                    input_base64: None,
                    max_duration_ms: Some(2_000),
                    max_memory_bytes: None,
                })
                .await
                .unwrap_err(),
            WasmEngineError::Capacity
        );

        // Abort (drop) the caller future; WasmtimeWorker must cancel and free its slot.
        running.abort();
        let _ = running.await;

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match engine
                    .execute(WasmExecuteRequest {
                        module_cid: cids[1].to_string(),
                        input_utf8: Some("20 22".into()),
                        input_base64: None,
                        max_duration_ms: Some(2_000),
                        max_memory_bytes: None,
                    })
                    .await
                {
                    Ok(resp) => {
                        assert_eq!(resp.stdout, "42");
                        break;
                    }
                    Err(WasmEngineError::Capacity) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(other) => panic!("unexpected error after cancel: {other:?}"),
                }
            }
        })
        .await
        .expect("slot released promptly after drop cancellation");
    }

    #[tokio::test]
    async fn budget_exhaustion_returns_verified_length_receipt_not_success() {
        let spin = spin_loop_wasm();
        let (_dir, _id, cids, engine) = setup_engine(&[&spin], 1, true).await;
        let engine = engine.expect("engine enabled");

        let resp = engine
            .execute(WasmExecuteRequest {
                module_cid: cids[0].to_string(),
                input_utf8: None,
                input_base64: None,
                max_duration_ms: Some(150),
                max_memory_bytes: Some(16 * 1024 * 1024),
            })
            .await
            .expect("limit exhaustion produces signed Length receipt");
        assert_eq!(resp.completion, Completion::Length);
        assert!(matches!(
            resp.limit_reason.as_deref(),
            Some("deadline" | "fuel")
        ));
        assert_eq!(resp.exit_code, None);
        assert!(resp.stdout.is_empty());
        assert!(resp.stderr.is_empty());
        assert!(resp.receipt_verified);
        resp.receipt.verify().expect("length receipt verifies");
        assert_eq!(engine.activity().completed_jobs, 0);
        assert_eq!(engine.activity().failed_jobs, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_world_readable_or_symlinked_artifact_store() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir(&artifacts).unwrap();
        std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config_path = write_private_config(dir.path(), &PlasmConfig::default());
        let policy = Arc::new(
            PolicyEngine::load_or_default(Some(dir.path().join("policy.toml")))
                .await
                .unwrap(),
        );
        let err = match WasmEngine::from_operator_paths(
            &config_path,
            &artifacts,
            NodeIdentity::generate(),
            policy.clone(),
        ) {
            Ok(_) => panic!("0755 artifact store must fail closed"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("0700"));

        let real_private = dir.path().join("real-private");
        crate::node_config::ensure_private_dir(&real_private).unwrap();
        let link = dir.path().join("link-artifacts");
        std::os::unix::fs::symlink(&real_private, &link).unwrap();
        let err = match WasmEngine::from_operator_paths(
            &config_path,
            &link,
            NodeIdentity::generate(),
            policy,
        ) {
            Ok(_) => panic!("symlinked artifact store must fail closed"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("non-symlink"));
    }
}
