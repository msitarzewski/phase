// SPDX-License-Identifier: Apache-2.0

//! Trusted Circle WASM compute over the workload-neutral Phase live relay.
//!
//! [`super::execution`] holds the pure admission and receipt checks. This
//! module is the I/O layer that serves and submits `JobSpec::Wasm` jobs over
//! `/phase/job-relay/2.0.0` between explicitly enrolled peers. `phase-net`
//! only ferries opaque bytes; everything WASM-specific stays here.
//!
//! - Default deny. A [`CircleWasmServer`] refuses every job until its
//!   operator-owned [`CircleWasmGrants`] share, name the submitter's Ed25519
//!   key and approve the exact module CID. Consuming capacity never installs
//!   a server or changes grants.
//! - No executable transfer. Only a content ID travels. The module must
//!   already be in the operator's local artifact store; the worker rehashes
//!   the exact bytes before Wasmtime sees them. Nothing is fetched.
//! - Bound, fresh requests. [`LiveJobAdmission`] checks the manifest
//!   signature (`verify_strict`, weak keys refused), its mandatory bounded
//!   TTL, and that the signer is the Noise-authenticated delivering peer. A
//!   bounded replay cache admits each signed manifest once until it expires.
//! - Server-side limits. Requests must state budgets within the operator's
//!   ceilings; the worker clamps again; Wasmtime enforces fuel, the epoch
//!   deadline, `StoreLimits` memory and stdout/stderr caps; and every job
//!   holds a permit from the worker's independent CPU pool.
//! - Live revocation. Each in-flight job watches the grants and re-checks
//!   them on a short interval. Withdrawing sharing, the submitter, the
//!   module, or the host's optional gate cancels the job: the runtime stops
//!   the guest at its next epoch/fuel yield, the CPU slot is released, and
//!   the revoked peer receives no further output.
//! - Privacy. Refusals are static strings and telemetry is counts only:
//!   never guest input or output, module CIDs, keys, PeerIds or addresses.
//!   A peer that does not currently hold a grant is refused before its
//!   manifest is parsed, always with the same "not authorized", so it cannot
//!   tell whether this node shares, which modules it approved or its
//!   ceilings. A server in Tor or privacy mode refuses all work.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use futures_util::StreamExt;
use phase_artifact_server::BlobId;
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_net::protocol::{
    JOB_RELAY_STREAM_MAX_DEADLINE_AHEAD_MS, JOB_RELAY_STREAM_MAX_IDLE_TIMEOUT_MS,
    JOB_RELAY_STREAM_MIN_IDLE_TIMEOUT_MS,
};
use phase_net::{
    libp2p_identity, Discovery, JobRelayStreamControl, JobRelayStreamControlKind,
    JobRelayStreamFrame, JobRelayStreamFrameKind, JobRelayStreamHandler, JobRelayStreamOpen,
    PeerId, JOB_RELAY_STREAM_SCHEMA_VERSION,
};
use phase_protocol::{
    Completion, JobEvent, JobResult, JobSpec, ProgressUpdate, SignedReceipt, WasmJobSpec, Worker,
    WorkerError,
};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::time::{timeout_at, Instant};
use tracing::debug;

use super::execution::{
    ed25519_peer_id, LiveJobAdmission, LiveJobRefusal, WasmLimit, WasmOutcome, WasmReceiptRefusal,
    WasmReceiptVerifier,
};
use crate::wasm::runtime::MAX_INPUT_BYTES;
use crate::worker::{WasmtimeWorker, WorkerSecurityConfig};

/// Longest manifest lifetime a requester may sign. Equal to the remote TTL
/// ceiling `phase-manifest` enforces on every serving node.
pub const CIRCLE_MAX_MANIFEST_TTL: Duration = Duration::from_secs(15 * 60);
/// Default manifest lifetime: long enough for modest clock skew, short
/// enough that a captured manifest is soon useless.
pub const CIRCLE_DEFAULT_MANIFEST_TTL: Duration = Duration::from_secs(2 * 60);
/// How often an in-flight job re-checks its authorization, in addition to
/// reacting to every grant change immediately.
pub const CIRCLE_REVOCATION_RECHECK: Duration = Duration::from_millis(100);

/// Signed manifests remembered for replay refusal. Full means busy, never
/// eviction of an unexpired entry. Each granted submitter may hold an equal
/// share, so no member (or group of members) can lock out the rest of the
/// circle; a sole submitter may use all of it. A busy refusal is retryable
/// once older manifests expire, and a shorter manifest TTL raises the rate.
const REPLAY_CACHE_CAPACITY: usize = 8192;
/// Entries outlive their manifest's expiry by this margin, so millisecond
/// rounding can never readmit a manifest admission still accepts.
const REPLAY_RETENTION_MARGIN_MS: i64 = 1_000;
/// Extra requester-side wall time beyond the guest budget for admission,
/// module load, signing and the receipt round trip.
const RELAY_GRACE: Duration = Duration::from_secs(30);
/// Bound on keepalive frames a requester accepts for one job. The relay
/// deadline bounds them too; this caps a misbehaving worker sooner.
const MAX_KEEPALIVES: u32 = 8192;
const KEEPALIVE_KIND: &str = "keepalive";
const PRIVACY_FILE_LIMIT: u64 = 64 * 1024;

// Static refusal and failure reasons. They never echo peer-supplied bytes,
// keys, CIDs or addresses, and each fits a live-relay reason. Admission
// refusals reuse `LiveJobRefusal`'s messages.
/// Refusal while the serving host is in Tor or privacy mode.
pub const PRIVACY_MODE_REASON: &str = "WASM sharing is disabled in Tor / privacy mode";
/// Refusal of a signed manifest that was already admitted once.
pub const REPLAY_REASON: &str = "remote manifest replay rejected";
/// Refusal while the replay cache holds its maximum of unexpired entries.
pub const REPLAY_FULL_REASON: &str = "busy: replay cache full";
/// Refusal while every slot of the worker's CPU pool is busy.
pub const BUSY_REASON: &str = "busy: WASM CPU slots are full";
/// Refusal of an approved module that is not in the local artifact store.
/// It is never fetched from the requester or anywhere else.
pub const UNAVAILABLE_REASON: &str = "approved WASM module is unavailable on this node";
/// Any other worker refusal before execution.
pub const WORKER_REFUSED_REASON: &str = "WASM worker refused the job";
/// Failure of an accepted job whose authorization was withdrawn mid-run.
pub const REVOKED_REASON: &str = "Trusted Circle WASM authorization revoked by operator";
const NO_TERMINAL_REASON: &str = "WASM worker ended without a terminal result";
const NO_RECEIPT_REASON: &str = "WASM worker produced no receipt";
const DEADLINE_REASON: &str = "remote WASM job deadline reached";

// ---------------------------------------------------------------------------
// Operator policy and live grants
// ---------------------------------------------------------------------------

/// One snapshot of the operator's Trusted Circle WASM serving policy.
///
/// Nothing is shared unless `share_wasm` is set; the submitter and module
/// lists are exact allowlists with no wildcard form. Build it from a
/// validated [`crate::config::Config`] with
/// [`crate::config::Config::circle_wasm_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircleWasmPolicy {
    /// Explicit operator consent to serve Trusted Circle peers.
    pub share_wasm: bool,
    /// Lowercase-hex Ed25519 keys allowed to submit WASM jobs.
    pub submitters: Vec<String>,
    /// Exact module content IDs approved for remote execution.
    pub approved_module_cids: Vec<BlobId>,
    /// Ceiling on a remote job's guest memory.
    pub max_memory_bytes: u64,
    /// Ceiling on a remote job's guest execution time.
    pub max_duration: Duration,
}

impl Default for CircleWasmPolicy {
    fn default() -> Self {
        let ceilings = WorkerSecurityConfig::default();
        Self {
            share_wasm: false,
            submitters: Vec::new(),
            approved_module_cids: Vec::new(),
            max_memory_bytes: ceilings.max_memory_bytes,
            max_duration: ceilings.max_duration,
        }
    }
}

impl CircleWasmPolicy {
    /// The default-deny policy: shares nothing with anyone.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Worker admission scope for this snapshot. Empty (deny everything)
    /// unless sharing is on. Never honors the unauthenticated escape hatch.
    pub fn worker_security(&self) -> WorkerSecurityConfig {
        let (authorized_submitters, approved_module_cids) = if self.share_wasm {
            (self.submitters.clone(), self.approved_module_cids.clone())
        } else {
            (Vec::new(), Vec::new())
        };
        WorkerSecurityConfig {
            authorized_submitters,
            allow_unauthenticated: false,
            approved_module_cids,
            max_memory_bytes: self.max_memory_bytes,
            max_duration: self.max_duration,
        }
    }

    /// Whether this snapshot still permits `signer_hex` to run `module`.
    pub fn permits(&self, signer_hex: &str, module: &BlobId) -> bool {
        self.share_wasm
            && self
                .submitters
                .iter()
                .any(|key| key.eq_ignore_ascii_case(signer_hex))
            && self.approved_module_cids.contains(module)
    }
}

/// Live, revocable Trusted Circle grants. Clones share one state; every
/// change is observed immediately by in-flight jobs, which are cancelled if
/// the change withdraws their authorization.
#[derive(Clone)]
pub struct CircleWasmGrants {
    sender: Arc<watch::Sender<CircleWasmPolicy>>,
}

impl fmt::Debug for CircleWasmGrants {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let policy = self.sender.borrow();
        f.debug_struct("CircleWasmGrants")
            .field("share_wasm", &policy.share_wasm)
            .field("submitters", &policy.submitters.len())
            .field("approved_modules", &policy.approved_module_cids.len())
            .finish()
    }
}

impl Default for CircleWasmGrants {
    fn default() -> Self {
        Self::new(CircleWasmPolicy::disabled())
    }
}

impl CircleWasmGrants {
    pub fn new(policy: CircleWasmPolicy) -> Self {
        let (sender, _) = watch::channel(policy);
        Self {
            sender: Arc::new(sender),
        }
    }

    pub fn snapshot(&self) -> CircleWasmPolicy {
        self.sender.borrow().clone()
    }

    /// Replace the whole policy, e.g. after the operator's config changed.
    pub fn replace(&self, policy: CircleWasmPolicy) {
        self.sender.send_replace(policy);
    }

    /// Turn sharing on or off without touching the allowlists.
    pub fn set_sharing(&self, enabled: bool) {
        self.sender
            .send_modify(|policy| policy.share_wasm = enabled);
    }

    /// Withdraw one submitter's grant. Returns whether it was present.
    pub fn revoke_submitter(&self, key_hex: &str) -> bool {
        let mut removed = false;
        self.sender.send_modify(|policy| {
            let before = policy.submitters.len();
            policy
                .submitters
                .retain(|key| !key.eq_ignore_ascii_case(key_hex));
            removed = policy.submitters.len() != before;
        });
        removed
    }

    /// Grant one submitter, validated exactly like a configured key
    /// (canonical lowercase hex, valid point, not weak).
    pub fn enroll_submitter(&self, key_hex: &str) -> anyhow::Result<()> {
        crate::config::validate_submitter_keys("submitter", &[key_hex.to_string()])?;
        self.sender.send_modify(|policy| {
            if !policy.submitters.iter().any(|key| key == key_hex) {
                policy.submitters.push(key_hex.to_string());
            }
        });
        Ok(())
    }

    /// Withdraw approval for one module. Returns whether it was present.
    pub fn revoke_module(&self, module: &BlobId) -> bool {
        let mut removed = false;
        self.sender.send_modify(|policy| {
            let before = policy.approved_module_cids.len();
            policy.approved_module_cids.retain(|cid| cid != module);
            removed = policy.approved_module_cids.len() != before;
        });
        removed
    }

    /// Re-read the operator config at `config_path` and apply its Trusted
    /// Circle policy. An unreadable or invalid config applies the disabled
    /// policy (cancelling in-flight jobs) and returns the error: sharing
    /// stays off until the operator fixes it. Returns whether the grants
    /// changed; an unchanged policy does not disturb in-flight jobs.
    pub fn reload_from(&self, config_path: &Path) -> anyhow::Result<bool> {
        let loaded =
            crate::config::Config::load(config_path).and_then(|config| config.circle_wasm_policy());
        let (next, outcome) = match loaded {
            Ok(policy) => (policy, Ok(())),
            Err(error) => (CircleWasmPolicy::disabled(), Err(error)),
        };
        let changed = self.sender.send_if_modified(|current| {
            let changed = *current != next;
            if changed {
                *current = next;
            }
            changed
        });
        outcome.map(|()| changed)
    }

    fn subscribe(&self) -> watch::Receiver<CircleWasmPolicy> {
        self.sender.subscribe()
    }
}

/// When a host gate is consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircleGateStage {
    /// Before a job is admitted. `false` refuses it as unauthorized.
    Admission,
    /// While an admitted job runs, on every re-check. `false` cancels it.
    Running,
}

/// Additional live host gate, called with the submitter's lowercase hex key.
/// A host uses it to require its own Trusted Circle enrollment and to honor
/// pause policies; the stage lets conditions that a running guest itself
/// affects, such as temperature, decide admission only.
pub type CircleAdmissionGate = Arc<dyn Fn(&str, CircleGateStage) -> bool + Send + Sync>;

// ---------------------------------------------------------------------------
// Metadata-only telemetry
// ---------------------------------------------------------------------------

/// Anonymous Trusted Circle WASM activity. Counts only: no module CIDs,
/// input, output, keys, PeerIds or addresses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CircleWasmActivity {
    pub sharing_enabled: bool,
    pub active_jobs: usize,
    pub max_slots: usize,
    pub accepted_jobs: u64,
    pub completed_jobs: u64,
    pub failed_jobs: u64,
    pub cancelled_jobs: u64,
    pub revoked_jobs: u64,
    pub refused_jobs: u64,
}

#[derive(Default)]
struct Counters {
    active: AtomicUsize,
    accepted: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    revoked: AtomicU64,
    refused: AtomicU64,
}

impl Counters {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Holds one active-job count for as long as a job is being served.
struct ActiveJob<'a>(&'a AtomicUsize);

impl<'a> ActiveJob<'a> {
    fn start(active: &'a AtomicUsize) -> Self {
        active.fetch_add(1, Ordering::AcqRel);
        Self(active)
    }
}

impl Drop for ActiveJob<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// ---------------------------------------------------------------------------
// Replay refusal
// ---------------------------------------------------------------------------

/// Signer plus manifest hash. The manifest hash covers payload and validity
/// window but not the signer, so both are needed to identify one request.
type ReplayKey = (String, [u8; 32]);

#[derive(Default)]
struct ReplayCache {
    expires_at_ms: Mutex<HashMap<ReplayKey, i64>>,
}

impl ReplayCache {
    /// Reserve a signed manifest for one execution until it expires.
    fn reserve(
        &self,
        key: ReplayKey,
        expires_at_ms: i64,
        granted_submitters: usize,
    ) -> Result<(), &'static str> {
        let now = Utc::now().timestamp_millis();
        let mut entries = self
            .expires_at_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, expiry| *expiry > now);
        if entries.contains_key(&key) {
            return Err(REPLAY_REASON);
        }
        let per_signer = REPLAY_CACHE_CAPACITY / granted_submitters.max(1);
        let held_by_signer = entries
            .keys()
            .filter(|(signer, _)| *signer == key.0)
            .count();
        if entries.len() >= REPLAY_CACHE_CAPACITY || held_by_signer >= per_signer {
            return Err(REPLAY_FULL_REASON);
        }
        entries.insert(
            key,
            expires_at_ms.saturating_add(REPLAY_RETENTION_MARGIN_MS),
        );
        Ok(())
    }

    /// Return a reservation for a job that never started, so a request
    /// refused as busy can be retried with the same manifest.
    fn release(&self, key: &ReplayKey) {
        self.expires_at_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }
}

// ---------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------

/// Serves `JobSpec::Wasm` jobs from enrolled Trusted Circle peers.
///
/// The server owns no CPU pool of its own: every job runs on a clone of the
/// supplied [`WasmtimeWorker`], whose clones share one execution semaphore.
/// A host that also runs local WASM can therefore hand the same worker to
/// both paths and keep a single independent CPU pool.
pub struct CircleWasmServer {
    worker: WasmtimeWorker,
    grants: CircleWasmGrants,
    gate: Option<CircleAdmissionGate>,
    privacy_mode: bool,
    replay: ReplayCache,
    counters: Counters,
}

impl fmt::Debug for CircleWasmServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircleWasmServer")
            .field("grants", &self.grants)
            .field("gated", &self.gate.is_some())
            .field("privacy_mode", &self.privacy_mode)
            .finish_non_exhaustive()
    }
}

/// A request that passed every admission check and holds a replay
/// reservation.
struct Admitted {
    job: phase_protocol::SignedManifest<JobSpec>,
    policy: CircleWasmPolicy,
    signer_hex: String,
    module: BlobId,
    replay_key: ReplayKey,
}

impl CircleWasmServer {
    /// `worker` must be configured with the operator's local artifact store.
    /// Its own security scope is ignored: each job runs on a clone scoped to
    /// the live grants at admission.
    pub fn new(worker: WasmtimeWorker, grants: CircleWasmGrants) -> Self {
        Self {
            worker,
            grants,
            gate: None,
            privacy_mode: false,
            replay: ReplayCache::default(),
            counters: Counters::default(),
        }
    }

    pub fn with_admission_gate(mut self, gate: CircleAdmissionGate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Refuse every job when the host runs in Tor or privacy mode.
    pub fn with_privacy_mode(mut self, active: bool) -> Self {
        self.privacy_mode = active;
        self
    }

    pub fn grants(&self) -> &CircleWasmGrants {
        &self.grants
    }

    pub fn activity(&self) -> CircleWasmActivity {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        CircleWasmActivity {
            sharing_enabled: !self.privacy_mode && self.grants.snapshot().share_wasm,
            active_jobs: self.counters.active.load(Ordering::Acquire),
            max_slots: self.worker.capacity_hint(),
            accepted_jobs: load(&self.counters.accepted),
            completed_jobs: load(&self.counters.completed),
            failed_jobs: load(&self.counters.failed),
            cancelled_jobs: load(&self.counters.cancelled),
            revoked_jobs: load(&self.counters.revoked),
            refused_jobs: load(&self.counters.refused),
        }
    }

    /// Install this server as `discovery`'s live-relay handler. Fails closed
    /// in Tor mode, when this server or this host is in privacy mode
    /// ([`privacy_mode_detected`], checked here for every caller), and on
    /// platforms where serving is withheld ([`sharing_platform_supported`]).
    /// A host that also
    /// serves other workloads should route by kind with
    /// [`Self::relay_stream_handler`] instead.
    pub async fn install(self: &Arc<Self>, discovery: &Discovery) -> anyhow::Result<()> {
        sharing_platform_supported().map_err(anyhow::Error::msg)?;
        let reachability = discovery.reachability_snapshot().await?;
        anyhow::ensure!(
            !self.privacy_mode && !privacy_mode_detected() && !reachability.tor_socks5_active,
            "{PRIVACY_MODE_REASON}"
        );
        discovery.set_job_relay_stream_handler(Some(self.relay_stream_handler()))
    }

    /// A `phase-net` live-relay handler backed by this server.
    pub fn relay_stream_handler(self: &Arc<Self>) -> JobRelayStreamHandler {
        let server = Arc::clone(self);
        Arc::new(move |peer, open, controls, frames| {
            let server = Arc::clone(&server);
            Box::pin(async move { server.serve(peer, open, controls, frames).await })
        })
    }

    /// Serve one live-relay stream from the transport-authenticated
    /// `delivering_peer`. Emits the decision, the WASM transcript, then the
    /// signed receipt; or a refusal or failure with a static reason.
    pub async fn serve(
        &self,
        delivering_peer: PeerId,
        open: JobRelayStreamOpen,
        mut controls: mpsc::Receiver<JobRelayStreamControl>,
        frames: mpsc::Sender<JobRelayStreamFrame>,
    ) {
        let deadline = relay_deadline(open.deadline_unix_ms);
        let mut replies = RelayReplies::new(frames, open.job_id, deadline);
        let admitted = match self.admit(&delivering_peer, &open) {
            Ok(admitted) => admitted,
            Err(reason) => {
                Counters::bump(&self.counters.refused);
                debug!(reason = %reason, "Trusted Circle WASM job refused");
                replies.refuse(reason).await;
                return;
            }
        };
        let Admitted {
            job,
            policy,
            signer_hex,
            module,
            replay_key,
        } = admitted;

        let worker = self.worker.clone().with_security(policy.worker_security());
        let (handle, mut stream) = match worker.execute(job).await {
            Ok(execution) => execution,
            Err(error) => {
                // The job never started: let the same manifest be retried.
                self.replay.release(&replay_key);
                Counters::bump(&self.counters.refused);
                let reason = worker_refusal(&error);
                debug!(reason = %reason, "Trusted Circle WASM job refused by worker");
                replies.refuse(reason).await;
                return;
            }
        };
        // Dropping this task (for example when phase-net aborts it) drops
        // the handle and stream, which the worker treats as cancellation.
        let _active = ActiveJob::start(&self.counters.active);
        Counters::bump(&self.counters.accepted);
        let mut grants = self.grants.subscribe();
        let mut revoked = false;
        match self
            .publish(
                &mut replies,
                &mut grants,
                &signer_hex,
                &module,
                JobRelayStreamFrameKind::Accepted,
            )
            .await
        {
            Publication::Sent => {}
            // Drained below, then refused once the guest has stopped.
            Publication::Revoked => {
                revoked = true;
                handle.cancel();
            }
            Publication::RequesterGone => {
                handle.cancel();
                Counters::bump(&self.counters.cancelled);
                return;
            }
        }

        let keepalive_every = keepalive_interval(open.idle_timeout_ms);
        let mut keepalive =
            tokio::time::interval_at(Instant::now() + keepalive_every, keepalive_every);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut recheck = tokio::time::interval(CIRCLE_REVOCATION_RECHECK);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut controls_open = true;
        let mut requester_gone = false;
        let mut saw_output = false;
        let mut terminal = false;

        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    handle.cancel();
                    Counters::bump(&self.counters.failed);
                    replies.refuse(DEADLINE_REASON).await;
                    return;
                }
                changed = grants.changed(), if !revoked => {
                    if changed.is_err() || !self.authorized_now(&signer_hex, &module) {
                        revoked = true;
                        handle.cancel();
                    }
                }
                _ = recheck.tick(), if !revoked => {
                    if !self.authorized_now(&signer_hex, &module) {
                        revoked = true;
                        handle.cancel();
                    }
                }
                control = controls.recv(), if controls_open => {
                    match control.map(|control| control.kind) {
                        Some(JobRelayStreamControlKind::Cancel { .. }) => handle.cancel(),
                        // The requester left (or acknowledged prematurely,
                        // which phase-net already refuses): stop the guest.
                        Some(JobRelayStreamControlKind::ReceiptAck) | None => {
                            controls_open = false;
                            requester_gone = true;
                            handle.cancel();
                        }
                    }
                }
                event = stream.next() => {
                    let Some(event) = event else {
                        break;
                    };
                    let is_final = matches!(event, JobEvent::Final { .. });
                    // Output after revocation or departure is withheld; the
                    // batch worker emits no progress of its own.
                    let releasable = is_final || matches!(event, JobEvent::Output(_));
                    if releasable && !revoked && !requester_gone {
                        saw_output |= !is_final;
                        match self
                            .publish_event(
                                &mut replies,
                                &mut grants,
                                &signer_hex,
                                &module,
                                &event,
                                is_final,
                            )
                            .await
                        {
                            Publication::Sent => {}
                            Publication::Revoked => {
                                revoked = true;
                                handle.cancel();
                            }
                            Publication::RequesterGone => {
                                requester_gone = true;
                                handle.cancel();
                            }
                        }
                    }
                    if is_final {
                        terminal = true;
                        break;
                    }
                }
                _ = keepalive.tick(), if !revoked && !requester_gone && !saw_output => {
                    match self
                        .publish_event(
                            &mut replies,
                            &mut grants,
                            &signer_hex,
                            &module,
                            &keepalive_event(),
                            false,
                        )
                        .await
                    {
                        Publication::Sent => {}
                        Publication::Revoked => {
                            revoked = true;
                            handle.cancel();
                        }
                        Publication::RequesterGone => {
                            requester_gone = true;
                            handle.cancel();
                        }
                    }
                }
            }
        }

        if revoked {
            // The terminal event arrives only after the guest has stopped
            // and the worker released its CPU slot.
            Counters::bump(&self.counters.revoked);
            debug!("Trusted Circle WASM job cancelled by revocation");
            replies.refuse(REVOKED_REASON).await;
            return;
        }
        if requester_gone {
            Counters::bump(&self.counters.cancelled);
            return;
        }
        if !terminal {
            Counters::bump(&self.counters.failed);
            replies.refuse(NO_TERMINAL_REASON).await;
            return;
        }
        let receipt = match timeout_at(deadline, handle.finish()).await {
            Ok(Ok(receipt)) => receipt,
            Ok(Err(_)) | Err(_) => {
                Counters::bump(&self.counters.failed);
                replies.refuse(NO_RECEIPT_REASON).await;
                return;
            }
        };
        let Ok(payload) = serde_json::to_vec(&receipt) else {
            Counters::bump(&self.counters.failed);
            replies.refuse(NO_RECEIPT_REASON).await;
            return;
        };
        let kind = JobRelayStreamFrameKind::Receipt { payload };
        match self
            .publish(&mut replies, &mut grants, &signer_hex, &module, kind)
            .await
        {
            Publication::Revoked => {
                Counters::bump(&self.counters.revoked);
                replies.refuse(REVOKED_REASON).await;
            }
            Publication::Sent | Publication::RequesterGone => match &receipt.result.completion {
                Completion::Stop => Counters::bump(&self.counters.completed),
                Completion::Cancelled => Counters::bump(&self.counters.cancelled),
                _ => Counters::bump(&self.counters.failed),
            },
        }
    }

    /// Publish one frame unless authorization is withdrawn first. Authority
    /// is checked before the send and raced against it, so a frame waiting
    /// on a requester that stopped reading is dropped on revocation, never
    /// released after it (`mpsc::Sender::send` delivers nothing when it
    /// loses a `select!`).
    async fn publish(
        &self,
        replies: &mut RelayReplies,
        grants: &mut watch::Receiver<CircleWasmPolicy>,
        signer_hex: &str,
        module: &BlobId,
        kind: JobRelayStreamFrameKind,
    ) -> Publication {
        tokio::select! {
            biased;
            () = self.until_unauthorized(grants, signer_hex, module) => Publication::Revoked,
            sent = replies.send(kind) => {
                if sent {
                    Publication::Sent
                } else {
                    Publication::RequesterGone
                }
            }
        }
    }

    /// [`Self::publish`] for one worker event. An event that cannot be
    /// encoded ends the stream as undeliverable.
    async fn publish_event(
        &self,
        replies: &mut RelayReplies,
        grants: &mut watch::Receiver<CircleWasmPolicy>,
        signer_hex: &str,
        module: &BlobId,
        event: &JobEvent,
        terminal: bool,
    ) -> Publication {
        let Ok(payload) = serde_json::to_vec(event) else {
            return Publication::RequesterGone;
        };
        let kind = JobRelayStreamFrameKind::Event { payload, terminal };
        self.publish(replies, grants, signer_hex, module, kind)
            .await
    }

    /// Resolve once `signer_hex` may no longer run `module` here: at once if
    /// that is already so, on a grant change that withdraws it, or within
    /// [`CIRCLE_REVOCATION_RECHECK`] of a host gate closing (gates have no
    /// change signal).
    async fn until_unauthorized(
        &self,
        grants: &mut watch::Receiver<CircleWasmPolicy>,
        signer_hex: &str,
        module: &BlobId,
    ) {
        while self.authorized_now(signer_hex, module) {
            tokio::select! {
                changed = grants.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(CIRCLE_REVOCATION_RECHECK) => {}
            }
        }
    }

    /// Whether `peer` may submit right now: sharing is on, not in privacy
    /// mode, and the peer's own Noise-authenticated key holds a grant and
    /// passes the host gate. Cheap and payload-free, so a host can route a
    /// stranger exactly as a node that does not share would.
    pub fn accepts_peer(&self, peer: &PeerId) -> bool {
        !self.privacy_mode
            && self
                .granted_peer_key(peer, &self.grants.snapshot())
                .is_some()
    }

    /// The granted submitter key `peer` authenticates as, if any.
    fn granted_peer_key(&self, peer: &PeerId, policy: &CircleWasmPolicy) -> Option<String> {
        if !policy.share_wasm {
            return None;
        }
        let key_hex = peer_key_hex(peer)?;
        let granted = policy
            .submitters
            .iter()
            .any(|granted| granted.eq_ignore_ascii_case(&key_hex));
        let gate_open = || {
            self.gate
                .as_ref()
                .is_none_or(|gate| gate(&key_hex, CircleGateStage::Admission))
        };
        (granted && gate_open()).then_some(key_hex)
    }

    /// Every admission check, then the replay reservation. A peer without a
    /// current grant is refused first, before any parsing or signature work,
    /// with one static reason whatever it sent and whether or not this node
    /// shares. Only granted peers learn more specific reasons.
    fn admit(
        &self,
        delivering_peer: &PeerId,
        open: &JobRelayStreamOpen,
    ) -> Result<Admitted, String> {
        let policy = self.grants.snapshot();
        if self.granted_peer_key(delivering_peer, &policy).is_none() {
            return Err(LiveJobRefusal::Unauthorized.to_string());
        }
        if self.privacy_mode {
            return Err(PRIVACY_MODE_REASON.to_string());
        }
        let admission = LiveJobAdmission::new(policy.worker_security());
        // Admission binds the strictly verified signer to the delivering
        // peer, so the signer is the granted key checked above.
        let admitted = admission
            .admit(delivering_peer, open.job_id, &open.payload)
            .map_err(|refusal| refusal.to_string())?;
        let signer_hex = admitted
            .manifest()
            .verifying_key()
            .map(|key| hex::encode(key.as_bytes()))
            .ok_or_else(|| LiveJobRefusal::BadManifest.to_string())?;
        let expires_at_ms = admitted
            .manifest()
            .expires_at
            .map(|expires_at| expires_at.timestamp_millis())
            .ok_or_else(|| LiveJobRefusal::BadManifest.to_string())?;
        let replay_key = (signer_hex.clone(), admitted.manifest_hash());
        self.replay
            .reserve(replay_key.clone(), expires_at_ms, policy.submitters.len())
            .map_err(str::to_string)?;
        let module = admitted.module_cid().clone();
        Ok(Admitted {
            job: admitted.into_manifest(),
            policy,
            signer_hex,
            module,
            replay_key,
        })
    }

    fn authorized_now(&self, signer_hex: &str, module: &BlobId) -> bool {
        !self.privacy_mode
            && self.grants.snapshot().permits(signer_hex, module)
            && self
                .gate
                .as_ref()
                .is_none_or(|gate| gate(signer_hex, CircleGateStage::Running))
    }
}

fn worker_refusal(error: &WorkerError) -> &'static str {
    match error {
        WorkerError::Capacity => BUSY_REASON,
        WorkerError::ArtifactUnavailable(_) => UNAVAILABLE_REASON,
        _ => WORKER_REFUSED_REASON,
    }
}

fn keepalive_event() -> JobEvent {
    JobEvent::Progress(ProgressUpdate {
        kind: KEEPALIVE_KIND.to_string(),
        fraction: None,
        message: None,
    })
}

fn keepalive_interval(idle_timeout_ms: u64) -> Duration {
    Duration::from_millis((idle_timeout_ms / 2).max(50))
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn relay_deadline(deadline_unix_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(deadline_unix_ms.saturating_sub(unix_now_ms()))
}

/// Sequenced server frames for one stream. Every send is bounded by the
/// stream's deadline; a failed send means the requester side is gone.
struct RelayReplies {
    frames: mpsc::Sender<JobRelayStreamFrame>,
    job_id: [u8; 32],
    next_sequence: u64,
    deadline: Instant,
}

impl RelayReplies {
    fn new(frames: mpsc::Sender<JobRelayStreamFrame>, job_id: [u8; 32], deadline: Instant) -> Self {
        Self {
            frames,
            job_id,
            next_sequence: 0,
            deadline,
        }
    }

    async fn send(&mut self, kind: JobRelayStreamFrameKind) -> bool {
        let frame = JobRelayStreamFrame {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: self.job_id,
            sequence: self.next_sequence,
            kind,
        };
        let sent = matches!(
            timeout_at(self.deadline, self.frames.send(frame)).await,
            Ok(Ok(()))
        );
        if sent {
            self.next_sequence += 1;
        }
        sent
    }

    /// A refusal before acceptance, a failure after it.
    async fn refuse(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        let kind = if self.next_sequence == 0 {
            JobRelayStreamFrameKind::Rejected { reason }
        } else {
            JobRelayStreamFrameKind::Failed { reason }
        };
        self.send(kind).await;
    }
}

/// How publishing one frame ended.
enum Publication {
    Sent,
    /// The requester side is gone, or the stream deadline passed.
    RequesterGone,
    /// Authorization was withdrawn first; the frame was not delivered.
    Revoked,
}

// ---------------------------------------------------------------------------
// Requesting
// ---------------------------------------------------------------------------

/// One Trusted Circle WASM request. Budgets are explicit and must fit the
/// serving operator's ceilings; the server refuses rather than clamps them.
#[derive(Clone)]
pub struct CircleWasmRequest {
    pub module_cid: BlobId,
    pub input: Vec<u8>,
    pub max_duration: Duration,
    pub max_memory_bytes: u64,
    pub manifest_ttl: Duration,
    pub idle_timeout: Duration,
}

impl fmt::Debug for CircleWasmRequest {
    // Omits the input so guest data never lands in logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircleWasmRequest")
            .field("module_cid", &self.module_cid)
            .field("input_bytes", &self.input.len())
            .field("max_duration", &self.max_duration)
            .field("max_memory_bytes", &self.max_memory_bytes)
            .field("manifest_ttl", &self.manifest_ttl)
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

impl CircleWasmRequest {
    /// 30 s, 64 MiB, a two-minute manifest and a 30 s idle bound.
    pub fn new(module_cid: BlobId, input: Vec<u8>) -> Self {
        Self {
            module_cid,
            input,
            max_duration: Duration::from_secs(30),
            max_memory_bytes: 64 * 1024 * 1024,
            manifest_ttl: CIRCLE_DEFAULT_MANIFEST_TTL,
            idle_timeout: Duration::from_secs(30),
        }
    }

    fn validate(&self) -> Result<(), CircleWasmError> {
        let ceilings = WorkerSecurityConfig::default();
        let idle_ms = u64::try_from(self.idle_timeout.as_millis()).unwrap_or(u64::MAX);
        let checks = [
            (self.input.len() <= MAX_INPUT_BYTES, "input exceeds limit"),
            (
                !self.max_duration.is_zero() && self.max_duration <= ceilings.max_duration,
                "max_duration out of range",
            ),
            (
                (1..=ceilings.max_memory_bytes).contains(&self.max_memory_bytes),
                "max_memory_bytes out of range",
            ),
            (
                self.manifest_ttl >= Duration::from_secs(1)
                    && self.manifest_ttl <= CIRCLE_MAX_MANIFEST_TTL,
                "manifest_ttl out of range",
            ),
            (
                (JOB_RELAY_STREAM_MIN_IDLE_TIMEOUT_MS..=JOB_RELAY_STREAM_MAX_IDLE_TIMEOUT_MS)
                    .contains(&idle_ms),
                "idle_timeout out of range",
            ),
        ];
        match checks.into_iter().find(|(ok, _)| !ok) {
            Some((_, reason)) => Err(CircleWasmError::InvalidRequest(reason)),
            None => Ok(()),
        }
    }
}

/// Why a Trusted Circle WASM request produced no verified result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CircleWasmError {
    #[error("requester identity is not the transport identity")]
    IdentityMismatch,
    /// This host runs in Tor or privacy mode, so it never dials a circle
    /// peer; nothing was signed or sent.
    #[error("Trusted Circle requests are disabled in Tor / privacy mode")]
    PrivacyMode,
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    /// The worker refused before accepting the job.
    #[error("refused by worker: {0}")]
    Refused(String),
    /// The worker accepted the job but ended it without a verifiable
    /// result (revocation, deadline, busy after accept).
    #[error("worker failed the job: {0}")]
    Failed(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    #[error("receipt verification failed: {0}")]
    Verification(WasmReceiptRefusal),
}

/// A result whose receipt was verified against the worker's PeerId, the
/// dispatched manifest hash and the replayed output commitment.
#[derive(Clone)]
pub struct CircleWasmReport {
    pub job_id: [u8; 32],
    pub module_cid: BlobId,
    pub outcome: WasmOutcome,
    /// Guest stdout, only when the job succeeded.
    pub stdout: Option<Vec<u8>>,
    /// Guest stderr, only when the job succeeded.
    pub stderr: Option<Vec<u8>>,
    pub receipt: SignedReceipt<JobResult>,
}

impl fmt::Debug for CircleWasmReport {
    // Omits output bytes so guest results never land in logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircleWasmReport")
            .field("job_id", &hex::encode(self.job_id))
            .field("module_cid", &self.module_cid)
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

impl CircleWasmReport {
    pub fn is_success(&self) -> bool {
        self.outcome == WasmOutcome::Succeeded
    }

    /// SHA-256 commitment over the ordered output chunks, as signed.
    pub fn output_commitment(&self) -> [u8; 32] {
        self.receipt.result.output_commitment
    }

    /// Stable lowercase label for the verified outcome.
    pub fn outcome_label(&self) -> &'static str {
        outcome_label(self.outcome)
    }
}

/// Stable lowercase label for a verified WASM outcome.
pub fn outcome_label(outcome: WasmOutcome) -> &'static str {
    match outcome {
        WasmOutcome::Succeeded => "succeeded",
        WasmOutcome::Failed { .. } => "failed",
        WasmOutcome::LimitReached(WasmLimit::Deadline) => "limit_deadline",
        WasmOutcome::LimitReached(WasmLimit::Fuel) => "limit_fuel",
        WasmOutcome::LimitReached(WasmLimit::Output) => "limit_output",
        WasmOutcome::Cancelled => "cancelled",
    }
}

/// Submit one approved-module WASM job to `worker` and return its verified
/// result. `identity` must be the identity `discovery` authenticates with,
/// because the server binds the manifest signer to the delivering PeerId.
/// When `cancel` resolves the job is cancelled; the worker then returns a
/// signed `Cancelled` receipt, which is verified like any other. Refused
/// with [`CircleWasmError::PrivacyMode`] before anything is signed or sent
/// when this host or `discovery` is in Tor or privacy mode.
pub async fn submit_circle_wasm<C>(
    discovery: &Discovery,
    worker: PeerId,
    identity: &NodeIdentity,
    request: &CircleWasmRequest,
    cancel: C,
) -> Result<CircleWasmReport, CircleWasmError>
where
    C: Future<Output = ()>,
{
    let tor_active = discovery
        .reachability_snapshot()
        .await
        .map_err(|_| CircleWasmError::Transport("read reachability".into()))?
        .tor_socks5_active;
    requester_privacy_guard(privacy_mode_detected(), tor_active)?;
    if discovery.public_key_hex() != hex::encode(identity.verifying_key().to_bytes()) {
        return Err(CircleWasmError::IdentityMismatch);
    }
    request.validate()?;
    let as_ms = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    let ttl = chrono::Duration::from_std(request.manifest_ttl)
        .map_err(|_| CircleWasmError::InvalidRequest("manifest_ttl out of range"))?;
    let now = Utc::now();
    let manifest = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
        module_cid: request.module_cid.to_string(),
        input: request.input.clone(),
        max_duration_ms: Some(as_ms(request.max_duration)),
        max_memory_bytes: Some(request.max_memory_bytes),
    }))
    .created_at(now)
    .expires_at(now + ttl)
    .sign_with(identity)
    .map_err(|_| CircleWasmError::InvalidRequest("manifest signing failed"))?;
    let job_id = manifest
        .manifest_hash()
        .map_err(|_| CircleWasmError::InvalidRequest("manifest hashing failed"))?;
    let payload = serde_json::to_vec(&manifest)
        .map_err(|_| CircleWasmError::InvalidRequest("manifest encoding failed"))?;
    let wall = as_ms(request.max_duration.saturating_add(RELAY_GRACE))
        .min(JOB_RELAY_STREAM_MAX_DEADLINE_AHEAD_MS);
    let mut stream = discovery
        .open_job_relay_stream(
            worker,
            JobRelayStreamOpen {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id,
                payload,
                deadline_unix_ms: unix_now_ms().saturating_add(wall),
                idle_timeout_ms: as_ms(request.idle_timeout),
            },
        )
        .await
        .map_err(|error| CircleWasmError::Transport(error.to_string()))?;

    tokio::pin!(cancel);
    let mut cancel_sent = false;
    let mut events: Vec<JobEvent> = Vec::with_capacity(3);
    let mut keepalives = 0_u32;
    loop {
        let frame = tokio::select! {
            biased;
            _ = &mut cancel, if !cancel_sent => {
                cancel_sent = true;
                // The worker answers with a signed Cancelled transcript.
                let _ = stream.cancel("requester cancelled").await;
                continue;
            }
            frame = stream.next_frame() => frame,
        };
        let frame = match frame {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => return Err(CircleWasmError::Transport(error.to_string())),
            None => {
                return Err(CircleWasmError::Transport(
                    "stream closed before the signed receipt".to_string(),
                ))
            }
        };
        match frame.kind {
            JobRelayStreamFrameKind::Accepted => {}
            JobRelayStreamFrameKind::Rejected { reason } => {
                return Err(CircleWasmError::Refused(reason))
            }
            JobRelayStreamFrameKind::Failed { reason } => {
                return Err(CircleWasmError::Failed(reason))
            }
            JobRelayStreamFrameKind::Event { payload, terminal } => {
                let event: JobEvent = serde_json::from_slice(&payload)
                    .map_err(|_| CircleWasmError::Protocol("undecodable worker event"))?;
                match (&event, terminal) {
                    (JobEvent::Progress(progress), false)
                        if events.is_empty() && is_keepalive(progress) =>
                    {
                        keepalives += 1;
                        if keepalives > MAX_KEEPALIVES {
                            return Err(CircleWasmError::Protocol("excessive keepalives"));
                        }
                    }
                    (JobEvent::Output(_), false) if events.len() < 2 => events.push(event),
                    (JobEvent::Final { .. }, true) => events.push(event),
                    _ => return Err(CircleWasmError::Protocol("unexpected WASM transcript")),
                }
            }
            JobRelayStreamFrameKind::Receipt { payload } => {
                let verified = WasmReceiptVerifier::default()
                    .verify(&worker, job_id, &events, &payload)
                    .map_err(CircleWasmError::Verification)?;
                // The worker may already have closed after its receipt.
                let _ = stream.acknowledge_receipt().await;
                let outcome = verified.outcome();
                let stdout = verified.stdout().map(<[u8]>::to_vec);
                let stderr = verified.stderr().map(<[u8]>::to_vec);
                return Ok(CircleWasmReport {
                    job_id,
                    module_cid: request.module_cid.clone(),
                    outcome,
                    stdout,
                    stderr,
                    receipt: verified.into_receipt(),
                });
            }
        }
    }
}

fn is_keepalive(progress: &ProgressUpdate) -> bool {
    progress.kind == KEEPALIVE_KIND && progress.fraction.is_none() && progress.message.is_none()
}

/// The Ed25519 public key an Ed25519 PeerId inlines (identity multihash of
/// the protobuf-encoded key), as lowercase hex. `None` for other key types.
fn peer_key_hex(peer: &PeerId) -> Option<String> {
    const IDENTITY_MULTIHASH: u64 = 0x00;
    let multihash = peer.as_ref();
    if multihash.code() != IDENTITY_MULTIHASH {
        return None;
    }
    let key = libp2p_identity::PublicKey::try_decode_protobuf(multihash.digest()).ok()?;
    Some(hex::encode(key.try_into_ed25519().ok()?.to_bytes()))
}

/// A Tor-routed or private host never dials a circle peer, whichever caller
/// asks.
fn requester_privacy_guard(privacy_mode: bool, tor_active: bool) -> Result<(), CircleWasmError> {
    if privacy_mode || tor_active {
        Err(CircleWasmError::PrivacyMode)
    } else {
        Ok(())
    }
}

/// The PeerId Noise authenticates for `identity`, as a requester or worker.
pub fn peer_id_of(identity: &NodeIdentity) -> Option<PeerId> {
    ed25519_peer_id(&identity.verifying_key())
}

// ---------------------------------------------------------------------------
// Privacy mode
// ---------------------------------------------------------------------------

/// Environment variable that puts a Phase host's node in Tor SOCKS5 mode.
pub const TOR_SOCKS5_ENV: &str = "LUCID_TOR_SOCKS5";

/// Whether this host runs in an anonymity-focused mode in which Trusted
/// Circle WASM must stay off, serving and requesting alike: Tor SOCKS5 mode
/// ([`TOR_SOCKS5_ENV`] set), Phase Boot Private mode (`phase.mode=private`
/// on the Linux kernel command line) or TailsOS. On Linux an indicator that
/// is missing, unreadable or ambiguous counts as privacy mode (fail closed).
pub fn privacy_mode_detected() -> bool {
    tor_env_requests_privacy(std::env::var_os(TOR_SOCKS5_ENV).as_deref()) || {
        #[cfg(target_os = "linux")]
        {
            privacy_mode_from(Path::new("/proc/cmdline"), &OS_RELEASE_PATHS.map(Path::new))
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

fn tor_env_requests_privacy(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// os-release(5): `/etc/os-release`, falling back to `/usr/lib/os-release`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const OS_RELEASE_PATHS: [&str; 2] = ["/etc/os-release", "/usr/lib/os-release"];

/// Phase Boot modes that are not private. `boot/README.md` lets operators
/// add their own modes; any other value may be private and fails closed.
const PUBLIC_BOOT_MODES: [&str; 2] = ["internet", "local"];

/// One privacy indicator file as read.
enum Indicator {
    Missing,
    Text(String),
    /// Unreadable, not UTF-8, or longer than [`PRIVACY_FILE_LIMIT`] (and so
    /// possibly cut mid-parameter).
    Unreadable,
}

fn read_indicator(path: &Path) -> Indicator {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Indicator::Missing,
        Err(_) => return Indicator::Unreadable,
    };
    let mut text = String::new();
    match file.take(PRIVACY_FILE_LIMIT + 1).read_to_string(&mut text) {
        Ok(read) if read as u64 <= PRIVACY_FILE_LIMIT => Indicator::Text(text),
        _ => Indicator::Unreadable,
    }
}

const QUOTES: [char; 2] = ['"', '\''];

/// Whether a kernel command line selects anything but a known public Phase
/// Boot mode. Every `phase.mode` parameter counts, whatever its case or
/// quoting; a value that is empty, unknown or private makes it private.
fn cmdline_is_private(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|parameter| {
        let parameter = parameter.trim_matches(QUOTES);
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let value = value.trim_matches(QUOTES);
        key.eq_ignore_ascii_case("phase.mode")
            && !PUBLIC_BOOT_MODES
                .iter()
                .any(|public| value.eq_ignore_ascii_case(public))
    })
}

/// Whether os-release marks the system private or leaves it unidentified:
/// TailsOS or a system derived from it (`ID` or `ID_LIKE`, either quoting
/// style os-release allows), or content with no non-empty `ID` or `ID_LIKE`
/// at all, such as an empty file, which cannot rule Tails out.
fn os_release_is_private(os_release: &str) -> bool {
    let ids: Vec<&str> = os_release
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .filter(|(key, _)| matches!(key.trim(), "ID" | "ID_LIKE"))
        .flat_map(|(_, value)| value.trim().trim_matches(QUOTES).split_whitespace())
        .collect();
    ids.is_empty() || ids.iter().any(|id| id.eq_ignore_ascii_case("tails"))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn privacy_mode_from(cmdline: &Path, os_release: &[&Path]) -> bool {
    let private_boot = match read_indicator(cmdline) {
        Indicator::Text(text) => cmdline_is_private(&text),
        // procfs always exposes the command line; without it the boot mode
        // is unknown.
        Indicator::Missing | Indicator::Unreadable => true,
    };
    // The first os-release present decides; none at all means the system
    // cannot be identified.
    let private_system = os_release
        .iter()
        .map(|path| read_indicator(path))
        .find(|indicator| !matches!(indicator, Indicator::Missing))
        .is_none_or(|indicator| match indicator {
            Indicator::Text(text) => os_release_is_private(&text),
            Indicator::Missing | Indicator::Unreadable => true,
        });
    private_boot || private_system
}

/// Refusal while Trusted Circle serving is withheld on a platform whose
/// owner-private checks are not yet qualified.
pub const SHARING_PLATFORM_REASON: &str =
    "Trusted Circle WASM sharing is disabled pending Windows owner-private ACL qualification";

/// Whether this platform may serve Trusted Circle WASM. Serving trusts that
/// only the operator can change its grants and approved module bytes, which
/// plasm verifies with Unix permission bits. Native Windows ACL verification
/// is not yet qualified, so serving is withheld on Windows (and any other
/// non-Unix target), fail closed. Requesting is unaffected.
pub fn sharing_platform_supported() -> Result<(), &'static str> {
    sharing_platform(std::env::consts::OS, cfg!(unix))
}

fn sharing_platform(os: &str, unix_permissions: bool) -> Result<(), &'static str> {
    if os == "windows" || !unix_permissions {
        Err(SHARING_PLATFORM_REASON)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Lab fixtures
// ---------------------------------------------------------------------------

/// Benign deterministic WASI modules for Trusted Circle qualification. They
/// use no host filesystem, network or environment capability. Assembling the
/// same source yields the same bytes and CID on every host.
pub mod fixtures {
    /// Reads two decimal integers separated by whitespace from stdin and
    /// writes their sum in decimal to stdout (`"19 23"` gives `"42"`).
    pub const SUM_WAT: &str = r#"(module
        (import "wasi_snapshot_preview1" "fd_read"
            (func $fd_read (param i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_write"
            (func $fd_write (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func $parse_int (param $pos i32) (param $end i32) (result i32 i32)
            (local $val i32)
            (local $c i32)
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
                (then unreachable))))"#;

    /// Copies up to 64 bytes of stdin to stdout.
    pub const ECHO_WAT: &str = r#"(module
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
                (then unreachable))))"#;

    /// Spins until its fuel, deadline or a cancellation stops it. Used to
    /// qualify mid-run revocation and cancellation.
    pub const SPIN_WAT: &str =
        r#"(module (memory (export "memory") 1) (func (export "_start") (loop $spin (br $spin))))"#;

    /// Every built-in fixture by stable name.
    pub const ALL: [(&str, &str); 3] = [("sum", SUM_WAT), ("echo", ECHO_WAT), ("spin", SPIN_WAT)];

    /// Assemble one fixture's WAT source to module bytes.
    pub fn assemble(source: &str) -> anyhow::Result<Vec<u8>> {
        Ok(wat::parse_str(source)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phase_artifact_server::ArtifactStore;
    use phase_protocol::{CommitmentAccumulator, SignedManifest};
    use tempfile::TempDir;

    struct Bench {
        _dir: TempDir,
        provider: NodeIdentity,
        submitter: NodeIdentity,
        submitter_peer: PeerId,
        sum: BlobId,
        spin: BlobId,
        echo: BlobId,
        grants: CircleWasmGrants,
        server: Arc<CircleWasmServer>,
    }

    fn key_hex(identity: &NodeIdentity) -> String {
        hex::encode(identity.verifying_key().to_bytes())
    }

    fn bench_with(
        share: bool,
        configure: impl FnOnce(CircleWasmServer) -> CircleWasmServer,
    ) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(dir.path().to_path_buf()).unwrap());
        let add = |source| {
            store
                .add_blob(&fixtures::assemble(source).unwrap())
                .unwrap()
        };
        let (sum, spin, echo) = (
            add(fixtures::SUM_WAT),
            add(fixtures::SPIN_WAT),
            add(fixtures::ECHO_WAT),
        );
        let provider = NodeIdentity::generate();
        let submitter = NodeIdentity::generate();
        let grants = CircleWasmGrants::new(CircleWasmPolicy {
            share_wasm: share,
            submitters: vec![key_hex(&submitter)],
            // `echo` is present in the store but deliberately unapproved.
            approved_module_cids: vec![sum.clone(), spin.clone()],
            max_memory_bytes: 64 * 1024 * 1024,
            max_duration: Duration::from_secs(60),
        });
        let worker = WasmtimeWorker::new(provider.clone())
            .with_capacity_hint(1)
            .with_artifact_store(store);
        let server = Arc::new(configure(CircleWasmServer::new(worker, grants.clone())));
        Bench {
            _dir: dir,
            submitter_peer: peer_id_of(&submitter).unwrap(),
            provider,
            submitter,
            sum,
            spin,
            echo,
            grants,
            server,
        }
    }

    fn bench(share: bool) -> Bench {
        bench_with(share, |server| server)
    }

    fn manifest(
        signer: &NodeIdentity,
        module: &BlobId,
        input: &[u8],
        max_duration_ms: u64,
    ) -> SignedManifest<JobSpec> {
        let now = Utc::now();
        ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
            module_cid: module.to_string(),
            input: input.to_vec(),
            max_duration_ms: Some(max_duration_ms),
            max_memory_bytes: Some(16 * 1024 * 1024),
        }))
        .created_at(now)
        .expires_at(now + chrono::Duration::minutes(2))
        .sign_with(signer)
        .unwrap()
    }

    fn open_for(manifest: &SignedManifest<JobSpec>) -> JobRelayStreamOpen {
        JobRelayStreamOpen {
            schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
            job_id: manifest.manifest_hash().unwrap(),
            payload: serde_json::to_vec(manifest).unwrap(),
            deadline_unix_ms: unix_now_ms() + 120_000,
            idle_timeout_ms: 1_000,
        }
    }

    /// Drive `serve` in process. Returns the control sender (kept alive so
    /// the server does not treat the requester as gone) and the frames.
    fn spawn_serve(
        server: &Arc<CircleWasmServer>,
        peer: PeerId,
        open: JobRelayStreamOpen,
    ) -> (
        mpsc::Sender<JobRelayStreamControl>,
        mpsc::Receiver<JobRelayStreamFrame>,
        tokio::task::JoinHandle<()>,
    ) {
        let (controls_tx, controls_rx) = mpsc::channel(4);
        let (frames_tx, frames_rx) = mpsc::channel(8);
        let server = Arc::clone(server);
        let task =
            tokio::spawn(async move { server.serve(peer, open, controls_rx, frames_tx).await });
        (controls_tx, frames_rx, task)
    }

    async fn collect(
        mut frames: mpsc::Receiver<JobRelayStreamFrame>,
    ) -> Vec<JobRelayStreamFrameKind> {
        let mut kinds = Vec::new();
        while let Some(frame) = frames.recv().await {
            assert_eq!(frame.sequence, kinds.len() as u64);
            kinds.push(frame.kind);
        }
        kinds
    }

    fn rejection(kinds: &[JobRelayStreamFrameKind]) -> &str {
        match kinds {
            [JobRelayStreamFrameKind::Rejected { reason }] => reason,
            other => panic!("expected a single rejection, got {other:?}"),
        }
    }

    async fn run(
        bench: &Bench,
        manifest: &SignedManifest<JobSpec>,
    ) -> Vec<JobRelayStreamFrameKind> {
        let (_controls, frames, task) =
            spawn_serve(&bench.server, bench.submitter_peer, open_for(manifest));
        let kinds = collect(frames).await;
        task.await.unwrap();
        kinds
    }

    #[test]
    fn fixtures_assemble_deterministically() {
        for (name, source) in fixtures::ALL {
            let first = fixtures::assemble(source).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(first, fixtures::assemble(source).unwrap(), "{name}");
            assert_eq!(&first[..4], b"\0asm", "{name}");
        }
    }

    #[test]
    fn grants_default_deny_and_live_edits() {
        let grants = CircleWasmGrants::default();
        let module = BlobId::from_content(b"module");
        let key = key_hex(&NodeIdentity::generate());
        assert!(!grants.snapshot().share_wasm);
        assert!(!grants.snapshot().permits(&key, &module));
        let security = grants.snapshot().worker_security();
        assert!(security.authorized_submitters.is_empty() && !security.allow_unauthenticated);

        grants.replace(CircleWasmPolicy {
            share_wasm: true,
            submitters: vec![key.clone()],
            approved_module_cids: vec![module.clone()],
            ..CircleWasmPolicy::default()
        });
        assert!(grants.snapshot().permits(&key, &module));
        assert!(!grants
            .snapshot()
            .permits(&key, &BlobId::from_content(b"other")));

        grants.set_sharing(false);
        assert!(!grants.snapshot().permits(&key, &module));
        assert!(grants
            .snapshot()
            .worker_security()
            .approved_module_cids
            .is_empty());
        grants.set_sharing(true);
        assert!(grants.revoke_submitter(&key));
        assert!(!grants.revoke_submitter(&key));
        assert!(!grants.snapshot().permits(&key, &module));
        grants.enroll_submitter(&key).unwrap();
        assert!(grants.snapshot().permits(&key, &module));
        for invalid in ["*", "00".repeat(32).as_str(), key.to_uppercase().as_str()] {
            assert!(grants.enroll_submitter(invalid).is_err(), "{invalid}");
        }
        assert!(grants.revoke_module(&module));
        assert!(!grants.snapshot().permits(&key, &module));
        assert!(!format!("{grants:?}").contains(&key));
    }

    #[test]
    fn reload_from_applies_config_and_fails_closed_on_bad_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plasm.json");
        let key = key_hex(&NodeIdentity::generate());
        let module = BlobId::from_content(b"module");
        let config = crate::config::Config {
            provide_wasm_enabled: true,
            authorized_submitters: vec![key_hex(&NodeIdentity::generate())],
            approved_module_cids: vec![module.to_string()],
            circle_submitters: vec![key.clone()],
            ..crate::config::Config::default()
        };
        config.save(&path).unwrap();
        let grants = CircleWasmGrants::default();
        assert!(grants.reload_from(&path).unwrap());
        let snapshot = grants.snapshot();
        assert!(!snapshot.share_wasm);
        assert_eq!(snapshot.submitters, [key.as_str()]);
        assert_eq!(snapshot.approved_module_cids, std::slice::from_ref(&module));
        assert!(!snapshot.permits(&key, &module));
        assert!(
            !grants.reload_from(&path).unwrap(),
            "unchanged config is a no-op"
        );

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(grants.reload_from(&path).is_err());
        assert_eq!(grants.snapshot(), CircleWasmPolicy::disabled());
        std::fs::remove_file(&path).unwrap();
        assert!(grants.reload_from(&path).is_err());
        assert!(!grants.snapshot().share_wasm);
    }

    // Sharing configs are refused off Unix (`sharing_platform_supported`), so
    // the success path that grants sharing only applies there.
    #[cfg(unix)]
    #[test]
    fn reload_from_applies_sharing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plasm.json");
        let key = key_hex(&NodeIdentity::generate());
        let module = BlobId::from_content(b"module");
        let config = crate::config::Config {
            provide_wasm_enabled: true,
            authorized_submitters: vec![key_hex(&NodeIdentity::generate())],
            approved_module_cids: vec![module.to_string()],
            share_wasm: true,
            circle_submitters: vec![key.clone()],
            ..crate::config::Config::default()
        };
        config.save(&path).unwrap();
        let grants = CircleWasmGrants::default();
        assert!(grants.reload_from(&path).unwrap());
        assert!(grants.snapshot().permits(&key, &module));
        assert!(
            !grants.reload_from(&path).unwrap(),
            "unchanged config is a no-op"
        );

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(grants.reload_from(&path).is_err());
        assert_eq!(grants.snapshot(), CircleWasmPolicy::disabled());
        assert!(!grants.snapshot().permits(&key, &module));
    }

    #[test]
    fn replay_cache_admits_once_until_expiry_and_releases_unstarted_jobs() {
        let cache = ReplayCache::default();
        let key = ("ab".repeat(32), [7; 32]);
        let future = Utc::now().timestamp_millis() + 60_000;
        cache.reserve(key.clone(), future, 1).unwrap();
        assert_eq!(cache.reserve(key.clone(), future, 1), Err(REPLAY_REASON));
        // A different signer of an identical envelope is a different request.
        cache
            .reserve(("cd".repeat(32), [7; 32]), future, 1)
            .unwrap();
        cache.release(&key);
        cache.reserve(key.clone(), future, 1).unwrap();
        // Expired entries are pruned rather than counted.
        let expired = ("ef".repeat(32), [8; 32]);
        cache.reserve(expired.clone(), 0, 1).unwrap();
        cache.reserve(expired, future, 1).unwrap();
    }

    #[test]
    fn replay_cache_is_bounded() {
        let cache = ReplayCache::default();
        let future = Utc::now().timestamp_millis() + 60_000;
        for n in 0..REPLAY_CACHE_CAPACITY {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
            cache.reserve((String::new(), hash), future, 1).unwrap();
        }
        assert_eq!(
            cache.reserve(("fresh signer".into(), [0xff; 32]), future, 2),
            Err(REPLAY_FULL_REASON)
        );
    }

    #[test]
    fn replay_cache_shares_capacity_per_signer_and_keeps_a_retention_margin() {
        let cache = ReplayCache::default();
        let future = Utc::now().timestamp_millis() + 60_000;
        let hash = |n: usize| {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
            hash
        };
        // With 8 granted submitters each holds at most an eighth, so even 7
        // colluding members leave the eighth its full share.
        let share = REPLAY_CACHE_CAPACITY / 8;
        for greedy in 0..7 {
            for n in 0..share {
                cache
                    .reserve((format!("greedy{greedy}"), hash(n)), future, 8)
                    .unwrap();
            }
            assert_eq!(
                cache.reserve((format!("greedy{greedy}"), hash(usize::MAX)), future, 8),
                Err(REPLAY_FULL_REASON)
            );
        }
        for n in 0..share {
            cache
                .reserve(("honest".into(), hash(n)), future, 8)
                .unwrap();
        }

        // A manifest that expires right now is still remembered briefly.
        let now = Utc::now().timestamp_millis();
        let cache = ReplayCache::default();
        cache.reserve(("edge".into(), hash(1)), now, 1).unwrap();
        assert_eq!(
            cache.reserve(("edge".into(), hash(1)), now, 1),
            Err(REPLAY_REASON)
        );
    }

    #[test]
    fn peer_key_hex_reads_the_key_an_ed25519_peer_id_inlines() {
        let identity = NodeIdentity::generate();
        assert_eq!(
            peer_key_hex(&peer_id_of(&identity).unwrap()),
            Some(hex::encode(identity.verifying_key().as_bytes()))
        );
        // A PeerId that inlines no Ed25519 key never matches a grant.
        assert_eq!(peer_key_hex(&PeerId::random()), None);
    }

    #[tokio::test]
    async fn only_granted_peers_are_accepted_and_only_they_learn_privacy_mode() {
        let bench = bench(true);
        let stranger = NodeIdentity::generate();
        let stranger_peer = peer_id_of(&stranger).unwrap();
        assert!(bench.server.accepts_peer(&bench.submitter_peer));
        assert!(!bench.server.accepts_peer(&stranger_peer));
        bench.server.grants().set_sharing(false);
        assert!(!bench.server.accepts_peer(&bench.submitter_peer));

        let private = bench_with(true, |server| server.with_privacy_mode(true));
        assert!(!private.server.accepts_peer(&private.submitter_peer));
        let job = manifest(&private.submitter, &private.sum, b"1 2", 5_000);
        assert_eq!(rejection(&run(&private, &job).await), PRIVACY_MODE_REASON);
        let foreign = manifest(&stranger, &private.sum, b"1 2", 5_000);
        let (_c, frames, task) = spawn_serve(&private.server, stranger_peer, open_for(&foreign));
        assert_eq!(
            rejection(&collect(frames).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        task.await.unwrap();
    }

    #[test]
    fn tor_socks5_env_counts_as_privacy_mode() {
        use std::ffi::OsStr;
        assert!(!tor_env_requests_privacy(None));
        assert!(!tor_env_requests_privacy(Some(OsStr::new(""))));
        assert!(tor_env_requests_privacy(Some(OsStr::new("127.0.0.1:9050"))));
    }

    #[test]
    fn privacy_mode_detects_private_boot_and_tails() {
        let dir = tempfile::tempdir().unwrap();
        let cmdline = dir.path().join("cmdline");
        let os_release = dir.path().join("os-release");
        let debian = "NAME=\"Debian GNU/Linux\"\nID=debian\n";
        let check = |boot: &str, release: &str| {
            std::fs::write(&cmdline, boot).unwrap();
            std::fs::write(&os_release, release).unwrap();
            privacy_mode_from(&cmdline, &[os_release.as_path()])
        };
        // A plain Linux host and the public Phase Boot modes share.
        for boot in [
            "quiet splash\n",
            "quiet phase.mode=internet splash\n",
            "phase.mode=local phase.cache=enabled\n",
            "PHASE.MODE=\"Internet\"\n",
            // Not the phase.mode parameter.
            "xphase.mode=private phase.modes=private\n",
        ] {
            assert!(!check(boot, debian), "{boot:?}");
        }
        // Private, and every ambiguous mode, fails closed: any case or
        // quoting, empty or missing values, unknown custom modes, and a
        // private mode anywhere among repeated parameters.
        for boot in [
            "phase.mode=private\n",
            "phase.mode=PRIVATE\n",
            "phase.mode=\"private\"\n",
            "\"phase.mode=private\"\n",
            "phase.mode='private'\n",
            "phase.mode=\n",
            "phase.mode\n",
            "phase.mode=privateish\n",
            "phase.mode=mymode\n",
            "phase.mode=internet phase.mode=private\n",
        ] {
            assert!(check(boot, debian), "{boot:?}");
        }
        // TailsOS, or a derivative, under either os-release quoting style.
        for release in [
            "ID=tails\n",
            "ID=\"tails\"\n",
            "ID='tails'\n",
            "ID=TAILS\n",
            "  ID = tails  \n",
            "ID=amnesia\nID_LIKE=\"debian tails\"\n",
        ] {
            assert!(check("quiet\n", release), "{release:?}");
        }
        for release in [
            "ID=debian\nID_LIKE=ubuntu\n",
            "ID=\"fedora\"\n",
            "ID_LIKE=debian\n",
        ] {
            assert!(!check("quiet\n", release), "{release:?}");
        }
        // Readable but unidentified os-release cannot rule Tails out.
        for release in [
            "",
            "\n  \n",
            "# comment only\n",
            "NAME=tails\nVERSION_ID=6\n",
            "ID=\n",
            "ID=\"\"\nID_LIKE=''\n",
            "IDENTIFIER=debian\nVERSION_ID=12\n",
            "not an os-release file",
        ] {
            assert!(check("quiet\n", release), "{release:?}");
        }
    }

    #[test]
    fn privacy_indicators_that_are_missing_unreadable_or_truncated_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let missing = path("missing");
        std::fs::write(path("cmdline"), "quiet\n").unwrap();
        std::fs::write(path("debian"), "ID=debian\n").unwrap();
        std::fs::write(path("binary"), [0xff, 0xfe, b'\n']).unwrap();
        let oversized = format!(
            "{}phase.mode=private\n",
            "x ".repeat(PRIVACY_FILE_LIMIT as usize)
        );
        std::fs::write(path("oversized"), oversized).unwrap();
        let cmdline = path("cmdline");
        let debian = path("debian");

        assert!(!privacy_mode_from(&cmdline, &[debian.as_path()]));
        // No /proc/cmdline: the boot mode is unknown.
        assert!(privacy_mode_from(&missing, &[debian.as_path()]));
        // os-release(5) falls back to /usr/lib/os-release ...
        assert!(!privacy_mode_from(
            &cmdline,
            &[missing.as_path(), debian.as_path()]
        ));
        // ... and with neither the system cannot be identified.
        assert!(privacy_mode_from(
            &cmdline,
            &[missing.as_path(), missing.as_path()]
        ));
        // A present but unreadable file decides; it is not skipped.
        assert!(privacy_mode_from(&cmdline, &[dir.path(), debian.as_path()]));
        assert!(privacy_mode_from(dir.path(), &[debian.as_path()]));
        // Not UTF-8, or too long to read whole (a cut could hide a mode).
        assert!(privacy_mode_from(&path("binary"), &[debian.as_path()]));
        assert!(privacy_mode_from(&cmdline, &[path("binary").as_path()]));
        assert!(privacy_mode_from(&path("oversized"), &[debian.as_path()]));
    }

    #[test]
    fn requesting_is_refused_in_privacy_and_tor_modes_before_anything_is_sent() {
        assert_eq!(requester_privacy_guard(false, false), Ok(()));
        for (privacy, tor) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                requester_privacy_guard(privacy, tor),
                Err(CircleWasmError::PrivacyMode)
            );
        }
    }

    #[test]
    fn sharing_is_withheld_on_windows_until_acls_are_qualified() {
        for (os, unix) in [("linux", true), ("macos", true), ("freebsd", true)] {
            assert_eq!(sharing_platform(os, unix), Ok(()), "{os}");
        }
        for (os, unix) in [("windows", false), ("windows", true), ("unknown", false)] {
            assert_eq!(
                sharing_platform(os, unix),
                Err(SHARING_PLATFORM_REASON),
                "{os}"
            );
        }
        assert_eq!(sharing_platform_supported().is_ok(), cfg!(unix));
    }

    #[test]
    fn request_bounds_are_validated_before_signing() {
        let module = BlobId::from_content(b"module");
        assert!(CircleWasmRequest::new(module.clone(), Vec::new())
            .validate()
            .is_ok());
        let cases: [fn(&mut CircleWasmRequest); 7] = [
            |r| r.input = vec![0; MAX_INPUT_BYTES + 1],
            |r| r.max_duration = Duration::ZERO,
            |r| r.max_duration = Duration::from_secs(301),
            |r| r.max_memory_bytes = 0,
            |r| r.max_memory_bytes = 128 * 1024 * 1024 + 1,
            |r| r.manifest_ttl = CIRCLE_MAX_MANIFEST_TTL + Duration::from_secs(1),
            |r| r.idle_timeout = Duration::from_millis(10),
        ];
        for edit in cases {
            let mut request = CircleWasmRequest::new(module.clone(), b"secret".to_vec());
            edit(&mut request);
            assert!(matches!(
                request.validate(),
                Err(CircleWasmError::InvalidRequest(_))
            ));
            assert!(!format!("{request:?}").contains("secret"));
        }
    }

    #[tokio::test]
    async fn sharing_off_refuses_exactly_like_a_missing_grant() {
        let bench = bench(false);
        let job = manifest(&bench.submitter, &bench.sum, b"19 23", 5_000);
        let kinds = run(&bench, &job).await;
        let reason = rejection(&kinds);
        // Indistinguishable from "sharing on, you hold no grant".
        assert_eq!(reason, LiveJobRefusal::Unauthorized.to_string());
        assert!(!reason.contains(bench.sum.as_str()));
        let activity = bench.server.activity();
        assert!(!activity.sharing_enabled);
        assert_eq!((activity.refused_jobs, activity.accepted_jobs), (1, 0));
    }

    #[tokio::test]
    async fn enrolled_job_streams_verifiable_transcript_and_receipt() {
        let bench = bench(true);
        let job = manifest(&bench.submitter, &bench.sum, b"19 23", 5_000);
        let job_id = job.manifest_hash().unwrap();
        let kinds = run(&bench, &job).await;
        assert!(matches!(
            kinds.first(),
            Some(JobRelayStreamFrameKind::Accepted)
        ));
        let mut events = Vec::new();
        let mut receipt = None;
        for kind in &kinds[1..] {
            match kind {
                JobRelayStreamFrameKind::Event { payload, .. } => {
                    let event: JobEvent = serde_json::from_slice(payload).unwrap();
                    if !matches!(event, JobEvent::Progress(_)) {
                        events.push(event);
                    }
                }
                JobRelayStreamFrameKind::Receipt { payload } => receipt = Some(payload.clone()),
                other => panic!("unexpected frame {other:?}"),
            }
        }
        let worker_peer = peer_id_of(&bench.provider).unwrap();
        let verified = WasmReceiptVerifier::default()
            .verify(&worker_peer, job_id, &events, &receipt.unwrap())
            .unwrap();
        assert_eq!(verified.stdout(), Some(&b"42"[..]));
        let mut commitment = CommitmentAccumulator::new();
        verified
            .committed_output()
            .iter()
            .for_each(|chunk| commitment.update(chunk));
        assert_eq!(
            commitment.finalize().0,
            verified.receipt().result.output_commitment
        );
        let activity = bench.server.activity();
        assert_eq!((activity.accepted_jobs, activity.completed_jobs), (1, 1));
        assert_eq!(activity.active_jobs, 0);
    }

    #[tokio::test]
    async fn replayed_manifest_is_refused_after_execution() {
        let bench = bench(true);
        let job = manifest(&bench.submitter, &bench.sum, b"1 2", 5_000);
        let first = run(&bench, &job).await;
        assert!(matches!(
            first.last(),
            Some(JobRelayStreamFrameKind::Receipt { .. })
        ));
        assert_eq!(rejection(&run(&bench, &job).await), REPLAY_REASON);
    }

    #[tokio::test]
    async fn unapproved_unenrolled_and_over_budget_jobs_are_refused() {
        let bench = bench(true);
        let unapproved = manifest(&bench.submitter, &bench.echo, b"x", 5_000);
        assert_eq!(
            rejection(&run(&bench, &unapproved).await),
            LiveJobRefusal::ModuleNotApproved.to_string()
        );
        let stranger = NodeIdentity::generate();
        let foreign = manifest(&stranger, &bench.sum, b"1 2", 5_000);
        let (_c, frames, task) = spawn_serve(
            &bench.server,
            peer_id_of(&stranger).unwrap(),
            open_for(&foreign),
        );
        assert_eq!(
            rejection(&collect(frames).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        task.await.unwrap();
        // Signed by an enrolled key but delivered by another peer.
        let relayed = manifest(&bench.submitter, &bench.sum, b"1 2", 5_000);
        let (_c, frames, task) = spawn_serve(
            &bench.server,
            peer_id_of(&stranger).unwrap(),
            open_for(&relayed),
        );
        assert_eq!(
            rejection(&collect(frames).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        task.await.unwrap();
        let over_budget = manifest(&bench.submitter, &bench.sum, b"1 2", 61_000);
        assert_eq!(
            rejection(&run(&bench, &over_budget).await),
            LiveJobRefusal::ResourceLimits.to_string()
        );
        // A peer without a grant cannot probe approvals or ceilings: admission
        // checks those before the signer, but the answer stays the same.
        for probe in [
            manifest(&stranger, &bench.echo, b"x", 5_000),
            manifest(&stranger, &bench.sum, b"1 2", 61_000),
        ] {
            let (_c, frames, task) = spawn_serve(
                &bench.server,
                peer_id_of(&stranger).unwrap(),
                open_for(&probe),
            );
            assert_eq!(
                rejection(&collect(frames).await),
                LiveJobRefusal::Unauthorized.to_string()
            );
            task.await.unwrap();
        }
        // Undecodable bytes reveal nothing either.
        let mut garbage = open_for(&foreign);
        garbage.payload = b"not a manifest".to_vec();
        let (_c, frames, task) =
            spawn_serve(&bench.server, peer_id_of(&stranger).unwrap(), garbage);
        assert_eq!(
            rejection(&collect(frames).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        task.await.unwrap();
        assert_eq!(bench.server.activity().refused_jobs, 7);
    }

    /// Serve `manifest` to a requester whose frame buffer holds one frame
    /// and that reads nothing until told to, so publication stalls.
    fn spawn_stalled(
        bench: &Bench,
        manifest: &SignedManifest<JobSpec>,
    ) -> (
        mpsc::Sender<JobRelayStreamControl>,
        mpsc::Receiver<JobRelayStreamFrame>,
        tokio::task::JoinHandle<()>,
    ) {
        let (controls_tx, controls_rx) = mpsc::channel(4);
        let (frames_tx, frames_rx) = mpsc::channel(1);
        let mut open = open_for(manifest);
        // No keepalives while the requester is stalled.
        open.idle_timeout_ms = 30_000;
        let server = Arc::clone(&bench.server);
        let peer = bench.submitter_peer;
        let task =
            tokio::spawn(async move { server.serve(peer, open, controls_rx, frames_tx).await });
        (controls_tx, frames_rx, task)
    }

    async fn drain(
        frames: &mut mpsc::Receiver<JobRelayStreamFrame>,
    ) -> Vec<JobRelayStreamFrameKind> {
        let mut kinds = Vec::new();
        while let Some(frame) = frames.recv().await {
            kinds.push(frame.kind);
        }
        kinds
    }

    /// Long enough for the guest to finish and its next frame to block.
    const STALL_SETTLE: Duration = Duration::from_millis(600);

    #[tokio::test]
    async fn revocation_withholds_output_queued_behind_a_stalled_requester() {
        let bench = bench(true);
        let job = manifest(&bench.submitter, &bench.sum, b"19 23", 5_000);
        let (_controls, mut frames, task) = spawn_stalled(&bench, &job);
        // Accepted fills the buffer; the guest's output waits behind it.
        tokio::time::sleep(STALL_SETTLE).await;
        bench.grants.set_sharing(false);
        let kinds = drain(&mut frames).await;
        task.await.unwrap();
        assert!(
            matches!(
                kinds.as_slice(),
                [JobRelayStreamFrameKind::Accepted, JobRelayStreamFrameKind::Failed { reason }]
                    if reason == REVOKED_REASON
            ),
            "output released after revocation: {kinds:?}"
        );
        assert_eq!(bench.server.activity().revoked_jobs, 1);
    }

    #[tokio::test]
    async fn revocation_withholds_a_receipt_queued_behind_a_stalled_requester() {
        let bench = bench(true);
        // Learn how many frames precede the receipt for this job.
        let calibration = run(
            &bench,
            &manifest(&bench.submitter, &bench.sum, b"19 23", 5_000),
        )
        .await;
        let receipt_at = calibration
            .iter()
            .position(|kind| matches!(kind, JobRelayStreamFrameKind::Receipt { .. }))
            .expect("calibration run ends with a receipt");

        let job = manifest(&bench.submitter, &bench.sum, b"20 22", 5_000);
        let (_controls, mut frames, task) = spawn_stalled(&bench, &job);
        // Read everything but the terminal event, which then fills the
        // buffer so the receipt waits behind it.
        for _ in 0..receipt_at - 1 {
            frames
                .recv()
                .await
                .expect("frame before the terminal event");
        }
        tokio::time::sleep(STALL_SETTLE).await;
        bench.grants.set_sharing(false);
        let rest = drain(&mut frames).await;
        task.await.unwrap();
        assert!(
            matches!(
                rest.as_slice(),
                [
                    JobRelayStreamFrameKind::Event { terminal: true, .. },
                    JobRelayStreamFrameKind::Failed { reason },
                ] if reason == REVOKED_REASON
            ),
            "receipt released after revocation: {rest:?}"
        );
        let activity = bench.server.activity();
        assert_eq!((activity.completed_jobs, activity.revoked_jobs), (1, 1));
    }

    #[tokio::test]
    async fn closing_gate_withholds_output_queued_behind_a_stalled_requester() {
        let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate = Arc::clone(&open);
        let bench = bench_with(true, move |server| {
            server.with_admission_gate(Arc::new(move |_, _| gate.load(Ordering::SeqCst)))
        });
        let job = manifest(&bench.submitter, &bench.sum, b"19 23", 5_000);
        let (_controls, mut frames, task) = spawn_stalled(&bench, &job);
        tokio::time::sleep(STALL_SETTLE).await;
        // A host gate has no change signal; it is re-polled while stalled.
        open.store(false, Ordering::SeqCst);
        tokio::time::sleep(CIRCLE_REVOCATION_RECHECK * 3).await;
        let kinds = drain(&mut frames).await;
        task.await.unwrap();
        assert!(
            matches!(
                kinds.as_slice(),
                [JobRelayStreamFrameKind::Accepted, JobRelayStreamFrameKind::Failed { reason }]
                    if reason == REVOKED_REASON
            ),
            "output released after the gate closed: {kinds:?}"
        );
    }

    #[tokio::test]
    async fn gate_withdrawn_after_admission_releases_no_output() {
        // The host gate admits the job, then withdraws at once: even a guest
        // that finishes in microseconds must not reach the requester.
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let bench = bench_with(true, move |server| {
            server.with_admission_gate(Arc::new(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst) == 0
            }))
        });
        let job = manifest(&bench.submitter, &bench.sum, b"19 23", 5_000);
        let kinds = run(&bench, &job).await;
        // Withdrawn before the job is even announced: one refusal, nothing
        // else reaches the requester.
        assert_eq!(rejection(&kinds), REVOKED_REASON);
        assert!(calls.load(Ordering::SeqCst) >= 2);
        assert_eq!(bench.server.activity().revoked_jobs, 1);
    }

    #[tokio::test]
    async fn host_gate_and_privacy_mode_fail_closed() {
        let gated = bench_with(true, |server| {
            server.with_admission_gate(Arc::new(|_, _| false))
        });
        let job = manifest(&gated.submitter, &gated.sum, b"1 2", 5_000);
        assert_eq!(
            rejection(&run(&gated, &job).await),
            LiveJobRefusal::Unauthorized.to_string()
        );
        let private = bench_with(true, |server| server.with_privacy_mode(true));
        let job = manifest(&private.submitter, &private.sum, b"1 2", 5_000);
        assert_eq!(rejection(&run(&private, &job).await), PRIVACY_MODE_REASON);
        assert!(!private.server.activity().sharing_enabled);
    }

    #[tokio::test]
    async fn revocation_mid_run_stops_guest_withholds_output_and_frees_slot() {
        let bench = bench(true);
        let job = manifest(&bench.submitter, &bench.spin, b"", 60_000);
        let (_controls, mut frames, task) =
            spawn_serve(&bench.server, bench.submitter_peer, open_for(&job));
        assert!(matches!(
            frames.recv().await.map(|frame| frame.kind),
            Some(JobRelayStreamFrameKind::Accepted)
        ));
        let started = std::time::Instant::now();
        assert!(bench.grants.revoke_submitter(&key_hex(&bench.submitter)));
        let mut rest = Vec::new();
        while let Some(frame) = frames.recv().await {
            rest.push(frame.kind);
        }
        task.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            matches!(rest.last(), Some(JobRelayStreamFrameKind::Failed { reason }) if reason == REVOKED_REASON)
        );
        assert!(rest.iter().all(|kind| !matches!(
            kind,
            JobRelayStreamFrameKind::Receipt { .. }
                | JobRelayStreamFrameKind::Event { terminal: true, .. }
        )));
        let activity = bench.server.activity();
        assert_eq!((activity.revoked_jobs, activity.active_jobs), (1, 0));

        // The single CPU slot is free again once the grant is restored.
        bench
            .grants
            .enroll_submitter(&key_hex(&bench.submitter))
            .unwrap();
        let again = manifest(&bench.submitter, &bench.sum, b"20 22", 5_000);
        assert!(matches!(
            run(&bench, &again).await.last(),
            Some(JobRelayStreamFrameKind::Receipt { .. })
        ));
    }

    #[tokio::test]
    async fn requester_cancel_yields_signed_cancelled_receipt() {
        let bench = bench(true);
        let job = manifest(&bench.submitter, &bench.spin, b"", 60_000);
        let (controls, mut frames, task) =
            spawn_serve(&bench.server, bench.submitter_peer, open_for(&job));
        assert!(matches!(
            frames.recv().await.map(|frame| frame.kind),
            Some(JobRelayStreamFrameKind::Accepted)
        ));
        controls
            .send(JobRelayStreamControl {
                schema_version: JOB_RELAY_STREAM_SCHEMA_VERSION,
                job_id: job.manifest_hash().unwrap(),
                kind: JobRelayStreamControlKind::Cancel {
                    reason: "test".into(),
                },
            })
            .await
            .unwrap();
        let mut receipt = None;
        while let Some(frame) = frames.recv().await {
            if let JobRelayStreamFrameKind::Receipt { payload } = frame.kind {
                receipt = Some(payload);
            }
        }
        task.await.unwrap();
        let receipt: SignedReceipt<JobResult> = serde_json::from_slice(&receipt.unwrap()).unwrap();
        receipt.verify().unwrap();
        assert_eq!(receipt.result.completion, Completion::Cancelled);
        assert_eq!(bench.server.activity().cancelled_jobs, 1);
    }
}
