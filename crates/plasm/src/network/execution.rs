//! Execution-side network glue.
//!
//! - [`ExecutionHandler`] is the legacy inline-module path behind the local
//!   `plasmd execute-job` command. It has no module approval gate and must
//!   stay off the network.
//! - [`LiveJobAdmission`] is the pure, default-deny admission check for the
//!   future approved-module live-job path. It decides whether one encoded
//!   signed manifest delivered by one authenticated peer may be handed to
//!   [`crate::worker::WasmtimeWorker`]. It performs no I/O, never fetches or
//!   executes a module and never accepts inline module bytes.

use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use phase_artifact_server::BlobId;
use phase_net::{
    libp2p_identity, PeerId, JOB_RELAY_STREAM_MAX_OPEN_BYTES, JOB_RELAY_STREAM_MAX_REASON_BYTES,
    JOB_RELAY_STREAM_MAX_RECEIPT_BYTES,
};
use phase_protocol::{
    CommitmentAccumulator, Completion, JobEvent, JobSpec, OutputChunk, SignedManifest,
    SignedReceipt, WasmJobSpec,
};
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::wasm::receipt::Receipt;
use crate::wasm::runtime::{Wasm3Runtime, WasmRuntime, MAX_INPUT_BYTES, MAX_OUTPUT_BYTES};
use crate::worker::WorkerSecurityConfig;
// JobRequest / JobResult moved to phase-net::protocol in M2; the network
// shim re-exports them so the rest of the daemon doesn't notice.
use super::protocol::{JobRequest, JobResult};

/// Job execution handler
pub struct ExecutionHandler {
    /// Node's signing key for receipts
    signing_key: SigningKey,
}

impl ExecutionHandler {
    /// Create a new execution handler
    pub fn new(signing_key: SigningKey) -> Self {
        Self { signing_key }
    }

    /// Execute a job request and return the result
    pub async fn execute_job(&self, request: JobRequest) -> Result<JobResult> {
        info!(
            "Executing job: {} (hash: {})",
            request.job_id, request.module_hash
        );

        // Validate request
        request
            .validate()
            .map_err(|e| anyhow::anyhow!("Job request validation failed: {}", e))?;

        // Verify module hash
        let computed_hash = self.compute_module_hash(&request.wasm_bytes);
        if computed_hash != request.module_hash {
            warn!(
                "Module hash mismatch: expected {}, got {}",
                request.module_hash, computed_hash
            );
            return Err(anyhow::anyhow!(
                "Module hash mismatch: expected {}, got {}",
                request.module_hash,
                computed_hash
            ));
        }

        debug!("Module hash verified: {}", computed_hash);

        // Execute WASM in sandbox
        let runtime =
            Wasm3Runtime::new().with_memory_limit(request.requirements.memory_mb * 1024 * 1024);

        let args_refs: Vec<&str> = request.args.iter().map(|s| s.as_str()).collect();

        let timeout = Duration::from_secs(request.requirements.timeout_seconds);
        let exec_result = runtime
            .execute_with_timeout(&request.wasm_bytes, &args_refs, timeout)
            .await
            .context("WASM execution failed")?;

        info!(
            "Job {} complete: exit_code={}, time={}ms",
            request.job_id, exec_result.exit_code, exec_result.wall_time_ms
        );

        // Create and sign receipt
        let mut receipt = Receipt::new(
            exec_result.module_hash.clone(),
            exec_result.exit_code,
            exec_result.wall_time_ms,
        );

        receipt
            .sign(&self.signing_key)
            .map_err(|e| anyhow::anyhow!("Failed to sign receipt: {}", e))?;

        let receipt_json = receipt
            .to_json()
            .map_err(|e| anyhow::anyhow!("Failed to serialize receipt: {}", e))?;

        debug!("Receipt signed with pubkey: {}", receipt.node_pubkey);

        // Return result
        Ok(JobResult {
            job_id: request.job_id,
            stdout: exec_result.stdout,
            stderr: exec_result.stderr,
            exit_code: exec_result.exit_code,
            receipt_json,
        })
    }

    /// Compute SHA-256 hash of WASM module
    fn compute_module_hash(&self, wasm_bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(wasm_bytes);
        format!("sha256:{}", hex::encode(hasher.finalize()))
    }

    /// Get the node's public key (hex-encoded)
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().to_bytes())
    }
}

// ---------------------------------------------------------------------------
// Approved-module live-job admission
// ---------------------------------------------------------------------------

/// Why a live WASM job was refused. Every message is static: refusals never
/// echo peer-supplied bytes, keys or CIDs, so they are safe to log and fit a
/// bounded relay refusal reason. Submitter authorization and peer binding
/// share one refusal so a peer cannot probe which keys are authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LiveJobRefusal {
    #[error("live WASM admission is not configured")]
    NotConfigured,
    #[error("encoded manifest size out of bounds")]
    EncodedSize,
    #[error("manifest could not be decoded")]
    Malformed,
    #[error("job kind not supported on the live WASM path")]
    UnsupportedKind,
    #[error("WASM input exceeds limit")]
    InputTooLarge,
    #[error("module_cid must be lowercase SHA-256 hex")]
    InvalidModuleCid,
    #[error("WASM resource limits must be explicit and within policy")]
    ResourceLimits,
    /// Signature, schema, expiry, clock skew or remote validity window.
    #[error("manifest failed remote verification")]
    BadManifest,
    #[error("manifest hash does not match the expected job id")]
    ManifestHashMismatch,
    #[error("submitter not authorized or signer does not match delivering peer")]
    Unauthorized,
    #[error("WASM module not approved")]
    ModuleNotApproved,
}

/// Default-deny admission policy for live WASM jobs from remote peers.
///
/// A job is admitted only when all of the following hold:
/// - the encoded manifest is non-empty and within the encoded-size bound;
/// - it decodes as a `SignedManifest<JobSpec>` carrying `JobSpec::Wasm`
///   (there is no inline-module form: legacy `JobRequest` bytes are refused);
/// - its input is within the input bound, its `module_cid` is canonical
///   SHA-256 hex, and it states both a non-zero duration and memory budget
///   no larger than this policy's ceilings;
/// - it passes `SignedManifest::verify_for_remote_execution` (signature,
///   schema, mandatory bounded expiry, clock skew);
/// - its `manifest_hash()` equals the hash the transport bound to the stream;
/// - its signer is explicitly listed in `authorized_submitters` AND is the
///   Ed25519 key behind the authenticated delivering `PeerId`;
/// - its module CID is explicitly listed in `approved_module_cids`.
///
/// `allow_unauthenticated` is ignored: this path has no escape hatch. The
/// check is pure; replay prevention (admitting a manifest hash once), slot
/// admission and loading the module through the worker's local-store rehash
/// remain the caller's job.
#[derive(Debug, Clone)]
pub struct LiveJobAdmission {
    security: WorkerSecurityConfig,
    max_encoded_bytes: usize,
    max_input_bytes: usize,
}

impl Default for LiveJobAdmission {
    fn default() -> Self {
        Self::new(WorkerSecurityConfig::default())
    }
}

impl LiveJobAdmission {
    /// Build the policy from the operator's worker security configuration.
    /// Duration and memory ceilings are additionally capped at the worker's
    /// default ceilings; size bounds start at the transport and runtime caps.
    pub fn new(mut security: WorkerSecurityConfig) -> Self {
        let hard = WorkerSecurityConfig::default();
        security.max_duration = security.max_duration.min(hard.max_duration);
        security.max_memory_bytes = security.max_memory_bytes.min(hard.max_memory_bytes);
        Self {
            security,
            max_encoded_bytes: JOB_RELAY_STREAM_MAX_OPEN_BYTES,
            max_input_bytes: MAX_INPUT_BYTES,
        }
    }

    /// Lower the encoded-manifest bound. It can never exceed the live relay
    /// open-frame limit.
    pub fn with_max_encoded_bytes(mut self, bytes: usize) -> Self {
        self.max_encoded_bytes = bytes.min(JOB_RELAY_STREAM_MAX_OPEN_BYTES);
        self
    }

    /// Lower the guest-input bound. It can never exceed the runtime limit.
    pub fn with_max_input_bytes(mut self, bytes: usize) -> Self {
        self.max_input_bytes = bytes.min(MAX_INPUT_BYTES);
        self
    }

    /// Decide whether `encoded_manifest`, delivered by the transport-
    /// authenticated `delivering_peer` on a stream bound to
    /// `expected_manifest_hash`, may be dispatched. Cheap structural bounds
    /// run before signature verification; module approval runs last so an
    /// unauthorized peer cannot probe the approved set.
    pub fn admit(
        &self,
        delivering_peer: &PeerId,
        expected_manifest_hash: [u8; 32],
        encoded_manifest: &[u8],
    ) -> Result<AdmittedLiveJob, LiveJobRefusal> {
        if self.security.authorized_submitters.is_empty()
            || self.security.approved_module_cids.is_empty()
        {
            return Err(LiveJobRefusal::NotConfigured);
        }
        if encoded_manifest.is_empty() || encoded_manifest.len() > self.max_encoded_bytes {
            return Err(LiveJobRefusal::EncodedSize);
        }
        let manifest: SignedManifest<JobSpec> =
            serde_json::from_slice(encoded_manifest).map_err(|_| LiveJobRefusal::Malformed)?;
        let JobSpec::Wasm(spec) = &manifest.payload else {
            return Err(LiveJobRefusal::UnsupportedKind);
        };
        if spec.input.len() > self.max_input_bytes {
            return Err(LiveJobRefusal::InputTooLarge);
        }
        let module_cid =
            BlobId::from_hex(&spec.module_cid).ok_or(LiveJobRefusal::InvalidModuleCid)?;
        manifest
            .verify_for_remote_execution()
            .map_err(|_| LiveJobRefusal::BadManifest)?;
        let manifest_hash = manifest
            .manifest_hash()
            .map_err(|_| LiveJobRefusal::BadManifest)?;
        if manifest_hash != expected_manifest_hash {
            return Err(LiveJobRefusal::ManifestHashMismatch);
        }

        let signer = manifest
            .verifying_key()
            .ok_or(LiveJobRefusal::BadManifest)?;
        let submitter = self.bound_submitter(&signer, delivering_peer)?;
        // Operator-specific budget and module grants are private until the
        // signed request is bound to an authorized transport identity.
        let (max_duration, max_memory_bytes) = self.requested_budget(spec)?;
        if !self.security.is_approved_module(&module_cid) {
            return Err(LiveJobRefusal::ModuleNotApproved);
        }

        Ok(AdmittedLiveJob {
            manifest,
            manifest_hash,
            submitter,
            module_cid,
            max_duration,
            max_memory_bytes,
        })
    }

    /// A remote request must state its own budget; it is refused, never
    /// silently clamped, so the signed request means what it says.
    fn requested_budget(&self, spec: &WasmJobSpec) -> Result<(Duration, u64), LiveJobRefusal> {
        let max_duration = spec
            .max_duration_ms
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .filter(|duration| *duration <= self.security.max_duration)
            .ok_or(LiveJobRefusal::ResourceLimits)?;
        let max_memory_bytes = spec
            .max_memory_bytes
            .filter(|bytes| (1..=self.security.max_memory_bytes).contains(bytes))
            .ok_or(LiveJobRefusal::ResourceLimits)?;
        Ok((max_duration, max_memory_bytes))
    }

    /// The verified signer must be explicitly authorized (no escape hatch)
    /// and must be the Ed25519 identity the transport authenticated.
    fn bound_submitter(
        &self,
        signer: &VerifyingKey,
        delivering_peer: &PeerId,
    ) -> Result<PeerId, LiveJobRefusal> {
        let signer_hex = hex::encode(signer.as_bytes());
        let authorized = self
            .security
            .authorized_submitters
            .iter()
            .any(|key| key.eq_ignore_ascii_case(&signer_hex));
        let signer_peer = ed25519_peer_id(signer).ok_or(LiveJobRefusal::Unauthorized)?;
        if !authorized || signer_peer != *delivering_peer {
            return Err(LiveJobRefusal::Unauthorized);
        }
        Ok(signer_peer)
    }
}

/// The libp2p `PeerId` that Noise authenticates for this Ed25519 key. Same
/// derivation as phase-net's discovery and LUCID's `signer_matches_peer`.
/// Any non-Ed25519 or hashed `PeerId` can never equal the result.
pub(crate) fn ed25519_peer_id(key: &VerifyingKey) -> Option<PeerId> {
    let public = libp2p_identity::ed25519::PublicKey::try_from_bytes(key.as_bytes()).ok()?;
    Some(PeerId::from(libp2p_identity::PublicKey::from(public)))
}

/// A live job that passed [`LiveJobAdmission::admit`]. Only `admit`
/// constructs it. The manifest is still re-verified by the worker, which
/// should be configured with the same signer and module grants.
pub struct AdmittedLiveJob {
    manifest: SignedManifest<JobSpec>,
    manifest_hash: [u8; 32],
    submitter: PeerId,
    module_cid: BlobId,
    max_duration: Duration,
    max_memory_bytes: u64,
}

impl std::fmt::Debug for AdmittedLiveJob {
    // Omits the manifest so guest input never lands in logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmittedLiveJob")
            .field("manifest_hash", &hex::encode(self.manifest_hash))
            .field("submitter", &self.submitter)
            .field("module_cid", &self.module_cid)
            .field("max_duration", &self.max_duration)
            .field("max_memory_bytes", &self.max_memory_bytes)
            .finish_non_exhaustive()
    }
}

impl AdmittedLiveJob {
    pub fn manifest(&self) -> &SignedManifest<JobSpec> {
        &self.manifest
    }

    pub fn manifest_hash(&self) -> [u8; 32] {
        self.manifest_hash
    }

    /// Authenticated peer that both signed and delivered the job.
    pub fn submitter(&self) -> &PeerId {
        &self.submitter
    }

    pub fn module_cid(&self) -> &BlobId {
        &self.module_cid
    }

    /// Exact signed duration budget; never exceeds the policy ceiling.
    pub fn max_duration(&self) -> Duration {
        self.max_duration
    }

    /// Exact signed memory budget; never exceeds the policy ceiling.
    pub fn max_memory_bytes(&self) -> u64 {
        self.max_memory_bytes
    }

    pub fn into_manifest(self) -> SignedManifest<JobSpec> {
        self.manifest
    }
}

// ---------------------------------------------------------------------------
// Approved-module WASM receipt verification
// ---------------------------------------------------------------------------

/// Output kinds in the exact order the batch WASM worker commits them.
const WASM_OUTPUT_KINDS: [&str; 2] = ["stdout", "stderr"];

/// Why a WASM result was rejected. Messages are static and never echo
/// worker-supplied bytes. Any refusal means the result must not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WasmReceiptRefusal {
    #[error("receipt size out of bounds")]
    ReceiptSize,
    #[error("receipt could not be decoded")]
    MalformedReceipt,
    /// Schema, public key or signature.
    #[error("receipt signature verification failed")]
    BadSignature,
    #[error("receipt not signed by the expected worker")]
    WrongWorker,
    #[error("receipt does not match the dispatched manifest")]
    ManifestMismatch,
    #[error("output transcript is not one ordered stdout/stderr record")]
    Transcript,
    #[error("output chunk exceeds limit")]
    OutputTooLarge,
    #[error("output does not match the signed commitment")]
    CommitmentMismatch,
    #[error("terminal result does not match the signed receipt")]
    ResultMismatch,
    #[error("completion label is inconsistent with the WASM result")]
    CompletionSemantics,
}

/// The budget a [`WasmOutcome::LimitReached`] job exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WasmLimit {
    Deadline,
    Fuel,
    Output,
}

/// Truthful outcome of a verified WASM job. Only [`Self::Succeeded`] is a
/// result; every other outcome is incomplete or failed, whatever output it
/// committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WasmOutcome {
    /// `Stop`: the guest exited 0 and both output streams were committed.
    Succeeded,
    /// `Error`: the worker-attested guest exit code when the guest ran. Same
    /// type as `ExecutionResult::exit_code`.
    Failed { exit_code: Option<u32> },
    /// `Length`: a fuel, deadline or output budget ended the run.
    LimitReached(WasmLimit),
    /// `Cancelled`: any committed output is an incomplete prefix.
    Cancelled,
}

/// Pure verifier for receipts of approved-module batch WASM jobs. It binds
/// a `SignedReceipt<JobResult>` (encoded with [`Self::verify`], or already
/// decoded in process with [`Self::verify_receipt`]) and the delivered event
/// transcript to the expected worker identity and manifest hash, replays
/// the ordered stdout/stderr commitment and checks that the completion
/// label matches the worker's failure semantics. Both entry points apply
/// the same caps and checks. No I/O, no dispatch.
#[derive(Debug, Clone)]
pub struct WasmReceiptVerifier {
    max_receipt_bytes: usize,
    max_output_bytes: usize,
}

impl Default for WasmReceiptVerifier {
    fn default() -> Self {
        Self {
            max_receipt_bytes: JOB_RELAY_STREAM_MAX_RECEIPT_BYTES,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }
}

impl WasmReceiptVerifier {
    /// Lower the encoded-receipt bound. It can never exceed the live relay
    /// receipt limit.
    pub fn with_max_receipt_bytes(mut self, bytes: usize) -> Self {
        self.max_receipt_bytes = bytes.min(JOB_RELAY_STREAM_MAX_RECEIPT_BYTES);
        self
    }

    /// Lower the per-stream output bound. It can never exceed the runtime's
    /// per-stream output limit.
    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes.min(MAX_OUTPUT_BYTES);
        self
    }

    /// Verify the complete result of one job dispatched to `expected_worker`
    /// under `expected_manifest_hash`. `events` is the whole delivered stream:
    /// at most one `stdout` (seq 0) and one `stderr` (seq 1) chunk, in that
    /// order, then exactly one `Final`. Progress, extra, reordered, duplicate
    /// or trailing events are refused.
    pub fn verify(
        &self,
        expected_worker: &PeerId,
        expected_manifest_hash: [u8; 32],
        events: &[JobEvent],
        receipt_bytes: &[u8],
    ) -> Result<VerifiedWasmReceipt, WasmReceiptRefusal> {
        if receipt_bytes.is_empty() || receipt_bytes.len() > self.max_receipt_bytes {
            return Err(WasmReceiptRefusal::ReceiptSize);
        }
        let receipt: SignedReceipt<phase_protocol::JobResult> =
            serde_json::from_slice(receipt_bytes)
                .map_err(|_| WasmReceiptRefusal::MalformedReceipt)?;
        self.verify_decoded(expected_worker, expected_manifest_hash, events, receipt)
    }

    /// [`Self::verify`] for a receipt already decoded in process, such as one
    /// from `JobHandle::finish`. The receipt's compact JSON encoding must fit
    /// the same receipt bound; measuring stops as soon as it is exceeded.
    pub fn verify_receipt(
        &self,
        expected_worker: &PeerId,
        expected_manifest_hash: [u8; 32],
        events: &[JobEvent],
        receipt: SignedReceipt<phase_protocol::JobResult>,
    ) -> Result<VerifiedWasmReceipt, WasmReceiptRefusal> {
        serde_json::to_writer(
            EncodedSizeLimit {
                remaining: self.max_receipt_bytes,
            },
            &receipt,
        )
        .map_err(|_| WasmReceiptRefusal::ReceiptSize)?;
        self.verify_decoded(expected_worker, expected_manifest_hash, events, receipt)
    }

    fn verify_decoded(
        &self,
        expected_worker: &PeerId,
        expected_manifest_hash: [u8; 32],
        events: &[JobEvent],
        receipt: SignedReceipt<phase_protocol::JobResult>,
    ) -> Result<VerifiedWasmReceipt, WasmReceiptRefusal> {
        receipt
            .verify()
            .map_err(|_| WasmReceiptRefusal::BadSignature)?;
        let signer_peer = receipt
            .verifying_key()
            .and_then(|key| ed25519_peer_id(&key));
        if signer_peer.as_ref() != Some(expected_worker) {
            return Err(WasmReceiptRefusal::WrongWorker);
        }
        if receipt.job_id_bytes() != Some(expected_manifest_hash)
            || receipt.result.job_spec_hash != expected_manifest_hash
        {
            return Err(WasmReceiptRefusal::ManifestMismatch);
        }

        let (output, result, error) = self.replay_transcript(events)?;
        if receipt.result != *result {
            return Err(WasmReceiptRefusal::ResultMismatch);
        }
        let outcome = classify_wasm_completion(result, error)?;
        Ok(VerifiedWasmReceipt {
            receipt,
            outcome,
            output,
        })
    }

    /// Check the exact transcript shape, cap each chunk and replay the
    /// commitment against the terminal result's signed count/commitment.
    #[allow(clippy::type_complexity)]
    fn replay_transcript<'a>(
        &self,
        events: &'a [JobEvent],
    ) -> Result<
        (
            Vec<OutputChunk>,
            &'a phase_protocol::JobResult,
            Option<&'a String>,
        ),
        WasmReceiptRefusal,
    > {
        // The shape checks refuse any fourth event, so this walk is bounded.
        let mut output = Vec::with_capacity(WASM_OUTPUT_KINDS.len());
        let mut commitment = CommitmentAccumulator::new();
        let mut terminal = None;
        for event in events {
            match event {
                _ if terminal.is_some() => return Err(WasmReceiptRefusal::Transcript),
                JobEvent::Output(chunk) => {
                    let index = output.len();
                    if WASM_OUTPUT_KINDS.get(index) != Some(&chunk.kind.as_str())
                        || chunk.seq != index as u64
                    {
                        return Err(WasmReceiptRefusal::Transcript);
                    }
                    if chunk.data.len() > self.max_output_bytes {
                        return Err(WasmReceiptRefusal::OutputTooLarge);
                    }
                    commitment.update(chunk);
                    output.push(chunk.clone());
                }
                JobEvent::Final { result, error } => terminal = Some((result, error.as_ref())),
                _ => return Err(WasmReceiptRefusal::Transcript),
            }
        }
        let (result, error) = terminal.ok_or(WasmReceiptRefusal::Transcript)?;
        if commitment.finalize() != (result.output_commitment, result.output_chunk_count) {
            return Err(WasmReceiptRefusal::CommitmentMismatch);
        }
        Ok((output, result, error))
    }
}

/// Byte sink that fails once more than `remaining` bytes are written, so a
/// serializer stops early instead of encoding an oversize value in full.
struct EncodedSizeLimit {
    remaining: usize,
}

impl std::io::Write for EncodedSizeLimit {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(buf.len())
            .ok_or_else(|| std::io::Error::other("encoded size limit exceeded"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Map the signed completion label to an outcome, refusing any label that
/// contradicts what the batch WASM worker signs for that case:
/// - `Stop`: both streams committed, `exit_code` "0", no limit, no error;
/// - `Length`: no output, no exit code, a known `limit_reason`, no error;
/// - `Cancelled`: no limit and no error (committed prefix allowed);
/// - `Error`: a bounded error message, no limit, and a complete transcript
///   only with a non-zero exit code.
///
/// `ToolCalls`, resumption tokens and non-canonical metric values are
/// never valid for WASM.
fn classify_wasm_completion(
    result: &phase_protocol::JobResult,
    error: Option<&String>,
) -> Result<WasmOutcome, WasmReceiptRefusal> {
    let refuse = WasmReceiptRefusal::CompletionSemantics;
    if result.resumption.is_some() {
        return Err(refuse);
    }
    let extra = &result.metrics.extra;
    let exit_code = match extra.get("exit_code") {
        None => None,
        Some(raw) => Some(
            raw.parse::<u32>()
                .ok()
                .filter(|code| code.to_string() == *raw)
                .ok_or(refuse)?,
        ),
    };
    let limit = match extra.get("limit_reason").map(String::as_str) {
        None => None,
        Some("deadline") => Some(WasmLimit::Deadline),
        Some("fuel") => Some(WasmLimit::Fuel),
        Some("output") => Some(WasmLimit::Output),
        Some(_) => return Err(refuse),
    };
    let complete = result.output_chunk_count == WASM_OUTPUT_KINDS.len() as u64;
    let error_message = error.is_some_and(|message| {
        !message.is_empty() && message.len() <= JOB_RELAY_STREAM_MAX_REASON_BYTES
    });
    match (&result.completion, limit) {
        (Completion::Stop, None) if complete && exit_code == Some(0) && error.is_none() => {
            Ok(WasmOutcome::Succeeded)
        }
        (Completion::Length, Some(limit))
            if result.output_chunk_count == 0 && exit_code.is_none() && error.is_none() =>
        {
            Ok(WasmOutcome::LimitReached(limit))
        }
        (Completion::Cancelled, None) if error.is_none() => Ok(WasmOutcome::Cancelled),
        (Completion::Error, None)
            if error_message && (!complete || exit_code.is_some_and(|code| code != 0)) =>
        {
            Ok(WasmOutcome::Failed { exit_code })
        }
        _ => Err(refuse),
    }
}

/// A WASM result that passed [`WasmReceiptVerifier::verify`]. Only `verify`
/// constructs it. Output is exposed as a result only on success; failed,
/// limited and cancelled output is available solely as committed chunks.
pub struct VerifiedWasmReceipt {
    receipt: SignedReceipt<phase_protocol::JobResult>,
    outcome: WasmOutcome,
    output: Vec<OutputChunk>,
}

impl std::fmt::Debug for VerifiedWasmReceipt {
    // Omits output bytes so guest results never land in logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedWasmReceipt")
            .field("job_id", &self.receipt.job_id)
            .field("outcome", &self.outcome)
            .field("committed_chunks", &self.output.len())
            .finish_non_exhaustive()
    }
}

impl VerifiedWasmReceipt {
    pub fn outcome(&self) -> WasmOutcome {
        self.outcome
    }

    pub fn is_success(&self) -> bool {
        self.outcome == WasmOutcome::Succeeded
    }

    /// Guest stdout, only when the job succeeded.
    pub fn stdout(&self) -> Option<&[u8]> {
        self.success_stream(0)
    }

    /// Guest stderr, only when the job succeeded.
    pub fn stderr(&self) -> Option<&[u8]> {
        self.success_stream(1)
    }

    /// Every committed chunk in order, whatever the outcome. Not a result
    /// unless [`Self::is_success`].
    pub fn committed_output(&self) -> &[OutputChunk] {
        &self.output
    }

    pub fn receipt(&self) -> &SignedReceipt<phase_protocol::JobResult> {
        &self.receipt
    }

    pub fn into_receipt(self) -> SignedReceipt<phase_protocol::JobResult> {
        self.receipt
    }

    fn success_stream(&self, index: usize) -> Option<&[u8]> {
        self.is_success()
            .then(|| self.output.get(index))
            .flatten()
            .map(|chunk| chunk.data.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::super::protocol::JobRequirements;
    use super::*;
    use rand::RngCore;

    fn generate_signing_key() -> SigningKey {
        let mut secret_bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret_bytes);
        SigningKey::from_bytes(&secret_bytes)
    }

    #[tokio::test]
    async fn test_execution_handler_creation() {
        let signing_key = generate_signing_key();
        let handler = ExecutionHandler::new(signing_key);

        assert!(!handler.public_key_hex().is_empty());
        assert_eq!(handler.public_key_hex().len(), 64); // 32 bytes hex
    }

    #[tokio::test]
    async fn test_module_hash_verification() {
        let signing_key = generate_signing_key();
        let handler = ExecutionHandler::new(signing_key);

        let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d]; // WASM magic
        let correct_hash = handler.compute_module_hash(&wasm_bytes);

        let request = JobRequest::new(
            "test-job".to_string(),
            correct_hash.clone(),
            wasm_bytes,
            vec![],
            JobRequirements {
                cpu_cores: 1,
                memory_mb: 128,
                timeout_seconds: 30,
                arch: "x86_64".to_string(),
                wasm_runtime: "wasmtime-27".to_string(),
            },
        );

        // Hash verification happens inside execute_job
        // This will fail at WASM execution but hash check passes
        let result = handler.execute_job(request).await;
        // Should fail at execution (invalid WASM), not hash check
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(!err_msg.contains("hash mismatch"));
    }

    #[tokio::test]
    async fn test_invalid_hash_rejected() {
        let signing_key = generate_signing_key();
        let handler = ExecutionHandler::new(signing_key);

        let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d];
        let wrong_hash = "sha256:deadbeef".to_string();

        let request = JobRequest::new(
            "test-job".to_string(),
            wrong_hash,
            wasm_bytes,
            vec![],
            JobRequirements {
                cpu_cores: 1,
                memory_mb: 128,
                timeout_seconds: 30,
                arch: "x86_64".to_string(),
                wasm_runtime: "wasmtime-27".to_string(),
            },
        );

        let result = handler.execute_job(request).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("hash mismatch"));
    }
}

#[cfg(test)]
mod live_admission_tests {
    use super::*;
    use chrono::{Duration as SignedDuration, Utc};
    use phase_identity::NodeIdentity;
    use phase_manifest::ManifestBuilder;
    use phase_net::JOB_RELAY_STREAM_MAX_REASON_BYTES;
    use phase_protocol::EmbeddingJobSpec;

    /// Benign numerical module: one page of memory and an empty `_start`.
    const BENIGN_WAT: &str = r#"(module (memory 1) (func (export "_start")))"#;

    struct Fixture {
        submitter: NodeIdentity,
        peer: PeerId,
        module_cid: BlobId,
    }

    impl Fixture {
        fn new() -> Self {
            let module = wat::parse_str(BENIGN_WAT).expect("benign WAT fixture");
            let submitter = NodeIdentity::generate();
            Self {
                peer: libp2p_peer_id(&submitter),
                module_cid: BlobId::from_content(&module),
                submitter,
            }
        }

        fn security(&self) -> WorkerSecurityConfig {
            WorkerSecurityConfig {
                authorized_submitters: vec![key_hex(&self.submitter)],
                approved_module_cids: vec![self.module_cid.clone()],
                ..WorkerSecurityConfig::default()
            }
        }

        fn policy(&self) -> LiveJobAdmission {
            LiveJobAdmission::new(self.security())
        }

        fn spec(&self) -> WasmJobSpec {
            WasmJobSpec {
                module_cid: self.module_cid.to_string(),
                input: b"3 4\n".to_vec(),
                max_duration_ms: Some(5_000),
                max_memory_bytes: Some(16 * 1024 * 1024),
            }
        }

        fn signed(&self, spec: WasmJobSpec) -> SignedManifest<JobSpec> {
            sign(JobSpec::Wasm(spec), &self.submitter, Some(5))
        }
    }

    /// Derived through libp2p's own keypair, independently of the code under
    /// test: this is the PeerId Noise would authenticate for the submitter.
    pub(super) fn libp2p_peer_id(identity: &NodeIdentity) -> PeerId {
        libp2p_identity::Keypair::ed25519_from_bytes(identity.signing_key().to_bytes())
            .expect("ed25519 secret")
            .public()
            .to_peer_id()
    }

    pub(super) fn key_hex(identity: &NodeIdentity) -> String {
        hex::encode(identity.verifying_key().to_bytes())
    }

    /// Signed two minutes ago, expiring `expires_in_minutes` from now.
    fn sign(
        payload: JobSpec,
        identity: &NodeIdentity,
        expires_in_minutes: Option<i64>,
    ) -> SignedManifest<JobSpec> {
        let now = Utc::now();
        let mut builder =
            ManifestBuilder::new(payload).created_at(now - SignedDuration::minutes(2));
        if let Some(minutes) = expires_in_minutes {
            builder = builder.expires_at(now + SignedDuration::minutes(minutes));
        }
        builder.sign_with(identity).expect("sign test manifest")
    }

    fn encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
        serde_json::to_vec(value).expect("encode")
    }

    fn hash(manifest: &SignedManifest<JobSpec>) -> [u8; 32] {
        manifest.manifest_hash().expect("manifest hash")
    }

    fn admit(
        policy: &LiveJobAdmission,
        peer: &PeerId,
        manifest: &SignedManifest<JobSpec>,
    ) -> Result<AdmittedLiveJob, LiveJobRefusal> {
        policy.admit(peer, hash(manifest), &encode(manifest))
    }

    #[test]
    fn admits_bound_authorized_job_for_approved_module() {
        let fx = Fixture::new();
        let manifest = fx.signed(fx.spec());

        let admitted = admit(&fx.policy(), &fx.peer, &manifest).expect("admitted");

        assert_eq!(admitted.manifest_hash(), hash(&manifest));
        assert_eq!(admitted.submitter(), &fx.peer);
        assert_eq!(admitted.module_cid(), &fx.module_cid);
        assert_eq!(admitted.max_duration(), Duration::from_millis(5_000));
        assert_eq!(admitted.max_memory_bytes(), 16 * 1024 * 1024);
        assert!(!format!("{admitted:?}").contains("input"));
        assert_eq!(hash(&admitted.into_manifest()), hash(&manifest));
    }

    #[test]
    fn default_policy_denies_everything() {
        let fx = Fixture::new();
        let manifest = fx.signed(fx.spec());
        let only_signer = LiveJobAdmission::new(WorkerSecurityConfig {
            authorized_submitters: vec![key_hex(&fx.submitter)],
            ..WorkerSecurityConfig::default()
        });
        let only_module = LiveJobAdmission::new(WorkerSecurityConfig {
            approved_module_cids: vec![fx.module_cid.clone()],
            ..WorkerSecurityConfig::default()
        });

        for policy in [LiveJobAdmission::default(), only_signer, only_module] {
            assert_eq!(
                admit(&policy, &fx.peer, &manifest).unwrap_err(),
                LiveJobRefusal::NotConfigured
            );
        }
    }

    #[test]
    fn unauthenticated_escape_hatch_does_not_apply() {
        let fx = Fixture::new();
        let other = NodeIdentity::generate();
        let policy = LiveJobAdmission::new(WorkerSecurityConfig {
            authorized_submitters: vec![key_hex(&other)],
            allow_unauthenticated: true,
            ..fx.security()
        });

        let manifest = fx.signed(fx.spec());
        assert_eq!(
            admit(&policy, &fx.peer, &manifest).unwrap_err(),
            LiveJobRefusal::Unauthorized
        );
    }

    #[test]
    fn signer_must_be_the_authenticated_delivering_peer() {
        let fx = Fixture::new();
        let relay = NodeIdentity::generate();
        let policy = LiveJobAdmission::new(WorkerSecurityConfig {
            authorized_submitters: vec![key_hex(&fx.submitter), key_hex(&relay)],
            ..fx.security()
        });
        let manifest = fx.signed(fx.spec());

        // Authorized signer, relayed by another authorized Ed25519 peer.
        assert_eq!(
            admit(&policy, &libp2p_peer_id(&relay), &manifest).unwrap_err(),
            LiveJobRefusal::Unauthorized
        );
        // A hashed (non-Ed25519, non-inline) PeerId never matches.
        let mut sha256_peer = vec![0x12, 0x20];
        sha256_peer.extend_from_slice(&[7; 32]);
        let hashed_peer = PeerId::from_bytes(&sha256_peer).expect("sha256 PeerId");
        assert_eq!(
            admit(&policy, &hashed_peer, &manifest).unwrap_err(),
            LiveJobRefusal::Unauthorized
        );
        assert!(admit(&policy, &fx.peer, &manifest).is_ok());
    }

    #[test]
    fn module_must_be_canonical_and_explicitly_approved() {
        let fx = Fixture::new();
        let policy = fx.policy();

        let other_module = wat::parse_str(r#"(module (func (export "_start") nop))"#).unwrap();
        let unapproved = fx.signed(WasmJobSpec {
            module_cid: BlobId::from_content(&other_module).to_string(),
            ..fx.spec()
        });
        assert_eq!(
            admit(&policy, &fx.peer, &unapproved).unwrap_err(),
            LiveJobRefusal::ModuleNotApproved
        );

        for module_cid in [
            fx.module_cid.as_str().to_uppercase(),
            format!("sha256:{}", fx.module_cid),
            String::new(),
        ] {
            let manifest = fx.signed(WasmJobSpec {
                module_cid,
                ..fx.spec()
            });
            assert_eq!(
                admit(&policy, &fx.peer, &manifest).unwrap_err(),
                LiveJobRefusal::InvalidModuleCid
            );
        }
    }

    #[test]
    fn refuses_inline_modules_and_other_job_kinds() {
        let fx = Fixture::new();
        let policy = fx.policy();

        // The legacy inline-module request is never an admissible encoding.
        let module = wat::parse_str(BENIGN_WAT).unwrap();
        let legacy = JobRequest::new(
            "legacy".into(),
            format!("sha256:{}", fx.module_cid),
            module,
            vec![],
            super::super::protocol::JobRequirements {
                cpu_cores: 1,
                memory_mb: 16,
                timeout_seconds: 5,
                arch: "wasm32".into(),
                wasm_runtime: "wasmtime".into(),
            },
        );
        assert_eq!(
            policy
                .admit(&fx.peer, [0; 32], &encode(&legacy))
                .unwrap_err(),
            LiveJobRefusal::Malformed
        );
        assert_eq!(
            policy.admit(&fx.peer, [0; 32], b"\0asm").unwrap_err(),
            LiveJobRefusal::Malformed
        );

        let embedding = sign(
            JobSpec::Embedding(EmbeddingJobSpec {
                model_cid: fx.module_cid.to_string(),
                input: vec!["x".into()],
            }),
            &fx.submitter,
            Some(5),
        );
        assert_eq!(
            admit(&policy, &fx.peer, &embedding).unwrap_err(),
            LiveJobRefusal::UnsupportedKind
        );
    }

    #[test]
    fn manifest_must_match_the_expected_hash() {
        let fx = Fixture::new();
        let manifest = fx.signed(fx.spec());
        let mut expected = hash(&manifest);
        expected[0] ^= 1;

        assert_eq!(
            fx.policy()
                .admit(&fx.peer, expected, &encode(&manifest))
                .unwrap_err(),
            LiveJobRefusal::ManifestHashMismatch
        );
    }

    #[test]
    fn refuses_tampered_or_resigned_manifests() {
        let fx = Fixture::new();
        let policy = fx.policy();

        let mut tampered = fx.signed(fx.spec());
        if let JobSpec::Wasm(spec) = &mut tampered.payload {
            spec.input = b"5 6\n".to_vec();
        }
        assert_eq!(
            admit(&policy, &fx.peer, &tampered).unwrap_err(),
            LiveJobRefusal::BadManifest
        );

        // Claiming the authorized key without its signature.
        let impostor = NodeIdentity::generate();
        let mut claimed = sign(JobSpec::Wasm(fx.spec()), &impostor, Some(5));
        claimed.signer_pubkey = key_hex(&fx.submitter);
        assert_eq!(
            admit(&policy, &fx.peer, &claimed).unwrap_err(),
            LiveJobRefusal::BadManifest
        );
    }

    #[test]
    fn requires_a_bounded_unexpired_remote_validity_window() {
        let fx = Fixture::new();
        let policy = fx.policy();
        let spec = || JobSpec::Wasm(fx.spec());

        let no_expiry = sign(spec(), &fx.submitter, None);
        let expired = sign(spec(), &fx.submitter, Some(-1));
        let too_long = sign(spec(), &fx.submitter, Some(60));
        for manifest in [no_expiry, expired, too_long] {
            assert_eq!(
                admit(&policy, &fx.peer, &manifest).unwrap_err(),
                LiveJobRefusal::BadManifest
            );
        }
    }

    #[test]
    fn bounds_encoded_manifest_and_input_sizes() {
        let fx = Fixture::new();
        let manifest = fx.signed(fx.spec());
        let encoded = encode(&manifest);

        assert_eq!(
            fx.policy()
                .admit(&fx.peer, hash(&manifest), &[])
                .unwrap_err(),
            LiveJobRefusal::EncodedSize
        );
        let raised = fx.policy().with_max_encoded_bytes(usize::MAX);
        assert_eq!(raised.max_encoded_bytes, JOB_RELAY_STREAM_MAX_OPEN_BYTES);
        let oversized = vec![b' '; JOB_RELAY_STREAM_MAX_OPEN_BYTES + 1];
        assert_eq!(
            raised.admit(&fx.peer, [0; 32], &oversized).unwrap_err(),
            LiveJobRefusal::EncodedSize
        );
        let tight = fx.policy().with_max_encoded_bytes(encoded.len() - 1);
        assert_eq!(
            tight
                .admit(&fx.peer, hash(&manifest), &encoded)
                .unwrap_err(),
            LiveJobRefusal::EncodedSize
        );

        assert_eq!(
            fx.policy().with_max_input_bytes(usize::MAX).max_input_bytes,
            MAX_INPUT_BYTES
        );
        let small_input = fx.policy().with_max_input_bytes(3);
        assert_eq!(
            admit(&small_input, &fx.peer, &manifest).unwrap_err(),
            LiveJobRefusal::InputTooLarge
        );
        assert!(admit(&fx.policy().with_max_input_bytes(4), &fx.peer, &manifest).is_ok());
    }

    #[test]
    fn unauthorized_submitters_cannot_probe_operator_budgets() {
        let fx = Fixture::new();
        let unapproved = NodeIdentity::generate();
        let peer = libp2p_peer_id(&unapproved);
        let policy = LiveJobAdmission::new(WorkerSecurityConfig {
            max_duration: Duration::from_secs(1),
            max_memory_bytes: 1024,
            ..fx.security()
        });
        for (duration, memory) in [(1, 1), (5_000, 16 * 1024 * 1024)] {
            let manifest = sign(
                JobSpec::Wasm(WasmJobSpec {
                    max_duration_ms: Some(duration),
                    max_memory_bytes: Some(memory),
                    ..fx.spec()
                }),
                &unapproved,
                Some(5),
            );
            assert_eq!(
                admit(&policy, &peer, &manifest).unwrap_err(),
                LiveJobRefusal::Unauthorized
            );
        }
    }

    #[test]
    fn resource_limits_must_be_explicit_and_within_hard_ceilings() {
        let fx = Fixture::new();
        let hard = WorkerSecurityConfig::default();
        let hard_ms = u64::try_from(hard.max_duration.as_millis()).unwrap();
        // An operator ceiling above the worker default is capped to it.
        let policy = LiveJobAdmission::new(WorkerSecurityConfig {
            max_duration: Duration::from_secs(24 * 60 * 60),
            max_memory_bytes: u64::MAX,
            ..fx.security()
        });

        for (duration, memory) in [
            (None, Some(1)),
            (Some(1), None),
            (Some(0), Some(1)),
            (Some(1), Some(0)),
            (Some(hard_ms + 1), Some(1)),
            (Some(1), Some(hard.max_memory_bytes + 1)),
            (Some(u64::MAX), Some(u64::MAX)),
        ] {
            let manifest = fx.signed(WasmJobSpec {
                max_duration_ms: duration,
                max_memory_bytes: memory,
                ..fx.spec()
            });
            assert_eq!(
                admit(&policy, &fx.peer, &manifest).unwrap_err(),
                LiveJobRefusal::ResourceLimits,
                "duration={duration:?} memory={memory:?}"
            );
        }

        let at_ceiling = fx.signed(WasmJobSpec {
            max_duration_ms: Some(hard_ms),
            max_memory_bytes: Some(hard.max_memory_bytes),
            ..fx.spec()
        });
        let admitted = admit(&policy, &fx.peer, &at_ceiling).expect("at ceiling");
        assert_eq!(admitted.max_duration(), hard.max_duration);
        assert_eq!(admitted.max_memory_bytes(), hard.max_memory_bytes);
    }

    #[test]
    fn refusal_reasons_are_static_and_fit_a_relay_reason() {
        let fx = Fixture::new();
        let refusals = [
            LiveJobRefusal::NotConfigured,
            LiveJobRefusal::EncodedSize,
            LiveJobRefusal::Malformed,
            LiveJobRefusal::UnsupportedKind,
            LiveJobRefusal::InputTooLarge,
            LiveJobRefusal::InvalidModuleCid,
            LiveJobRefusal::ResourceLimits,
            LiveJobRefusal::BadManifest,
            LiveJobRefusal::ManifestHashMismatch,
            LiveJobRefusal::Unauthorized,
            LiveJobRefusal::ModuleNotApproved,
        ];
        for refusal in refusals {
            let reason = refusal.to_string();
            assert!(!reason.is_empty());
            assert!(reason.len() <= JOB_RELAY_STREAM_MAX_REASON_BYTES);
            assert!(!reason.contains(fx.module_cid.as_str()));
            assert!(!reason.contains(&key_hex(&fx.submitter)));
        }
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::live_admission_tests::{key_hex, libp2p_peer_id};
    use super::*;
    use bytes::Bytes;
    use chrono::{TimeZone, Utc};
    use futures_util::StreamExt;
    use phase_artifact_server::ArtifactStore;
    use phase_identity::NodeIdentity;
    use phase_manifest::ManifestBuilder;
    use phase_protocol::{
        ConversationToken, JobMetrics, JobResult as ProtocolResult, ProgressUpdate, Worker,
    };
    use phase_receipt::ReceiptBuilder;
    use std::sync::Arc;

    use crate::worker::WasmtimeWorker;

    /// Benign numerical module: computes 6 * 7 and prints "42\n".
    const NUMERIC_WAT: &str = r#"
        (module
          (import "wasi_snapshot_preview1" "fd_write"
            (func $fd_write (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (func (export "_start")
            (local $n i32)
            (local.set $n (i32.mul (i32.const 6) (i32.const 7)))
            (i32.store8 (i32.const 16)
              (i32.add (i32.const 48) (i32.div_u (local.get $n) (i32.const 10))))
            (i32.store8 (i32.const 17)
              (i32.add (i32.const 48) (i32.rem_u (local.get $n) (i32.const 10))))
            (i32.store8 (i32.const 18) (i32.const 10))
            (i32.store (i32.const 0) (i32.const 16))
            (i32.store (i32.const 4) (i32.const 3))
            (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
    "#;
    const EXIT_3_WAT: &str = r#"
        (module
          (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
          (memory (export "memory") 1)
          (func (export "_start") (call $exit (i32.const 3))))
    "#;
    const SPIN_WAT: &str =
        r#"(module (memory (export "memory") 1) (func (export "_start") (loop $spin (br $spin))))"#;
    const NO_START_WAT: &str = r#"(module (memory (export "memory") 1))"#;

    struct Transcript {
        worker: PeerId,
        manifest_hash: [u8; 32],
        events: Vec<JobEvent>,
        /// Wire form, for [`WasmReceiptVerifier::verify`].
        receipt: Vec<u8>,
        /// The same receipt as produced in process, for `verify_receipt`.
        typed: SignedReceipt<ProtocolResult>,
    }

    impl Transcript {
        fn verify(&self) -> Result<VerifiedWasmReceipt, WasmReceiptRefusal> {
            self.check(&self.events)
        }

        fn with_events(&self, events: Vec<JobEvent>) -> Result<(), WasmReceiptRefusal> {
            self.check(&events).map(drop)
        }

        /// Run both entry points; they must reach the same verdict.
        fn check(&self, events: &[JobEvent]) -> Result<VerifiedWasmReceipt, WasmReceiptRefusal> {
            let verifier = WasmReceiptVerifier::default();
            let encoded = verifier.verify(&self.worker, self.manifest_hash, events, &self.receipt);
            let typed = verifier.verify_receipt(
                &self.worker,
                self.manifest_hash,
                events,
                self.typed.clone(),
            );
            let verdict = |result: &Result<VerifiedWasmReceipt, WasmReceiptRefusal>| {
                result.as_ref().map(|v| v.outcome()).map_err(|e| *e)
            };
            assert_eq!(verdict(&encoded), verdict(&typed), "entry points disagree");
            typed
        }
    }

    /// Execute a benign module on the real worker, in process, and capture
    /// the complete delivered transcript and encoded receipt.
    async fn run_worker(wat: &str, max_duration_ms: u64) -> Transcript {
        let module = wat::parse_str(wat).expect("benign WAT fixture");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(dir.path().to_path_buf()).unwrap());
        let cid = store.add_blob(&module).unwrap();
        let node = NodeIdentity::generate();
        let client = NodeIdentity::generate();
        let worker = WasmtimeWorker::new(node.clone())
            .with_artifact_store(store)
            .with_security(WorkerSecurityConfig {
                authorized_submitters: vec![key_hex(&client)],
                approved_module_cids: vec![cid.clone()],
                ..WorkerSecurityConfig::default()
            });
        let manifest = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
            module_cid: cid.to_string(),
            input: Vec::new(),
            max_duration_ms: Some(max_duration_ms),
            max_memory_bytes: Some(16 * 1024 * 1024),
        }))
        .sign_with(&client)
        .unwrap();
        let manifest_hash = manifest.manifest_hash().unwrap();
        let (handle, stream) = worker.execute(manifest).await.expect("admitted");
        let events: Vec<JobEvent> = stream.collect().await;
        let receipt = handle.finish().await.expect("signed receipt");
        drop(dir);
        Transcript {
            worker: libp2p_peer_id(&node),
            manifest_hash,
            events,
            receipt: serde_json::to_vec(&receipt).unwrap(),
            typed: receipt,
        }
    }

    /// Sign exactly what the worker would for `outputs` under `completion`,
    /// after `edit` adjusts the result. Deterministic for a given key.
    fn signed(
        worker: &NodeIdentity,
        outputs: &[&[u8]],
        completion: Completion,
        extra: &[(&str, &str)],
        error: Option<&str>,
        edit: impl FnOnce(&mut ProtocolResult),
    ) -> Transcript {
        let manifest_hash = [7; 32];
        let chunks: Vec<OutputChunk> = outputs
            .iter()
            .zip(WASM_OUTPUT_KINDS)
            .enumerate()
            .map(|(seq, (data, kind))| OutputChunk {
                kind: kind.into(),
                data: Bytes::copy_from_slice(data),
                seq: seq as u64,
            })
            .collect();
        let mut commitment = CommitmentAccumulator::new();
        chunks.iter().for_each(|chunk| commitment.update(chunk));
        let (output_commitment, output_chunk_count) = commitment.finalize();
        let mut result = ProtocolResult {
            job_spec_hash: manifest_hash,
            output_commitment,
            output_chunk_count,
            completion,
            resumption: None,
            metrics: JobMetrics {
                extra: extra
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                ..JobMetrics::default()
            },
        };
        edit(&mut result);
        let receipt = ReceiptBuilder::new(result.clone(), manifest_hash)
            .completed_at(Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap())
            .sign_with(worker)
            .unwrap();
        let mut events: Vec<JobEvent> = chunks.into_iter().map(JobEvent::Output).collect();
        events.push(JobEvent::Final {
            result,
            error: error.map(str::to_string),
        });
        Transcript {
            worker: libp2p_peer_id(worker),
            manifest_hash,
            events,
            receipt: serde_json::to_vec(&receipt).unwrap(),
            typed: receipt,
        }
    }

    fn success(worker: &NodeIdentity) -> Transcript {
        signed(
            worker,
            &[b"42\n", b""],
            Completion::Stop,
            &[("exit_code", "0")],
            None,
            |_| {},
        )
    }

    #[tokio::test]
    async fn real_worker_numerical_result_verifies_as_success() {
        let run = run_worker(NUMERIC_WAT, 5_000).await;
        let verified = run.verify().expect("verified");

        assert_eq!(verified.outcome(), WasmOutcome::Succeeded);
        assert!(verified.is_success());
        assert_eq!(verified.stdout(), Some(&b"42\n"[..]));
        assert_eq!(verified.stderr(), Some(&b""[..]));
        assert_eq!(verified.committed_output().len(), 2);
        assert_eq!(verified.receipt().result.completion, Completion::Stop);
        assert!(!format!("{verified:?}").contains(r"42\n"));
        assert_eq!(
            verified.into_receipt().job_id,
            hex::encode(run.manifest_hash)
        );
    }

    #[tokio::test]
    async fn real_worker_failures_are_never_reported_as_success() {
        let exit = run_worker(EXIT_3_WAT, 5_000).await.verify().expect("exit");
        assert_eq!(exit.outcome(), WasmOutcome::Failed { exit_code: Some(3) });
        assert_eq!(exit.committed_output().len(), 2);

        let invalid = run_worker(NO_START_WAT, 5_000)
            .await
            .verify()
            .expect("invalid");
        assert_eq!(invalid.outcome(), WasmOutcome::Failed { exit_code: None });
        assert!(invalid.committed_output().is_empty());

        let spin = run_worker(SPIN_WAT, 100).await.verify().expect("limited");
        assert!(matches!(
            spin.outcome(),
            WasmOutcome::LimitReached(WasmLimit::Fuel | WasmLimit::Deadline)
        ));
        assert!(spin.committed_output().is_empty());

        for verified in [exit, invalid, spin] {
            assert!(!verified.is_success());
            assert_eq!(verified.stdout(), None);
            assert_eq!(verified.stderr(), None);
        }
    }

    #[test]
    fn binds_signer_manifest_and_terminal_result() {
        let worker = NodeIdentity::generate();
        let other = NodeIdentity::generate();
        let run = success(&worker);
        let verifier = WasmReceiptVerifier::default();
        assert!(run.verify().is_ok());

        assert_eq!(
            verifier
                .verify(
                    &libp2p_peer_id(&other),
                    run.manifest_hash,
                    &run.events,
                    &run.receipt
                )
                .unwrap_err(),
            WasmReceiptRefusal::WrongWorker
        );
        // A valid receipt from another worker for the same job and output.
        let resigned = success(&other);
        assert_eq!(
            verifier
                .verify(
                    &run.worker,
                    run.manifest_hash,
                    &resigned.events,
                    &resigned.receipt
                )
                .unwrap_err(),
            WasmReceiptRefusal::WrongWorker
        );
        assert_eq!(
            verifier
                .verify(&run.worker, [8; 32], &run.events, &run.receipt)
                .unwrap_err(),
            WasmReceiptRefusal::ManifestMismatch
        );
        let other_spec = signed(
            &worker,
            &[b"42\n", b""],
            Completion::Stop,
            &[("exit_code", "0")],
            None,
            |result| result.job_spec_hash = [8; 32],
        );
        assert_eq!(
            other_spec.verify().unwrap_err(),
            WasmReceiptRefusal::ManifestMismatch
        );
        // Correct job_spec_hash, but signed for another job id.
        let Some(JobEvent::Final { result, .. }) = run.events.last() else {
            unreachable!("success transcript ends with Final")
        };
        let other_job = ReceiptBuilder::new(result.clone(), [8; 32])
            .sign_with(&worker)
            .unwrap();
        assert_eq!(
            verifier
                .verify(
                    &run.worker,
                    run.manifest_hash,
                    &run.events,
                    &serde_json::to_vec(&other_job).unwrap()
                )
                .unwrap_err(),
            WasmReceiptRefusal::ManifestMismatch
        );

        // The unsigned Final mirror must equal the signed result exactly.
        let mut events = run.events.clone();
        if let Some(JobEvent::Final { result, .. }) = events.last_mut() {
            result.metrics.total_duration_ms += 1;
        }
        assert_eq!(
            run.with_events(events).unwrap_err(),
            WasmReceiptRefusal::ResultMismatch
        );
    }

    #[test]
    fn rejects_malformed_tampered_and_oversize_receipts() {
        let worker = NodeIdentity::generate();
        let run = success(&worker);
        let verify = |verifier: &WasmReceiptVerifier, receipt: &[u8]| {
            verifier
                .verify(&run.worker, run.manifest_hash, &run.events, receipt)
                .unwrap_err()
        };
        let verifier = WasmReceiptVerifier::default();

        assert_eq!(verify(&verifier, &[]), WasmReceiptRefusal::ReceiptSize);
        let raised = WasmReceiptVerifier::default().with_max_receipt_bytes(usize::MAX);
        assert_eq!(raised.max_receipt_bytes, JOB_RELAY_STREAM_MAX_RECEIPT_BYTES);
        let oversized = vec![b' '; JOB_RELAY_STREAM_MAX_RECEIPT_BYTES + 1];
        assert_eq!(verify(&raised, &oversized), WasmReceiptRefusal::ReceiptSize);
        let tight = WasmReceiptVerifier::default().with_max_receipt_bytes(run.receipt.len() - 1);
        assert_eq!(
            verify(&tight, &run.receipt),
            WasmReceiptRefusal::ReceiptSize
        );

        assert_eq!(
            verify(&verifier, b"{}"),
            WasmReceiptRefusal::MalformedReceipt
        );
        // The legacy unbound receipt format is not a WASM job receipt.
        let mut legacy = Receipt::new("sha256:00".into(), 0, 1);
        legacy.sign(worker.signing_key()).unwrap();
        assert_eq!(
            verify(&verifier, legacy.to_json().unwrap().as_bytes()),
            WasmReceiptRefusal::MalformedReceipt
        );

        let decoded: SignedReceipt<ProtocolResult> = serde_json::from_slice(&run.receipt).unwrap();
        let mut tampered = decoded.clone();
        tampered.result.metrics.total_duration_ms += 1;
        let mut future_schema = decoded;
        future_schema.schema_version += 1;
        for receipt in [tampered, future_schema] {
            assert_eq!(
                verify(&verifier, &serde_json::to_vec(&receipt).unwrap()),
                WasmReceiptRefusal::BadSignature
            );
        }
    }

    #[test]
    fn requires_one_exact_ordered_bounded_transcript() {
        let run = success(&NodeIdentity::generate());
        let [stdout, stderr, last] = <[JobEvent; 3]>::try_from(run.events.clone()).unwrap();
        let mut relabelled = stderr.clone();
        if let JobEvent::Output(chunk) = &mut relabelled {
            chunk.seq = 0;
        }
        let mut misnumbered = stdout.clone();
        if let JobEvent::Output(chunk) = &mut misnumbered {
            chunk.seq = 1;
        }
        let progress = JobEvent::Progress(ProgressUpdate {
            kind: "queued".into(),
            fraction: None,
            message: None,
        });

        for events in [
            vec![stderr.clone(), stdout.clone(), last.clone()],
            vec![relabelled, last.clone()],
            vec![misnumbered, stderr.clone(), last.clone()],
            vec![stdout.clone(), last.clone(), stderr.clone()],
            vec![stdout.clone(), stderr.clone()],
            vec![stdout.clone(), progress, last.clone()],
            vec![stdout.clone(), stderr.clone(), last.clone(), last.clone()],
            vec![stdout.clone(), stderr.clone(), stdout.clone(), last.clone()],
            vec![],
        ] {
            assert_eq!(
                run.with_events(events).unwrap_err(),
                WasmReceiptRefusal::Transcript
            );
        }

        // Dropped or altered output cannot match the signed commitment.
        let mut altered = stdout.clone();
        if let JobEvent::Output(chunk) = &mut altered {
            chunk.data = Bytes::from_static(b"43\n");
        }
        for events in [
            vec![stdout.clone(), last.clone()],
            vec![altered, stderr.clone(), last.clone()],
        ] {
            assert_eq!(
                run.with_events(events).unwrap_err(),
                WasmReceiptRefusal::CommitmentMismatch
            );
        }

        let raised = WasmReceiptVerifier::default().with_max_output_bytes(usize::MAX);
        assert_eq!(raised.max_output_bytes, MAX_OUTPUT_BYTES);
        let capped = WasmReceiptVerifier::default().with_max_output_bytes(2);
        assert_eq!(
            capped
                .verify(&run.worker, run.manifest_hash, &run.events, &run.receipt)
                .unwrap_err(),
            WasmReceiptRefusal::OutputTooLarge
        );
    }

    /// Committed output chunks and signed metric entries of one table case.
    type Outputs<'a> = &'a [&'a [u8]];
    type Metrics<'a> = &'a [(&'a str, &'a str)];

    #[test]
    fn completion_labels_must_match_worker_semantics() {
        let worker = NodeIdentity::generate();
        let full: &[&[u8]] = &[b"42\n", b""];
        let prefix: &[&[u8]] = &[b"42\n"];
        let none: &[&[u8]] = &[];
        let long_error = "e".repeat(JOB_RELAY_STREAM_MAX_REASON_BYTES + 1);
        use Completion::*;
        use WasmLimit::*;
        use WasmOutcome::{Failed, LimitReached, Succeeded};

        let admitted: &[(Outputs, Completion, Metrics, Option<&str>, WasmOutcome)] = &[
            (full, Stop, &[("exit_code", "0")], None, Succeeded),
            (
                full,
                Error,
                &[("exit_code", "3")],
                Some("wasm exit_code=3"),
                Failed { exit_code: Some(3) },
            ),
            (
                none,
                Error,
                &[],
                Some("WASM execution failed"),
                Failed { exit_code: None },
            ),
            (
                prefix,
                Error,
                &[("exit_code", "0")],
                Some("WASM result queue capacity exceeded"),
                Failed { exit_code: Some(0) },
            ),
            (
                none,
                Length,
                &[("limit_reason", "deadline")],
                None,
                LimitReached(Deadline),
            ),
            (
                none,
                Length,
                &[("limit_reason", "fuel")],
                None,
                LimitReached(Fuel),
            ),
            (
                none,
                Length,
                &[("limit_reason", "output")],
                None,
                LimitReached(Output),
            ),
            (
                prefix,
                Cancelled,
                &[("exit_code", "0")],
                None,
                WasmOutcome::Cancelled,
            ),
            (none, Cancelled, &[], None, WasmOutcome::Cancelled),
        ];
        for (outputs, completion, extra, error, outcome) in admitted {
            let run = signed(&worker, outputs, completion.clone(), extra, *error, |_| {});
            assert_eq!(
                run.verify().map(|v| v.outcome()),
                Ok(*outcome),
                "{completion:?} {extra:?}"
            );
        }

        let refused: &[(Outputs, Completion, Metrics, Option<&str>)] = &[
            (full, Stop, &[("exit_code", "3")], None),
            (full, Stop, &[], None),
            (full, Stop, &[("exit_code", "00")], None),
            (full, Stop, &[("exit_code", "+0")], None),
            (prefix, Stop, &[("exit_code", "0")], None),
            (none, Stop, &[("exit_code", "0")], None),
            (full, Stop, &[("exit_code", "0")], Some("error")),
            (
                full,
                Stop,
                &[("exit_code", "0"), ("limit_reason", "fuel")],
                None,
            ),
            (full, Length, &[("limit_reason", "fuel")], None),
            (none, Length, &[], None),
            (none, Length, &[("limit_reason", "sleep")], None),
            (
                none,
                Length,
                &[("limit_reason", "fuel"), ("exit_code", "0")],
                None,
            ),
            (none, Length, &[("limit_reason", "fuel")], Some("error")),
            (none, Cancelled, &[("limit_reason", "fuel")], None),
            (none, Cancelled, &[], Some("error")),
            (none, Error, &[], None),
            (none, Error, &[], Some("")),
            (none, Error, &[], Some(long_error.as_str())),
            (none, Error, &[("limit_reason", "fuel")], Some("error")),
            (full, Error, &[("exit_code", "0")], Some("error")),
            (full, Error, &[("exit_code", "-1")], Some("error")),
            (full, Error, &[("exit_code", "4294967296")], Some("error")),
            (full, Error, &[], Some("error")),
            (full, ToolCalls, &[("exit_code", "0")], None),
        ];
        for (outputs, completion, extra, error) in refused {
            let run = signed(&worker, outputs, completion.clone(), extra, *error, |_| {});
            assert_eq!(
                run.verify().map(|v| v.outcome()),
                Err(WasmReceiptRefusal::CompletionSemantics),
                "{completion:?} {extra:?} {error:?}"
            );
        }

        let resumable = signed(&worker, full, Stop, &[("exit_code", "0")], None, |result| {
            result.resumption = Some(ConversationToken {
                issuer: phase_protocol::PeerId("worker".into()),
                state: Bytes::new(),
                valid_until_unix_ms: 1,
            });
        });
        assert_eq!(
            resumable.verify().unwrap_err(),
            WasmReceiptRefusal::CompletionSemantics
        );
    }

    #[test]
    fn typed_entry_point_applies_the_same_caps_and_binding() {
        let worker = NodeIdentity::generate();
        let run = success(&worker);
        let typed = |verifier: &WasmReceiptVerifier, receipt: SignedReceipt<ProtocolResult>| {
            verifier
                .verify_receipt(&run.worker, run.manifest_hash, &run.events, receipt)
                .map(|verified| verified.outcome())
        };
        let verifier = WasmReceiptVerifier::default();
        assert_eq!(
            typed(&verifier, run.typed.clone()),
            Ok(WasmOutcome::Succeeded)
        );

        // The compact encoding is what is measured against the receipt bound.
        let exact = WasmReceiptVerifier::default().with_max_receipt_bytes(run.receipt.len());
        assert_eq!(typed(&exact, run.typed.clone()), Ok(WasmOutcome::Succeeded));
        let tight = WasmReceiptVerifier::default().with_max_receipt_bytes(run.receipt.len() - 1);
        assert_eq!(
            typed(&tight, run.typed.clone()),
            Err(WasmReceiptRefusal::ReceiptSize)
        );
        let mut oversized = run.typed.clone();
        oversized.result.metrics.extra.insert(
            "padding".into(),
            "p".repeat(JOB_RELAY_STREAM_MAX_RECEIPT_BYTES),
        );
        assert_eq!(
            typed(&verifier, oversized),
            Err(WasmReceiptRefusal::ReceiptSize)
        );

        let mut tampered = run.typed.clone();
        tampered.result.metrics.total_duration_ms += 1;
        let mut future_schema = run.typed.clone();
        future_schema.schema_version += 1;
        for receipt in [tampered, future_schema] {
            assert_eq!(
                typed(&verifier, receipt),
                Err(WasmReceiptRefusal::BadSignature)
            );
        }

        let other = NodeIdentity::generate();
        assert_eq!(
            typed(&verifier, success(&other).typed),
            Err(WasmReceiptRefusal::WrongWorker)
        );
        assert_eq!(
            verifier
                .verify_receipt(&run.worker, [8; 32], &run.events, run.typed.clone())
                .unwrap_err(),
            WasmReceiptRefusal::ManifestMismatch
        );
    }

    #[test]
    fn refusal_reasons_are_static_and_fit_a_relay_reason() {
        for refusal in [
            WasmReceiptRefusal::ReceiptSize,
            WasmReceiptRefusal::MalformedReceipt,
            WasmReceiptRefusal::BadSignature,
            WasmReceiptRefusal::WrongWorker,
            WasmReceiptRefusal::ManifestMismatch,
            WasmReceiptRefusal::Transcript,
            WasmReceiptRefusal::OutputTooLarge,
            WasmReceiptRefusal::CommitmentMismatch,
            WasmReceiptRefusal::ResultMismatch,
            WasmReceiptRefusal::CompletionSemantics,
        ] {
            let reason = refusal.to_string();
            assert!(!reason.is_empty() && reason.len() <= JOB_RELAY_STREAM_MAX_REASON_BYTES);
        }
    }
}
