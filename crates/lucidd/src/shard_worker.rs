// SPDX-License-Identifier: AGPL-3.0-or-later

//! Tier-1 Trusted-Circle `ShardWorker` coordinator and inbound stage server.
//!
//! Bridges the pure partition/receipt math in [`crate::shard_plan`] onto
//! `phase-net`'s workload-neutral `/phase/shard-stage/1.0.0` substream so a
//! private invited circle of heterogeneous machines (e.g., 16 GB GPU + 32 GB
//! Apple Silicon + 128 GB Apple Silicon) can execute multi-stage pipelines with
//! per-stage Ed25519 attribution and SHA-256 activation handoff verification.
//!
//! Security & honesty boundaries:
//! - Tier-1 `TrustedCircle` ONLY: `ShardTrustTier::UntrustedSpotChecked` fails
//!   closed on both coordinator and stage worker.
//! - Default-deny inbound authorization: every inbound stage request must come
//!   from an explicitly enrolled peer (via `PolicyEngine` allowlist or grant)
//!   and carry a valid, unexpired coordinator-signed `SignedShardPartitionPlan`
//!   naming this exact node and verifying key for `request.stage_index`.
//! - Never claims third-party cryptographic proof of intermediate tensor math;
//!   every verification result carries `trust_label = "trusted-circle-sharded"`.
//!
//! The same module serves the provider side of `/phase/shard-rpc/1.0.0`: an
//! enrolled coordinator's opaque byte tunnel is bridged onto a loopback
//! `ggml-rpc-server` (see [`make_opt_in_inbound_shard_rpc_handler`]), either
//! operator-run (`--shard-rpc-bridge-port`) or, with zero CLI, the pinned
//! build that [`ManagedShardRpcProvider`] runs only while `cluster_enabled`
//! is on.

use crate::runtime_manager::{LEGACY_PINNED_LLAMA_CPP_TAG, PINNED_LLAMA_CPP_TAG};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use phase_identity::NodeIdentity;
use phase_net::{
    BlobStreamFrameKind, BlobStreamRequest, CapacityOfferHandler, CapacityOfferReply, Discovery,
    PeerId, ShardHydrateHandler, ShardHydrateReply, ShardRpcAdmission, ShardRpcHandler,
    ShardRpcLocalEndpoint, ShardStageHandler, ShardStageRequest, ShardStageResponse,
    ShardStageResponseKind, SHARD_STAGE_DEFAULT_IDLE_TIMEOUT_MS, SHARD_STAGE_MAX_PAYLOAD_BYTES,
    SHARD_STAGE_SCHEMA_VERSION,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{Child, Command};

use crate::node_config::NodeConfigStore;
use crate::policy::{PolicyDecision, PolicyEngine};
use crate::shard_plan::{
    is_public_ip, sign_stage_receipt, validate_trusted_hydration_url, verify_composite_shard_chain,
    verify_shard_plan, verify_slice_hydration_manifest, CompositeShardVerification,
    ShardStageAssignment, ShardStageReceiptBody, ShardTrustTier, SignedShardPartitionPlan,
    SignedShardStageReceipt, SignedSliceHydrationManifest, SliceTensorEntry,
    SHARD_PLAN_SCHEMA_VERSION,
};

/// Context supplied to a local stage backend when executing one slice of a
/// verified [`SignedShardPartitionPlan`].
#[derive(Debug, Clone)]
pub struct ShardStageContext {
    pub plan_id: String,
    pub job_id: String,
    pub model_cid_hex: String,
    pub model_alias: String,
    pub stage_index: u32,
    pub start_layer: u32,
    pub end_layer: u32,
    pub includes_embedding: bool,
    pub includes_lm_head: bool,
    pub trust_label: String,
}

impl ShardStageContext {
    pub fn from_plan_stage(
        plan: &SignedShardPartitionPlan,
        stage: &ShardStageAssignment,
        job_id: &str,
    ) -> Self {
        Self {
            plan_id: plan.plan.plan_id.clone(),
            job_id: job_id.to_string(),
            model_cid_hex: plan.plan.model_cid_hex.clone(),
            model_alias: plan.plan.model_alias.clone(),
            stage_index: stage.stage_index,
            start_layer: stage.start_layer,
            end_layer: stage.end_layer,
            includes_embedding: stage.includes_embedding,
            includes_lm_head: stage.includes_lm_head,
            trust_label: plan.plan.trust_label.clone(),
        }
    }
}

/// Pluggable backend that executes one contiguous layer range on this machine.
///
/// Production deployments bind this to a sandboxed loopback inference runner
/// (e.g. `llama.cpp` RPC/pipeline stage inside `env_clear()` loopback isolation);
/// multi-peer integration tests supply a deterministic executor to exercise the
/// real libp2p transport, authz, signature chaining, and failure boundaries.
#[async_trait]
pub trait ShardStageExecutor: Send + Sync {
    async fn execute_stage(&self, ctx: &ShardStageContext, input_payload: &[u8])
        -> Result<Vec<u8>>;
}

/// Sandboxed loopback HTTP bridge for forwarding a verified stage slice to a
/// local inference stage runner bound strictly to `127.0.0.1`.
pub struct LoopbackStageBridgeExecutor {
    endpoint_url: String,
    client: reqwest::Client,
}

impl LoopbackStageBridgeExecutor {
    pub fn new(port: u16, timeout: Duration) -> Result<Self> {
        if port == 0 {
            bail!("loopback stage bridge port must be non-zero");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .context("failed to build loopback stage HTTP client")?;
        Ok(Self {
            endpoint_url: format!("http://127.0.0.1:{port}/shard/stage"),
            client,
        })
    }
}

#[async_trait]
impl ShardStageExecutor for LoopbackStageBridgeExecutor {
    async fn execute_stage(
        &self,
        ctx: &ShardStageContext,
        input_payload: &[u8],
    ) -> Result<Vec<u8>> {
        let resp = self
            .client
            .post(&self.endpoint_url)
            .header("x-lucid-plan-id", &ctx.plan_id)
            .header("x-lucid-job-id", &ctx.job_id)
            .header("x-lucid-model-cid", &ctx.model_cid_hex)
            .header("x-lucid-stage-index", ctx.stage_index.to_string())
            .header(
                "x-lucid-layer-range",
                format!("{}..{}", ctx.start_layer, ctx.end_layer),
            )
            .body(input_payload.to_vec())
            .send()
            .await
            .context("loopback stage backend request failed")?;

        if !resp.status().is_success() {
            bail!(
                "loopback stage backend returned HTTP {}",
                resp.status().as_u16()
            );
        }
        let bytes = resp
            .bytes()
            .await
            .context("failed reading loopback stage backend output")?;
        if bytes.is_empty() || bytes.len() > SHARD_STAGE_MAX_PAYLOAD_BYTES {
            bail!(
                "loopback stage output size {} outside 1..={SHARD_STAGE_MAX_PAYLOAD_BYTES}",
                bytes.len()
            );
        }
        Ok(bytes.to_vec())
    }
}

/// Configuration for spawning a sandboxed loopback stage-runner binary
/// (e.g. a SHA-256-pinned `llama.cpp` `rpc-server` or pipeline stage runner).
///
/// Security boundary:
/// - Binary path MUST be absolute and verified by SHA-256 before spawn (no
///   `PATH` lookup).
/// - Child environment is cleared via `env_clear()`.
/// - Listener is strictly bound to `127.0.0.1` so remote peers can NEVER
///   bypass libp2p Noise+TLS, `PolicyEngine` authz, or signed partition plans.
#[derive(Debug, Clone)]
pub struct SandboxedStageProcessConfig {
    pub binary_path: PathBuf,
    pub expected_sha256: String,
    pub loopback_port: u16,
    pub extra_args: Vec<String>,
}

/// Owned sandboxed loopback stage subprocess. Killed automatically on drop.
pub struct SandboxedStageProcess {
    child: Child,
    port: u16,
}

impl SandboxedStageProcess {
    /// Verify the binary's SHA-256 digest and spawn it inside an `env_clear()`
    /// loopback-only sandbox (`127.0.0.1:<port>`).
    pub async fn spawn_verified(cfg: &SandboxedStageProcessConfig) -> Result<Self> {
        if !cfg.binary_path.is_absolute() {
            bail!("stage runner binary path must be absolute");
        }
        if cfg.loopback_port == 0 {
            bail!("stage runner loopback_port must be non-zero");
        }
        let meta = std::fs::symlink_metadata(&cfg.binary_path).with_context(|| {
            format!("cannot inspect stage runner {}", cfg.binary_path.display())
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("stage runner binary must be a regular non-symlink file");
        }
        let path_for_hash = cfg.binary_path.clone();
        let actual_sha = tokio::task::spawn_blocking(move || {
            crate::runtime_manager::sha256_file_hex(&path_for_hash)
        })
        .await
        .context("stage runner SHA-256 task panicked")??;
        if !actual_sha.eq_ignore_ascii_case(cfg.expected_sha256.trim()) {
            bail!(
                "stage runner binary SHA-256 mismatch (expected {}, got {actual_sha})",
                cfg.expected_sha256
            );
        }

        let mut cmd = Command::new(&cfg.binary_path);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.env_clear();
        cmd.env("NO_COLOR", "1");
        cmd.arg("--host").arg("127.0.0.1");
        cmd.arg("--port").arg(cfg.loopback_port.to_string());
        for arg in &cfg.extra_args {
            cmd.arg(arg);
        }
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn sandboxed stage runner {}",
                cfg.binary_path.display()
            )
        })?;
        Ok(Self {
            child,
            port: cfg.loopback_port,
        })
    }

    pub fn loopback_port(&self) -> u16 {
        self.port
    }

    pub fn bridge_executor(&self, timeout: Duration) -> Result<LoopbackStageBridgeExecutor> {
        LoopbackStageBridgeExecutor::new(self.port, timeout)
    }

    pub async fn shutdown(mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

/// Completed output of an end-to-end Tier-1 multi-peer sharded pipeline run.
#[derive(Debug, Clone)]
pub struct ShardPipelineOutput {
    pub output_payload: Vec<u8>,
    pub receipts: Vec<SignedShardStageReceipt>,
    pub verification: CompositeShardVerification,
}

/// Build the inbound `/phase/shard-stage/1.0.0` libp2p handler gated by live
/// `NodeConfigStore::cluster_enabled` opt-in plus `PolicyEngine` authz/pause.
///
/// Turning `cluster_enabled` off in `node.toml` (via the Desktop app or
/// `/api/lucid/settings`) immediately rejects inbound stage requests with zero
/// daemon restart.
pub fn make_opt_in_inbound_shard_stage_handler(
    identity: Arc<NodeIdentity>,
    local_peer_id: PeerId,
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    executor: Arc<dyn ShardStageExecutor>,
) -> ShardStageHandler {
    let inner = make_inbound_shard_stage_handler(identity, local_peer_id, policy, executor);
    Arc::new(move |caller_peer: PeerId, request: ShardStageRequest| {
        let inner = inner.clone();
        let node_config = node_config.clone();
        Box::pin(async move {
            if !node_config.snapshot().cluster_enabled {
                return ShardStageResponse {
                    schema_version: SHARD_STAGE_SCHEMA_VERSION,
                    session_id: request.session_id,
                    stage_index: request.stage_index,
                    kind: ShardStageResponseKind::Rejected {
                        reason: "trusted-circle cluster mode is disabled by operator preference"
                            .to_string(),
                    },
                };
            }
            inner(caller_peer, request).await
        })
    })
}

/// Build the inbound `/phase/shard-stage/1.0.0` libp2p handler for a serving
/// node participating in a Trusted Circle.
///
/// Enforces:
/// 1. `PolicyEngine` serving & pause gates (manual pause, battery, thermal).
/// 2. Default-deny caller authorization: explicit allowlist entry or an
///    unexpired enrollment grant, with the plan signer bound to the caller.
/// 3. Cryptographic verification of `SignedShardPartitionPlan` (signature,
///    expiry, contiguous layer coverage, `Tier 1 TrustedCircle` only).
/// 4. Strict binding of `stage_index`, `local_peer_id`, and `local_verifying_key`.
/// 5. Exact SHA-256 input/output commitment signing into `SignedShardStageReceipt`.
pub fn make_inbound_shard_stage_handler(
    identity: Arc<NodeIdentity>,
    local_peer_id: PeerId,
    policy: Arc<PolicyEngine>,
    executor: Arc<dyn ShardStageExecutor>,
) -> ShardStageHandler {
    let local_peer_str = local_peer_id.to_string();
    let local_pubkey_hex = hex::encode(identity.peer_id_bytes());

    Arc::new(move |caller_peer: PeerId, request: ShardStageRequest| {
        let identity = identity.clone();
        let policy = policy.clone();
        let executor = executor.clone();
        let local_peer_str = local_peer_str.clone();
        let local_pubkey_hex = local_pubkey_hex.clone();

        Box::pin(async move {
            let reject = |reason: String| ShardStageResponse {
                schema_version: SHARD_STAGE_SCHEMA_VERSION,
                session_id: request.session_id,
                stage_index: request.stage_index,
                kind: ShardStageResponseKind::Rejected { reason },
            };
            let fail = |reason: String| ShardStageResponse {
                schema_version: SHARD_STAGE_SCHEMA_VERSION,
                session_id: request.session_id,
                stage_index: request.stage_index,
                kind: ShardStageResponseKind::Failed { reason },
            };

            let envelope: InboundPlanEnvelope = match serde_json::from_slice(&request.plan_bytes) {
                Ok(env) => env,
                Err(_) => return reject("malformed shard plan envelope".to_string()),
            };

            // 1. Default-deny Trusted-Circle caller authorization.
            if !is_caller_authorized(&policy, &caller_peer, &envelope.signed_plan) {
                return reject(
                    "caller peer is not authorized for trusted-circle sharded execution"
                        .to_string(),
                );
            }

            // 2. Cryptographically verify the coordinator-signed plan.
            let now_ms = unix_time_ms();
            if let Err(err) = verify_shard_plan(&envelope.signed_plan, now_ms) {
                return reject(format!("invalid shard partition plan: {err}"));
            }
            if envelope.signed_plan.plan.trust_tier != ShardTrustTier::TrustedCircle {
                return reject("untrusted sharded execution is disabled".to_string());
            }

            // 3. Enforce operator policy (manual pause, battery, thermal, model allowlist).
            match policy.should_serve(&envelope.signed_plan.plan.model_alias, 0) {
                PolicyDecision::Allow => {}
                PolicyDecision::Pause { reason } => {
                    return reject(format!("node policy paused shard execution: {reason:?}"));
                }
            }

            // 4. Verify this exact stage is assigned to THIS peer and verifying key.
            let Some(stage) = envelope
                .signed_plan
                .plan
                .stages
                .get(request.stage_index as usize)
            else {
                return reject("requested stage_index out of bounds".to_string());
            };
            if stage.stage_index != request.stage_index
                || stage.peer_id != local_peer_str
                || !stage
                    .verifying_key_hex
                    .eq_ignore_ascii_case(&local_pubkey_hex)
            {
                return reject("stage assignment does not match this peer's identity".to_string());
            }

            // 5. Execute the assigned layer slice and commit exact wire bytes.
            let input_commitment_hex = sha256_hex(&request.input_payload);
            let ctx =
                ShardStageContext::from_plan_stage(&envelope.signed_plan, stage, &envelope.job_id);
            let output_payload = match executor.execute_stage(&ctx, &request.input_payload).await {
                Ok(out) if !out.is_empty() && out.len() <= SHARD_STAGE_MAX_PAYLOAD_BYTES => out,
                Ok(_) => return fail("stage executor returned empty or oversized output".into()),
                Err(err) => return fail(format!("stage execution failed: {err}")),
            };
            let output_commitment_hex = sha256_hex(&output_payload);

            let receipt_body = ShardStageReceiptBody {
                schema_version: SHARD_PLAN_SCHEMA_VERSION,
                plan_id: envelope.signed_plan.plan.plan_id.clone(),
                job_id: envelope.job_id,
                model_cid_hex: envelope.signed_plan.plan.model_cid_hex.clone(),
                stage_index: stage.stage_index,
                start_layer: stage.start_layer,
                end_layer: stage.end_layer,
                peer_id: local_peer_str,
                worker_pubkey_hex: local_pubkey_hex,
                input_commitment_hex,
                output_commitment_hex,
                completed_at_ms: unix_time_ms(),
            };
            let signed_receipt = match sign_stage_receipt(&identity, receipt_body) {
                Ok(r) => r,
                Err(err) => return fail(format!("failed to sign stage receipt: {err}")),
            };
            let receipt_bytes = match serde_json::to_vec(&signed_receipt) {
                Ok(b) => b,
                Err(err) => return fail(format!("failed to encode stage receipt: {err}")),
            };

            ShardStageResponse {
                schema_version: SHARD_STAGE_SCHEMA_VERSION,
                session_id: request.session_id,
                stage_index: request.stage_index,
                kind: ShardStageResponseKind::Completed {
                    output_payload,
                    receipt_bytes,
                },
            }
        })
    })
}

/// How often a live shard-rpc bridge session re-checks the authorization that
/// admitted it. Revoking `cluster_enabled`, the caller's enrollment, or
/// flipping the manual pause tears the session down within this interval.
pub const SHARD_RPC_REAUTHORIZE_INTERVAL: Duration = Duration::from_millis(250);
const SHARD_RPC_BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Build the inbound `/phase/shard-rpc/1.0.0` admission handler for a Tier-1
/// Trusted-Circle provider.
///
/// Each admitted tunnel is bridged onto a fresh TCP connection to
/// `127.0.0.1:<bridge_port>`, where the operator runs
/// `ggml-rpc-server -H 127.0.0.1 -p <bridge_port> -c`. `ggml-rpc` has no
/// authentication of its own, so this handler is the whole access boundary:
///
/// 1. The authenticated libp2p caller is an *enrolled* peer: its Ed25519 key
///    is in `authorized_submitters` or holds an unexpired enrollment grant.
///    `allow_unauthenticated_jobs` never opens a raw tunnel; while that
///    development escape hatch is on, only an explicit `authorized_submitters`
///    entry admits a caller. Un-enrolled peers are dropped by the peer
///    pre-filter before `phase-net` reads anything from them, so they cannot
///    hold handshake slots or learn the node's settings.
/// 2. Live `cluster_enabled = true` in `node.toml` (checked per tunnel, no
///    restart needed to turn it off).
/// 3. The operator's manual pause is not engaged.
///
/// The same checks re-run every [`SHARD_RPC_REAUTHORIZE_INTERVAL`] for as
/// long as a session lives; the first failure drops the bridge connection
/// (and with it the remote coordinator's RPC session) fail-closed.
/// Cross-workload exclusion for inbound tensor services.
///
/// `ggml-rpc-server` answers one connection at a time, and a coordinator keeps
/// its connection for as long as its model stays loaded. So text connections
/// coexist only when they come from the same coordinator; another one is
/// refused at once instead of waiting on a server that will not answer. An
/// image job requires all of them to be closed and denies new text connections
/// until its lease ends.
#[derive(Clone, Default, Debug)]
pub struct RpcWorkloadGate(Arc<std::sync::Mutex<RpcWorkload>>);

#[derive(Default, Debug)]
struct RpcWorkload {
    text: usize,
    /// The coordinator behind the open text connections.
    holder: Option<PeerId>,
    image: bool,
}

/// Refusal for a coordinator that wants a helper another one is using.
pub const SHARD_RPC_IN_USE: &str = "helper is in use by another computer";
pub(crate) struct RpcWorkloadPermit {
    gate: RpcWorkloadGate,
    image: bool,
}
impl RpcWorkloadGate {
    /// Public cluster capacity is offered only when no local execution
    /// slot or inbound image lease is in use. Text RPC connections persist
    /// with warm models, and do not independently imply active generation.
    pub fn public_cluster_idle(&self, queue: &crate::router::queue::SlotQueue) -> bool {
        self.0.lock().is_ok_and(|state| !state.image) && queue.stats().active_slots == 0
    }
    pub(crate) fn try_image(&self) -> Option<RpcWorkloadPermit> {
        let mut state = self.0.lock().ok()?;
        if state.text != 0 || state.image {
            return None;
        }
        state.image = true;
        Some(RpcWorkloadPermit {
            gate: self.clone(),
            image: true,
        })
    }
    fn try_text(&self, caller: PeerId) -> Result<RpcWorkloadPermit, &'static str> {
        const RESERVED: &str = "GPU reserved for another workload";
        let mut state = self.0.lock().map_err(|_| RESERVED)?;
        if state.image {
            return Err(RESERVED);
        }
        if state.holder.is_some_and(|holder| holder != caller) {
            return Err(SHARD_RPC_IN_USE);
        }
        state.text = state.text.checked_add(1).ok_or(RESERVED)?;
        state.holder = Some(caller);
        Ok(RpcWorkloadPermit {
            gate: self.clone(),
            image: false,
        })
    }

    /// Whether a coordinator other than `caller` is using this helper.
    pub fn in_use_by_other(&self, caller: &PeerId) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.holder.is_some_and(|holder| holder != *caller))
    }
}
#[cfg(test)]
mod rpc_workload_tests {
    use super::*;
    #[test]
    fn public_cluster_idle_checks_actual_slot_and_image_leases() {
        use crate::router::queue::{QueueCaller, SlotQueue, SlotQueueConfig};
        let gate = RpcWorkloadGate::default();
        let queue = SlotQueue::new(SlotQueueConfig::default(), || 1);
        assert!(gate.public_cluster_idle(&queue));
        for caller in [
            QueueCaller::Local,
            QueueCaller::TrustedCircle(PeerId::random()),
        ] {
            let permit = queue.try_acquire(caller).unwrap();
            assert!(!gate.public_cluster_idle(&queue));
            drop(permit);
            assert!(gate.public_cluster_idle(&queue));
        }
        let image = gate.try_image().unwrap();
        assert!(!gate.public_cluster_idle(&queue));
        drop(image);
        assert!(gate.public_cluster_idle(&queue));
    }

    #[test]
    fn text_connections_and_image_lease_never_overlap() {
        let gate = RpcWorkloadGate::default();
        let caller = PeerId::random();
        let a = gate.try_text(caller).unwrap();
        let b = gate.try_text(caller).unwrap();
        assert!(gate.try_image().is_none());
        drop(a);
        assert!(gate.try_image().is_none());
        drop(b);
        let image = gate.try_image().unwrap();
        assert!(gate.try_text(caller).is_err());
        assert!(gate.try_image().is_none());
        drop(image);
        assert!(gate.try_text(caller).is_ok());
    }

    #[test]
    fn one_coordinator_at_a_time_uses_the_text_service() {
        let gate = RpcWorkloadGate::default();
        let (first, second) = (PeerId::random(), PeerId::random());
        assert!(!gate.in_use_by_other(&second));

        let loading = gate.try_text(first).unwrap();
        let serving = gate.try_text(first).unwrap();
        assert!(!gate.in_use_by_other(&first));
        assert!(gate.in_use_by_other(&second));
        assert_eq!(gate.try_text(second).err(), Some(SHARD_RPC_IN_USE));

        // It stays taken until the last of the holder's connections closes.
        drop(loading);
        assert_eq!(gate.try_text(second).err(), Some(SHARD_RPC_IN_USE));
        drop(serving);
        assert!(!gate.in_use_by_other(&second));
        let _theirs = gate.try_text(second).unwrap();
        assert_eq!(gate.try_text(first).err(), Some(SHARD_RPC_IN_USE));
    }
}

impl Drop for RpcWorkloadPermit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.gate.0.lock() {
            if self.image {
                state.image = false;
            } else {
                state.text = state.text.saturating_sub(1);
                if state.text == 0 {
                    state.holder = None;
                }
            }
        }
    }
}

pub fn make_opt_in_inbound_shard_rpc_handler(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    bridge_port: u16,
) -> Result<ShardRpcHandler> {
    make_opt_in_inbound_shard_rpc_handler_with_gate(
        policy,
        node_config,
        bridge_port,
        RpcWorkloadGate::default(),
    )
}
pub fn make_opt_in_inbound_shard_rpc_handler_with_gate(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    bridge_port: u16,
    workload_gate: RpcWorkloadGate,
) -> Result<ShardRpcHandler> {
    if bridge_port == 0 {
        bail!("shard rpc bridge port must be non-zero");
    }
    let filter_policy = policy.clone();
    let handler = ShardRpcHandler::new(move |caller: PeerId, _open| {
        let policy = policy.clone();
        let node_config = node_config.clone();
        let workload_gate = workload_gate.clone();
        async move {
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                tracing::info!(peer = %caller, reason, "refusing shard rpc tunnel");
                return ShardRpcAdmission::reject(reason);
            }
            let workload_permit = match workload_gate.try_text(caller) {
                Ok(permit) => permit,
                Err(reason) => {
                    tracing::info!(peer = %caller, reason, "refusing shard rpc tunnel");
                    return ShardRpcAdmission::reject(reason);
                }
            };
            let connect = tokio::time::timeout(
                SHARD_RPC_BRIDGE_CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, bridge_port)),
            )
            .await;
            let bridge = match connect {
                Ok(Ok(bridge)) => bridge,
                Ok(Err(error)) => {
                    tracing::warn!(peer = %caller, bridge_port, %error, "shard rpc loopback bridge is unreachable");
                    return ShardRpcAdmission::reject("local shard rpc backend is unavailable");
                }
                Err(_) => {
                    tracing::warn!(peer = %caller, bridge_port, "shard rpc loopback bridge connect timed out");
                    return ShardRpcAdmission::reject("local shard rpc backend is unavailable");
                }
            };
            // ggml-rpc is chatty and latency-bound (one small command per
            // graph step); never let Nagle batch it.
            let _ = bridge.set_nodelay(true);
            // Authorization may have changed while connecting.
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                return ShardRpcAdmission::reject(reason);
            }
            tracing::info!(peer = %caller, bridge_port, "admitted shard rpc tunnel");
            let revoked = async move {
                let _permit = workload_permit;
                shard_rpc_authorization_revoked(policy, node_config, caller).await;
            };
            ShardRpcAdmission::Accept(ShardRpcLocalEndpoint::new(bridge).with_revocation(revoked))
        }
    });
    Ok(handler.with_peer_filter(move |peer| is_enrolled_shard_rpc_peer(&filter_policy, peer)))
}

/// Derive the content-addressed `slice-cache-v2` directory as a sibling of the
/// managed `ggml-rpc-cache` directory (`<cache_dir>/lucidd/slice-cache-v2`).
/// Using a versioned directory isolates SHA-256-verified v2 slices from any
/// legacy `slice-cache` files or `ggml-rpc-server -c` hardlinks (including on
/// rollback to pre-v0.2.0 builds).
pub fn slice_cache_dir_for_rpc_cache(rpc_cache_dir: &Path) -> PathBuf {
    rpc_cache_dir
        .parent()
        .unwrap_or(rpc_cache_dir)
        .join("slice-cache-v2")
}

/// Default content-addressed v2 slice cache directory for this OS user.
pub fn default_slice_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("lucidd")
        .join("slice-cache-v2")
}

/// Default `ggml-rpc-server -c` FNV-1a-64 hash cache directory (`LLAMA_CACHE/rpc`).
pub fn default_rpc_hash_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("lucidd")
        .join("ggml-rpc-cache")
        .join("rpc")
}

/// Build the inbound `/phase/shard-rpc/2.0.0` wire-deduplicated admission handler.
/// Applies the exact same enrollment, `cluster_enabled`, pause, and live-revocation
/// boundary as [`make_opt_in_inbound_shard_rpc_handler`], while expanding any
/// `LUCID_RPC_CMD_SET_TENSOR_HYDRATED` references from `slice_cache_dir` straight
/// into the loopback `ggml-rpc-server`.
pub fn make_opt_in_inbound_shard_rpc_dedup_handler(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    bridge_port: u16,
    slice_cache_dir: PathBuf,
) -> Result<ShardRpcHandler> {
    make_opt_in_inbound_shard_rpc_dedup_handler_with_gate(
        policy,
        node_config,
        bridge_port,
        slice_cache_dir,
        RpcWorkloadGate::default(),
    )
}
pub fn make_opt_in_inbound_shard_rpc_dedup_handler_with_gate(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    bridge_port: u16,
    slice_cache_dir: PathBuf,
    workload_gate: RpcWorkloadGate,
) -> Result<ShardRpcHandler> {
    if bridge_port == 0 {
        bail!("shard rpc dedup bridge port must be non-zero");
    }
    ensure_slice_cache_v2(&slice_cache_dir)?;
    let filter_policy = policy.clone();
    let handler = ShardRpcHandler::new(move |caller: PeerId, _open| {
        let policy = policy.clone();
        let node_config = node_config.clone();
        let slice_cache_dir = slice_cache_dir.clone();
        let workload_gate = workload_gate.clone();
        async move {
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                tracing::info!(peer = %caller, reason, "refusing shard rpc dedup tunnel");
                return ShardRpcAdmission::reject(reason);
            }
            let workload_permit = match workload_gate.try_text(caller) {
                Ok(permit) => permit,
                Err(reason) => {
                    tracing::info!(peer = %caller, reason, "refusing shard rpc tunnel");
                    return ShardRpcAdmission::reject(reason);
                }
            };
            let connect = tokio::time::timeout(
                SHARD_RPC_BRIDGE_CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, bridge_port)),
            )
            .await;
            let bridge = match connect {
                Ok(Ok(bridge)) => bridge,
                Ok(Err(error)) => {
                    tracing::warn!(peer = %caller, bridge_port, %error, "shard rpc dedup loopback bridge is unreachable");
                    return ShardRpcAdmission::reject("local shard rpc backend is unavailable");
                }
                Err(_) => {
                    tracing::warn!(peer = %caller, bridge_port, "shard rpc dedup loopback bridge connect timed out");
                    return ShardRpcAdmission::reject("local shard rpc backend is unavailable");
                }
            };
            let _ = bridge.set_nodelay(true);
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                return ShardRpcAdmission::reject(reason);
            }
            let (bridge_read, mut bridge_write) = bridge.into_split();
            // `tunnel_to_decoder` receives bytes from the remote coordinator via
            // `ShardRpcLocalEndpoint`'s write half; the background task decodes
            // hydrated refs and writes standard `ggml-rpc` frames to `bridge_write`.
            let (tunnel_writer, decoder_reader) = tokio::io::duplex(256 * 1024);
            tokio::spawn(async move {
                if let Err(error) = crate::worker_llama::rpc_peers::pump_dedup_tunnel_to_rpc_server(
                    decoder_reader,
                    &mut bridge_write,
                    slice_cache_dir,
                )
                .await
                {
                    tracing::debug!(%error, "shard rpc dedup helper decoder ended");
                }
                let _ = bridge_write.shutdown().await;
            });
            let endpoint_io = tokio::io::join(bridge_read, tunnel_writer);
            tracing::info!(peer = %caller, bridge_port, "admitted wire-dedup shard rpc v2 tunnel");
            let revoked = async move {
                let _permit = workload_permit;
                shard_rpc_authorization_revoked(policy, node_config, caller).await;
            };
            ShardRpcAdmission::Accept(
                ShardRpcLocalEndpoint::new(endpoint_io).with_revocation(revoked),
            )
        }
    });
    Ok(handler.with_peer_filter(move |peer| is_enrolled_shard_rpc_peer(&filter_policy, peer)))
}

// ---------------------------------------------------------------------------
// Trusted-Source Slice Hydration Engine (/phase/shard-hydrate/1.0.0)
// ---------------------------------------------------------------------------

/// Default helper slice-cache disk ceiling when `disk_budget_bytes` is unset (64 GiB).
const DEFAULT_SLICE_CACHE_BUDGET_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Concurrent HTTP Range tensor downloads per hydration job.
const HYDRATION_HTTP_CONCURRENCY: usize = 4;
/// Streams a helper opens to its coordinator per hydration job. A node admits
/// four streams per peer across all workloads, so this leaves room for chats.
const COORDINATOR_PULL_STREAMS: usize = 2;
/// Most bytes one of those streams carries, so an interruption costs little.
const COORDINATOR_PULL_SPAN_BYTES: u64 = 512 * 1024 * 1024;
/// Longest one such stream may take. Silence ends it much sooner.
const COORDINATOR_PULL_DEADLINE: Duration = Duration::from_secs(45 * 60);
/// Attempts in a row that may fetch nothing before the helper gives up.
const COORDINATOR_PULL_IDLE_ATTEMPTS: u32 = 3;
/// Why a helper with nowhere to fetch slices from stops. Helpers from before
/// slices came from the coordinator say the same, and can only download.
pub(crate) const NO_SLICE_SOURCE: &str =
    "no trusted HTTPS source URL available for uncached slices";
/// How long finished slices are kept for the coordinator after it last asked
/// about them. It asks right before it loads the model, and a slice missing
/// then fails that load.
const SLICE_HANDOFF: Duration = Duration::from_secs(5 * 60);

/// Enrolled control message sent over `/phase/shard-hydrate/1.0.0`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ShardHydrateControlRequest {
    Start {
        signed_manifest: SignedSliceHydrationManifest,
    },
    Poll {
        model_cid_hex: String,
    },
    Cancel {
        model_cid_hex: String,
    },
}

/// Helper response carried over `/phase/shard-hydrate/1.0.0`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ShardHydrateControlResponse {
    pub model_cid_hex: String,
    /// `"ready"`, `"hydrating"`, `"partial"`, `"cancelled"`, or `"error"`
    pub state: String,
    pub ready_tensors: u32,
    pub total_tensors: u32,
    pub ready_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: u64,
    /// Lowercase 64-hex SHA-256 digests currently verified on disk in `slice-cache`.
    pub ready_sha256s: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Bytes received so far, unfinished tensors included. Shows that a large
    /// tensor is still arriving; only `ready_*` counts what can be used.
    #[serde(default)]
    pub received_bytes: u64,
}

struct HydrationJobState {
    job_id: u64,
    model_cid_hex: String,
    state: String,
    total_tensors: u32,
    total_bytes: u64,
    ready_bytes: u64,
    started_at: std::time::Instant,
    received_bytes: u64,
    ready_sha256s: std::collections::HashSet<String>,
    error: Option<String>,
    cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    /// When the job ended, however it ended.
    settled_at: Option<std::time::Instant>,
}

impl HydrationJobState {
    /// Whether its coordinator may still be about to load these slices.
    fn holds_slices(&self) -> bool {
        self.settled_at
            .is_none_or(|at| at.elapsed() < SLICE_HANDOFF)
    }

    fn to_response(&self) -> ShardHydrateControlResponse {
        let elapsed_secs = self.started_at.elapsed().as_secs_f64();
        let bytes_per_sec = if self.received_bytes > 0 && elapsed_secs > 0.05 {
            (self.received_bytes as f64 / elapsed_secs) as u64
        } else {
            0
        };
        let mut ready_sha256s: Vec<String> = self.ready_sha256s.iter().cloned().collect();
        ready_sha256s.sort_unstable();
        ShardHydrateControlResponse {
            model_cid_hex: self.model_cid_hex.clone(),
            state: self.state.clone(),
            ready_tensors: ready_sha256s.len() as u32,
            total_tensors: self.total_tensors,
            ready_bytes: self.ready_bytes,
            total_bytes: self.total_bytes,
            bytes_per_sec,
            ready_sha256s,
            error: self.error.clone(),
            received_bytes: self.received_bytes,
        }
    }
}

/// RAII guard that unlinks a staging `.tmp` file on any early error,
/// cancellation, or dropped future unless explicitly defused after rename.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn sweep_stale_slice_temp_files(slice_cache_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(slice_cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && name.ends_with(".tmp") {
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_file() || meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// Marker file indicating `slice-cache-v2` has been initialized and purged of
/// any pre-v2 hardlinked entries so every file in the directory is an
/// independent, SHA-256-verified regular file.
const SLICE_CACHE_V2_MARKER: &str = ".slice-cache-v2";

/// Purge pre-v2 entries (if any) once per directory before serving or
/// admitting cached tensors. Never sweeps `.tmp` files when the v2 marker
/// already exists so concurrent hydration jobs' in-flight staging files stay
/// intact (stale `.tmp` files are swept once at startup).
fn ensure_slice_cache_v2(slice_cache_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(slice_cache_dir)?;
    let marker = slice_cache_dir.join(SLICE_CACHE_V2_MARKER);
    if marker.is_file() {
        return Ok(());
    }
    if let Ok(entries) = std::fs::read_dir(slice_cache_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_file() || meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    let tmp = slice_cache_dir.join(format!(
        ".slice-cache-v2.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempFileGuard::new(tmp.clone());
    std::fs::write(&tmp, b"v2\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &marker)?;
    guard.defuse();
    Ok(())
}

/// Helper-side engine that hydrates assigned layer tensors from local verified
/// GGUFs, the coordinator itself, or an allowlisted HTTPS Range source, with
/// fail-closed SHA-256 verification. The coordinator decides between the last
/// two: it names an HTTPS source only for helpers off its local network.
pub struct ShardHydrationEngine {
    local_peer: PeerId,
    /// Weak: the network handle owns the handler that owns this engine.
    coordinator_pull: Option<std::sync::Weak<Discovery>>,
    slice_cache_dir: PathBuf,
    verified_models_dir: Option<PathBuf>,
    tor_mode: bool,
    next_job_id: std::sync::atomic::AtomicU64,
    jobs: Arc<std::sync::Mutex<std::collections::HashMap<(PeerId, String), HydrationJobState>>>,
    /// One job writes at a time, so each sees the disk space the last one left.
    writing: Arc<tokio::sync::Semaphore>,
}

impl ShardHydrationEngine {
    pub fn new(
        local_peer: PeerId,
        slice_cache_dir: PathBuf,
        _rpc_hash_cache_dir: PathBuf,
        verified_models_dir: Option<PathBuf>,
        tor_mode: bool,
    ) -> Self {
        if slice_cache_dir.exists() {
            sweep_stale_slice_temp_files(&slice_cache_dir);
        }
        Self {
            local_peer,
            coordinator_pull: None,
            slice_cache_dir,
            verified_models_dir,
            tor_mode,
            next_job_id: std::sync::atomic::AtomicU64::new(1),
            jobs: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            writing: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    /// Fetch slices from the coordinator over the existing peer connection
    /// when it names no HTTPS source.
    pub fn with_coordinator_pull(mut self, discovery: &Arc<Discovery>) -> Self {
        self.coordinator_pull = Some(Arc::downgrade(discovery));
        self
    }

    pub async fn handle_request(
        self: &Arc<Self>,
        caller: PeerId,
        request: ShardHydrateControlRequest,
        disk_budget_bytes: u64,
    ) -> Result<ShardHydrateControlResponse> {
        match request {
            ShardHydrateControlRequest::Poll { model_cid_hex } => {
                let cid = model_cid_hex.to_ascii_lowercase();
                let key = (caller, cid.clone());
                let mut jobs = self
                    .jobs
                    .lock()
                    .map_err(|_| anyhow!("hydration state lock poisoned"))?;
                if let Some(job) = jobs.get_mut(&key) {
                    if job.settled_at.is_some() {
                        // The coordinator still wants them: name only what is
                        // on disk now, and keep that for it again.
                        job.ready_sha256s
                            .retain(|sha| self.slice_cache_dir.join(sha).is_file());
                        job.settled_at = Some(std::time::Instant::now());
                    }
                    Ok(job.to_response())
                } else {
                    Ok(ShardHydrateControlResponse {
                        model_cid_hex: cid,
                        state: "idle".to_string(),
                        ready_tensors: 0,
                        total_tensors: 0,
                        ready_bytes: 0,
                        total_bytes: 0,
                        bytes_per_sec: 0,
                        ready_sha256s: Vec::new(),
                        error: None,
                        received_bytes: 0,
                    })
                }
            }
            ShardHydrateControlRequest::Cancel { model_cid_hex } => {
                let cid = model_cid_hex.to_ascii_lowercase();
                let key = (caller, cid.clone());
                let mut jobs = self
                    .jobs
                    .lock()
                    .map_err(|_| anyhow!("hydration state lock poisoned"))?;
                if let Some(job) = jobs.get_mut(&key) {
                    if let Some(tx) = job.cancel_tx.take() {
                        let _ = tx.send(true);
                    }
                    if job.state == "hydrating" {
                        job.state = "cancelled".to_string();
                        job.settled_at = Some(std::time::Instant::now());
                    }
                    Ok(job.to_response())
                } else {
                    Ok(ShardHydrateControlResponse {
                        model_cid_hex: cid,
                        state: "cancelled".to_string(),
                        ready_tensors: 0,
                        total_tensors: 0,
                        ready_bytes: 0,
                        total_bytes: 0,
                        bytes_per_sec: 0,
                        ready_sha256s: Vec::new(),
                        error: None,
                        received_bytes: 0,
                    })
                }
            }
            ShardHydrateControlRequest::Start { signed_manifest } => {
                verify_slice_hydration_manifest(
                    &signed_manifest,
                    &caller,
                    &self.local_peer,
                    unix_time_ms(),
                )?;
                let manifest = signed_manifest.manifest;
                let model_cid = manifest.model_cid_hex.to_ascii_lowercase();
                let job_key = (caller, model_cid.clone());
                let total_tensors = manifest.tensors.len() as u32;
                let total_bytes = manifest.total_bytes()?;

                // Honor explicit zero-disk-budget promises strictly: never write
                // slice files or escalate 0 to DEFAULT_SLICE_CACHE_BUDGET_BYTES.
                if disk_budget_bytes == 0 {
                    return Ok(ShardHydrateControlResponse {
                        model_cid_hex: model_cid,
                        state: "partial".to_string(),
                        ready_tensors: 0,
                        total_tensors,
                        ready_bytes: 0,
                        total_bytes,
                        bytes_per_sec: 0,
                        ready_sha256s: Vec::new(),
                        error: Some(
                            "helper disk budget is 0 bytes; slice caching is disabled".to_string(),
                        ),
                        received_bytes: 0,
                    });
                }
                if total_bytes > disk_budget_bytes {
                    bail!(
                        "slice hydration manifest ({total_bytes} bytes) exceeds helper disk budget ({disk_budget_bytes} bytes)"
                    );
                }

                ensure_slice_cache_v2(&self.slice_cache_dir)?;

                // Held until the job is registered: eviction takes the same lock,
                // so nothing counted as ready here can go before it is protected.
                let mut jobs = self
                    .jobs
                    .lock()
                    .map_err(|_| anyhow!("hydration state lock poisoned"))?;

                // 1. Check what is already verified in local v2 slice-cache.
                let mut ready_sha256s = std::collections::HashSet::new();
                let mut ready_bytes = 0_u64;
                let mut missing: Vec<SliceTensorEntry> = Vec::new();
                for entry in &manifest.tensors {
                    if slice_is_cached(&self.slice_cache_dir, entry) {
                        ready_sha256s.insert(entry.sha256_hex.clone());
                        ready_bytes = ready_bytes.saturating_add(entry.size);
                    } else {
                        missing.push(entry.clone());
                    }
                }

                // 2. Fast-path: if everything is already cached, return ready immediately!
                if missing.is_empty() {
                    let job_id = self
                        .next_job_id
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let resp = ShardHydrateControlResponse {
                        model_cid_hex: model_cid.clone(),
                        state: "ready".to_string(),
                        ready_tensors: ready_sha256s.len() as u32,
                        total_tensors,
                        ready_bytes,
                        total_bytes,
                        bytes_per_sec: 0,
                        ready_sha256s: {
                            let mut v: Vec<String> = ready_sha256s.into_iter().collect();
                            v.sort_unstable();
                            v
                        },
                        error: None,
                        received_bytes: 0,
                    };
                    if let Some(prev) = jobs.get_mut(&job_key) {
                        if let Some(tx) = prev.cancel_tx.take() {
                            let _ = tx.send(true);
                        }
                    }
                    let now = std::time::Instant::now();
                    jobs.insert(
                        job_key,
                        HydrationJobState {
                            job_id,
                            model_cid_hex: resp.model_cid_hex.clone(),
                            state: resp.state.clone(),
                            total_tensors,
                            total_bytes,
                            ready_bytes,
                            started_at: now,
                            received_bytes: 0,
                            ready_sha256s: resp.ready_sha256s.iter().cloned().collect(),
                            error: None,
                            cancel_tx: None,
                            settled_at: Some(now),
                        },
                    );
                    return Ok(resp);
                }

                // Cancel any prior in-flight job for this (caller, model_cid) before spawning a fresh one.
                let job_id = self
                    .next_job_id
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                let initial_resp = {
                    if let Some(prev) = jobs.get_mut(&job_key) {
                        if let Some(tx) = prev.cancel_tx.take() {
                            let _ = tx.send(true);
                        }
                    }
                    let job = HydrationJobState {
                        job_id,
                        model_cid_hex: model_cid.clone(),
                        state: "hydrating".to_string(),
                        total_tensors,
                        total_bytes,
                        ready_bytes,
                        started_at: std::time::Instant::now(),
                        received_bytes: 0,
                        ready_sha256s,
                        error: None,
                        cancel_tx: Some(cancel_tx),
                        settled_at: None,
                    };
                    let resp = job.to_response();
                    jobs.insert(job_key.clone(), job);
                    resp
                };
                drop(jobs);

                let engine = Arc::clone(self);
                let source_url = manifest.source_url.clone();
                let keep_set: std::collections::HashSet<String> = manifest
                    .tensors
                    .iter()
                    .map(|t| t.sha256_hex.clone())
                    .collect();

                tokio::spawn(async move {
                    engine
                        .run_background_hydration(
                            job_id,
                            job_key,
                            missing,
                            source_url,
                            keep_set,
                            disk_budget_bytes,
                            cancel_rx,
                        )
                        .await;
                });

                Ok(initial_resp)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_background_hydration(
        self: Arc<Self>,
        job_id: u64,
        job_key: (PeerId, String),
        mut missing: Vec<SliceTensorEntry>,
        source_url: Option<String>,
        keep_set: std::collections::HashSet<String>,
        disk_budget_bytes: u64,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let model_cid = job_key.1.clone();
        let _writing = tokio::select! {
            _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                self.mark_job_state(job_id, &job_key, "cancelled", None);
                return;
            }
            permit = self.writing.clone().acquire_owned() => permit,
        };
        // The job before this one may have fetched some of the same slices.
        missing.retain(|entry| {
            let cached = slice_is_cached(&self.slice_cache_dir, entry);
            if cached {
                self.record_tensor_ready(job_id, &job_key, &entry.sha256_hex, entry.size);
            }
            !cached
        });
        // It also used disk space, so measure what is free again.
        let disk_budget_bytes = disk_budget_bytes.min(slice_cache_budget(
            u64::MAX,
            slice_cache_total_bytes(&self.slice_cache_dir),
            crate::starter_models::free_disk_bytes(&self.slice_cache_dir),
        ));
        // Evict oldest unused slice-cache entries before pulling new bytes and
        // fail closed if eviction cannot make room within the operator's budget.
        let needed_bytes: u64 = missing.iter().map(|t| t.size).sum();
        if let Err(err) = self.make_room(
            &job_key.0,
            keep_set,
            disk_budget_bytes.saturating_sub(needed_bytes),
        ) {
            self.mark_job_state(
                job_id,
                &job_key,
                "error",
                Some(format!("slice cache eviction failed: {err}")),
            );
            return;
        }
        if slice_cache_total_bytes(&self.slice_cache_dir).saturating_add(needed_bytes)
            > disk_budget_bytes
        {
            self.mark_job_state(
                job_id,
                &job_key,
                "error",
                Some("insufficient helper disk budget after eviction".to_string()),
            );
            return;
        }

        // 1. Local verified GGUF fast-path (zero network!).
        if let Some(ref models_dir) = self.verified_models_dir {
            let local_gguf = models_dir.join(format!("{model_cid}.gguf"));
            if local_gguf.is_file() {
                let mut still_missing = Vec::new();
                for entry in missing {
                    if *cancel_rx.borrow() {
                        self.mark_job_state(job_id, &job_key, "cancelled", None);
                        return;
                    }
                    let gguf_clone = local_gguf.clone();
                    let slice_dir = self.slice_cache_dir.clone();
                    let entry_clone = entry.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        hydrate_tensor_from_local_file(&gguf_clone, &entry_clone, &slice_dir)
                    })
                    .await;
                    match res {
                        Ok(Ok(())) => self.record_tensor_ready(
                            job_id,
                            &job_key,
                            &entry.sha256_hex,
                            entry.size,
                        ),
                        _ => still_missing.push(entry),
                    }
                }
                missing = still_missing;
            }
        }

        if missing.is_empty() {
            self.mark_job_state(job_id, &job_key, "ready", None);
            return;
        }

        // 2. The coordinator, over the connection this request came in on.
        let coordinator = self
            .coordinator_pull
            .as_ref()
            .filter(|_| source_url.is_none() && !self.tor_mode)
            .and_then(std::sync::Weak::upgrade);
        let coordinator = match coordinator {
            Some(discovery) if discovery.is_on_local_network(&job_key.0).await => Some(discovery),
            _ => None,
        };
        if let Some(discovery) = coordinator {
            let failure = self
                .pull_from_coordinator(&discovery, job_id, &job_key, missing, &mut cancel_rx)
                .await;
            if *cancel_rx.borrow() {
                self.mark_job_state(job_id, &job_key, "cancelled", None);
            } else if let Some(error) = failure {
                tracing::warn!(model_cid = %model_cid, %error, "could not fetch every slice from the coordinator");
                self.mark_job_state(job_id, &job_key, "partial", Some(error));
            } else {
                self.mark_job_state(job_id, &job_key, "ready", None);
            }
            return;
        }

        // 3. Direct HTTPS Range hydration (hard-blocked in Tor mode!).
        if self.tor_mode {
            self.mark_job_state(
                job_id,
                &job_key,
                "partial",
                Some("external HTTPS slice hydration is disabled in Tor mode".to_string()),
            );
            return;
        }
        let Some(url_str) = source_url else {
            self.mark_job_state(
                job_id,
                &job_key,
                "partial",
                Some(NO_SLICE_SOURCE.to_string()),
            );
            return;
        };
        let validated_url = match validate_trusted_hydration_url(&url_str) {
            Ok(u) => u,
            Err(err) => {
                self.mark_job_state(job_id, &job_key, "error", Some(err.to_string()));
                return;
            }
        };

        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .user_agent(concat!("lucidd/", env!("CARGO_PKG_VERSION")))
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                self.mark_job_state(job_id, &job_key, "error", Some(err.to_string()));
                return;
            }
        };

        let sem = Arc::new(tokio::sync::Semaphore::new(HYDRATION_HTTP_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        for entry in missing {
            let permit = tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        join_set.abort_all();
                        self.mark_job_state(job_id, &job_key, "cancelled", None);
                        return;
                    }
                    continue;
                }
                p = sem.clone().acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => break,
                }
            };
            let engine = Arc::clone(&self);
            let client = client.clone();
            let url = validated_url.clone();
            let key_clone = job_key.clone();
            let cancel_clone = cancel_rx.clone();
            join_set.spawn(async move {
                let _permit = permit;
                if *cancel_clone.borrow() {
                    return Ok(());
                }
                hydrate_tensor_from_https_range(
                    &client,
                    &url,
                    &entry,
                    &engine.slice_cache_dir,
                    cancel_clone,
                    |bytes| engine.record_received(job_id, &key_clone, bytes),
                )
                .await?;
                engine.record_tensor_ready(job_id, &key_clone, &entry.sha256_hex, entry.size);
                Ok::<(), anyhow::Error>(())
            });
        }

        let mut first_error: Option<String> = None;
        while let Some(res) = join_set.join_next().await {
            if *cancel_rx.borrow() {
                join_set.abort_all();
                self.mark_job_state(job_id, &job_key, "cancelled", None);
                return;
            }
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err.to_string());
                    }
                }
                Err(join_err) => {
                    if first_error.is_none() {
                        first_error = Some(join_err.to_string());
                    }
                }
            }
        }

        if let Some(err) = first_error {
            tracing::warn!(model_cid = %model_cid, error = %err, "helper slice hydration finished with errors");
            self.mark_job_state(job_id, &job_key, "partial", Some(err));
        } else {
            self.mark_job_state(job_id, &job_key, "ready", None);
        }
    }

    /// Evict the oldest slices down to `max_bytes`, sparing `keep` and what
    /// other coordinators are about to load.
    fn make_room(
        &self,
        caller: &PeerId,
        mut keep: std::collections::HashSet<String>,
        max_bytes: u64,
    ) -> Result<u64> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| anyhow!("hydration state lock poisoned"))?;
        for ((owner, _), job) in jobs.iter() {
            if owner != caller && job.holds_slices() {
                keep.extend(job.ready_sha256s.iter().cloned());
            }
        }
        evict_slice_cache_lru(&self.slice_cache_dir, &keep, max_bytes)
    }

    /// Fetch `missing` from the coordinator. Returns why anything is still
    /// missing, or `None` when everything arrived and verified.
    async fn pull_from_coordinator(
        &self,
        discovery: &Discovery,
        job_id: u64,
        job_key: &(PeerId, String),
        mut missing: Vec<SliceTensorEntry>,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<String> {
        use futures_util::StreamExt as _;

        let mut idle_attempts = 0;
        loop {
            let before = missing.len();
            let pulls = futures_util::stream::iter(crate::worker_llama::rpc_peers::slice_spans(
                missing,
                COORDINATOR_PULL_SPAN_BYTES,
            ))
            .map(|span| self.pull_span(discovery, job_id, job_key, span))
            .buffer_unordered(COORDINATOR_PULL_STREAMS)
            .collect::<Vec<_>>();
            let results = tokio::select! {
                // Dropping the transfers closes their streams.
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => return None,
                results = pulls => results,
            };
            missing = Vec::new();
            let mut error = None;
            for (left, failure) in results {
                missing.extend(left);
                error = error.or(failure);
            }
            if missing.is_empty() {
                return None;
            }
            idle_attempts = if missing.len() < before {
                0
            } else {
                idle_attempts + 1
            };
            if idle_attempts >= COORDINATOR_PULL_IDLE_ATTEMPTS {
                return Some(error.unwrap_or_else(|| "the coordinator sent no slices".to_string()));
            }
            tokio::select! {
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => return None,
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    /// Fetch one run of tensors on one stream, saving each as it completes.
    /// Returns the tensors that did not make it and why.
    async fn pull_span(
        &self,
        discovery: &Discovery,
        job_id: u64,
        job_key: &(PeerId, String),
        span: Vec<SliceTensorEntry>,
    ) -> (Vec<SliceTensorEntry>, Option<String>) {
        let mut done = 0;
        let result = self
            .stream_span(discovery, job_id, job_key, &span, &mut done)
            .await;
        match result {
            Ok(()) => (Vec::new(), None),
            Err(error) => (span[done..].to_vec(), Some(format!("{error:#}"))),
        }
    }

    async fn stream_span(
        &self,
        discovery: &Discovery,
        job_id: u64,
        job_key: &(PeerId, String),
        span: &[SliceTensorEntry],
        done: &mut usize,
    ) -> Result<()> {
        let (coordinator, model_cid) = job_key;
        if !discovery.is_on_local_network(coordinator).await {
            bail!("the coordinator is no longer on this network");
        }
        let (start, end) = crate::worker_llama::rpc_peers::span_range(span);
        let content_id: [u8; 32] = hex::decode(model_cid)?
            .try_into()
            .map_err(|_| anyhow!("model CID is not 32 bytes"))?;
        let deadline_ms = u64::try_from(COORDINATOR_PULL_DEADLINE.as_millis())?;
        let mut stream = discovery
            .open_blob_stream(
                *coordinator,
                BlobStreamRequest {
                    schema_version: phase_net::BLOB_STREAM_SCHEMA_VERSION,
                    content_id,
                    offset: start,
                    deadline_unix_ms: unix_time_ms().saturating_add(deadline_ms),
                    idle_timeout_ms: phase_net::BLOB_STREAM_DEFAULT_IDLE_TIMEOUT_MS,
                    metadata: crate::worker_llama::rpc_peers::slice_request_metadata(end - start),
                },
            )
            .await?;
        match stream.next_frame().await?.kind {
            BlobStreamFrameKind::Accepted { total_size, .. } if total_size == end => {}
            BlobStreamFrameKind::Rejected { reason } => {
                bail!("the coordinator refused to send slices: {reason}")
            }
            _ => bail!("the coordinator offered a different byte range"),
        }

        // `chunk[at..]` is received but not yet used; it starts at `cursor`.
        let mut cursor = start;
        let mut chunk: Vec<u8> = Vec::new();
        let mut at = 0;
        for entry in span {
            if entry.offset < cursor {
                bail!("slice {} overlaps the one before it", entry.name);
            }
            let mut slice = IncomingSlice::create(&self.slice_cache_dir, entry).await?;
            while slice.remaining > 0 {
                if at == chunk.len() {
                    let BlobStreamFrameKind::Chunk { bytes, .. } = stream.next_frame().await?.kind
                    else {
                        bail!("the coordinator ended slice {} early", entry.name);
                    };
                    self.record_received(job_id, job_key, bytes.len());
                    chunk = bytes;
                    at = 0;
                }
                let available = chunk.len() - at;
                let skip = usize::try_from(entry.offset.saturating_sub(cursor))
                    .unwrap_or(available)
                    .min(available);
                let take = usize::try_from(slice.remaining)
                    .unwrap_or(available)
                    .min(available - skip);
                slice.write(&chunk[at + skip..at + skip + take]).await?;
                at += skip + take;
                cursor += (skip + take) as u64;
            }
            slice.finish(entry).await?;
            self.record_tensor_ready(job_id, job_key, &entry.sha256_hex, entry.size);
            *done += 1;
        }
        // Everything is saved; reading `Eof` only closes the stream cleanly.
        let _ = stream.next_frame().await;
        Ok(())
    }

    fn record_tensor_ready(
        &self,
        job_id: u64,
        job_key: &(PeerId, String),
        sha256_hex: &str,
        size: u64,
    ) {
        if let Ok(mut jobs) = self.jobs.lock() {
            if let Some(job) = jobs.get_mut(job_key) {
                if job.job_id != job_id {
                    return;
                }
                if job.ready_sha256s.insert(sha256_hex.to_string()) {
                    job.ready_bytes = job.ready_bytes.saturating_add(size);
                }
            }
        }
    }

    fn record_received(&self, job_id: u64, job_key: &(PeerId, String), bytes: usize) {
        if let Ok(mut jobs) = self.jobs.lock() {
            if let Some(job) = jobs.get_mut(job_key).filter(|job| job.job_id == job_id) {
                job.received_bytes = job.received_bytes.saturating_add(bytes as u64);
            }
        }
    }

    fn mark_job_state(
        &self,
        job_id: u64,
        job_key: &(PeerId, String),
        state: &str,
        error: Option<String>,
    ) {
        if let Ok(mut jobs) = self.jobs.lock() {
            if let Some(job) = jobs.get_mut(job_key) {
                if job.job_id != job_id {
                    return;
                }
                job.state = state.to_string();
                job.error = error;
                if state != "hydrating" {
                    job.cancel_tx = None;
                    job.settled_at = Some(std::time::Instant::now());
                }
            }
        }
    }
}

/// A slice being received: staged beside the cache, and moved into it only
/// after its SHA-256 matches.
struct IncomingSlice {
    staging: TempFileGuard,
    staged_at: PathBuf,
    destination: PathBuf,
    file: tokio::fs::File,
    sha: Sha256,
    remaining: u64,
}

impl IncomingSlice {
    async fn create(slice_cache_dir: &Path, entry: &SliceTensorEntry) -> Result<Self> {
        let staged_at = slice_cache_dir.join(format!(
            ".{}.{}.{}.tmp",
            entry.sha256_hex,
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let staging = TempFileGuard::new(staged_at.clone());
        let file = tokio::fs::File::create(&staged_at).await?;
        Ok(Self {
            staging,
            staged_at,
            destination: slice_cache_dir.join(&entry.sha256_hex),
            file,
            sha: Sha256::new(),
            remaining: entry.size,
        })
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.sha.update(bytes);
        self.file.write_all(bytes).await?;
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() as u64)
            .context("slice received more bytes than expected")?;
        Ok(())
    }

    async fn finish(mut self, entry: &SliceTensorEntry) -> Result<()> {
        self.file.flush().await?;
        drop(self.file);
        if self.remaining != 0 || hex::encode(self.sha.finalize()) != entry.sha256_hex {
            bail!("SHA-256 verification failed for slice {}", entry.name);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.staged_at, std::fs::Permissions::from_mode(0o600));
        }
        tokio::fs::rename(&self.staged_at, &self.destination).await?;
        self.staging.defuse();
        Ok(())
    }
}

/// The operator's `budget` for saved slices, lowered so they never use the disk
/// space this computer needs for itself. Slices already saved count as room,
/// because older ones are replaced first. `free_disk` is 0 when unknown.
fn slice_cache_budget(budget: u64, saved: u64, free_disk: u64) -> u64 {
    if free_disk == 0 {
        return budget;
    }
    budget.min(
        saved
            .saturating_add(free_disk)
            .saturating_sub(crate::runtime_manager::MIN_OS_DISK_RESERVE_BYTES),
    )
}

fn slice_is_cached(slice_cache_dir: &Path, entry: &SliceTensorEntry) -> bool {
    std::fs::symlink_metadata(slice_cache_dir.join(&entry.sha256_hex)).is_ok_and(|meta| {
        !meta.file_type().is_symlink() && meta.is_file() && meta.len() == entry.size
    })
}

fn slice_cache_total_bytes(slice_cache_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(slice_cache_dir) else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == SLICE_CACHE_V2_MARKER {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Build the helper's `/phase/shard-hydrate/1.0.0` responder, enforcing the
/// same enrolled-peer + `cluster_enabled` + pause boundary as `/phase/shard-rpc`.
pub fn make_shard_hydrate_handler(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    engine: Arc<ShardHydrationEngine>,
    workload: RpcWorkloadGate,
) -> ShardHydrateHandler {
    let filter_policy = policy.clone();
    ShardHydrateHandler::new(move |caller: PeerId, request_bytes: Vec<u8>| {
        let policy = policy.clone();
        let node_config = node_config.clone();
        let engine = engine.clone();
        let workload = workload.clone();
        async move {
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                return ShardHydrateReply::Refused(reason.to_string());
            }
            let req: ShardHydrateControlRequest = match serde_json::from_slice(&request_bytes) {
                Ok(r) => r,
                Err(err) => {
                    return ShardHydrateReply::Refused(format!(
                        "invalid shard hydrate request: {err}"
                    ));
                }
            };
            // Its tunnel would be refused next, so fetch nothing for it.
            if matches!(req, ShardHydrateControlRequest::Start { .. })
                && workload.in_use_by_other(&caller)
            {
                return ShardHydrateReply::Refused(SHARD_RPC_IN_USE.to_string());
            }
            let budget = node_config
                .snapshot()
                .disk_budget_bytes
                .unwrap_or(DEFAULT_SLICE_CACHE_BUDGET_BYTES);
            let budget = match &req {
                ShardHydrateControlRequest::Start { .. } => {
                    let dir = engine.slice_cache_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        slice_cache_budget(
                            budget,
                            slice_cache_total_bytes(&dir),
                            crate::starter_models::free_disk_bytes(&dir),
                        )
                    })
                    .await
                    .unwrap_or(0)
                }
                _ => budget,
            };
            match engine.handle_request(caller, req, budget).await {
                Ok(resp) => match serde_json::to_vec(&resp) {
                    Ok(bytes) => ShardHydrateReply::Ok(bytes),
                    Err(err) => ShardHydrateReply::Refused(format!(
                        "failed to serialize shard hydrate response: {err}"
                    )),
                },
                Err(err) => ShardHydrateReply::Refused(err.to_string()),
            }
        }
    })
    .with_peer_filter(move |peer| is_enrolled_shard_rpc_peer(&filter_policy, peer))
}

fn hydrate_tensor_from_local_file(
    gguf_path: &Path,
    entry: &SliceTensorEntry,
    slice_cache_dir: &Path,
) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut src = std::fs::File::open(gguf_path)?;
    src.seek(SeekFrom::Start(entry.offset))?;
    let dst = slice_cache_dir.join(&entry.sha256_hex);
    let tmp = slice_cache_dir.join(format!(
        ".{}.{}.{}.tmp",
        entry.sha256_hex,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempFileGuard::new(tmp.clone());
    let mut out = std::fs::File::create(&tmp)?;
    let mut sha = Sha256::new();
    let mut buf = vec![0_u8; 4 * 1024 * 1024];
    let mut remaining = entry.size;
    while remaining > 0 {
        let chunk = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        src.read_exact(&mut buf[..chunk])?;
        sha.update(&buf[..chunk]);
        out.write_all(&buf[..chunk])?;
        remaining -= chunk as u64;
    }
    out.flush()?;
    drop(out);
    let actual_hex = hex::encode(sha.finalize());
    if actual_hex != entry.sha256_hex {
        bail!("local GGUF slice SHA-256 mismatch for {}", entry.name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &dst)?;
    guard.defuse();
    Ok(())
}

async fn check_host_public_dns(url: &reqwest::Url) -> Result<()> {
    let host = url.host_str().context("URL missing host")?;
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("DNS lookup failed for {host}"))?;
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if !is_public_ip(addr.ip()) {
            bail!("SSRF guard blocked non-public IP for hydration host {host}");
        }
    }
    if !saw_any {
        bail!("DNS returned no addresses for hydration host {host}");
    }
    Ok(())
}

async fn hydrate_tensor_from_https_range(
    client: &reqwest::Client,
    initial_url: &reqwest::Url,
    entry: &SliceTensorEntry,
    slice_cache_dir: &Path,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    on_received: impl Fn(usize),
) -> Result<()> {
    use futures_util::StreamExt as _;

    let range_end = entry
        .offset
        .checked_add(entry.size)
        .and_then(|end| end.checked_sub(1))
        .context("tensor byte range overflow")?;
    let range_header = format!("bytes={}-{range_end}", entry.offset);

    // Manually follow up to 5 redirects, re-validating host allowlist + public DNS at every hop!
    let mut current_url = initial_url.clone();
    let response = {
        let mut hops = 0_u8;
        loop {
            validate_trusted_hydration_url(current_url.as_str())?;
            check_host_public_dns(&current_url).await?;
            let resp = client
                .get(current_url.clone())
                .header(reqwest::header::RANGE, &range_header)
                .send()
                .await
                .with_context(|| format!("HTTPS Range request failed for {}", entry.name))?;
            if resp.status().is_redirection() {
                hops += 1;
                if hops > 5 {
                    bail!("too many redirects hydrating {}", entry.name);
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .context("redirect missing Location header")?;
                current_url = current_url.join(loc).context("invalid redirect URL")?;
                continue;
            }
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                bail!(
                    "expected HTTP 206 Partial Content for {}, got {}",
                    entry.name,
                    resp.status()
                );
            }
            break resp;
        }
    };

    let dst = slice_cache_dir.join(&entry.sha256_hex);
    let tmp = slice_cache_dir.join(format!(
        ".{}.{}.{}.tmp",
        entry.sha256_hex,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempFileGuard::new(tmp.clone());
    let mut out = tokio::fs::File::create(&tmp).await?;
    let mut sha = Sha256::new();
    let mut received = 0_u64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if *cancel_rx.borrow() {
            drop(out);
            bail!("hydration cancelled");
        }
        let chunk = chunk?;
        received = received.saturating_add(chunk.len() as u64);
        if received > entry.size {
            drop(out);
            bail!(
                "HTTPS Range response exceeded expected byte length for {}",
                entry.name
            );
        }
        on_received(chunk.len());
        sha.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);

    if received != entry.size {
        bail!(
            "HTTPS Range truncated for {}: expected {} bytes, got {}",
            entry.name,
            entry.size,
            received
        );
    }
    let actual_hex = hex::encode(sha.finalize());
    if actual_hex != entry.sha256_hex {
        bail!(
            "SHA-256 verification failed for hydrated slice {} (fail-closed)",
            entry.name
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    tokio::fs::rename(&tmp, &dst).await?;
    guard.defuse();
    Ok(())
}

/// Evict oldest-mtime files from `slice_cache_dir` (skipping digests in `keep`)
/// until total directory size is at or below `max_bytes`.
pub fn evict_slice_cache_lru(
    slice_cache_dir: &Path,
    keep: &std::collections::HashSet<String>,
    max_bytes: u64,
) -> Result<u64> {
    let Ok(entries) = std::fs::read_dir(slice_cache_dir) else {
        return Ok(0);
    };
    let mut files: Vec<(SystemTime, u64, PathBuf, bool)> = Vec::new();
    let mut total_bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        files.push((mtime, len, path, keep.contains(&name)));
    }
    if total_bytes <= max_bytes {
        return Ok(0);
    }
    files.sort_by_key(|(mtime, _, _, _)| *mtime);
    let mut evicted = 0_u64;
    for (_, len, path, protected) in files {
        if total_bytes <= max_bytes {
            break;
        }
        if protected {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            evicted = evicted.saturating_add(len);
        }
    }
    Ok(evicted)
}

/// Live inputs the capacity-offer responder reads on every request.
#[derive(Clone)]
pub struct CapacityOfferSource {
    /// The helper's measured backend and safe working set; `None` until the
    /// hardware probe has run, in which case the helper refuses to guess.
    pub capacity: Arc<dyn Fn() -> Option<crate::cluster::offer::HelperCapacity> + Send + Sync>,
    /// Whether this node's RPC server is up right now.
    pub serving: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Whether operator/circle work and image leases are idle.
    pub higher_priority_idle: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Whether a coordinator other than the given one is using this helper.
    pub in_use_by_other: Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    /// SHA-256 of the pinned RPC server binary lucidd manages, if any.
    pub rpc_runtime_sha256: Option<String>,
    /// Optional fallback `(device_name, hardware_summary)` from the local
    /// hardware probe (used for v2 circle offers; `node_config.device_name`
    /// takes precedence over the probed computer name when set).
    pub device_metadata: Arc<dyn Fn() -> (Option<String>, Option<String>) + Send + Sync>,
}

impl std::fmt::Debug for CapacityOfferSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapacityOfferSource")
            .field("rpc_runtime_sha256", &self.rpc_runtime_sha256)
            .finish_non_exhaustive()
    }
}

/// Build the helper's `/phase/capacity-offer/1.0.0` responder.
///
/// Strangers are dropped by the same enrolled-peer pre-filter as shard-rpc
/// tunnels, before anything is read. An enrolled coordinator is refused with
/// the same reasons as a tunnel would be while cluster mode is off or the
/// node is paused, and while the hardware has not been measured. Otherwise
/// it gets a freshly signed offer that echoes its nonce, is addressed to it,
/// and expires within 60 s. The offer carries no PeerIds other than the two
/// parties and is never published.
pub fn make_capacity_offer_handler(
    identity: NodeIdentity,
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    source: CapacityOfferSource,
) -> CapacityOfferHandler {
    use crate::cluster::offer::{build_capacity_offer, CapacityOfferRequest, OfferContext};

    let filter_policy = policy.clone();
    CapacityOfferHandler::new(move |caller: PeerId, request: Vec<u8>| {
        let identity = identity.clone();
        let policy = policy.clone();
        let node_config = node_config.clone();
        let source = source.clone();
        async move {
            let request = match CapacityOfferRequest::decode(&request) {
                Ok(request) => request,
                Err(error) => {
                    return CapacityOfferReply::Refused(format!(
                        "invalid capacity offer request: {error}"
                    ))
                }
            };
            if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
                return CapacityOfferReply::Refused(reason.to_string());
            }
            // Its memory is taken and its RPC server would not answer, so the
            // caller must not plan with it, or copy slices to it, until then.
            if (source.in_use_by_other)(&caller) {
                return CapacityOfferReply::Refused(SHARD_RPC_IN_USE.to_string());
            }
            let Some(capacity) = (source.capacity)() else {
                return CapacityOfferReply::Refused(
                    "helper capacity has not been measured yet".to_string(),
                );
            };
            let cfg_snapshot = node_config.snapshot();
            let (probed_name, hardware_summary) = (source.device_metadata)();
            let device_name = cfg_snapshot.device_name.clone().or(probed_name);
            let offer = build_capacity_offer(
                &identity,
                OfferContext {
                    coordinator: caller,
                    request: &request,
                    capacity: &capacity,
                    operator_budget: cfg_snapshot.cluster_helper_budget_bytes,
                    serving: (source.serving)(),
                    public_cluster_work: cfg_snapshot.public_cluster_donation_enabled()
                        && !policy.remote_compute_paused()
                        && (source.higher_priority_idle)(),
                    rpc_runtime_sha256: source.rpc_runtime_sha256.clone(),
                    device_name,
                    hardware_summary,
                    now_ms: unix_time_ms(),
                },
            )
            .and_then(|signed| signed.encode());
            match offer {
                Ok(bytes) => CapacityOfferReply::Offer(bytes),
                Err(error) => {
                    tracing::warn!(peer = %caller, %error, "could not build a capacity offer");
                    CapacityOfferReply::Refused("helper could not sign a capacity offer".into())
                }
            }
        }
    })
    .with_peer_filter(move |peer| is_enrolled_shard_rpc_peer(&filter_policy, peer))
}

/// Uniform refusal for any caller that is not an enrolled member.
const SHARD_RPC_NOT_ENROLLED: &str = "caller peer is not an enrolled trusted-circle member";

/// `None` when `caller` may hold a shard-rpc session right now, otherwise the
/// refusal reason sent back to the caller. Enrollment is checked first, so a
/// stranger learns nothing about the node's other settings.
pub(crate) fn shard_rpc_refusal(
    policy: &PolicyEngine,
    node_config: &NodeConfigStore,
    caller: &PeerId,
) -> Option<&'static str> {
    if !is_enrolled_shard_rpc_peer(policy, caller) {
        return Some(SHARD_RPC_NOT_ENROLLED);
    }
    if !node_config.snapshot().cluster_enabled {
        return Some("trusted-circle cluster mode is disabled by operator preference");
    }
    if policy.config().manual_pause {
        return Some("node is manually paused");
    }
    if policy.remote_compute_paused() {
        return Some("remote compute is paused by node policy");
    }
    None
}

async fn shard_rpc_authorization_revoked(
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    caller: PeerId,
) {
    // `interval` ticks immediately: re-check before the first sleep.
    let mut checks = tokio::time::interval(SHARD_RPC_REAUTHORIZE_INTERVAL);
    loop {
        checks.tick().await;
        if let Some(reason) = shard_rpc_refusal(&policy, &node_config, &caller) {
            tracing::warn!(peer = %caller, reason, "revoking active shard rpc tunnel");
            return;
        }
    }
}

/// Explicit allowlist entry or unexpired enrollment grant — never the
/// `allow_unauthenticated_jobs` development escape hatch.
pub(crate) fn is_enrolled_shard_rpc_peer(policy: &PolicyEngine, caller: &PeerId) -> bool {
    let Some(pubkey_hex) = ed25519_pubkey_hex_for_peer(caller) else {
        return false;
    };
    policy.is_explicitly_enrolled_submitter(&pubkey_hex)
}

/// Lowercase-hex Ed25519 key that `peer` was derived from, or `None` for any
/// non-Ed25519 or non-inline PeerId (fail closed). The key is re-derived and
/// compared, so the result always binds to exactly this PeerId.
pub(crate) fn ed25519_pubkey_hex_for_peer(peer: &PeerId) -> Option<String> {
    use phase_net::libp2p_identity::PublicKey;
    const IDENTITY_MULTIHASH_CODE: u64 = 0x00;
    let multihash = peer.as_ref();
    if multihash.code() != IDENTITY_MULTIHASH_CODE {
        return None;
    }
    let key = PublicKey::try_decode_protobuf(multihash.digest())
        .ok()?
        .try_into_ed25519()
        .ok()?;
    let pubkey_hex = hex::encode(key.to_bytes());
    (PeerId::from(PublicKey::from(key)) == *peer).then_some(pubkey_hex)
}

// ---------------------------------------------------------------------------
// Zero-CLI auto-managed loopback `ggml-rpc-server` (Tier-1 provider)
// ---------------------------------------------------------------------------

/// File name of the `ggml-rpc` backend server that every pinned `llama.cpp`
/// release archive ships next to `llama-server`.
#[cfg(not(windows))]
pub const GGML_RPC_SERVER_BINARY_NAME: &str = "ggml-rpc-server";
/// File name of the `ggml-rpc` backend server that every pinned `llama.cpp`
/// release archive ships next to `llama-server.exe`.
#[cfg(windows)]
pub const GGML_RPC_SERVER_BINARY_NAME: &str = "ggml-rpc-server.exe";

const CUDA_RPC_WRAPPER_SHA256: &str =
    "7f8f4a788f8c2fee8d2ead139d1a0d97e2336051dff0115f2847229da1dbb156";

/// SHA-256 of `ggml-rpc-server` inside each pinned `b13526` archive of
/// [`crate::runtime_manager::PINNED_LLAMA_ASSETS`], keyed by `platform_id`.
/// Each digest was taken from an archive whose own pinned SHA-256 matched.
///
/// The executable is small: most of its code is in the `libggml*` shared
/// libraries beside it, which it loads from its own directory (Linux builds
/// also load backend plugins found there). Those libraries are covered by the
/// install-time archive verification plus the ownership and write-permission
/// checks of [`locate_pinned_ggml_rpc_server`], not re-hashed on each spawn.
pub const PINNED_GGML_RPC_SERVER_SHA256: &[(&str, &str)] = &[
    (
        "macos-arm64-metal",
        "41b6815b1af350fd2ff4ef177bbd9cdcdd0c27c44d46d500af65ddf1e624269b",
    ),
    ("linux-x86_64-cuda", CUDA_RPC_WRAPPER_SHA256),
    (
        "linux-x86_64-vulkan",
        "6641b9fff7111cd9e622eda5db853df061888b2408a40b4cfae76e7640042850",
    ),
    (
        "linux-x86_64-cpu",
        "6641b9fff7111cd9e622eda5db853df061888b2408a40b4cfae76e7640042850",
    ),
    (
        "linux-aarch64-cpu",
        "3e5899aff2f49fc08859b51b5bcf45c1caf06595004668d31652b07404c6b25f",
    ),
    (
        "windows-x86_64-vulkan",
        "8e3f1b7a1f0eef1600f97b0128a71697e3299e89ee7503993a71d5c5625b97f7",
    ),
];

/// Previously verified b12977 executables for existing installs.
pub const LEGACY_GGML_RPC_SERVER_SHA256: &[(&str, &str)] = &[
    (
        "macos-arm64-metal",
        "49328546e556f1e8700ef3b3434524ac5d3ae05dbbfde288bd4616c1ddc79a3e",
    ),
    ("linux-x86_64-cuda", CUDA_RPC_WRAPPER_SHA256),
    (
        "linux-x86_64-vulkan",
        "a8a238a73da848562e08256364fe983b143e343beab89585981af2d56c8c9dde",
    ),
    (
        "linux-x86_64-cpu",
        "a8a238a73da848562e08256364fe983b143e343beab89585981af2d56c8c9dde",
    ),
    (
        "linux-aarch64-cpu",
        "c7b2129989bce69a5f55589a86715bbedcc65b134cbf100535708e90ce159fc9",
    ),
    (
        "windows-x86_64-vulkan",
        "a98d828473998efac984bc7fbf510e9e6f5cf931ddde9a32fb04976ada6ca186",
    ),
];

/// Line the pinned `ggml-rpc-server` writes to stderr from its own accept
/// loop (`ggml_backend_rpc_start_server`). Readiness requires it after the
/// probe connection: a listener that won the close-to-bind race for the
/// reserved port could answer the probe, but cannot make our child log it.
const GGML_RPC_SERVER_ACCEPT_LINE: &str = "Accepted client connection";
/// How long the child has to log its accept of the readiness probe.
const MANAGED_RPC_ACCEPT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a managed server must stay up after it accepted the probe. When
/// its port was taken, `ggml-rpc-server` prints
/// `Failed to create server socket` and exits (status 0) after device init.
const MANAGED_RPC_SERVER_SETTLE: Duration = Duration::from_millis(300);
const MANAGED_RPC_SERVER_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const MANAGED_RPC_SERVER_PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// Bound on waiting for the child to exit once it is told to stop: the
/// guard after its lifeline closes (Unix), the server after its kill (Windows).
const MANAGED_RPC_REAP_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGED_RPC_MAX_LOG_LINE_BYTES: usize = 4 * 1024;

/// First stderr line of the lifeline guard: `<prefix> <server pid>`, so a
/// last-resort kill can reach the server even if the guard is wedged.
const GUARD_PID_LINE_PREFIX: &str = "lucidd-rpc-guard: server pid";

/// `/bin/sh` guard that runs `ggml-rpc-server` (`$1`, arguments after it)
/// as its own child and ties it to lucidd's lifetime without `unsafe`: its
/// stdin is a pipe whose only writer is lucidd. A watcher kills the server
/// once that pipe reaches EOF, which happens however lucidd ends, SIGKILL
/// included, and also when lucidd closes it to stop the server. The guard
/// itself exits with the server's status once the server is gone, so lucidd
/// still observes an unexpected exit. ggml-rpc has no authentication, so the
/// server must never outlive the libp2p handler in front of it.
#[cfg(not(windows))]
const RPC_SERVER_LIFELINE_GUARD: &str = r#"exec 3<&0
server=$1
shift
"$server" "$@" </dev/null 3<&- &
child=$!
printf '%s %s\n' "$GUARD_PID_PREFIX" "$child" >&2
{
    while read -r _; do :; done
    kill -KILL "$child" 2>/dev/null
} <&3 &
watcher=$!
exec 3<&-
wait "$child"
status=$?
kill "$watcher" 2>/dev/null
exit "$status"
"#;
/// Start or run failures tolerated within [`MANAGED_RPC_FAILURE_WINDOW`]
/// before the manager stops retrying until `cluster_enabled` is turned off
/// and on again.
const MANAGED_RPC_MAX_FAILURES: usize = 3;
const MANAGED_RPC_FAILURE_WINDOW: Duration = Duration::from_secs(60);
const MANAGED_RPC_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// A `ggml-rpc-server` executable verified to be a pinned build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRpcServerBinary {
    tag: &'static str,
    path: PathBuf,
    sha256: String,
    /// Account trusted (with root) to own the binary, its libraries, and
    /// every directory above them.
    trusted_owner: u32,
}

impl PinnedRpcServerBinary {
    pub fn tag(&self) -> &'static str {
        self.tag
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Repeat the locate-time checks and require the very bytes located
    /// then, so a binary replaced while lucidd runs is never spawned.
    fn reverify(&self) -> Result<()> {
        let actual = verify_rpc_server_binary(&self.path, self.trusted_owner)?;
        if actual != self.sha256
            || (actual == CUDA_RPC_WRAPPER_SHA256 && cuda_rpc_tag(&self.path)? != self.tag)
        {
            bail!("pinned ggml-rpc-server or RPC library changed");
        }
        Ok(())
    }
}

/// Find the pinned `ggml-rpc-server` beside the configured
/// `llama-server` (no `PATH` lookup) and verify it:
///
/// - a regular, executable, non-symlink file whose SHA-256 is one of
///   [`PINNED_GGML_RPC_SERVER_SHA256`] or [`LEGACY_GGML_RPC_SERVER_SHA256`];
/// - it, its directory, and the `libggml*` libraries it loads from that
///   directory are owned by root or `trusted_owner` (the account that owns
///   this node's identity) and writable by neither group nor others, and
///   every library symlink stays inside the directory;
/// - every directory above is owned by root or `trusted_owner` and, unless
///   sticky, writable by neither group nor others, so nobody else can swap
///   the runtime directory out from under it.
///
/// `trusted_owner` is a Unix uid; it is ignored elsewhere.
pub fn locate_pinned_ggml_rpc_server(
    llama_server: &Path,
    trusted_owner: u32,
) -> Result<PinnedRpcServerBinary> {
    locate_rpc_server_beside(
        llama_server,
        &[
            (
                PINNED_LLAMA_CPP_TAG,
                crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S,
            ),
            (
                LEGACY_PINNED_LLAMA_CPP_TAG,
                crate::runtime_manager::LEGACY_GGML_RPC_SERVER_SHA256S,
            ),
        ],
        trusted_owner,
    )
}

// Both CUDA archives ship byte-identical wrappers. The wire protocol lives
// in the adjacent library, so verify its archive-derived hash even on respawn.
fn cuda_rpc_tag(path: &Path) -> Result<&'static str> {
    let library = crate::runtime_manager::sha256_file_hex(&path.with_file_name("libggml-rpc.so"))?;
    match library.as_str() {
        "f0a20c32f8d88b6636eae34dee618e386223319f1a4001fc319a9f01fdef22b8" => {
            Ok(PINNED_LLAMA_CPP_TAG)
        }
        "9e5020145d62b34ae3731d3ba14740cc7e99c42736b22290d2c75703c9b905f2" => {
            Ok(LEGACY_PINNED_LLAMA_CPP_TAG)
        }
        _ => bail!("unrecognized CUDA RPC library"),
    }
}

fn locate_rpc_server_beside(
    llama_server: &Path,
    pinned: &[(&'static str, &[&str])],
    trusted_owner: u32,
) -> Result<PinnedRpcServerBinary> {
    if !llama_server.is_absolute() {
        bail!("llama-server path must be absolute to locate ggml-rpc-server beside it");
    }
    let llama_server = llama_server
        .canonicalize()
        .with_context(|| format!("cannot resolve llama-server {}", llama_server.display()))?;
    let directory = llama_server
        .parent()
        .context("llama-server path has no parent directory")?;
    let path = directory.join(GGML_RPC_SERVER_BINARY_NAME);
    let sha256 = verify_rpc_server_binary(&path, trusted_owner)?;
    let tag = if sha256 == CUDA_RPC_WRAPPER_SHA256 {
        let cuda_tag = cuda_rpc_tag(&path)?;
        if !pinned
            .iter()
            .any(|(tag, hashes)| *tag == cuda_tag && hashes.contains(&sha256.as_str()))
        {
            bail!(
                "{} ({cuda_tag}) is not in the permitted ggml-rpc-server pin set (SHA-256 {sha256})",
                path.display()
            );
        }
        cuda_tag
    } else {
        pinned.iter().find_map(|(tag, hashes)| hashes.contains(&sha256.as_str()).then_some(*tag))
            .with_context(|| format!(
                "{} is not the pinned {PINNED_LLAMA_CPP_TAG} or {LEGACY_PINNED_LLAMA_CPP_TAG} ggml-rpc-server (SHA-256 {sha256})",
                path.display()
            ))?
    };
    Ok(PinnedRpcServerBinary {
        tag,
        path,
        sha256,
        trusted_owner,
    })
}

fn verify_rpc_server_binary(path: &Path, trusted_owner: u32) -> Result<String> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!("{} must be a regular file, not a symlink", path.display());
    }
    let directory = path
        .parent()
        .context("ggml-rpc-server path has no parent directory")?;
    let directory_metadata = std::fs::symlink_metadata(directory)
        .with_context(|| format!("cannot inspect {}", directory.display()))?;
    if !directory_metadata.is_dir() {
        bail!("{} must be a real directory", directory.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            bail!("{} is not executable", path.display());
        }
        require_owner_only_writable(path, &metadata, trusted_owner, false)?;
        require_owner_only_writable(directory, &directory_metadata, trusted_owner, false)
            .context("ggml-rpc-server loads its libraries from its own directory")?;
        for ancestor in directory.ancestors().skip(1) {
            let ancestor_metadata = std::fs::symlink_metadata(ancestor)
                .with_context(|| format!("cannot inspect {}", ancestor.display()))?;
            require_owner_only_writable(ancestor, &ancestor_metadata, trusted_owner, true)?;
        }
        verify_rpc_server_libraries(directory, trusted_owner)?;
    }
    #[cfg(not(unix))]
    let _ = trusted_owner;
    crate::runtime_manager::sha256_file_hex(path)
}

/// `path` is owned by root or `trusted_owner` and neither group nor others
/// can write it; a sticky directory (others cannot rename entries they do
/// not own) is accepted when `allow_sticky`.
#[cfg(unix)]
fn require_owner_only_writable(
    path: &Path,
    metadata: &std::fs::Metadata,
    trusted_owner: u32,
    allow_sticky: bool,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    const STICKY: u32 = 0o1000;
    let owner = metadata.uid();
    if owner != 0 && owner != trusted_owner {
        bail!(
            "{} is owned by uid {owner}, not root or this node's owner",
            path.display()
        );
    }
    let mode = metadata.permissions().mode();
    if mode & 0o022 != 0 && !(allow_sticky && metadata.is_dir() && mode & STICKY != 0) {
        bail!("{} must not be writable by group or others", path.display());
    }
    Ok(())
}

/// Every `libggml*` entry beside the binary is a library it may load: each
/// must be a trusted, owner-only-writable regular file, or a symlink that
/// resolves to one inside the same directory.
#[cfg(unix)]
fn verify_rpc_server_libraries(directory: &Path, trusted_owner: u32) -> Result<()> {
    let entries = std::fs::read_dir(directory)
        .with_context(|| format!("cannot list {}", directory.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot list {}", directory.display()))?;
        if !entry.file_name().to_string_lossy().starts_with("libggml") {
            continue;
        }
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("cannot inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            let target = path
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            if target.parent() != Some(directory) {
                bail!(
                    "{} must resolve inside {}",
                    path.display(),
                    directory.display()
                );
            }
            let target_metadata = std::fs::metadata(&target)
                .with_context(|| format!("cannot inspect {}", target.display()))?;
            if !target_metadata.is_file() {
                bail!("{} must resolve to a regular file", path.display());
            }
            require_owner_only_writable(&target, &target_metadata, trusted_owner, false)?;
        } else if metadata.is_file() {
            require_owner_only_writable(&path, &metadata, trusted_owner, false)?;
        } else {
            bail!("{} must be a regular file or symlink", path.display());
        }
    }
    Ok(())
}

/// Default private cache directory handed to the managed server's `-c`
/// tensor cache (`LLAMA_CACHE`), kept apart from any other llama.cpp cache.
pub fn default_managed_rpc_cache_dir() -> Result<PathBuf> {
    let base = dirs::cache_dir().context("could not resolve the platform cache directory")?;
    Ok(base.join("lucidd").join("ggml-rpc-cache"))
}

/// How [`ManagedShardRpcProvider`] runs its `ggml-rpc-server`.
#[derive(Debug, Clone)]
pub struct ManagedRpcServerConfig {
    pub workload_gate: RpcWorkloadGate,
    pub binary: PinnedRpcServerBinary,
    /// Directory for the `-c` tensor cache, passed as `LLAMA_CACHE`. Created
    /// `0700` before every spawn. With `b12651` the coordinator's client sets
    /// the cache flag only for tensors over 10 MiB in a weights buffer
    /// (`rpc_use_hash_cache`), so the cache holds uploaded weights, not
    /// activations. It is shared by every enrolled coordinator and not
    /// size-bounded by `ggml-rpc-server`.
    pub cache_dir: PathBuf,
    /// Extra child environment, e.g. the CUDA library path `llama-server`
    /// also gets. Cannot override `LLAMA_CACHE`.
    pub extra_env: Vec<(String, String)>,
    /// Deadline for a spawned server to accept connections.
    pub ready_timeout: Duration,
    /// How often the live `cluster_enabled` opt-in is re-read.
    pub gate_poll_interval: Duration,
    /// First restart delay after a failure; doubles per failure in the window.
    pub restart_backoff: Duration,
}

impl ManagedRpcServerConfig {
    pub fn new(binary: PinnedRpcServerBinary, cache_dir: PathBuf) -> Self {
        Self {
            workload_gate: RpcWorkloadGate::default(),
            binary,
            cache_dir,
            extra_env: Vec::new(),
            ready_timeout: Duration::from_secs(30),
            gate_poll_interval: SHARD_RPC_REAUTHORIZE_INTERVAL,
            restart_backoff: Duration::from_secs(1),
        }
    }
}

/// Zero-CLI Tier-1 Trusted-Circle provider. While the live `cluster_enabled`
/// opt-in is on, it keeps one pinned `ggml-rpc-server -c` running on an
/// ephemeral `127.0.0.1` port and bridges enrolled peers'
/// `/phase/shard-rpc/1.0.0` tunnels to it through
/// [`make_opt_in_inbound_shard_rpc_handler`], so every tunnel passes exactly
/// the same admission (explicit enrollment, `cluster_enabled`, manual pause)
/// as with an operator-run bridge. When `cluster_enabled` turns off, the
/// server exits on its own, or the provider shuts down, it withdraws the
/// handler first (dropping every live tunnel) and then kills and reaps the
/// server. On Unix it runs under a `/bin/sh` lifeline guard; on Windows it is
/// held in a kill-on-close Job Object. Either way it also dies when
/// lucidd dies without cleaning up (SIGKILL, crash). It owns the node's
/// shard-rpc handler slot, so it is only for nodes without a manual
/// `--shard-rpc-bridge-port`.
pub struct ManagedShardRpcProvider {
    stop: tokio::sync::watch::Sender<bool>,
    serving: tokio::sync::watch::Receiver<Option<u16>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ManagedShardRpcProvider {
    /// Start supervising; nothing is spawned until `cluster_enabled` is on.
    pub fn start(
        discovery: Arc<Discovery>,
        policy: Arc<PolicyEngine>,
        node_config: Arc<NodeConfigStore>,
        config: ManagedRpcServerConfig,
    ) -> Self {
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (serving_tx, serving) = tokio::sync::watch::channel(None);
        let manager = RpcServerManager {
            discovery,
            policy,
            node_config,
            config,
            stop: stop_rx,
            serving: serving_tx,
            failures: Vec::new(),
        };
        Self {
            stop,
            serving,
            task: Some(tokio::spawn(manager.run())),
        }
    }

    /// Loopback port of the server currently bridged to peers. `None` while
    /// no server runs; it turns `None` only after the server is reaped.
    pub fn serving_port(&self) -> Option<u16> {
        *self.serving.borrow()
    }

    /// A live view of [`Self::serving_port`] that outlives borrows of the
    /// provider (for the capacity-offer responder).
    pub fn serving_watch(&self) -> tokio::sync::watch::Receiver<Option<u16>> {
        self.serving.clone()
    }

    /// Withdraw the shard-rpc handler, kill and reap the server, and wait
    /// (bounded) for the manager to finish.
    pub async fn shutdown(mut self) {
        self.stop.send_replace(true);
        if let Some(mut task) = self.task.take() {
            if tokio::time::timeout(MANAGED_RPC_SHUTDOWN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                tracing::warn!(
                    "auto-managed ggml-rpc-server manager did not stop in time; aborting it"
                );
                // The aborted task drops the child, and `kill_on_drop`
                // still terminates it.
                task.abort();
            }
        }
    }
}

impl Drop for ManagedShardRpcProvider {
    fn drop(&mut self) {
        // The manager notices and cleans up on its own while the runtime
        // lives. If it is torn down instead, dropping the server closes its
        // lifeline, and the guard kills it (Unix); on Windows `kill_on_drop`
        // and the kill-on-close job stop it.
        self.stop.send_replace(true);
    }
}

/// One running managed server under its lifeline guard (Unix) or kill-on-close
/// Job Object (Windows). Owned by the manager outside any future it races, so
/// a cancelled wait can still kill **and reap** it.
struct ManagedRpcServer {
    /// On Unix, the `/bin/sh` lifeline guard (`ggml-rpc-server` is its child);
    /// on Windows, `ggml-rpc-server` itself, spawned directly.
    child: Child,
    /// Write end of the Unix guard's lifeline. Closing it (or lucidd ending in
    /// any way) makes the guard kill the server. Always `None` on Windows.
    lifeline: Option<tokio::process::ChildStdin>,
    /// Windows Job Object holding the server with
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Dropping it terminates the
    /// server, which is what a lucidd crash does when the last handle closes.
    #[cfg(windows)]
    job: Option<win_job::KillOnCloseJob>,
    port: u16,
    /// Number of `Accepted client connection` lines the server has logged.
    accepted: tokio::sync::watch::Receiver<u64>,
    /// The server's pid, as its guard reported it (Unix) or its direct child
    /// pid (Windows).
    server_pid: tokio::sync::watch::Receiver<Option<u32>>,
    log_drain: tokio::task::JoinHandle<()>,
}

impl Drop for ManagedRpcServer {
    fn drop(&mut self) {
        // Unix: dropping also closes the lifeline, so the guard kills the
        // server even if `kill_on_drop` takes the guard down first. Windows:
        // `kill_on_drop` kills the server and dropping the job closes it.
        self.log_drain.abort();
    }
}

/// Windows Job Object holding one child server with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: when lucidd exits, crashes or is
/// force-stopped and the last handle closes, Windows terminates every process
/// in the job. The unauthenticated `ggml-rpc-server` never outlives the bridge
/// in front of it, and `llama-server` never keeps a model in memory without
/// lucidd (`crate::worker_llama`).
///
/// The Job Object API has no safe wrapper in this workspace, so this module
/// alone is exempt from lucidd's crate-wide `#![deny(unsafe_code)]` (SEC-11,
/// L7). Keep it to these kernel32 calls.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) mod win_job {
    use anyhow::{Context, Result};
    use tokio::process::Child;

    pub(crate) struct KillOnCloseJob(isize);

    impl Drop for KillOnCloseJob {
        fn drop(&mut self) {
            // Closing the last handle of a kill-on-close job terminates it.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0 as _);
            }
        }
    }

    pub(crate) fn create_kill_on_close_job() -> Result<KillOnCloseJob> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error())
                    .context("create a kill-on-close job object");
            }
            let job = KillOnCloseJob(job as isize);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            let set = SetInformationJobObject(
                job.0 as _,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                size,
            );
            if set == 0 {
                return Err(std::io::Error::last_os_error())
                    .context("set JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE on the job object");
            }
            Ok(job)
        }
    }

    /// Test helper: `true` while `pid` names a live (not exited) process.
    #[cfg(test)]
    pub(crate) fn process_is_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code = 0_u32;
            let queried = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            queried != 0 && exit_code == STILL_ACTIVE as u32
        }
    }

    pub(crate) fn assign_to_job(job: &KillOnCloseJob, child: &Child) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let process = child
            .raw_handle()
            .context("the child has no process handle to assign to its job")?;
        let assigned = unsafe { AssignProcessToJobObject(job.0 as _, process as _) };
        if assigned == 0 {
            return Err(std::io::Error::last_os_error())
                .context("assign the child to its kill-on-close job");
        }
        Ok(())
    }

    /// Test helper: a real handle that is not a Job Object, so
    /// `AssignProcessToJobObject` fails the way an unusable job would.
    #[cfg(test)]
    pub(crate) fn non_job_handle_for_test() -> Result<KillOnCloseJob> {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, std::process::id()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("open a non-job handle for the assignment failure test");
        }
        Ok(KillOnCloseJob(handle as isize))
    }
}

enum StartOutcome {
    Ready(Box<ManagedRpcServer>),
    Stopped,
    ClusterOff,
    Failed(anyhow::Error),
}

enum RunEnd {
    Stopped,
    ClusterOff,
    Exited(std::io::Result<std::process::ExitStatus>),
}

struct RpcServerManager {
    discovery: Arc<Discovery>,
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    config: ManagedRpcServerConfig,
    stop: tokio::sync::watch::Receiver<bool>,
    serving: tokio::sync::watch::Sender<Option<u16>>,
    /// Recent start/run failures, for the restart budget.
    failures: Vec<std::time::Instant>,
}

impl RpcServerManager {
    async fn run(mut self) {
        loop {
            // Idle until the operator opts in.
            if !self.wait_for_cluster(true).await {
                return;
            }
            let mut server = match self.start().await {
                StartOutcome::Ready(server) => *server,
                StartOutcome::Stopped => return,
                StartOutcome::ClusterOff => continue,
                StartOutcome::Failed(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "auto-managed ggml-rpc-server failed to start");
                    if !self.back_off_after_failure().await {
                        return;
                    }
                    continue;
                }
            };
            let port = server.port;
            let slice_cache_dir = slice_cache_dir_for_rpc_cache(&self.config.cache_dir);
            let installed = make_opt_in_inbound_shard_rpc_handler_with_gate(
                self.policy.clone(),
                self.node_config.clone(),
                port,
                self.config.workload_gate.clone(),
            )
            .and_then(|handler| self.discovery.set_shard_rpc_handler(Some(handler)))
            .and_then(|()| {
                make_opt_in_inbound_shard_rpc_dedup_handler_with_gate(
                    self.policy.clone(),
                    self.node_config.clone(),
                    port,
                    slice_cache_dir,
                    self.config.workload_gate.clone(),
                )
            })
            .and_then(|dedup| self.discovery.set_shard_rpc_dedup_handler(Some(dedup)));
            if let Err(error) = installed {
                tracing::error!(error = %format!("{error:#}"), "cannot register the shard rpc bridge; stopping the auto-managed ggml-rpc-server");
                let _ = self.discovery.set_shard_rpc_handler(None);
                let _ = self.discovery.set_shard_rpc_dedup_handler(None);
                reap_managed_rpc_server(&mut server).await;
                return;
            }
            self.serving.send_replace(Some(port));
            tracing::info!(
                loopback_port = port,
                "auto-managed ggml-rpc-server is bridged to enrolled peers over /phase/shard-rpc/1.0.0 and /2.0.0"
            );

            let end = tokio::select! {
                biased;
                _ = self.stop.wait_for(|stop| *stop) => RunEnd::Stopped,
                () = cluster_enabled_becomes(&self.node_config, false, self.config.gate_poll_interval) => RunEnd::ClusterOff,
                status = server.child.wait() => RunEnd::Exited(status),
            };
            // Withdraw first: no new tunnel can reach the dying server, and
            // every live session the handler admitted drops now.
            if let Err(error) = self.discovery.set_shard_rpc_handler(None) {
                tracing::error!(error = %format!("{error:#}"), "cannot withdraw the shard rpc bridge");
            }
            if let Err(error) = self.discovery.set_shard_rpc_dedup_handler(None) {
                tracing::error!(error = %format!("{error:#}"), "cannot withdraw the shard rpc dedup bridge");
            }
            reap_managed_rpc_server(&mut server).await;
            self.serving.send_replace(None);
            match end {
                RunEnd::Stopped => {
                    tracing::info!("stopped the auto-managed ggml-rpc-server");
                    return;
                }
                RunEnd::ClusterOff => {
                    tracing::info!("cluster_enabled turned off: withdrew the shard rpc bridge and stopped ggml-rpc-server");
                    self.failures.clear();
                }
                RunEnd::Exited(status) => {
                    tracing::warn!(?status, "auto-managed ggml-rpc-server exited unexpectedly; withdrew the shard rpc bridge");
                    if !self.back_off_after_failure().await {
                        return;
                    }
                }
            }
        }
    }

    /// Verify, spawn, and wait for readiness, abandoning (with kill and
    /// reap) as soon as the opt-in is withdrawn or the provider stops.
    async fn start(&mut self) -> StartOutcome {
        let mut server = match spawn_managed_rpc_server(&self.config).await {
            Ok(server) => server,
            Err(error) => return StartOutcome::Failed(error),
        };
        let outcome = tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => StartOutcome::Stopped,
            () = cluster_enabled_becomes(&self.node_config, false, self.config.gate_poll_interval) => StartOutcome::ClusterOff,
            ready = wait_managed_rpc_server_ready(&mut server, self.config.ready_timeout) => match ready {
                Ok(()) => return StartOutcome::Ready(Box::new(server)),
                Err(error) => StartOutcome::Failed(error),
            },
        };
        reap_managed_rpc_server(&mut server).await;
        outcome
    }

    /// Record a failure and wait out the restart backoff. Once the failure
    /// budget is spent, stay stopped until the operator turns
    /// `cluster_enabled` off (and later on) again. Returns `false` when the
    /// provider is stopping.
    async fn back_off_after_failure(&mut self) -> bool {
        let now = std::time::Instant::now();
        self.failures
            .retain(|at| now.duration_since(*at) < MANAGED_RPC_FAILURE_WINDOW);
        self.failures.push(now);
        if self.failures.len() >= MANAGED_RPC_MAX_FAILURES {
            tracing::error!(
                failures = self.failures.len(),
                "auto-managed ggml-rpc-server keeps failing; leaving it stopped until cluster_enabled is turned off and on again"
            );
            let resumed = self.wait_for_cluster(false).await;
            self.failures.clear();
            return resumed;
        }
        let exponent = u32::try_from(self.failures.len() - 1).unwrap_or(u32::MAX);
        let delay = self
            .config
            .restart_backoff
            .saturating_mul(2_u32.saturating_pow(exponent));
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => false,
            // Withdrawn meanwhile: the outer loop idles until it is back.
            () = cluster_enabled_becomes(&self.node_config, false, self.config.gate_poll_interval) => true,
            () = tokio::time::sleep(delay) => true,
        }
    }

    /// Wait until `cluster_enabled == enabled`; `false` if stopping first.
    async fn wait_for_cluster(&mut self, enabled: bool) -> bool {
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|stop| *stop) => false,
            () = cluster_enabled_becomes(&self.node_config, enabled, self.config.gate_poll_interval) => true,
        }
    }
}

async fn cluster_enabled_becomes(node_config: &NodeConfigStore, enabled: bool, every: Duration) {
    let mut checks = tokio::time::interval(every);
    checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        checks.tick().await;
        if node_config.snapshot().cluster_enabled == enabled {
            return;
        }
    }
}

/// Assign the freshly spawned server to its kill-on-close job. If the job
/// cannot take it, the server must not be left running outside the lifeline:
/// kill it and wait (bounded) for it to be reaped before returning the error,
/// so its loopback port and GPU context are released.
#[cfg(windows)]
async fn assign_spawned_rpc_child_to_job(
    job: &win_job::KillOnCloseJob,
    child: &mut Child,
    port: u16,
) -> Result<()> {
    if let Err(error) = win_job::assign_to_job(job, child) {
        if let Err(kill_error) = child.start_kill() {
            tracing::warn!(
                %kill_error,
                port,
                "failed to stop ggml-rpc-server after a failed job assignment"
            );
        }
        match tokio::time::timeout(MANAGED_RPC_REAP_TIMEOUT, child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(wait_error)) => {
                tracing::warn!(
                    %wait_error,
                    port,
                    "failed to wait for ggml-rpc-server after a failed job assignment"
                );
            }
            Err(_) => {
                tracing::warn!(
                    port,
                    "ggml-rpc-server did not exit after a failed job assignment"
                );
                // Termination was already requested by `start_kill` above.
            }
        }
        return Err(error.context("ggml-rpc-server cannot run outside its job"));
    }
    Ok(())
}

/// Re-verify the pinned binary, then spawn it on a fresh ephemeral loopback
/// port inside a cleared environment, under the Unix lifeline guard or, on
/// Windows, directly inside a kill-on-close Job Object.
async fn spawn_managed_rpc_server(config: &ManagedRpcServerConfig) -> Result<ManagedRpcServer> {
    let binary = config.binary.clone();
    let cache_dir = config.cache_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        binary.reverify()?;
        crate::node_config::ensure_private_dir(&cache_dir)
    })
    .await
    .context("ggml-rpc-server verification task failed")??;

    // ggml-rpc-server cannot inherit a listener, so this only proves the port
    // was free a moment ago; losing the close-to-bind race makes the server
    // exit, which readiness and supervision catch.
    let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .context("reserve a loopback port for ggml-rpc-server")?
        .port();
    let directory = config
        .binary
        .path()
        .parent()
        .context("ggml-rpc-server path has no parent directory")?;
    let mut cmd;
    #[cfg(not(windows))]
    {
        cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(RPC_SERVER_LIFELINE_GUARD)
            .arg("ggml-rpc-guard")
            .arg(config.binary.path());
    }
    #[cfg(windows)]
    {
        // Windows has no `/bin/sh`: run the pinned server directly and hold it
        // in a kill-on-close Job Object instead of the Unix lifeline guard.
        cmd = Command::new(config.binary.path());
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.stdin(Stdio::null());
    }
    // Start empty: nothing from lucidd's environment reaches the guard or
    // the server, except the few Windows values added below.
    cmd.env_clear();
    #[cfg(unix)]
    cmd.env("PATH", "/usr/bin:/bin");
    #[cfg(windows)]
    {
        // `env_clear` also removed what Winsock and the C runtime need to
        // start, so give it the same minimal Windows environment as
        // `llama-server.exe`: an absolute `SystemRoot`/`WINDIR`, system-only
        // `PATH`, and `TEMP`/`TMP` for GPU/Vulkan shader caches.
        for (key, value) in crate::worker_llama::windows_child_env(
            std::env::var_os("SystemRoot"),
            std::env::var_os("TEMP"),
            std::env::var_os("TMP"),
        ) {
            cmd.env(key, value);
        }
    }
    for (key, value) in &config.extra_env {
        cmd.env(key, value);
    }
    // Only the Unix guard script reads this.
    #[cfg(unix)]
    cmd.env("GUARD_PID_PREFIX", GUARD_PID_LINE_PREFIX);
    // ggml also searches the working directory for backend plugins; keep it
    // the verified binary directory rather than wherever lucidd started.
    cmd.current_dir(directory);
    // One GPU per participant (Wave 4 slice quorums): the server exposes
    // every device it sees, and this helper's capacity offer reports that
    // count (`HelperCapacity::devices`). Coordinators only slice onto
    // single-GPU helpers, because a sliced plan gives each RPC endpoint
    // exactly one `--tensor-split` weight; more devices would shift layers.
    cmd.arg("-H").arg("127.0.0.1");
    cmd.arg("-p").arg(port.to_string());
    // Intentionally omit `-c` on the shared managed `ggml-rpc-server`: its
    // native cache keys by unverified FNV-1a-64 names across all coordinators
    // and writes non-atomically. Wire deduplication instead uses the helper's
    // SHA-256-verified `/phase/shard-rpc/2.0.0` `slice-cache`.
    // No memory cap flag: the pinned `ggml-rpc-server` has no `-m/--mem`
    // option; the helper's budget is signed into its capacity offer instead.
    #[cfg(not(windows))]
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    let job = win_job::create_kill_on_close_job()?;
    #[cfg(not(windows))]
    let spawn_error = format!(
        "failed to spawn the /bin/sh lifeline guard for {}",
        config.binary.path().display()
    );
    #[cfg(windows)]
    let spawn_error = format!(
        "failed to spawn ggml-rpc-server for {}",
        config.binary.path().display()
    );
    let mut child = cmd.spawn().with_context(|| spawn_error)?;
    // Narrow crash window: the child starts runnable before it is assigned
    // below, so a lucidd crash or forced stop in this one-call gap can leave the
    // server outside the job. Creation-time association
    // (`PROC_THREAD_ATTRIBUTE_JOB_LIST`) would close it, but neither std nor
    // tokio's `Command` exposes a `STARTUPINFOEX` attribute list on stable
    // Rust, and `CREATE_SUSPENDED` would need the primary thread handle to
    // resume, which tokio's `Child` does not expose.
    //
    // The job must own the server for its whole life; a failure here would
    // leave it outside the kill-on-close lifeline, so refuse to run it.
    #[cfg(windows)]
    assign_spawned_rpc_child_to_job(&job, &mut child, port).await?;
    let lifeline = child.stdin.take();
    let (accepted_tx, accepted) = tokio::sync::watch::channel(0_u64);
    let (server_pid_tx, server_pid) = tokio::sync::watch::channel(None);
    // Unix learns the server pid from the guard's stderr line; on Windows the
    // server is the direct child, so its pid is known immediately.
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        server_pid_tx.send_replace(Some(pid));
    }
    let log_drain = match child.stderr.take() {
        Some(stderr) => tokio::spawn(drain_managed_rpc_server_log(
            stderr,
            accepted_tx,
            server_pid_tx,
        )),
        None => tokio::spawn(async {}),
    };
    Ok(ManagedRpcServer {
        child,
        lifeline,
        #[cfg(windows)]
        job: Some(job),
        port,
        accepted,
        server_pid,
        log_drain,
    })
}

/// Drain the guard's and server's stderr in bounded lines (a full pipe would
/// stall the server), recording the server pid the guard reports and
/// counting the accept lines readiness relies on.
async fn drain_managed_rpc_server_log(
    mut stderr: tokio::process::ChildStderr,
    accepted: tokio::sync::watch::Sender<u64>,
    server_pid: tokio::sync::watch::Sender<Option<u32>>,
) {
    use tokio::io::AsyncReadExt;
    let mut buffer = [0_u8; 1024];
    let mut line: Vec<u8> = Vec::new();
    loop {
        let read = match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        for &byte in &buffer[..read] {
            if byte != b'\n' {
                if line.len() < MANAGED_RPC_MAX_LOG_LINE_BYTES {
                    line.push(byte);
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            if text.trim() == GGML_RPC_SERVER_ACCEPT_LINE {
                accepted.send_modify(|count| *count = count.wrapping_add(1));
            } else if server_pid.borrow().is_none() {
                if let Some(pid) = text
                    .strip_prefix(GUARD_PID_LINE_PREFIX)
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                {
                    server_pid.send_replace(Some(pid));
                }
            }
            tracing::trace!(target: "lucidd::ggml_rpc_server", line = %text.escape_debug(), "ggml-rpc-server output");
            line.clear();
        }
    }
}

async fn wait_managed_rpc_server_ready(
    server: &mut ManagedRpcServer,
    deadline: Duration,
) -> Result<()> {
    let started = tokio::time::Instant::now();
    loop {
        if let Some(status) = server.child.try_wait()? {
            bail!("ggml-rpc-server exited during startup ({status})");
        }
        if started.elapsed() >= deadline {
            bail!("ggml-rpc-server did not accept connections within {deadline:?}");
        }
        let accepted_before = *server.accepted.borrow();
        let probe = tokio::time::timeout(
            MANAGED_RPC_SERVER_PROBE_TIMEOUT,
            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, server.port)),
        )
        .await;
        if let Ok(Ok(probe)) = probe {
            drop(probe);
            // Only our child logs its own accepts; anything else answering on
            // the port (it won the close-to-bind race) never produces one.
            let accepted = &mut server.accepted;
            let confirmed = tokio::time::timeout(MANAGED_RPC_ACCEPT_CONFIRM_TIMEOUT, async move {
                accepted
                    .wait_for(|accepted| *accepted > accepted_before)
                    .await
                    .is_ok()
            })
            .await;
            if confirmed != Ok(true) {
                bail!(
                    "127.0.0.1:{} answered, but ggml-rpc-server did not accept that connection: another process holds the port",
                    server.port
                );
            }
            tokio::time::sleep(MANAGED_RPC_SERVER_SETTLE).await;
            if let Some(status) = server.child.try_wait()? {
                bail!("ggml-rpc-server exited right after starting ({status})");
            }
            return Ok(());
        }
        tokio::time::sleep(MANAGED_RPC_SERVER_PROBE_INTERVAL).await;
    }
}

/// Stop the server and wait for it, so its port and GPU context are released
/// before this returns: on Unix closing the lifeline makes the guard SIGKILL
/// the server, reap it, and exit; on Windows the child is the server, so it is
/// killed directly and its kill-on-close job is closed so any descendants it
/// started are terminated too. On Unix, killing the server and the guard
/// directly is only the fallback.
async fn reap_managed_rpc_server(server: &mut ManagedRpcServer) {
    drop(server.lifeline.take());
    // Windows has no lifeline to close: stop the direct child now, then wait.
    #[cfg(windows)]
    if let Err(error) = server.child.start_kill() {
        tracing::warn!(%error, port = server.port, "failed to stop ggml-rpc-server");
    }
    if tokio::time::timeout(MANAGED_RPC_REAP_TIMEOUT, server.child.wait())
        .await
        .is_err()
    {
        #[cfg(not(windows))]
        tracing::warn!(
            port = server.port,
            "ggml-rpc-server guard did not exit after its lifeline closed; killing the server and its guard"
        );
        #[cfg(windows)]
        tracing::warn!(
            port = server.port,
            "ggml-rpc-server did not exit after it was stopped; killing it"
        );
        #[cfg(unix)]
        {
            // The guard is still alive, so it has not reaped the server and
            // the pid cannot have been reused: kill the server first, then
            // the guard.
            let server_pid = *server.server_pid.borrow();
            if let Some(pid) = server_pid {
                let _ = Command::new("/bin/kill")
                    .env_clear()
                    .arg("-KILL")
                    .arg(pid.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
        }
        // Close the job before the fallback kill: closing it terminates the
        // server and its descendants even when the direct kill fails or its
        // wait never returns.
        #[cfg(windows)]
        drop(server.job.take());
        match tokio::time::timeout(MANAGED_RPC_REAP_TIMEOUT, server.child.kill()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                #[cfg(not(windows))]
                tracing::warn!(%error, port = server.port, "failed to kill the ggml-rpc-server guard");
                #[cfg(windows)]
                tracing::warn!(%error, port = server.port, "failed to kill ggml-rpc-server");
            }
            Err(_) => {
                tracing::warn!(
                    port = server.port,
                    "timed out waiting for fallback kill of ggml-rpc-server"
                );
            }
        }
    }
    // Close the kill-on-close job on every stop path, not only after a reap
    // timeout: descendants the server started are terminated with it (the
    // job is also the crash-time lifeline), and the handle is released before
    // returning to backoff/idle.
    #[cfg(windows)]
    {
        tracing::debug!(
            pid = ?*server.server_pid.borrow(),
            port = server.port,
            "closing the ggml-rpc-server job"
        );
        drop(server.job.take());
    }
}

/// Wire envelope carried inside `ShardStageRequest::plan_bytes` (opaque to `phase-net`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct InboundPlanEnvelope {
    job_id: String,
    signed_plan: SignedShardPartitionPlan,
}

fn is_caller_authorized(
    policy: &PolicyEngine,
    caller_peer: &PeerId,
    plan: &SignedShardPartitionPlan,
) -> bool {
    // Use the same explicit-enrollment boundary as the raw RPC tunnel.
    // A valid plan signature also needs an exact signer-to-transport binding.
    ed25519_pubkey_hex_for_peer(caller_peer).is_some_and(|key| {
        key.eq_ignore_ascii_case(&plan.plan.coordinator_pubkey_hex)
            && policy.is_explicitly_enrolled_submitter(&key)
    })
}

/// Execute a verified multi-stage Tier-1 Trusted-Circle pipeline across local
/// and remote peers over `/phase/shard-stage/1.0.0`, verifying every intermediate
/// handoff and the complete composite receipt chain before returning.
pub async fn execute_sharded_pipeline(
    discovery: &Discovery,
    local_identity: &NodeIdentity,
    signed_plan: &SignedShardPartitionPlan,
    job_id: &str,
    initial_input: &[u8],
    local_executor: Option<&dyn ShardStageExecutor>,
    per_stage_timeout: Duration,
) -> Result<ShardPipelineOutput> {
    if initial_input.is_empty() || initial_input.len() > SHARD_STAGE_MAX_PAYLOAD_BYTES {
        bail!(
            "initial pipeline input size {} outside 1..={SHARD_STAGE_MAX_PAYLOAD_BYTES}",
            initial_input.len()
        );
    }
    let now_ms = unix_time_ms();
    verify_shard_plan(signed_plan, now_ms).context("cannot execute invalid shard plan")?;

    let envelope_bytes = serde_json::to_vec(&InboundPlanEnvelope {
        job_id: job_id.to_string(),
        signed_plan: signed_plan.clone(),
    })
    .context("failed to serialize shard plan envelope")?;

    let local_peer_str = discovery.local_peer_id().to_string();
    let local_pubkey_hex = hex::encode(local_identity.peer_id_bytes());
    let prompt_commitment_hex = sha256_hex(initial_input);

    let mut current_payload = initial_input.to_vec();
    let mut receipts = Vec::with_capacity(signed_plan.plan.stages.len());
    let idle_ms = per_stage_timeout
        .as_millis()
        .clamp(250, u128::from(SHARD_STAGE_DEFAULT_IDLE_TIMEOUT_MS * 4)) as u64;

    for stage in &signed_plan.plan.stages {
        if stage.peer_id == local_peer_str {
            let executor = local_executor.ok_or_else(|| {
                anyhow!(
                    "stage {} assigned to local peer but no local stage executor is configured",
                    stage.stage_index
                )
            })?;
            let in_hash = sha256_hex(&current_payload);
            let ctx = ShardStageContext::from_plan_stage(signed_plan, stage, job_id);
            let out_payload = executor
                .execute_stage(&ctx, &current_payload)
                .await
                .with_context(|| format!("local stage {} execution failed", stage.stage_index))?;
            let out_hash = sha256_hex(&out_payload);
            let receipt = sign_stage_receipt(
                local_identity,
                ShardStageReceiptBody {
                    schema_version: SHARD_PLAN_SCHEMA_VERSION,
                    plan_id: signed_plan.plan.plan_id.clone(),
                    job_id: job_id.to_string(),
                    model_cid_hex: signed_plan.plan.model_cid_hex.clone(),
                    stage_index: stage.stage_index,
                    start_layer: stage.start_layer,
                    end_layer: stage.end_layer,
                    peer_id: local_peer_str.clone(),
                    worker_pubkey_hex: local_pubkey_hex.clone(),
                    input_commitment_hex: in_hash,
                    output_commitment_hex: out_hash,
                    completed_at_ms: unix_time_ms(),
                },
            )?;
            receipts.push(receipt);
            current_payload = out_payload;
        } else {
            let peer_id: PeerId = stage.peer_id.parse().with_context(|| {
                format!(
                    "invalid PeerId '{}' in stage {}",
                    stage.peer_id, stage.stage_index
                )
            })?;
            let session_id =
                derive_session_id(&signed_plan.plan.plan_id, job_id, stage.stage_index);
            let req_now = unix_time_ms();
            let request = ShardStageRequest {
                schema_version: SHARD_STAGE_SCHEMA_VERSION,
                session_id,
                stage_index: stage.stage_index,
                plan_bytes: envelope_bytes.clone(),
                input_payload: current_payload.clone(),
                deadline_unix_ms: req_now.saturating_add(idle_ms.saturating_mul(2)),
                idle_timeout_ms: idle_ms,
            };
            let response = discovery
                .execute_shard_stage(peer_id, request)
                .await
                .with_context(|| {
                    format!(
                        "remote shard stage {} on peer {} failed",
                        stage.stage_index, stage.peer_id
                    )
                })?;

            match response.kind {
                ShardStageResponseKind::Completed {
                    output_payload,
                    receipt_bytes,
                } => {
                    let receipt: SignedShardStageReceipt = serde_json::from_slice(&receipt_bytes)
                        .with_context(|| {
                        format!("malformed stage {} receipt from peer", stage.stage_index)
                    })?;
                    let expected_out = sha256_hex(&output_payload);
                    if !receipt
                        .body
                        .output_commitment_hex
                        .eq_ignore_ascii_case(&expected_out)
                    {
                        bail!(
                            "stage {} peer returned output bytes that do not match its signed receipt",
                            stage.stage_index
                        );
                    }
                    receipts.push(receipt);
                    current_payload = output_payload;
                }
                ShardStageResponseKind::Rejected { reason } => {
                    bail!(
                        "stage {} rejected by peer {}: {reason}",
                        stage.stage_index,
                        stage.peer_id
                    );
                }
                ShardStageResponseKind::Failed { reason } => {
                    bail!(
                        "stage {} failed on peer {}: {reason}",
                        stage.stage_index,
                        stage.peer_id
                    );
                }
            }
        }
    }

    let final_output_hex = sha256_hex(&current_payload);
    let verification = verify_composite_shard_chain(
        signed_plan,
        &receipts,
        job_id,
        &prompt_commitment_hex,
        &final_output_hex,
        unix_time_ms(),
    )
    .context("composite shard receipt chain verification failed")?;

    Ok(ShardPipelineOutput {
        output_payload: current_payload,
        receipts,
        verification,
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn derive_session_id(plan_id: &str, job_id: &str, stage_index: u32) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"phase/shard-stage-session/v1\0");
    hasher.update(plan_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(job_id.as_bytes());
    hasher.update(stage_index.to_be_bytes());
    hasher.finalize().into()
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Shared two-node fixtures for the shard-rpc provider and coordinator tests.
#[cfg(test)]
pub(crate) mod shard_rpc_test_support {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use phase_identity::NodeIdentity;
    use phase_net::{Discovery, DiscoveryConfig, Multiaddr, PeerId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::node_config::{NodeConfig, NodeConfigStore};
    use crate::policy::{PolicyConfig, PolicyEngine, PolicyState};

    /// Real libp2p swarms on one host contend for CPU during protocol
    /// negotiation; serialize only these heavyweight tests.
    pub(crate) async fn two_node_gate() -> tokio::sync::SemaphorePermit<'static> {
        static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
        GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
            .acquire()
            .await
            .expect("two-node test gate stays open")
    }

    pub(crate) fn peer_id_of(identity: &NodeIdentity) -> PeerId {
        use phase_net::libp2p_identity::{ed25519, PublicKey};
        let key = ed25519::PublicKey::try_from_bytes(&identity.peer_id_bytes())
            .expect("node identity holds a valid Ed25519 key");
        PeerId::from(PublicKey::from(key))
    }

    pub(crate) fn discovery_for(identity: &NodeIdentity) -> Arc<Discovery> {
        Arc::new(
            Discovery::new(DiscoveryConfig {
                identity: Some(identity.clone()),
                ..DiscoveryConfig::default()
            })
            .expect("discovery"),
        )
    }

    /// `client` dials `server` over loopback TCP (Noise + yamux) and waits
    /// until the connection is established.
    pub(crate) async fn connect(client: &Discovery, server: &Discovery) {
        server
            .listen("/ip4/127.0.0.1/tcp/0")
            .await
            .expect("server listens");
        let mut address: Option<Multiaddr> = None;
        for _ in 0..100 {
            if let Some(found) = server.listen_addrs().await.unwrap().into_iter().next() {
                address = Some(found);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let address = address.expect("server reports a listen address");
        client
            .dial_peer(&format!("{address}/p2p/{}", server.local_peer_id()))
            .await
            .expect("client dials server");
        for _ in 0..250 {
            let snapshot = client.reachability_snapshot().await.unwrap();
            if snapshot
                .connections
                .iter()
                .any(|connection| connection.peer_id == *server.local_peer_id())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("client never connected to server");
    }

    /// Policy that enrolls exactly `enrolled` (by Ed25519 key) and nothing else.
    pub(crate) fn policy_enrolling(enrolled: &[&NodeIdentity]) -> Arc<PolicyEngine> {
        Arc::new(PolicyEngine::new_for_tests(
            PolicyConfig {
                authorized_submitters: enrolled
                    .iter()
                    .map(|identity| hex::encode(identity.peer_id_bytes()))
                    .collect(),
                ..PolicyConfig::default()
            },
            PolicyState::default(),
        ))
    }

    pub(crate) fn cluster_config(enabled: bool) -> Arc<NodeConfigStore> {
        NodeConfigStore::in_memory(NodeConfig {
            cluster_enabled: enabled,
            ..NodeConfig::default()
        })
    }

    pub(crate) fn set_cluster(store: &NodeConfigStore, enabled: bool) {
        store
            .update(|config| {
                config.cluster_enabled = enabled;
                Ok(())
            })
            .expect("update node config");
    }

    /// Loopback TCP echo server standing in for an operator's
    /// `ggml-rpc-server`. Counts accepted connections and live connections.
    pub(crate) struct EchoBackend {
        pub(crate) port: u16,
        pub(crate) accepted: Arc<AtomicUsize>,
        pub(crate) live: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl EchoBackend {
        pub(crate) async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind echo backend");
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(AtomicUsize::new(0));
            let live = Arc::new(AtomicUsize::new(0));
            let (accepted_count, live_count) = (accepted.clone(), live.clone());
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    accepted_count.fetch_add(1, Ordering::SeqCst);
                    live_count.fetch_add(1, Ordering::SeqCst);
                    let live_count = live_count.clone();
                    tokio::spawn(async move {
                        let mut buffer = vec![0_u8; 64 * 1024];
                        loop {
                            match socket.read(&mut buffer).await {
                                Ok(0) | Err(_) => break,
                                Ok(read) => {
                                    if socket.write_all(&buffer[..read]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        live_count.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
            Self {
                port,
                accepted,
                live,
                task,
            }
        }

        pub(crate) async fn wait_live(&self, expected: usize, within: Duration) -> bool {
            wait_count(&self.live, expected, within).await
        }

        pub(crate) async fn wait_accepted(&self, expected: usize, within: Duration) -> bool {
            wait_count(&self.accepted, expected, within).await
        }
    }

    /// Wait until `counter == expected`, then confirm it stays there briefly
    /// (so an overshoot racing in is still caught).
    async fn wait_count(counter: &AtomicUsize, expected: usize, within: Duration) -> bool {
        let started = tokio::time::Instant::now();
        while started.elapsed() < within {
            if counter.load(Ordering::SeqCst) == expected {
                tokio::time::sleep(Duration::from_millis(50)).await;
                return counter.load(Ordering::SeqCst) == expected;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    impl Drop for EchoBackend {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Deterministic non-repeating test bytes.
    pub(crate) fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed.max(1);
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xff) as u8
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_config::NodeConfig;

    #[tokio::test]
    async fn sandboxed_stage_process_rejects_relative_and_sha_mismatch_fail_closed() {
        // Relative path rejected before touching filesystem.
        let rel = SandboxedStageProcess::spawn_verified(&SandboxedStageProcessConfig {
            binary_path: PathBuf::from("rpc-server"),
            expected_sha256: "0".repeat(64),
            loopback_port: 19991,
            extra_args: Vec::new(),
        })
        .await;
        assert!(rel.is_err());

        // Real file with wrong SHA-256 rejected before spawn.
        let dir = tempfile::tempdir().unwrap();
        let fake_bin = dir.path().join("fake-rpc");
        std::fs::write(&fake_bin, b"#!/bin/sh\necho nope\n").unwrap();
        let bad_sha = SandboxedStageProcess::spawn_verified(&SandboxedStageProcessConfig {
            binary_path: fake_bin,
            expected_sha256: "f".repeat(64),
            loopback_port: 19992,
            extra_args: Vec::new(),
        })
        .await;
        assert!(bad_sha
            .err()
            .map(|e| e.to_string().contains("SHA-256 mismatch"))
            .unwrap_or(false));
    }

    struct NoopExec;

    #[async_trait]
    impl ShardStageExecutor for NoopExec {
        async fn execute_stage(
            &self,
            _ctx: &ShardStageContext,
            input_payload: &[u8],
        ) -> Result<Vec<u8>> {
            Ok(input_payload.to_vec())
        }
    }

    #[tokio::test]
    async fn opt_in_gate_rejects_immediately_while_cluster_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let id = Arc::new(NodeIdentity::generate());
        let peer_id = PeerId::random();
        let policy = Arc::new(
            PolicyEngine::load_or_default(Some(dir.path().join("policy.toml")))
                .await
                .unwrap(),
        );
        let node_cfg = NodeConfigStore::in_memory(NodeConfig::default()); // cluster_enabled = false
        let handler = make_opt_in_inbound_shard_stage_handler(
            id,
            peer_id,
            policy,
            node_cfg,
            Arc::new(NoopExec),
        );
        let resp = handler(
            PeerId::random(),
            ShardStageRequest {
                schema_version: SHARD_STAGE_SCHEMA_VERSION,
                session_id: [1_u8; 32],
                stage_index: 0,
                plan_bytes: b"{}".to_vec(),
                input_payload: b"hi".to_vec(),
                deadline_unix_ms: unix_time_ms() + 10_000,
                idle_timeout_ms: 5_000,
            },
        )
        .await;
        match resp.kind {
            ShardStageResponseKind::Rejected { reason } => {
                assert!(reason.contains("cluster mode is disabled"));
            }
            other => panic!("expected Rejected when cluster_enabled=false, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------
    // /phase/shard-rpc/1.0.0 provider bridge
    // -----------------------------------------------------------------

    use super::shard_rpc_test_support::*;
    use phase_net::{ShardRpcOpen, ShardRpcSessionEnd};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn rpc_open(session: u8) -> ShardRpcOpen {
        ShardRpcOpen::new([session; 32])
    }

    async fn admit(handler: &ShardRpcHandler, caller: PeerId) -> Result<(), String> {
        match handler.admit(caller, rpc_open(1)).await {
            ShardRpcAdmission::Accept(_) => Ok(()),
            ShardRpcAdmission::Reject { reason } => Err(reason),
        }
    }

    #[test]
    fn shard_rpc_caller_key_binds_exactly_to_its_peer_id() {
        let identity = NodeIdentity::generate();
        let peer = peer_id_of(&identity);
        assert_eq!(
            ed25519_pubkey_hex_for_peer(&peer).as_deref(),
            Some(hex::encode(identity.peer_id_bytes()).as_str())
        );
        // A PeerId that does not inline an Ed25519 key never authorizes.
        assert_eq!(ed25519_pubkey_hex_for_peer(&PeerId::random()), None);
    }

    #[test]
    fn shard_stage_authorization_requires_explicit_enrollment_and_bound_signer() {
        use crate::shard_plan::{sign_shard_plan, ShardPartitionPlan};

        let coordinator = NodeIdentity::generate();
        let other = NodeIdentity::generate();
        let policy = policy_enrolling(&[&coordinator]);
        let plan = sign_shard_plan(
            &coordinator,
            ShardPartitionPlan {
                schema_version: SHARD_PLAN_SCHEMA_VERSION,
                plan_id: "test-plan".into(),
                model_cid_hex: "a".repeat(64),
                model_alias: "test-model".into(),
                total_layers: 2,
                trust_tier: ShardTrustTier::TrustedCircle,
                trust_label: ShardTrustTier::TrustedCircle.trust_label().into(),
                coordinator_pubkey_hex: hex::encode(coordinator.peer_id_bytes()),
                created_at_ms: 1,
                expires_at_ms: 2,
                stages: Vec::new(),
            },
        )
        .unwrap();
        // Exercise the authorization predicate only; structural validation
        // and expiry are checked separately by verify_shard_plan.
        for legacy_open in [false, true] {
            policy
                .update_config(|cfg| cfg.allow_unauthenticated_jobs = legacy_open)
                .unwrap();
            assert!(is_caller_authorized(
                &policy,
                &peer_id_of(&coordinator),
                &plan
            ));
            assert!(!is_caller_authorized(&policy, &peer_id_of(&other), &plan));
        }
        policy
            .update_config(|cfg| cfg.authorized_submitters.clear())
            .unwrap();
        assert!(!is_caller_authorized(
            &policy,
            &peer_id_of(&coordinator),
            &plan
        ));
    }

    #[tokio::test]
    async fn shard_rpc_admission_fails_closed_on_every_gate() {
        let enrolled = NodeIdentity::generate();
        let stranger = NodeIdentity::generate();
        let backend = EchoBackend::start().await;
        let node_config = cluster_config(false);
        let policy = policy_enrolling(&[&enrolled]);
        let handler = make_opt_in_inbound_shard_rpc_handler(
            policy.clone(),
            node_config.clone(),
            backend.port,
        )
        .unwrap();

        // 0. Strangers are filtered before phase-net reads anything, and get
        //    one uniform refusal that reveals none of the node's settings.
        assert!(handler.accepts_peer(&peer_id_of(&enrolled)));
        assert!(!handler.accepts_peer(&peer_id_of(&stranger)));
        assert!(!handler.accepts_peer(&PeerId::random()));
        let refused = admit(&handler, peer_id_of(&stranger)).await.unwrap_err();
        assert_eq!(refused, SHARD_RPC_NOT_ENROLLED);

        // 1. cluster_enabled = false (the default) refuses even enrolled peers.
        let refused = admit(&handler, peer_id_of(&enrolled)).await.unwrap_err();
        assert!(refused.contains("cluster mode is disabled"), "{refused}");

        // 2. Opted in, but the caller is not enrolled.
        set_cluster(&node_config, true);
        let refused = admit(&handler, peer_id_of(&stranger)).await.unwrap_err();
        assert_eq!(refused, SHARD_RPC_NOT_ENROLLED);
        assert!(admit(&handler, PeerId::random()).await.is_err());

        // 3. The open-jobs development escape hatch never opens a raw tunnel.
        policy
            .update_config(|config| config.allow_unauthenticated_jobs = true)
            .unwrap();
        let refused = admit(&handler, peer_id_of(&stranger)).await.unwrap_err();
        assert_eq!(refused, SHARD_RPC_NOT_ENROLLED);
        assert!(!handler.accepts_peer(&peer_id_of(&stranger)));
        // An explicit allowlist entry still counts in that mode.
        admit(&handler, peer_id_of(&enrolled)).await.unwrap();
        policy
            .update_config(|config| config.allow_unauthenticated_jobs = false)
            .unwrap();

        // 4. The operator's manual pause wins.
        policy.set_manual_pause(true).await;
        let refused = admit(&handler, peer_id_of(&enrolled)).await.unwrap_err();
        assert!(refused.contains("manually paused"), "{refused}");
        policy.set_manual_pause(false).await;

        // 5. Every gate holds: admitted onto a loopback bridge connection.
        admit(&handler, peer_id_of(&enrolled)).await.unwrap();
        assert!(
            backend.wait_accepted(2, Duration::from_secs(2)).await,
            "refused callers must never reach the loopback backend; the two admitted ones must"
        );

        // 6. A missing backend is refused, not left hanging.
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let orphan =
            make_opt_in_inbound_shard_rpc_handler(policy.clone(), node_config, closed_port)
                .unwrap();
        let refused = admit(&orphan, peer_id_of(&enrolled)).await.unwrap_err();
        assert!(refused.contains("backend is unavailable"), "{refused}");

        assert!(make_opt_in_inbound_shard_rpc_handler(policy, cluster_config(true), 0).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn enrolled_two_node_tunnel_bridges_loopback_tcp_and_drops_when_cluster_disabled() {
        let _gate = two_node_gate().await;
        let provider_identity = NodeIdentity::generate();
        let coordinator_identity = NodeIdentity::generate();
        let provider = discovery_for(&provider_identity);
        let coordinator = discovery_for(&coordinator_identity);
        connect(&coordinator, &provider).await;

        let backend = EchoBackend::start().await;
        let node_config = cluster_config(true);
        provider
            .set_shard_rpc_handler(Some(
                make_opt_in_inbound_shard_rpc_handler(
                    policy_enrolling(&[&coordinator_identity]),
                    node_config.clone(),
                    backend.port,
                )
                .unwrap(),
            ))
            .unwrap();

        let tunnel = coordinator
            .open_shard_rpc_tunnel(*provider.local_peer_id(), rpc_open(2))
            .await
            .expect("enrolled coordinator is admitted");
        let (splice_io, mut local) = tokio::io::duplex(256 * 1024);
        let session = tokio::spawn(tunnel.splice(splice_io, None));

        // Coordinator loopback -> libp2p (Noise) -> provider -> loopback TCP
        // backend, and back: a multi-MiB payload arrives intact.
        let payload = pattern(2 * 1024 * 1024 + 3, 0xabc);
        let expected = payload.clone();
        let (mut reader, mut writer) = tokio::io::split(local);
        let write = tokio::spawn(async move {
            writer.write_all(&payload).await.unwrap();
            writer
        });
        let mut echoed = vec![0_u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(30), reader.read_exact(&mut echoed))
            .await
            .expect("echo completes")
            .unwrap();
        assert!(echoed == expected, "bytes survive the round trip intact");
        local = reader.unsplit(write.await.unwrap());
        assert!(backend.wait_live(1, Duration::from_secs(2)).await);

        // Turning cluster_enabled off mid-session drops the live bridge
        // connection and the coordinator's tunnel, without a restart.
        set_cluster(&node_config, false);
        assert!(
            backend.wait_live(0, Duration::from_secs(3)).await,
            "provider must drop its loopback bridge connection"
        );
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), local.read_to_end(&mut rest))
            .await
            .expect("coordinator endpoint observes the tunnel ending")
            .unwrap();
        drop(local);
        let report = tokio::time::timeout(Duration::from_secs(5), session)
            .await
            .expect("coordinator session ends")
            .unwrap();
        assert_eq!(report.end, ShardRpcSessionEnd::RemoteClosed, "{report:?}");

        // And no new tunnel is admitted while it stays off.
        let refused = coordinator
            .open_shard_rpc_tunnel(*provider.local_peer_id(), rpc_open(3))
            .await
            .expect_err("cluster disabled refuses new tunnels");
        assert!(
            refused.to_string().contains("cluster mode is disabled"),
            "{refused:#}"
        );
        assert_eq!(
            backend.accepted.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unenrolled_peer_is_refused_and_withdrawn_enrollment_drops_live_tunnel() {
        let _gate = two_node_gate().await;
        let provider_identity = NodeIdentity::generate();
        let enrolled_identity = NodeIdentity::generate();
        let stranger_identity = NodeIdentity::generate();
        let provider = discovery_for(&provider_identity);
        let enrolled = discovery_for(&enrolled_identity);
        let stranger = discovery_for(&stranger_identity);
        connect(&enrolled, &provider).await;
        connect(&stranger, &provider).await;

        let backend = EchoBackend::start().await;
        let policy = policy_enrolling(&[&enrolled_identity]);
        provider
            .set_shard_rpc_handler(Some(
                make_opt_in_inbound_shard_rpc_handler(
                    policy.clone(),
                    cluster_config(true),
                    backend.port,
                )
                .unwrap(),
            ))
            .unwrap();

        // An authenticated but un-enrolled peer gets nothing — not even a
        // refusal reason: its stream is dropped before anything is read.
        let refused = stranger
            .open_shard_rpc_tunnel(*provider.local_peer_id(), rpc_open(4))
            .await
            .expect_err("un-enrolled peer is refused");
        let refused = format!("{refused:#}");
        assert!(
            !refused.contains("cluster") && !refused.contains("paused"),
            "strangers must not learn the node's settings: {refused}"
        );
        assert_eq!(
            backend.accepted.load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let tunnel = enrolled
            .open_shard_rpc_tunnel(*provider.local_peer_id(), rpc_open(5))
            .await
            .expect("enrolled peer is admitted");
        let (splice_io, mut local) = tokio::io::duplex(64 * 1024);
        let session = tokio::spawn(tunnel.splice(splice_io, None));
        local.write_all(b"hello").await.unwrap();
        let mut echoed = [0_u8; 5];
        local.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");

        // Withdrawing the enrollment drops the live tunnel fail-closed.
        policy
            .update_config(|config| config.authorized_submitters.clear())
            .unwrap();
        assert!(backend.wait_live(0, Duration::from_secs(3)).await);
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), local.read_to_end(&mut rest))
            .await
            .expect("enrolled endpoint observes revocation")
            .unwrap();
        drop(local);
        let report = tokio::time::timeout(Duration::from_secs(5), session)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.end, ShardRpcSessionEnd::RemoteClosed, "{report:?}");
    }

    // -----------------------------------------------------------------
    // Zero-CLI auto-managed ggml-rpc-server
    // -----------------------------------------------------------------

    /// The managed provider driven against a stand-in `ggml-rpc-server`
    /// re-entered from this test executable through a recording launcher,
    /// so the real spawn, readiness, supervision, and reaping paths run.
    mod managed_rpc_server {
        use super::*;
        use std::io::{Read, Write};

        const ENTRYPOINT: &str =
            "shard_worker::tests::managed_rpc_server::fake_ggml_rpc_server_entrypoint";

        /// Internal subprocess entrypoint: a loopback echo server on the
        /// launcher's `-p` port. Like the pinned `ggml-rpc-server`, it logs
        /// each accept to stderr and exits with status 0 when its port is
        /// taken. Ignored in ordinary runs.
        #[test]
        #[ignore = "internal ggml-rpc-server fixture subprocess entrypoint"]
        fn fake_ggml_rpc_server_entrypoint() {
            if std::env::var_os("PHASE_FAKE_GGML_RPC_PROCESS").is_none() {
                eprintln!("internal fixture entrypoint unavailable outside its launcher");
                return;
            }
            let port: u16 = std::env::var("PHASE_FAKE_GGML_RPC_PORT")
                .expect("launcher sets the port")
                .parse()
                .expect("port is a u16");
            if let Some(ms) = std::env::var("PHASE_FAKE_GGML_RPC_EXIT_AFTER_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
            {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(ms));
                    std::process::exit(3);
                });
            }
            if let Some(ms) = std::env::var("PHASE_FAKE_GGML_RPC_BIND_DELAY_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
            {
                std::thread::sleep(Duration::from_millis(ms));
            }
            // Silent: answers connections like any listener, but never logs
            // the accept (what readiness sees when another process holds
            // the port).
            let silent = std::env::var_os("PHASE_FAKE_GGML_RPC_SILENT").is_some();
            let Ok(listener) = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            else {
                eprintln!("Failed to create server socket");
                std::process::exit(0);
            };
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                if !silent {
                    eprintln!("{GGML_RPC_SERVER_ACCEPT_LINE}");
                }
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 64 * 1024];
                    loop {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => {
                                if stream.write_all(&buffer[..read]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        }

        fn shell_quote(value: &str) -> String {
            format!("'{}'", value.replace('\'', "'\\''"))
        }

        #[cfg(unix)]
        fn set_mode(path: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        struct Fixture {
            dir: tempfile::TempDir,
            llama_server: PathBuf,
            launcher: PathBuf,
        }

        /// How the stand-in server misbehaves, if at all.
        #[derive(Default)]
        struct Behaviour {
            /// Exit on its own this long after starting.
            exit_after_ms: Option<u64>,
            /// Wait this long before binding its port.
            bind_delay_ms: Option<u64>,
            /// Never log accepts.
            silent: bool,
        }

        impl Fixture {
            fn new(exit_after_ms: Option<u64>) -> Self {
                Self::with(Behaviour {
                    exit_after_ms,
                    ..Behaviour::default()
                })
            }

            /// A fake runtime directory: a `llama-server` file and, beside it,
            /// a `ggml-rpc-server` launcher that records each spawn's argv,
            /// environment, working directory, and PID before exec'ing the
            /// stand-in with `behaviour`.
            fn with(behaviour: Behaviour) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let llama_server = dir.path().join("llama-server");
                std::fs::write(&llama_server, b"#!/bin/sh\nexit 0\n").unwrap();
                let records = dir.path().join("fixture");
                let test_exe = std::env::current_exe().unwrap();
                let script = format!(
                    r#"#!/bin/sh
records={records}
for arg in "$@"; do
    printf '%s\n' "$arg"
done > "$records.argv.$$"
/usr/bin/env > "$records.env.$$"
pwd -P > "$records.cwd.$$"
port=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -p)
            [ "$#" -ge 2 ] || exit 64
            port="$2"
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done
[ -n "$port" ] || exit 64
for kind in argv env cwd; do
    mv "$records.$kind.$$" "$records.$port.$kind"
done
printf '%s\n' "$$" >> "$records.pids"
export PHASE_FAKE_GGML_RPC_PROCESS=1
export PHASE_FAKE_GGML_RPC_PORT="$port"
export PHASE_FAKE_GGML_RPC_EXIT_AFTER_MS={exit_after}
export PHASE_FAKE_GGML_RPC_BIND_DELAY_MS={bind_delay}
{silent}exec {exe} --exact {entrypoint} --ignored --nocapture
"#,
                    records = shell_quote(records.to_str().unwrap()),
                    exit_after = shell_quote(
                        &behaviour
                            .exit_after_ms
                            .map(|ms| ms.to_string())
                            .unwrap_or_default()
                    ),
                    bind_delay = shell_quote(
                        &behaviour
                            .bind_delay_ms
                            .map(|ms| ms.to_string())
                            .unwrap_or_default()
                    ),
                    silent = if behaviour.silent {
                        "export PHASE_FAKE_GGML_RPC_SILENT=1\n"
                    } else {
                        ""
                    },
                    exe = shell_quote(test_exe.to_str().unwrap()),
                    entrypoint = ENTRYPOINT,
                );
                let launcher = dir.path().join(GGML_RPC_SERVER_BINARY_NAME);
                std::fs::write(&launcher, script).unwrap();
                #[cfg(unix)]
                {
                    set_mode(&llama_server, 0o755);
                    set_mode(&launcher, 0o755);
                }
                Self {
                    dir,
                    llama_server,
                    launcher,
                }
            }

            /// The launcher, pinned to its own digest (production pins only
            /// accept verified release binaries).
            fn pinned(&self) -> PinnedRpcServerBinary {
                let sha256 = crate::runtime_manager::sha256_file_hex(&self.launcher).unwrap();
                locate_rpc_server_beside(
                    &self.llama_server,
                    &[(PINNED_LLAMA_CPP_TAG, &[sha256.as_str()])],
                    self.owner(),
                )
                .unwrap()
            }

            /// The test's own account, as owner of everything it created.
            fn owner(&self) -> u32 {
                owner_of(self.dir.path())
            }

            fn cache_dir(&self) -> PathBuf {
                self.dir.path().join("rpc-cache")
            }

            fn config(&self) -> ManagedRpcServerConfig {
                ManagedRpcServerConfig {
                    ready_timeout: Duration::from_secs(15),
                    gate_poll_interval: Duration::from_millis(50),
                    restart_backoff: Duration::from_millis(50),
                    ..ManagedRpcServerConfig::new(self.pinned(), self.cache_dir())
                }
            }

            fn pids(&self) -> Vec<u32> {
                std::fs::read_to_string(self.dir.path().join("fixture.pids"))
                    .unwrap_or_default()
                    .lines()
                    .map(|line| line.parse().unwrap())
                    .collect()
            }

            fn record(&self, port: u16, kind: &str) -> Vec<String> {
                std::fs::read_to_string(self.dir.path().join(format!("fixture.{port}.{kind}")))
                    .unwrap_or_else(|_| panic!("spawn on {port} recorded its {kind}"))
                    .lines()
                    .map(str::to_string)
                    .collect()
            }
        }

        /// Windows fixture: a real `.exe` stand-in (the `fake_ggml_rpc_server`
        /// test target) copied beside a fake `llama-server`, pinned by its own
        /// digest. The managed server spawns it directly, exactly as it does
        /// the pinned build.
        #[cfg(windows)]
        struct WindowsFixture {
            dir: tempfile::TempDir,
            llama_server: PathBuf,
            launcher: PathBuf,
        }

        #[cfg(windows)]
        impl WindowsFixture {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let llama_server = dir.path().join("llama-server.exe");
                std::fs::write(&llama_server, b"").unwrap();
                let launcher = dir.path().join(GGML_RPC_SERVER_BINARY_NAME);
                std::fs::copy(fake_rpc_server_exe(), &launcher).unwrap();
                Self {
                    dir,
                    llama_server,
                    launcher,
                }
            }

            fn pinned(&self) -> PinnedRpcServerBinary {
                let sha256 = crate::runtime_manager::sha256_file_hex(&self.launcher).unwrap();
                locate_rpc_server_beside(
                    &self.llama_server,
                    &[(PINNED_LLAMA_CPP_TAG, &[sha256.as_str()])],
                    0,
                )
                .unwrap()
            }

            fn cache_dir(&self) -> PathBuf {
                self.dir.path().join("rpc-cache")
            }

            fn config(&self, pid_file: &Path) -> ManagedRpcServerConfig {
                let mut config = ManagedRpcServerConfig {
                    ready_timeout: Duration::from_secs(15),
                    gate_poll_interval: Duration::from_millis(50),
                    restart_backoff: Duration::from_millis(50),
                    ..ManagedRpcServerConfig::new(self.pinned(), self.cache_dir())
                };
                config
                    .extra_env
                    .push(("PHASE_FAKE_GGML_RPC_PROCESS".into(), "1".into()));
                config.extra_env.push((
                    "PHASE_FAKE_GGML_RPC_PID_FILE".into(),
                    pid_file.display().to_string(),
                ));
                config
            }
        }

        /// Cargo builds the `fake_ggml_rpc_server` test target in the same
        /// target profile as this test binary; pick its newest copy.
        #[cfg(windows)]
        fn fake_rpc_server_exe() -> PathBuf {
            let test_exe = std::env::current_exe().unwrap();
            let search_dirs = fake_rpc_server_search_dirs(&test_exe);
            let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
            for dir in search_dirs {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if !name.starts_with("fake_ggml_rpc_server-") || !name.ends_with(".exe") {
                        continue;
                    }
                    let modified = entry
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    if newest.as_ref().is_none_or(|(seen, _)| modified > *seen) {
                        newest = Some((modified, entry.path()));
                    }
                }
            }
            newest.map(|(_, path)| path).expect(
                "the fake_ggml_rpc_server test target is not built; run `cargo test -p lucidd` \
                 (all targets) or build it with `cargo test -p lucidd --test fake_ggml_rpc_server --no-run`",
            )
        }

        /// Directories that can hold the `fake_ggml_rpc_server` test binary
        /// for the cargo profile that built `test_exe`.
        #[cfg(windows)]
        fn fake_rpc_server_search_dirs(test_exe: &Path) -> Vec<PathBuf> {
            // Walk up to the profile directory (whatever name cargo gave it:
            // `debug`, `release`, or a custom `--profile`), identified by the
            // `deps/` directory that holds the integration-test binaries, or
            // by a `build/lucidd/` directory.
            let mut search_dirs: Vec<PathBuf> = Vec::new();
            for ancestor in test_exe.ancestors().skip(1) {
                search_dirs.push(ancestor.to_path_buf());
                let deps = ancestor.join("deps");
                // Also search `build/lucidd/<hash>/out/`, in case a cargo
                // layout puts the binary there and has no `deps/` directory.
                if deps.is_dir() || ancestor.join("build").join("lucidd").is_dir() {
                    search_dirs.push(deps);
                    if let Ok(entries) = std::fs::read_dir(ancestor.join("build").join("lucidd")) {
                        for entry in entries.flatten() {
                            search_dirs.push(entry.path().join("out"));
                        }
                    }
                    break;
                }
            }
            search_dirs
        }

        #[cfg(windows)]
        #[test]
        fn fake_rpc_server_search_dirs_accepts_any_profile_name() {
            let dir = tempfile::tempdir().unwrap();
            let profile = dir.path().join("release-lto");
            let deps = profile.join("deps");
            let out = profile
                .join("build")
                .join("lucidd")
                .join("abc123")
                .join("out");
            std::fs::create_dir_all(&deps).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            let test_exe = deps.join("lucidd-0123abcdef.exe");
            std::fs::write(&test_exe, b"").unwrap();
            let dirs = fake_rpc_server_search_dirs(&test_exe);
            assert!(dirs.contains(&deps), "{dirs:?}");
            assert!(
                dirs.contains(&out),
                "a custom profile's build output directory is searched: {dirs:?}"
            );
        }

        /// A server spawned on Windows, waited ready, and then killed by
        /// closing its Job Object handle. Windows closes that handle when
        /// lucidd exits or is terminated; this test closes it in-process and
        /// does not kill a parent process.
        #[cfg(windows)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn windows_managed_server_runs_directly_and_dies_with_its_job() {
            let fixture = WindowsFixture::new();
            let pid_file = fixture.dir.path().join("server.pid");
            let mut server = spawn_managed_rpc_server(&fixture.config(&pid_file))
                .await
                .expect("spawn the stand-in without /bin/sh");
            wait_managed_rpc_server_ready(&mut server, Duration::from_secs(15))
                .await
                .expect("the direct child becomes ready");
            assert!(server.job.is_some(), "the server is held by a job object");
            let pid = *server.server_pid.borrow();
            let pid = pid.expect("Windows knows the direct child's pid");
            assert_eq!(Some(pid), server.child.id());
            assert!(pid_exists(pid), "the direct child is running");

            // Closing the last job handle terminates the server, exactly as
            // lucidd exiting or crashing would.
            drop(server.job.take());
            let started = tokio::time::Instant::now();
            while pid_exists(pid) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "server {pid} outlived its kill-on-close job"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let status = tokio::time::timeout(Duration::from_secs(5), server.child.wait())
                .await
                .expect("the killed child is reapable");
            assert!(
                status.is_ok(),
                "reaping the killed child succeeds: {status:?}"
            );
        }

        /// The zero-CLI provider starts the server while `cluster_enabled` is
        /// on and stops it (kill and reap) when the manager is dropped. This
        /// test checks the stop path as a whole. It does not need the job:
        /// the job is checked by
        /// `windows_managed_server_runs_directly_and_dies_with_its_job`.
        #[cfg(windows)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn windows_provider_starts_and_stops_the_managed_server() {
            let _gate = two_node_gate().await;
            let fixture = WindowsFixture::new();
            let pid_file = fixture.dir.path().join("server.pid");
            let provider = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                cluster_config(true),
                fixture.config(&pid_file),
            );
            let port = wait_serving(&provider, Duration::from_secs(15), |port| port.is_some())
                .await
                .expect("the managed server is bridged");
            assert!(port > 0);
            let pid: u32 = std::fs::read_to_string(&pid_file)
                .expect("the stand-in records its pid")
                .trim()
                .parse()
                .unwrap();
            assert!(pid_exists(pid), "managed server {pid} is running");

            // Dropping the manager stops and reaps the server.
            drop(provider);
            let started = tokio::time::Instant::now();
            while pid_exists(pid) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "managed server {pid} outlived its manager"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        /// The Windows server starts from a cleared environment with only the
        /// Winsock prerequisites and the temp directories GPU/Vulkan shader
        /// caches need: the same minimal environment as `llama-server.exe`.
        #[cfg(windows)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn windows_managed_server_keeps_a_hardened_child_environment() {
            let fixture = WindowsFixture::new();
            let pid_file = fixture.dir.path().join("server.pid");
            let env_file = fixture.dir.path().join("server.env");
            let mut config = fixture.config(&pid_file);
            config.extra_env.push((
                "PHASE_FAKE_GGML_RPC_ENV_FILE".into(),
                env_file.display().to_string(),
            ));
            let mut server = spawn_managed_rpc_server(&config)
                .await
                .expect("spawn the stand-in without /bin/sh");
            wait_managed_rpc_server_ready(&mut server, Duration::from_secs(15))
                .await
                .expect("the direct child becomes ready");
            let dump =
                std::fs::read_to_string(&env_file).expect("the stand-in records its environment");
            let variable = |key: &str| {
                dump.lines()
                    .find_map(|line| line.strip_prefix(&format!("{key}=")).map(str::to_string))
            };
            let root = variable("SystemRoot").expect("SystemRoot is set");
            assert!(
                Path::new(&root).is_absolute(),
                "SystemRoot must be absolute, got {root:?}"
            );
            assert_eq!(variable("WINDIR").as_deref(), Some(root.as_str()));
            assert!(
                variable("PATH").is_some_and(|path| path.contains("System32")),
                "PATH keeps the system directories"
            );
            let temp = std::env::var_os("TEMP")
                .expect("the test process has TEMP on Windows")
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                variable("TEMP").as_deref(),
                Some(temp.as_str()),
                "TEMP is preserved for GPU/Vulkan shader caches"
            );
            let tmp = std::env::var_os("TMP")
                .expect("the test process has TMP on Windows")
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                variable("TMP").as_deref(),
                Some(tmp.as_str()),
                "TMP is preserved for GPU/Vulkan shader caches"
            );
            // Nothing else from this process reaches the server. (Windows
            // itself can add names that start with `=`.)
            let allowed = ["SYSTEMROOT", "WINDIR", "PATH", "TEMP", "TMP"];
            let is_allowed = |name: &str| {
                let upper = name.to_ascii_uppercase();
                name.starts_with('=')
                    || allowed.contains(&upper.as_str())
                    || upper.starts_with("PHASE_FAKE_GGML_RPC_")
            };
            let names = variable("ENV_NAMES").expect(
                "the stand-in lists its variable names (an old stand-in build does not: rebuild it with `cargo test -p lucidd --test fake_ggml_rpc_server --no-run`)",
            );
            let extra: Vec<&str> = names
                .split(';')
                .filter(|name| !name.is_empty() && !is_allowed(name))
                .collect();
            assert!(
                extra.is_empty(),
                "the server got variables it must not get: {extra:?}"
            );
            assert!(
                std::env::vars_os().any(|(key, _)| !is_allowed(&key.to_string_lossy())),
                "control: this test process has other variables to keep out"
            );
            reap_managed_rpc_server(&mut server).await;
        }

        /// Reaping closes the kill-on-close job handle on the normal stop path
        /// too, so descendants of the server cannot outlive it.
        #[cfg(windows)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn windows_reap_closes_the_job_even_when_the_server_exits_in_time() {
            let fixture = WindowsFixture::new();
            let pid_file = fixture.dir.path().join("server.pid");
            let mut server = spawn_managed_rpc_server(&fixture.config(&pid_file))
                .await
                .expect("spawn the stand-in without /bin/sh");
            wait_managed_rpc_server_ready(&mut server, Duration::from_secs(15))
                .await
                .expect("the direct child becomes ready");
            assert!(server.job.is_some(), "the server starts inside its job");
            reap_managed_rpc_server(&mut server).await;
            assert!(
                server.job.is_none(),
                "reap closes the job handle so no descendant survives the server"
            );
            assert!(
                server.child.id().is_none(),
                "reap waited for the direct child to exit"
            );
        }

        /// If the job cannot take the freshly spawned server, the server is
        /// stopped and reaped before the spawn returns an error, so it cannot
        /// keep the loopback port or a GPU handle.
        #[cfg(windows)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn windows_assign_failure_kills_and_reaps_the_server() {
            let job = crate::shard_worker::win_job::non_job_handle_for_test()
                .expect("open a non-job handle");
            let mut command = Command::new(fake_rpc_server_exe());
            command
                .arg("-p")
                .arg("0")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = command.spawn().expect("spawn the stand-in");
            let error = assign_spawned_rpc_child_to_job(&job, &mut child, 0)
                .await
                .expect_err("a non-job handle cannot take the process");
            assert!(
                format!("{error:#}").contains("ggml-rpc-server cannot run outside its job"),
                "{error:#}"
            );
            assert!(
                child.id().is_none(),
                "a failed assignment waits for the child to be reaped before returning"
            );
        }

        #[cfg(unix)]
        fn owner_of(path: &Path) -> u32 {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path).unwrap().uid()
        }

        #[cfg(not(unix))]
        fn owner_of(_: &Path) -> u32 {
            0
        }

        /// `true` while `pid` still exists, zombie included: a reaped child
        /// is gone from the process table.
        #[cfg(unix)]
        fn pid_exists(pid: u32) -> bool {
            std::process::Command::new("/bin/kill")
                .arg("-0")
                .arg(pid.to_string())
                .stderr(Stdio::null())
                .status()
                .expect("probe pid")
                .success()
        }

        /// `true` while `pid` is a live (not exited) process.
        #[cfg(windows)]
        fn pid_exists(pid: u32) -> bool {
            crate::shard_worker::win_job::process_is_alive(pid)
        }

        async fn wait_serving(
            provider: &ManagedShardRpcProvider,
            within: Duration,
            predicate: impl Fn(Option<u16>) -> bool,
        ) -> Option<u16> {
            let started = tokio::time::Instant::now();
            loop {
                let port = provider.serving_port();
                if predicate(port) {
                    return port;
                }
                assert!(
                    started.elapsed() < within,
                    "serving port never reached the expected state (now {port:?})"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        /// The provider's shard-rpc handler slot is empty: `phase-net` drops
        /// the stream before any admission decision. A handler still
        /// installed would answer with a rejection instead (cluster off, or
        /// its dead backend unavailable).
        async fn assert_no_bridge(coordinator: &Discovery, provider: PeerId, session: u8) {
            let refused = coordinator
                .open_shard_rpc_tunnel(provider, rpc_open(session))
                .await
                .expect_err("no bridge, no tunnel");
            assert!(
                !format!("{refused:#}").contains("rejected"),
                "the bridge must be withdrawn, not merely refusing: {refused:#}"
            );
        }

        async fn wait_pids(fixture: &Fixture, count: usize, within: Duration) {
            let started = tokio::time::Instant::now();
            while fixture.pids().len() < count {
                assert!(
                    started.elapsed() < within,
                    "expected {count} spawns, saw {:?}",
                    fixture.pids()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn echo_round_trip(
            coordinator: &Discovery,
            provider: PeerId,
            session_byte: u8,
        ) -> (
            tokio::io::DuplexStream,
            tokio::task::JoinHandle<phase_net::ShardRpcSessionReport>,
        ) {
            let tunnel = coordinator
                .open_shard_rpc_tunnel(provider, rpc_open(session_byte))
                .await
                .expect("enrolled coordinator is admitted");
            let (splice_io, mut local) = tokio::io::duplex(64 * 1024);
            let session = tokio::spawn(tunnel.splice(splice_io, None));
            let payload = pattern(256 * 1024, u32::from(session_byte));
            local.write_all(&payload).await.unwrap();
            let mut echoed = vec![0_u8; payload.len()];
            tokio::time::timeout(Duration::from_secs(20), local.read_exact(&mut echoed))
                .await
                .expect("echo through the managed server completes")
                .unwrap();
            assert!(echoed == payload, "bytes survive the managed bridge intact");
            (local, session)
        }

        #[cfg(unix)]
        #[test]
        fn locate_requires_a_pinned_owner_only_executable_beside_llama_server() {
            let fixture = Fixture::new(None);
            let digest = crate::runtime_manager::sha256_file_hex(&fixture.launcher).unwrap();
            let pinned = [(PINNED_LLAMA_CPP_TAG, &[digest.as_str()][..])];
            let owner = fixture.owner();
            let located = locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap();
            assert_eq!(
                located.path(),
                fixture
                    .dir
                    .path()
                    .canonicalize()
                    .unwrap()
                    .join(GGML_RPC_SERVER_BINARY_NAME)
            );
            assert_eq!(located.sha256(), digest);

            // Production pins accept only verified upstream releases.
            let unpinned = locate_pinned_ggml_rpc_server(&fixture.llama_server, owner).unwrap_err();
            assert!(
                format!("{unpinned:#}").contains("not the pinned b13526"),
                "{unpinned:#}"
            );
            // Never resolved through PATH or a relative path.
            assert!(locate_rpc_server_beside(Path::new("llama-server"), &pinned, owner).is_err());

            // Writable by group/others, or in such a directory: refused.
            set_mode(&fixture.launcher, 0o775);
            assert!(locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).is_err());
            set_mode(&fixture.launcher, 0o644);
            let not_executable =
                locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap_err();
            assert!(format!("{not_executable:#}").contains("not executable"));
            set_mode(&fixture.launcher, 0o755);
            set_mode(fixture.dir.path(), 0o777);
            let shared_dir =
                locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap_err();
            assert!(
                format!("{shared_dir:#}").contains("loads its libraries"),
                "{shared_dir:#}"
            );
            set_mode(fixture.dir.path(), 0o700);

            // A symlink in place of the binary is refused, even to pinned bytes.
            let real = fixture.dir.path().join("real-ggml-rpc-server");
            std::fs::rename(&fixture.launcher, &real).unwrap();
            std::os::unix::fs::symlink(&real, &fixture.launcher).unwrap();
            assert!(locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).is_err());
            std::fs::remove_file(&fixture.launcher).unwrap();
            assert!(locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).is_err());
            std::fs::rename(&real, &fixture.launcher).unwrap();

            // Owned by anyone but root or this node's owner: refused. (Run
            // as root, everything here is root-owned and trusted.)
            if owner != 0 {
                let foreign =
                    locate_rpc_server_beside(&fixture.llama_server, &pinned, owner.wrapping_add(1))
                        .unwrap_err();
                assert!(
                    format!("{foreign:#}").contains("not root or this node's owner"),
                    "{foreign:#}"
                );
            }

            // Libraries it loads from its directory must be owner-only
            // writable and must not point outside it.
            let library = fixture.dir.path().join("libggml-base.so");
            std::fs::write(&library, b"library").unwrap();
            set_mode(&library, 0o666);
            let writable_library =
                locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap_err();
            assert!(
                format!("{writable_library:#}").contains("libggml-base.so"),
                "{writable_library:#}"
            );
            set_mode(&library, 0o644);
            locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap();
            let outside = tempfile::tempdir().unwrap();
            let elsewhere = outside.path().join("libggml-cpu.so");
            std::fs::write(&elsewhere, b"library").unwrap();
            std::os::unix::fs::symlink(&elsewhere, fixture.dir.path().join("libggml-cpu.so"))
                .unwrap();
            let escaping =
                locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap_err();
            assert!(
                format!("{escaping:#}").contains("must resolve inside"),
                "{escaping:#}"
            );
            std::fs::remove_file(fixture.dir.path().join("libggml-cpu.so")).unwrap();
            // A library symlink to any writable file beside it is refused too.
            let blob = fixture.dir.path().join("blob.so");
            std::fs::write(&blob, b"library").unwrap();
            set_mode(&blob, 0o666);
            std::os::unix::fs::symlink(&blob, fixture.dir.path().join("libggml-cpu.so")).unwrap();
            let writable_target =
                locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap_err();
            assert!(
                format!("{writable_target:#}").contains("blob.so"),
                "{writable_target:#}"
            );
            std::fs::remove_file(fixture.dir.path().join("libggml-cpu.so")).unwrap();
            std::fs::remove_file(&blob).unwrap();

            // A directory above it that others can write (and is not sticky)
            // lets them swap the whole runtime directory: refused.
            let shared = fixture.dir.path().join("shared");
            let runtime = shared.join("runtime");
            std::fs::create_dir_all(&runtime).unwrap();
            for name in ["llama-server", GGML_RPC_SERVER_BINARY_NAME] {
                std::fs::copy(fixture.dir.path().join(name), runtime.join(name)).unwrap();
                set_mode(&runtime.join(name), 0o755);
            }
            set_mode(&shared, 0o777);
            let swappable = locate_rpc_server_beside(&runtime.join("llama-server"), &pinned, owner)
                .unwrap_err();
            assert!(format!("{swappable:#}").contains("shared"), "{swappable:#}");
            set_mode(&shared, 0o1777);
            locate_rpc_server_beside(&runtime.join("llama-server"), &pinned, owner)
                .expect("a sticky ancestor cannot have our entries renamed");
            set_mode(&shared, 0o755);

            // Replacing the located bytes later fails re-verification.
            let located = locate_rpc_server_beside(&fixture.llama_server, &pinned, owner).unwrap();
            located.reverify().unwrap();
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&fixture.launcher)
                .unwrap();
            file.write_all(b"# replaced\n").unwrap();
            assert!(located.reverify().is_err());
        }

        #[test]
        fn locate_rpc_server_beside_records_the_matching_generation() {
            let fixture = Fixture::new(None);
            let digest = crate::runtime_manager::sha256_file_hex(&fixture.launcher).unwrap();
            for tag in [PINNED_LLAMA_CPP_TAG, LEGACY_PINNED_LLAMA_CPP_TAG] {
                let binary = locate_rpc_server_beside(
                    &fixture.llama_server,
                    &[(tag, &[&digest])],
                    fixture.owner(),
                )
                .unwrap();
                assert_eq!(binary.tag(), tag);
                binary.reverify().unwrap();
            }
        }

        #[cfg(unix)]
        #[test]
        #[ignore = "requires both verified Linux CUDA archives unpacked under LLAMA_RPC_FIXTURES"]
        fn locate_pinned_ggml_rpc_server_accepts_both_cuda_releases() {
            let root = PathBuf::from(std::env::var_os("LLAMA_RPC_FIXTURES").unwrap());
            let temp = tempfile::tempdir().unwrap();
            let server = temp.path().join("llama-server");
            let mut previous: Option<PinnedRpcServerBinary> = None;
            for tag in ["b12977", "b13526"] {
                for file in ["llama-server", "ggml-rpc-server", "libggml-rpc.so"] {
                    std::fs::copy(
                        root.join(format!("llama-{tag}")).join(file),
                        temp.path().join(file),
                    )
                    .unwrap();
                }
                let binary = locate_pinned_ggml_rpc_server(&server, owner_of(temp.path())).unwrap();
                assert_eq!(binary.tag(), tag);
                binary.reverify().unwrap();
                if let Some(old) = previous {
                    assert!(old.reverify().is_err());
                }
                previous = Some(binary);
            }
        }

        #[test]
        fn pinned_rpc_server_digests_cover_every_pinned_llama_asset() {
            for asset in crate::runtime_manager::PINNED_LLAMA_ASSETS {
                assert_eq!(asset.tag, crate::runtime_manager::PINNED_LLAMA_CPP_TAG);
                let pinned = PINNED_GGML_RPC_SERVER_SHA256
                    .iter()
                    .find(|(platform, _)| *platform == asset.platform_id)
                    .unwrap_or_else(|| panic!("no ggml-rpc-server pin for {}", asset.platform_id));
                assert_eq!(pinned.1.len(), 64);
                assert!(pinned
                    .1
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
                assert!(
                    crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S.contains(&pinned.1),
                    "PINNED_GGML_RPC_SERVER_SHA256S missing digest for {}",
                    asset.platform_id
                );
            }
            for (platform, digest) in LEGACY_GGML_RPC_SERVER_SHA256 {
                assert!(
                    crate::runtime_manager::LEGACY_GGML_RPC_SERVER_SHA256S.contains(digest),
                    "LEGACY_GGML_RPC_SERVER_SHA256S missing legacy digest for {platform}"
                );
            }
            assert_eq!(
                PINNED_GGML_RPC_SERVER_SHA256.len(),
                crate::runtime_manager::PINNED_LLAMA_ASSETS.len()
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn runs_only_while_cluster_enabled_and_bridges_enrolled_tunnels() {
            let _gate = two_node_gate().await;
            let fixture = Fixture::new(None);
            let provider_identity = NodeIdentity::generate();
            let coordinator_identity = NodeIdentity::generate();
            let provider = discovery_for(&provider_identity);
            let coordinator = discovery_for(&coordinator_identity);
            connect(&coordinator, &provider).await;
            let provider_peer = *provider.local_peer_id();
            let node_config = cluster_config(false);
            let managed = ManagedShardRpcProvider::start(
                provider.clone(),
                policy_enrolling(&[&coordinator_identity]),
                node_config.clone(),
                fixture.config(),
            );

            // Default off: no server, no bridge.
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(managed.serving_port(), None);
            assert!(
                fixture.pids().is_empty(),
                "nothing spawns before the opt-in"
            );
            assert!(
                !fixture.cache_dir().exists(),
                "nothing is even prepared before the opt-in"
            );
            assert_no_bridge(&coordinator, provider_peer, 20).await;

            // Opting in spawns the server on demand and bridges to it.
            set_cluster(&node_config, true);
            let port = wait_serving(&managed, Duration::from_secs(15), |port| port.is_some())
                .await
                .unwrap();
            assert_eq!(
                fixture.record(port, "argv"),
                ["-H", "127.0.0.1", "-p", &port.to_string()]
            );
            let env = fixture.record(port, "env");
            assert!(env.contains(&"PATH=/usr/bin:/bin".to_string()), "{env:?}");
            assert!(
                !env.iter().any(|entry| entry.starts_with("LLAMA_CACHE=")),
                "managed ggml-rpc-server must not export LLAMA_CACHE without -c: {env:?}"
            );
            assert!(
                !env.iter()
                    .any(|entry| entry.starts_with("HOME=") || entry.starts_with("CARGO")),
                "lucidd's environment must not reach the server: {env:?}"
            );
            assert_eq!(
                fixture.record(port, "cwd"),
                [fixture
                    .pinned()
                    .path()
                    .parent()
                    .unwrap()
                    .display()
                    .to_string()]
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(fixture.cache_dir())
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o700, "tensor cache stays private");
            }
            let (mut local, session) = echo_round_trip(&coordinator, provider_peer, 21).await;

            // Withdrawing the opt-in drops the live tunnel, then kills and
            // reaps the server before the port reads as no longer serving.
            let first_pid = fixture.pids()[0];
            set_cluster(&node_config, false);
            wait_serving(&managed, Duration::from_secs(5), |port| port.is_none()).await;
            assert!(
                !pid_exists(first_pid),
                "ggml-rpc-server {first_pid} must be reaped"
            );
            assert!(std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok());
            let mut rest = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), local.read_to_end(&mut rest))
                .await
                .expect("coordinator observes the tunnel ending")
                .unwrap();
            drop(local);
            let report = tokio::time::timeout(Duration::from_secs(5), session)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(report.end, ShardRpcSessionEnd::RemoteClosed, "{report:?}");
            assert_no_bridge(&coordinator, provider_peer, 22).await;

            // Opting in again starts a fresh server.
            set_cluster(&node_config, true);
            wait_serving(&managed, Duration::from_secs(15), |port| port.is_some()).await;
            assert_eq!(fixture.pids().len(), 2);
            let (local, _session) = echo_round_trip(&coordinator, provider_peer, 23).await;
            drop(local);

            // Shutdown (lucidd exiting) kills and reaps it and withdraws the bridge.
            let second_pid = fixture.pids()[1];
            managed.shutdown().await;
            assert!(
                !pid_exists(second_pid),
                "ggml-rpc-server {second_pid} must be reaped"
            );
            assert_no_bridge(&coordinator, provider_peer, 24).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn a_crashed_server_is_unbridged_and_restarted() {
            let _gate = two_node_gate().await;
            let fixture = Fixture::new(Some(3_000));
            let provider = discovery_for(&NodeIdentity::generate());
            let managed = ManagedShardRpcProvider::start(
                provider,
                policy_enrolling(&[]),
                cluster_config(true),
                fixture.config(),
            );
            wait_serving(&managed, Duration::from_secs(15), |port| port.is_some()).await;
            // The server exits on its own; the bridge comes down with it...
            wait_serving(&managed, Duration::from_secs(5), |port| port.is_none()).await;
            assert!(!pid_exists(fixture.pids()[0]));
            // ...and a replacement is started and bridged after the backoff.
            wait_serving(&managed, Duration::from_secs(15), |port| port.is_some()).await;
            assert!(fixture.pids().len() >= 2);
            managed.shutdown().await;
            assert!(fixture.pids().iter().all(|pid| !pid_exists(*pid)));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn repeated_start_failures_stop_retrying_until_cluster_is_toggled() {
            let _gate = two_node_gate().await;
            // Exits immediately, as if it lost its port every time.
            let fixture = Fixture::new(Some(0));
            let node_config = cluster_config(true);
            let managed = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                node_config.clone(),
                fixture.config(),
            );
            let started = tokio::time::Instant::now();
            while fixture.pids().len() < MANAGED_RPC_MAX_FAILURES {
                assert_eq!(
                    managed.serving_port(),
                    None,
                    "a failed start is never bridged"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(15),
                    "{:?}",
                    fixture.pids()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert_eq!(
                fixture.pids().len(),
                MANAGED_RPC_MAX_FAILURES,
                "budget spent: no more retries"
            );
            assert!(fixture.pids().iter().all(|pid| !pid_exists(*pid)));

            // Turning the opt-in off and on again re-arms it.
            set_cluster(&node_config, false);
            tokio::time::sleep(Duration::from_millis(200)).await;
            set_cluster(&node_config, true);
            wait_pids(
                &fixture,
                MANAGED_RPC_MAX_FAILURES + 1,
                Duration::from_secs(10),
            )
            .await;
            managed.shutdown().await;
            assert!(fixture.pids().iter().all(|pid| !pid_exists(*pid)));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn a_listener_that_never_logs_our_accept_is_never_bridged() {
            let _gate = two_node_gate().await;
            // Stands in for another process winning the race for the reserved
            // port: the probe connects, but our child never logs accepting it.
            let fixture = Fixture::with(Behaviour {
                silent: true,
                ..Behaviour::default()
            });
            let managed = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                cluster_config(true),
                fixture.config(),
            );
            let started = tokio::time::Instant::now();
            while fixture.pids().len() < MANAGED_RPC_MAX_FAILURES {
                assert_eq!(
                    managed.serving_port(),
                    None,
                    "an unconfirmed listener is never bridged"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "{:?}",
                    fixture.pids()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Each attempt is refused once its accept confirmation times
            // out, then killed and reaped; the spent budget starts no more.
            let started = tokio::time::Instant::now();
            while fixture.pids().iter().any(|pid| pid_exists(*pid)) {
                assert_eq!(managed.serving_port(), None);
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "an unconfirmed server was not reaped"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(managed.serving_port(), None);
            assert_eq!(fixture.pids().len(), MANAGED_RPC_MAX_FAILURES);
            managed.shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn withdrawing_cluster_during_startup_kills_the_starting_server() {
            let _gate = two_node_gate().await;
            let fixture = Fixture::with(Behaviour {
                bind_delay_ms: Some(10_000),
                ..Behaviour::default()
            });
            let node_config = cluster_config(true);
            let managed = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                node_config.clone(),
                fixture.config(),
            );
            wait_pids(&fixture, 1, Duration::from_secs(10)).await;
            let pid = fixture.pids()[0];
            set_cluster(&node_config, false);
            let started = tokio::time::Instant::now();
            while pid_exists(pid) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "starting server outlived the opt-in"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(managed.serving_port(), None);
            assert_eq!(fixture.pids().len(), 1, "no restart while opted out");
            managed.shutdown().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn dropping_the_provider_without_shutdown_still_reaps_the_server() {
            let _gate = two_node_gate().await;
            let fixture = Fixture::new(None);
            let managed = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                cluster_config(true),
                fixture.config(),
            );
            wait_serving(&managed, Duration::from_secs(15), |port| port.is_some()).await;
            let pid = fixture.pids()[0];
            drop(managed);
            let started = tokio::time::Instant::now();
            while pid_exists(pid) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "server outlived its provider"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[cfg_attr(not(unix), ignore = "fixture launcher and lifeline guard need /bin/sh")]
        async fn the_server_dies_with_its_lifeline_even_when_the_guard_is_killed() {
            let _gate = two_node_gate().await;
            let fixture = Fixture::new(None);
            let config = fixture.config();
            let mut server = spawn_managed_rpc_server(&config).await.unwrap();
            wait_managed_rpc_server_ready(&mut server, Duration::from_secs(15))
                .await
                .expect("stand-in becomes ready");
            let pid = fixture.pids()[0];
            assert_eq!(
                *server.server_pid.borrow(),
                Some(pid),
                "the guard reports the server pid the last-resort kill targets"
            );

            // SIGKILL the guard, as `kill_on_drop` or a crash would: the
            // server keeps running only while lucidd's end of the lifeline
            // is open...
            server.child.kill().await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(pid_exists(pid), "the guard alone does not hold the server");
            // ...and dies as soon as it closes, which is also what any exit
            // of lucidd itself does, SIGKILL included.
            drop(server.lifeline.take());
            let started = tokio::time::Instant::now();
            while pid_exists(pid) {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "server outlived its lifeline"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        #[tokio::test]
        async fn a_binary_replaced_after_startup_is_never_spawned() {
            let fixture = Fixture::new(None);
            let config = fixture.config();
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&fixture.launcher)
                .unwrap();
            file.write_all(b"# replaced\n").unwrap();
            drop(file);
            let managed = ManagedShardRpcProvider::start(
                discovery_for(&NodeIdentity::generate()),
                policy_enrolling(&[]),
                cluster_config(true),
                config,
            );
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            assert_eq!(managed.serving_port(), None);
            assert!(
                fixture.pids().is_empty(),
                "a replaced binary must never run"
            );
            managed.shutdown().await;
        }
    }
}

#[cfg(test)]
mod capacity_offer_tests {
    use super::shard_rpc_test_support::*;
    use super::*;
    use crate::cluster::offer::{verify_capacity_offer, CapacityOfferRequest, HelperCapacity};
    use crate::policy::{PolicyConfig, PolicyState};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn measured() -> HelperCapacity {
        HelperCapacity {
            backend: "metal".to_string(),
            safe_working_set_bytes: 21 << 30,
            max_budget_bytes: 0,
            devices: 1,
        }
    }

    fn source(capacity: Option<HelperCapacity>, serving: Arc<AtomicBool>) -> CapacityOfferSource {
        CapacityOfferSource {
            capacity: Arc::new(move || capacity.clone()),
            serving: Arc::new(move || serving.load(Ordering::SeqCst)),
            higher_priority_idle: Arc::new(|| true),
            in_use_by_other: Arc::new(|_| false),
            rpc_runtime_sha256: Some("cd".repeat(32)),
            device_metadata: Arc::new(|| {
                (
                    Some("Michael's iMac".to_string()),
                    Some("Apple M1 · 16 GB".to_string()),
                )
            }),
        }
    }

    async fn ask(
        handler: &CapacityOfferHandler,
        caller: PeerId,
        request: &CapacityOfferRequest,
    ) -> CapacityOfferReply {
        handler.respond(caller, request.encode().unwrap()).await
    }

    #[tokio::test]
    async fn public_offer_requires_both_opt_ins_idle_and_live_remote_policy() {
        let helper = NodeIdentity::generate();
        let coordinator = NodeIdentity::generate();
        let caller = peer_id_of(&coordinator);
        let policy = policy_enrolling(&[&coordinator]);
        let node_config = cluster_config(true);
        let idle = Arc::new(AtomicBool::new(true));
        let mut source = source(Some(measured()), Arc::new(AtomicBool::new(true)));
        source.higher_priority_idle = {
            let idle = idle.clone();
            Arc::new(move || idle.load(Ordering::SeqCst))
        };
        let handler = make_capacity_offer_handler(
            helper.clone(),
            policy.clone(),
            node_config.clone(),
            source,
        );
        let request = CapacityOfferRequest::with_nonce([4; 32]);
        for (donate, cluster, available, expected) in [
            (false, false, true, false),
            (true, false, true, false),
            (false, true, true, false),
            (true, true, false, false),
            (true, true, true, true),
        ] {
            node_config
                .update(|cfg| {
                    cfg.public_donate_enabled = donate;
                    cfg.public_donate_cluster_models = cluster;
                    Ok(())
                })
                .unwrap();
            idle.store(available, Ordering::SeqCst);
            let CapacityOfferReply::Offer(bytes) = ask(&handler, caller, &request).await else {
                panic!("offer expected");
            };
            assert_eq!(
                verify_capacity_offer(
                    &bytes,
                    &peer_id_of(&helper),
                    &caller,
                    &request,
                    unix_time_ms()
                )
                .unwrap()
                .offer()
                .public_cluster_work,
                expected
            );
        }

        let battery_policy = PolicyEngine::new_for_tests(
            PolicyConfig {
                authorized_submitters: vec![hex::encode(coordinator.peer_id_bytes())],
                ..PolicyConfig::default()
            },
            PolicyState {
                on_battery: Some(true),
                ..PolicyState::default()
            },
        );
        assert_eq!(
            shard_rpc_refusal(&battery_policy, &node_config, &caller),
            Some("remote compute is paused by node policy")
        );
    }

    #[tokio::test]
    async fn only_enrolled_active_helpers_answer_and_their_offer_verifies() {
        let helper = NodeIdentity::generate();
        let coordinator = NodeIdentity::generate();
        let stranger = NodeIdentity::generate();
        let policy = policy_enrolling(&[&coordinator]);
        let node_config = cluster_config(false);
        let serving = Arc::new(AtomicBool::new(true));
        let handler = make_capacity_offer_handler(
            helper.clone(),
            policy.clone(),
            node_config.clone(),
            source(Some(measured()), serving.clone()),
        );
        let request = CapacityOfferRequest::with_nonce([3; 32]);

        // Strangers are dropped before phase-net reads anything.
        assert!(handler.accepts_peer(&peer_id_of(&coordinator)));
        assert!(!handler.accepts_peer(&peer_id_of(&stranger)));
        assert!(!handler.accepts_peer(&PeerId::random()));
        assert_eq!(
            ask(&handler, peer_id_of(&stranger), &request).await,
            CapacityOfferReply::Refused(SHARD_RPC_NOT_ENROLLED.to_string())
        );

        // Cluster mode off, then paused: refused like a tunnel would be.
        let CapacityOfferReply::Refused(reason) =
            ask(&handler, peer_id_of(&coordinator), &request).await
        else {
            panic!("cluster mode is off");
        };
        assert!(reason.contains("cluster mode is disabled"), "{reason}");
        set_cluster(&node_config, true);
        policy.set_manual_pause(true).await;
        assert_eq!(
            ask(&handler, peer_id_of(&coordinator), &request).await,
            CapacityOfferReply::Refused("node is manually paused".to_string())
        );
        policy.set_manual_pause(false).await;

        // Active: a signed offer addressed to this coordinator for this nonce.
        node_config
            .update(|config| {
                config.cluster_helper_budget_bytes = Some(8 << 30);
                Ok(())
            })
            .unwrap();
        let CapacityOfferReply::Offer(bytes) =
            ask(&handler, peer_id_of(&coordinator), &request).await
        else {
            panic!("an enrolled, active helper answers");
        };
        let verified = verify_capacity_offer(
            &bytes,
            &peer_id_of(&helper),
            &peer_id_of(&coordinator),
            &request,
            unix_time_ms(),
        )
        .expect("the helper's own offer verifies");
        assert_eq!(verified.usable_bytes(), 8 << 30, "the operator budget wins");
        assert_eq!(verified.offer().backend, "metal");
        assert!(verified.offer().serving);
        assert_eq!(verified.offer().rpc_runtime_sha256, Some("cd".repeat(32)));
        // The offer names only the two parties.
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains(&peer_id_of(&stranger).to_string()));

        // Without an operator budget the measured safe working set (less
        // headroom) is offered; `serving` follows the RPC server.
        node_config
            .update(|config| {
                config.cluster_helper_budget_bytes = None;
                Ok(())
            })
            .unwrap();
        serving.store(false, Ordering::SeqCst);
        let CapacityOfferReply::Offer(bytes) =
            ask(&handler, peer_id_of(&coordinator), &request).await
        else {
            panic!("offer");
        };
        let verified = verify_capacity_offer(
            &bytes,
            &peer_id_of(&helper),
            &peer_id_of(&coordinator),
            &request,
            unix_time_ms(),
        )
        .unwrap();
        assert_eq!(verified.usable_bytes(), 20 << 30);
        assert!(!verified.offer().serving);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_coordinator_gets_a_verifiable_offer_over_real_noise_peers_and_strangers_do_not() {
        let _gate = two_node_gate().await;
        let helper = NodeIdentity::generate();
        let coordinator = NodeIdentity::generate();
        let stranger = NodeIdentity::generate();
        let helper_net = discovery_for(&helper);
        let coordinator_net = discovery_for(&coordinator);
        let stranger_net = discovery_for(&stranger);
        connect(&coordinator_net, &helper_net).await;
        connect(&stranger_net, &helper_net).await;
        helper_net
            .set_capacity_offer_handler(Some(make_capacity_offer_handler(
                helper.clone(),
                policy_enrolling(&[&coordinator]),
                cluster_config(true),
                source(Some(measured()), Arc::new(AtomicBool::new(true))),
            )))
            .unwrap();

        let request = CapacityOfferRequest::random().unwrap();
        let reply = coordinator_net
            .request_capacity_offer(*helper_net.local_peer_id(), request.encode().unwrap())
            .await
            .expect("offer exchange");
        let CapacityOfferReply::Offer(bytes) = reply else {
            panic!("expected an offer, got {reply:?}");
        };
        let verified = verify_capacity_offer(
            &bytes,
            helper_net.local_peer_id(),
            coordinator_net.local_peer_id(),
            &request,
            unix_time_ms(),
        )
        .expect("offer verifies against the answering PeerId");
        assert_eq!(verified.usable_bytes(), 20 << 30);

        // A peer that is not enrolled is dropped before anything is read.
        assert!(stranger_net
            .request_capacity_offer(
                *helper_net.local_peer_id(),
                CapacityOfferRequest::random().unwrap().encode().unwrap(),
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_helper_offers_nothing_to_others_while_a_coordinator_uses_it() {
        let holder = NodeIdentity::generate();
        let waiting = NodeIdentity::generate();
        let gate = RpcWorkloadGate::default();
        let mut offers = source(Some(measured()), Arc::new(AtomicBool::new(true)));
        let workload = gate.clone();
        offers.in_use_by_other = Arc::new(move |caller| workload.in_use_by_other(caller));
        let handler = make_capacity_offer_handler(
            NodeIdentity::generate(),
            policy_enrolling(&[&holder, &waiting]),
            cluster_config(true),
            offers,
        );
        let request = CapacityOfferRequest::random().unwrap();
        let connection = gate.try_text(peer_id_of(&holder)).unwrap();
        assert!(matches!(
            ask(&handler, peer_id_of(&holder), &request).await,
            CapacityOfferReply::Offer(_)
        ));
        assert!(matches!(
            ask(&handler, peer_id_of(&waiting), &request).await,
            CapacityOfferReply::Refused(reason) if reason == SHARD_RPC_IN_USE
        ));
        drop(connection);
        assert!(matches!(
            ask(&handler, peer_id_of(&waiting), &request).await,
            CapacityOfferReply::Offer(_)
        ));
    }

    #[tokio::test]
    async fn a_helper_in_use_prepares_no_slices_for_another_coordinator() {
        let dir = tempfile::tempdir().unwrap();
        let helper = peer_id_of(&NodeIdentity::generate());
        let holder = NodeIdentity::generate();
        let waiting = NodeIdentity::generate();
        let gate = RpcWorkloadGate::default();
        let handler = make_shard_hydrate_handler(
            policy_enrolling(&[&holder, &waiting]),
            cluster_config(true),
            Arc::new(ShardHydrationEngine::new(
                helper,
                dir.path().join("slices"),
                dir.path().join("rpc"),
                None,
                false,
            )),
            gate.clone(),
        );
        let ask = |coordinator: &NodeIdentity, request: ShardHydrateControlRequest| {
            handler.respond(
                peer_id_of(coordinator),
                serde_json::to_vec(&request).unwrap(),
            )
        };
        let start = |coordinator: &NodeIdentity| {
            let manifest = crate::shard_plan::SliceHydrationManifest {
                schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
                model_cid_hex: "a".repeat(64),
                coordinator_peer_id: peer_id_of(coordinator).to_string(),
                helper_peer_id: helper.to_string(),
                source_url: None,
                issued_at_ms: unix_time_ms(),
                expires_at_ms: unix_time_ms() + 60_000,
                tensors: vec![SliceTensorEntry {
                    name: "blk.0.ffn_gate.weight".into(),
                    layer: 0,
                    offset: 0,
                    size: 128 * 1024,
                    sha256_hex: "b".repeat(64),
                    fnv64_hex: None,
                }],
            };
            ShardHydrateControlRequest::Start {
                signed_manifest: crate::shard_plan::sign_slice_hydration_manifest(
                    coordinator,
                    manifest,
                )
                .unwrap(),
            }
        };
        let model_cid_hex = "a".repeat(64);
        let in_use = ShardHydrateReply::Refused(SHARD_RPC_IN_USE.to_string());

        let connection = gate.try_text(peer_id_of(&holder)).unwrap();
        assert_eq!(ask(&waiting, start(&waiting)).await, in_use);
        assert!(!dir.path().join("slices").exists());
        // It can still follow and stop what it started before.
        for request in [
            ShardHydrateControlRequest::Poll {
                model_cid_hex: model_cid_hex.clone(),
            },
            ShardHydrateControlRequest::Cancel { model_cid_hex },
        ] {
            assert!(matches!(
                ask(&waiting, request).await,
                ShardHydrateReply::Ok(_)
            ));
        }
        assert!(matches!(
            ask(&holder, start(&holder)).await,
            ShardHydrateReply::Ok(_)
        ));

        drop(connection);
        assert!(matches!(
            ask(&waiting, start(&waiting)).await,
            ShardHydrateReply::Ok(_)
        ));
    }

    #[tokio::test]
    async fn unmeasured_helpers_and_malformed_requests_are_refused() {
        let helper = NodeIdentity::generate();
        let coordinator = NodeIdentity::generate();
        let handler = make_capacity_offer_handler(
            helper,
            policy_enrolling(&[&coordinator]),
            cluster_config(true),
            source(None, Arc::new(AtomicBool::new(true))),
        );
        assert_eq!(
            ask(
                &handler,
                peer_id_of(&coordinator),
                &CapacityOfferRequest::with_nonce([1; 32])
            )
            .await,
            CapacityOfferReply::Refused("helper capacity has not been measured yet".to_string())
        );
        let CapacityOfferReply::Refused(reason) = handler
            .respond(
                peer_id_of(&coordinator),
                br#"{"schema_version":9,"nonce_hex":"x"}"#.to_vec(),
            )
            .await
        else {
            panic!("malformed request");
        };
        assert!(
            reason.starts_with("invalid capacity offer request"),
            "{reason}"
        );
    }

    #[test]
    fn saved_slices_leave_the_computer_its_free_disk_space() {
        const GIB: u64 = 1 << 30;
        // Plenty of room: the operator's budget decides.
        assert_eq!(slice_cache_budget(64 * GIB, 0, 500 * GIB), 64 * GIB);
        // A nearly full disk: 20 GiB stay free, whatever the budget says.
        assert_eq!(slice_cache_budget(64 * GIB, 0, 34 * GIB), 14 * GIB);
        // Filling the cache does not lower the limit any further.
        assert_eq!(slice_cache_budget(64 * GIB, 14 * GIB, 20 * GIB), 14 * GIB);
        // Below the reserve, saved slices give space back; then none are kept.
        assert_eq!(slice_cache_budget(64 * GIB, 14 * GIB, 10 * GIB), 4 * GIB);
        assert_eq!(slice_cache_budget(64 * GIB, 0, 10 * GIB), 0);
        // A smaller budget still wins, and unknown free space changes nothing.
        assert_eq!(slice_cache_budget(GIB, 0, 500 * GIB), GIB);
        assert_eq!(slice_cache_budget(64 * GIB, 0, 0), 64 * GIB);
    }

    #[tokio::test]
    async fn slices_another_coordinator_is_about_to_load_are_not_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(ShardHydrationEngine::new(
            PeerId::random(),
            dir.path().to_path_buf(),
            dir.path().join("rpc"),
            None,
            false,
        ));
        let (first, second) = (PeerId::random(), PeerId::random());
        let slice = "a".repeat(64);
        let set_job = |settled_at| {
            engine.jobs.lock().unwrap().insert(
                (first, "model".into()),
                HydrationJobState {
                    job_id: 1,
                    model_cid_hex: "model".into(),
                    state: "ready".into(),
                    total_tensors: 1,
                    total_bytes: 4,
                    ready_bytes: 4,
                    started_at: std::time::Instant::now(),
                    received_bytes: 0,
                    ready_sha256s: [slice.clone()].into(),
                    error: None,
                    cancel_tx: None,
                    settled_at,
                },
            );
        };
        let evicted_for = |caller: &PeerId| {
            std::fs::write(dir.path().join(&slice), b"data").unwrap();
            engine.make_room(caller, Default::default(), 0).unwrap() > 0
        };
        // Still being prepared, or ready a moment ago: only its own
        // coordinator may replace it.
        for settled_at in [None, Some(std::time::Instant::now())] {
            set_job(settled_at);
            assert!(!evicted_for(&second));
            assert!(evicted_for(&first));
        }
        // Loaded long ago.
        set_job(std::time::Instant::now().checked_sub(SLICE_HANDOFF));
        assert!(evicted_for(&second));

        // Long ago, but its coordinator still asks for it: kept again.
        let poll = || {
            let request = ShardHydrateControlRequest::Poll {
                model_cid_hex: "model".into(),
            };
            engine.handle_request(first, request, 1 << 20)
        };
        set_job(std::time::Instant::now().checked_sub(SLICE_HANDOFF));
        std::fs::write(dir.path().join(&slice), b"data").unwrap();
        assert_eq!(poll().await.unwrap().ready_sha256s, vec![slice.clone()]);
        assert!(!evicted_for(&second));
        // What is gone from the disk is no longer promised.
        std::fs::remove_file(dir.path().join(&slice)).unwrap();
        assert!(poll().await.unwrap().ready_sha256s.is_empty());
    }

    #[tokio::test]
    async fn a_waiting_job_reports_nothing_until_the_one_before_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = NodeIdentity::generate();
        let helper = PeerId::random();
        let models = dir.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        let bytes = vec![5_u8; 128 * 1024];
        let model_cid = "e".repeat(64);
        std::fs::write(models.join(format!("{model_cid}.gguf")), &bytes).unwrap();
        let engine = Arc::new(ShardHydrationEngine::new(
            helper,
            dir.path().join("slices"),
            dir.path().join("rpc"),
            Some(models),
            false,
        ));
        let manifest = crate::shard_plan::SliceHydrationManifest {
            schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: model_cid.clone(),
            coordinator_peer_id: peer_id_of(&coordinator).to_string(),
            helper_peer_id: helper.to_string(),
            source_url: None,
            issued_at_ms: unix_time_ms(),
            expires_at_ms: unix_time_ms() + 60_000,
            tensors: vec![SliceTensorEntry {
                name: "blk.0.ffn_gate.weight".into(),
                layer: 0,
                offset: 0,
                size: bytes.len() as u64,
                sha256_hex: hex::encode(Sha256::digest(&bytes)),
                fnv64_hex: None,
            }],
        };
        let signed =
            crate::shard_plan::sign_slice_hydration_manifest(&coordinator, manifest).unwrap();
        let ask = |request| engine.handle_request(peer_id_of(&coordinator), request, 1 << 20);
        let poll = || ShardHydrateControlRequest::Poll {
            model_cid_hex: model_cid.clone(),
        };

        let running = engine.writing.clone().acquire_owned().await.unwrap();
        let start = ShardHydrateControlRequest::Start {
            signed_manifest: signed,
        };
        assert_eq!(ask(start.clone()).await.unwrap().state, "hydrating");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let waiting = ask(poll()).await.unwrap();
        assert_eq!(
            (waiting.state.as_str(), waiting.ready_tensors),
            ("hydrating", 0)
        );

        // Cancelling does not have to wait for its turn, and a new one does.
        let cancel = ShardHydrateControlRequest::Cancel {
            model_cid_hex: model_cid.clone(),
        };
        assert_eq!(ask(cancel).await.unwrap().state, "cancelled");
        ask(start).await.unwrap();
        drop(running);
        for _ in 0..80 {
            if ask(poll()).await.unwrap().state == "ready" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the job never got its turn");
    }

    #[tokio::test]
    async fn slices_are_pulled_only_from_a_coordinator_on_this_network() {
        let _gate = two_node_gate().await;
        let dir = tempfile::tempdir().unwrap();
        let helper = NodeIdentity::generate();
        let helper_net = discovery_for(&helper);
        let coordinator = NodeIdentity::generate();
        let engine = Arc::new(
            ShardHydrationEngine::new(
                peer_id_of(&helper),
                dir.path().join("slices"),
                dir.path().join("rpc"),
                None,
                false,
            )
            .with_coordinator_pull(&helper_net),
        );
        let model_cid = "d".repeat(64);
        let manifest = crate::shard_plan::SliceHydrationManifest {
            schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: model_cid.clone(),
            coordinator_peer_id: peer_id_of(&coordinator).to_string(),
            helper_peer_id: peer_id_of(&helper).to_string(),
            source_url: None,
            issued_at_ms: unix_time_ms(),
            expires_at_ms: unix_time_ms() + 60_000,
            tensors: vec![SliceTensorEntry {
                name: "blk.0.ffn_gate.weight".into(),
                layer: 0,
                offset: 0,
                size: 128 * 1024,
                sha256_hex: "1".repeat(64),
                fnv64_hex: None,
            }],
        };
        let signed =
            crate::shard_plan::sign_slice_hydration_manifest(&coordinator, manifest).unwrap();
        let ask = |request| engine.handle_request(peer_id_of(&coordinator), request, 1 << 20);
        ask(ShardHydrateControlRequest::Start {
            signed_manifest: signed,
        })
        .await
        .unwrap();
        for _ in 0..80 {
            let status = ask(ShardHydrateControlRequest::Poll {
                model_cid_hex: model_cid.clone(),
            })
            .await
            .unwrap();
            if status.state != "hydrating" {
                assert_eq!(status.state, "partial");
                assert_eq!(status.error.as_deref(), Some(NO_SLICE_SOURCE));
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the job never settled");
    }

    #[test]
    fn slice_cache_lru_eviction_respects_budget_and_keep_set() {
        let dir = tempfile::tempdir().unwrap();
        let keep_digest = "a".repeat(64);
        let old_digest = "b".repeat(64);
        let newer_digest = "c".repeat(64);
        std::fs::write(dir.path().join(&old_digest), vec![1_u8; 4096]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.path().join(&keep_digest), vec![2_u8; 4096]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(dir.path().join(&newer_digest), vec![3_u8; 4096]).unwrap();

        let mut keep = std::collections::HashSet::new();
        keep.insert(keep_digest.clone());
        let evicted = evict_slice_cache_lru(dir.path(), &keep, 8192).unwrap();
        assert_eq!(evicted, 4096);
        assert!(
            !dir.path().join(&old_digest).exists(),
            "oldest unused file evicted"
        );
        assert!(
            dir.path().join(&keep_digest).exists(),
            "protected keep file preserved"
        );
        assert!(
            dir.path().join(&newer_digest).exists(),
            "newer file preserved within budget"
        );
    }

    #[tokio::test]
    async fn hydration_engine_uses_local_gguf_fast_path_and_blocks_https_in_tor_mode() {
        let dir = tempfile::tempdir().unwrap();
        let slice_dir = dir.path().join("slice-cache");
        let rpc_dir = dir.path().join("rpc-cache");
        let models_dir = dir.path().join("verified-models");
        std::fs::create_dir_all(&models_dir).unwrap();

        let coord = NodeIdentity::generate();
        let helper = NodeIdentity::generate();
        let coord_peer = peer_id_of(&coord);
        let helper_peer = peer_id_of(&helper);
        let model_cid = "e".repeat(64);

        let tensor_bytes = vec![0x5a_u8; 128 * 1024];
        let tensor_sha = hex::encode(Sha256::digest(&tensor_bytes));
        let mut fake_gguf = vec![0_u8; 4096];
        fake_gguf.extend_from_slice(&tensor_bytes);
        std::fs::write(models_dir.join(format!("{model_cid}.gguf")), &fake_gguf).unwrap();

        let manifest = crate::shard_plan::SliceHydrationManifest {
            schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: model_cid.clone(),
            coordinator_peer_id: coord_peer.to_string(),
            helper_peer_id: helper_peer.to_string(),
            source_url: Some(
                "https://huggingface.co/ggml-org/demo/resolve/deadbeef/demo.gguf".into(),
            ),
            issued_at_ms: unix_time_ms(),
            expires_at_ms: unix_time_ms() + 60_000,
            tensors: vec![SliceTensorEntry {
                name: "blk.0.attn_q.weight".into(),
                layer: 0,
                offset: 4096,
                size: tensor_bytes.len() as u64,
                sha256_hex: tensor_sha.clone(),
                fnv64_hex: None,
            }],
        };
        let signed = crate::shard_plan::sign_slice_hydration_manifest(&coord, manifest).unwrap();

        // 1. Local GGUF fast-path hydrates with zero network even in Tor mode!
        let engine = Arc::new(ShardHydrationEngine::new(
            helper_peer,
            slice_dir.clone(),
            rpc_dir.clone(),
            Some(models_dir),
            true,
        ));
        let _ = engine
            .handle_request(
                coord_peer,
                ShardHydrateControlRequest::Start {
                    signed_manifest: signed,
                },
                64 * 1024 * 1024,
            )
            .await
            .unwrap();
        let mut done = None;
        for _ in 0..40 {
            let poll = engine
                .handle_request(
                    coord_peer,
                    ShardHydrateControlRequest::Poll {
                        model_cid_hex: model_cid.clone(),
                    },
                    64 * 1024 * 1024,
                )
                .await
                .unwrap();
            if poll.state != "hydrating" {
                done = Some(poll);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let resp = done.expect("local hydration must finish quickly");
        assert_eq!(resp.state, "ready");
        assert_eq!(resp.ready_sha256s, vec![tensor_sha.clone()]);
        assert!(slice_dir.join(&tensor_sha).is_file());

        // 2. Without local GGUF, Tor mode blocks direct HTTPS fetch cleanly.
        let tor_engine = Arc::new(ShardHydrationEngine::new(
            helper_peer,
            dir.path().join("tor-slice-cache"),
            dir.path().join("tor-rpc-cache"),
            None,
            true,
        ));
        let manifest2 = crate::shard_plan::SliceHydrationManifest {
            schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: "f".repeat(64),
            coordinator_peer_id: coord_peer.to_string(),
            helper_peer_id: helper_peer.to_string(),
            source_url: Some(
                "https://huggingface.co/ggml-org/demo/resolve/deadbeef/demo.gguf".into(),
            ),
            issued_at_ms: unix_time_ms(),
            expires_at_ms: unix_time_ms() + 60_000,
            tensors: vec![SliceTensorEntry {
                name: "blk.0.attn_q.weight".into(),
                layer: 0,
                offset: 4096,
                size: 128 * 1024,
                sha256_hex: "1".repeat(64),
                fnv64_hex: None,
            }],
        };
        let signed2 = crate::shard_plan::sign_slice_hydration_manifest(&coord, manifest2).unwrap();
        let _ = tor_engine
            .handle_request(
                coord_peer,
                ShardHydrateControlRequest::Start {
                    signed_manifest: signed2,
                },
                64 * 1024 * 1024,
            )
            .await
            .unwrap();
        let mut tor_done = None;
        for _ in 0..40 {
            let poll = tor_engine
                .handle_request(
                    coord_peer,
                    ShardHydrateControlRequest::Poll {
                        model_cid_hex: "f".repeat(64),
                    },
                    64 * 1024 * 1024,
                )
                .await
                .unwrap();
            if poll.state != "hydrating" {
                tor_done = Some(poll);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let tor_resp = tor_done.expect("Tor mode refusal must settle quickly");
        assert_eq!(tor_resp.state, "partial");
        assert!(tor_resp.error.unwrap_or_default().contains("Tor"));
    }

    #[tokio::test]
    async fn slice_cache_v2_purges_legacy_files_honors_zero_budget_and_scopes_callers() {
        let dir = tempfile::tempdir().unwrap();
        let slice_dir = dir.path().join("slice-cache");
        let rpc_dir = dir.path().join("rpc");
        std::fs::create_dir_all(&slice_dir).unwrap();

        // Pre-v2 tampered entry of the same length must be purged on upgrade.
        let payload = vec![0xab_u8; 64 * 1024];
        let sha_hex = hex::encode(Sha256::digest(&payload));
        let tampered = vec![0xcd_u8; 64 * 1024];
        std::fs::write(slice_dir.join(&sha_hex), &tampered).unwrap();
        ensure_slice_cache_v2(&slice_dir).unwrap();
        assert!(
            !slice_dir.join(&sha_hex).exists(),
            "legacy pre-v2 slice file must be purged on migration"
        );
        assert!(slice_dir.join(SLICE_CACHE_V2_MARKER).is_file());

        // Subsequent ensure_slice_cache_v2 preserves valid v2 files AND any
        // in-flight concurrent job's `.tmp` staging file.
        std::fs::write(slice_dir.join(&sha_hex), &payload).unwrap();
        let active_tmp = slice_dir.join(".active.1234.tmp");
        std::fs::write(&active_tmp, b"partial-write").unwrap();
        assert_eq!(
            slice_cache_total_bytes(&slice_dir),
            payload.len() as u64 + b"partial-write".len() as u64,
            "slice_cache_total_bytes must include staging .tmp files in budget accounting"
        );
        ensure_slice_cache_v2(&slice_dir).unwrap();
        assert_eq!(std::fs::read(slice_dir.join(&sha_hex)).unwrap(), payload);
        assert!(
            active_tmp.exists(),
            "ensure_slice_cache_v2 must NOT delete another live job's in-flight .tmp file"
        );
        // Startup sweep removes orphaned stale .tmp files left by crashed runs.
        sweep_stale_slice_temp_files(&slice_dir);
        assert!(
            !active_tmp.exists(),
            "startup sweep must clean stale staging .tmp files"
        );
        assert!(
            default_slice_cache_dir().ends_with("slice-cache-v2"),
            "default slice cache must use isolated slice-cache-v2 directory"
        );
        // RAII TempFileGuard unlinks staging files on drop unless defused.
        let guarded = slice_dir.join(".guarded.tmp");
        std::fs::write(&guarded, b"temp").unwrap();
        {
            let _guard = TempFileGuard::new(guarded.clone());
        }
        assert!(
            !guarded.exists(),
            "TempFileGuard must unlink staging file on drop"
        );

        let helper = NodeIdentity::generate();
        let helper_peer = peer_id_of(&helper);
        let coord_a = NodeIdentity::generate();
        let coord_a_peer = peer_id_of(&coord_a);
        let coord_b = NodeIdentity::generate();
        let coord_b_peer = peer_id_of(&coord_b);

        let engine = Arc::new(ShardHydrationEngine::new(
            helper_peer,
            dir.path().join("zero-slice"),
            rpc_dir,
            None,
            false,
        ));
        let manifest = crate::shard_plan::SliceHydrationManifest {
            schema_version: crate::shard_plan::SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: "a".repeat(64),
            coordinator_peer_id: coord_a_peer.to_string(),
            helper_peer_id: helper_peer.to_string(),
            source_url: None,
            issued_at_ms: unix_time_ms(),
            expires_at_ms: unix_time_ms() + 60_000,
            tensors: vec![SliceTensorEntry {
                name: "blk.0.ffn_gate.weight".into(),
                layer: 0,
                offset: 0,
                size: 128 * 1024,
                sha256_hex: sha_hex.clone(),
                fnv64_hex: None,
            }],
        };
        let signed =
            crate::shard_plan::sign_slice_hydration_manifest(&coord_a, manifest.clone()).unwrap();

        // Explicit 0 disk budget must NOT escalate to 64 GiB or create files.
        let zero_resp = engine
            .handle_request(
                coord_a_peer,
                ShardHydrateControlRequest::Start {
                    signed_manifest: signed.clone(),
                },
                0,
            )
            .await
            .unwrap();
        assert_eq!(zero_resp.state, "partial");
        assert!(zero_resp.ready_sha256s.is_empty());
        assert!(!dir.path().join("zero-slice").exists());

        // Manifest exceeding positive budget fails closed before downloading.
        assert!(engine
            .handle_request(
                coord_a_peer,
                ShardHydrateControlRequest::Start {
                    signed_manifest: signed,
                },
                64 * 1024,
            )
            .await
            .is_err());

        // Caller scoping: coordinator B polling/cancelling cannot see or affect coordinator A's job.
        let cid = "a".repeat(64);
        {
            let mut jobs = engine.jobs.lock().unwrap();
            jobs.insert(
                (coord_a_peer, cid.clone()),
                HydrationJobState {
                    job_id: 2,
                    model_cid_hex: cid.clone(),
                    state: "hydrating".into(),
                    total_tensors: 10,
                    total_bytes: 1024,
                    ready_bytes: 0,
                    started_at: std::time::Instant::now(),
                    received_bytes: 0,
                    ready_sha256s: std::collections::HashSet::new(),
                    error: None,
                    cancel_tx: None,
                    settled_at: None,
                },
            );
        }
        let b_poll = engine
            .handle_request(
                coord_b_peer,
                ShardHydrateControlRequest::Poll {
                    model_cid_hex: cid.clone(),
                },
                64 * 1024 * 1024,
            )
            .await
            .unwrap();
        assert_eq!(b_poll.state, "idle");
        let _ = engine
            .handle_request(
                coord_b_peer,
                ShardHydrateControlRequest::Cancel {
                    model_cid_hex: cid.clone(),
                },
                64 * 1024 * 1024,
            )
            .await
            .unwrap();
        assert_eq!(
            engine
                .jobs
                .lock()
                .unwrap()
                .get(&(coord_a_peer, cid.clone()))
                .unwrap()
                .state,
            "hydrating"
        );

        // Old job 1 exiting after cancellation must NOT overwrite job 2.
        let key_a = (coord_a_peer, cid);
        engine.mark_job_state(1, &key_a, "cancelled", None);
        assert_eq!(
            engine.jobs.lock().unwrap().get(&key_a).unwrap().state,
            "hydrating"
        );
        engine.mark_job_state(2, &key_a, "ready", None);
        assert_eq!(
            engine.jobs.lock().unwrap().get(&key_a).unwrap().state,
            "ready"
        );
    }
}
