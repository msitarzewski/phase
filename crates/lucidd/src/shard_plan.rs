// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pipeline-sharded execution planner, signed partition plans, and chained
//! stage-receipt verification (`ShardWorker` foundation).
//!
//! Trust & honesty boundaries (see `memory-bank/releases/lucid-v0.2/shardworker-adr.md`):
//! - **Tier 1 (`ShardTrustTier::TrustedCircle`)**: explicitly authorized
//!   private circles (e.g., an operator's own heterogeneous fleet: RTX 5060 Ti
//!   16 GB + Mac M1 Max 32 GB + Mac M5 Max 128 GB). Every stage signs a
//!   `ShardStageReceipt` proving identity, layer range, and activation handoff
//!   continuity. Surfaced with explicit label `"trusted-circle-sharded"` —
//!   never misrepresented as cryptographically verified untrusted compute.
//! - **Tier 2 (`ShardTrustTier::UntrustedSpotChecked`)**: blocked fail-closed
//!   until the partial-compute verification research gate and cross-hardware
//!   tolerance ADR pass acceptance.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use phase_identity::NodeIdentity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SHARD_PLAN_SCHEMA_VERSION: u32 = 1;
pub const SHARD_PLAN_DOMAIN: &str = "phase/lucid-shard-plan/v1";
pub const SHARD_STAGE_RECEIPT_DOMAIN: &str = "phase/lucid-shard-stage-receipt/v1";
pub const MAX_SHARD_STAGES: usize = 16;

/// Explicit trust model for a sharded execution plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShardTrustTier {
    /// Private invited/operator-owned peer cluster. Stages sign receipts
    /// proving attribution and handoff hashes; intermediate tensors are not
    /// independently re-verified by third parties.
    TrustedCircle,
    /// Open/untrusted peer cluster with probabilistic activation spot checks.
    /// Currently fail-closed pending partial-compute verification ADR approval.
    UntrustedSpotChecked,
}

impl ShardTrustTier {
    pub fn trust_label(self) -> &'static str {
        match self {
            Self::TrustedCircle => "trusted-circle-sharded",
            Self::UntrustedSpotChecked => "untrusted-spot-checked",
        }
    }
}

/// Hardware & memory envelope advertised by one candidate peer for sharding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerShardCapacity {
    pub peer_id: String,
    /// Hex-encoded 32-byte Ed25519 verifying key bound to `peer_id`.
    pub verifying_key_hex: String,
    /// Free GPU/unified memory the operator permits LUCID to use for weights +
    /// KV cache (after reserving operator headroom).
    pub available_memory_bytes: u64,
    /// Backend label (`"cuda"`, `"metal"`, `"vulkan"`, `"cpu"`).
    pub backend: String,
}

/// Static layer and memory footprint of a model revision (`ModelCid`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelShardSpec {
    pub model_cid_hex: String,
    pub model_alias: String,
    pub total_layers: u32,
    pub per_layer_bytes: u64,
    pub embedding_bytes: u64,
    pub lm_head_bytes: u64,
}

impl ModelShardSpec {
    pub fn total_required_bytes(&self) -> u64 {
        self.embedding_bytes
            .saturating_add(self.lm_head_bytes)
            .saturating_add(
                self.per_layer_bytes
                    .saturating_mul(u64::from(self.total_layers)),
            )
    }
}

pub const DEFAULT_SLICE_TARGET_BYTES: u64 = 3 * 1024 * 1024 * 1024;
pub const MAX_MODEL_SLICES: u32 = 128;
const COORDINATOR_RUNTIME_OVERHEAD_BYTES: u64 = 512 * 1024 * 1024;
const SLICE_FINGERPRINT_DOMAIN: &str = "phase/lucid-slice-quorum/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvCacheGeometry {
    pub n_kv_heads: u32,
    pub head_dim: u32,
    pub value_head_dim: u32,
}

/// Weight and KV geometry for the slice planner. The original pipeline spec
/// still supports callers that construct a weight-only estimate.
pub trait SliceModelSpec {
    fn shard_spec(&self) -> &ModelShardSpec;

    fn kv_cache_geometry(&self) -> Option<KvCacheGeometry> {
        None
    }

    /// Per-layer weights when available, or an empty slice for a uniform estimate.
    fn layer_weight_bytes(&self) -> &[u64] {
        &[]
    }
}

impl SliceModelSpec for ModelShardSpec {
    fn shard_spec(&self) -> &ModelShardSpec {
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GgufModelShardSpec {
    pub model: ModelShardSpec,
    pub kv_cache: Option<KvCacheGeometry>,
    pub layer_weight_bytes: Vec<u64>,
}

impl SliceModelSpec for GgufModelShardSpec {
    fn shard_spec(&self) -> &ModelShardSpec {
        &self.model
    }

    fn kv_cache_geometry(&self) -> Option<KvCacheGeometry> {
        self.kv_cache
    }

    fn layer_weight_bytes(&self) -> &[u64] {
        &self.layer_weight_bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceLayout {
    pub total_layers: u32,
    pub required_slices: u32,
    pub slice_bytes: u64,
    pub kv_bytes_per_layer: u64,
    pub coordinator_overhead_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperSliceOffer {
    pub peer_id: String,
    pub usable_bytes: u64,
    pub backend: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSliceAssignment {
    /// None identifies the local coordinator.
    pub peer_id: Option<String>,
    pub slices: u32,
    pub layer_start: u32,
    pub layer_end: u32,
    pub layer_count: u32,
    pub estimated_bytes: u64,
    pub backend: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuorumState {
    Ready,
    Waiting { missing_slices: u32 },
    Blocked { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceQuorumPlan {
    pub model_cid: String,
    pub ctx_size: u32,
    pub kv_cache_q8: bool,
    pub required_slices: u32,
    pub online_slices: u32,
    pub slice_bytes: u64,
    pub coordinator_overhead_bytes: u64,
    pub local_slices: u32,
    pub state: QuorumState,
    /// Helpers in tensor-split order, followed by the coordinator.
    pub assignments: Vec<DeviceSliceAssignment>,
    pub tensor_split_weights: Vec<u32>,
    pub plan_fingerprint: [u8; 32],
}

/// K and V bytes per layer for the requested context. Q8_0 stores 32 values
/// and a 2-byte scale per block, rounded up separately for K and V rows.
pub fn slice_bytes_for_context(
    spec: &impl SliceModelSpec,
    ctx_size: u32,
    kv_cache_q8: bool,
) -> Result<u64> {
    if ctx_size == 0 {
        return Ok(0);
    }
    let KvCacheGeometry {
        n_kv_heads,
        head_dim,
        value_head_dim,
    } = spec
        .kv_cache_geometry()
        .context("KV cache geometry is unavailable")?;
    if n_kv_heads == 0 || head_dim == 0 || value_head_dim == 0 {
        bail!("KV cache dimensions must be positive");
    }
    let row_bytes = |dim| {
        let elements = u64::from(n_kv_heads) * u64::from(dim);
        if kv_cache_q8 {
            elements.div_ceil(32).checked_mul(34)
        } else {
            elements.checked_mul(2)
        }
    };
    row_bytes(head_dim)
        .and_then(|k| k.checked_add(row_bytes(value_head_dim)?))
        .and_then(|bytes| bytes.checked_mul(u64::from(ctx_size)))
        .context("KV cache byte size overflow")
}

pub fn slice_layout(
    spec: &impl SliceModelSpec,
    ctx_size: u32,
    kv_cache_q8: bool,
    override_slices: Option<u32>,
) -> Result<SliceLayout> {
    let model = spec.shard_spec();
    let layers = model.total_layers;
    if layers == 0 || model.per_layer_bytes == 0 {
        bail!("layer count and weight size must be positive");
    }
    let kv_bytes_per_layer = slice_bytes_for_context(spec, ctx_size, kv_cache_q8)?;
    let layer_weights = spec.layer_weight_bytes();
    if !layer_weights.is_empty()
        && (layer_weights.len() != layers as usize || layer_weights.contains(&0))
    {
        bail!("layer weights must cover every layer with positive byte counts");
    }
    let sum = |values: &[u64]| {
        values
            .iter()
            .try_fold(0_u64, |total, size| total.checked_add(*size))
    };
    let total_weights = if layer_weights.is_empty() {
        model.per_layer_bytes.checked_mul(u64::from(layers))
    } else {
        sum(layer_weights)
    };
    let total_layer_plus_kv_bytes = kv_bytes_per_layer
        .checked_mul(u64::from(layers))
        .and_then(|kv| total_weights?.checked_add(kv))
        .context("model layer and KV byte size overflow")?;
    let max_slices = layers.min(MAX_MODEL_SLICES);
    let required_slices = match override_slices {
        Some(n) if (1..=max_slices).contains(&n) => n,
        Some(_) => bail!("slice override must be in 1..={max_slices}"),
        None => total_layer_plus_kv_bytes
            .div_ceil(DEFAULT_SLICE_TARGET_BYTES)
            .clamp(1, u64::from(max_slices)) as u32,
    };

    let mut slice_bytes = total_layer_plus_kv_bytes.div_ceil(u64::from(required_slices));
    // A slice can contain an extra layer after rounding, or a heavier layer
    // on a heterogeneous model. Reserve enough for even the largest slice.
    for slice in 0..required_slices {
        let start = layer_boundary(slice, layers, required_slices);
        let end = layer_boundary(slice + 1, layers, required_slices);
        let count = u64::from(end - start);
        let weights = if layer_weights.is_empty() {
            model.per_layer_bytes.checked_mul(count)
        } else {
            sum(&layer_weights[start as usize..end as usize])
        };
        let bytes = kv_bytes_per_layer
            .checked_mul(count)
            .and_then(|kv| weights?.checked_add(kv))
            .context("slice byte size overflow")?;
        slice_bytes = slice_bytes.max(bytes);
    }
    let slice_bytes = slice_bytes
        .checked_add(slice_bytes.div_ceil(10))
        .context("slice safety margin overflow")?;
    let coordinator_overhead_bytes = model
        .embedding_bytes
        .checked_add(model.lm_head_bytes)
        .and_then(|bytes| bytes.checked_add(COORDINATOR_RUNTIME_OVERHEAD_BYTES))
        .context("coordinator overhead overflow")?;

    Ok(SliceLayout {
        total_layers: layers,
        required_slices,
        slice_bytes,
        kv_bytes_per_layer,
        coordinator_overhead_bytes,
    })
}

fn layer_boundary(slice: u32, layers: u32, required_slices: u32) -> u32 {
    ((u64::from(slice) * u64::from(layers)) / u64::from(required_slices)) as u32
}

fn slice_fingerprint(plan: &SliceQuorumPlan) -> Result<[u8; 32]> {
    let ranges: Vec<_> = plan
        .assignments
        .iter()
        .map(|device| {
            (
                device.peer_id.as_deref(),
                device.layer_start,
                device.layer_end,
            )
        })
        .collect();
    domain_digest(
        SLICE_FINGERPRINT_DOMAIN,
        &(&plan.model_cid, plan.ctx_size, plan.kv_cache_q8, ranges),
    )
}

pub fn plan_slice_quorum(
    spec: &impl SliceModelSpec,
    ctx_size: u32,
    kv_cache_q8: bool,
    override_slices: Option<u32>,
    local_usable_bytes: u64,
    local_backend: &str,
    helpers: &[HelperSliceOffer],
) -> Result<SliceQuorumPlan> {
    let model = spec.shard_spec();
    if model.model_cid_hex.len() != 64
        || !model.model_cid_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        bail!("model_cid_hex must be a 64-character hex SHA-256 digest");
    }
    let layout = slice_layout(spec, ctx_size, kv_cache_q8, override_slices)?;
    let n = layout.required_slices;
    let capacity = |bytes: u64| (bytes / layout.slice_bytes).min(u64::from(n)) as u32;
    let local_slices =
        capacity(local_usable_bytes.saturating_sub(layout.coordinator_overhead_bytes));

    let mut seen = HashSet::new();
    let mut eligible = Vec::new();
    let mut online_slices = local_slices;
    for helper in helpers {
        if helper.peer_id.trim().is_empty() || !seen.insert(helper.peer_id.as_str()) {
            bail!("helper peer IDs must be nonempty and unique");
        }
        let slices = capacity(helper.usable_bytes);
        if slices > 0 {
            eligible.push((slices, helper));
            online_slices = online_slices.saturating_add(slices);
        }
    }

    let state = if local_slices == 0 {
        // The output head must stay on the coordinator, which needs a
        // nonempty final device assignment in the layer split.
        QuorumState::Blocked {
            reason: "coordinator cannot fit fixed overhead and one slice".into(),
        }
    } else if online_slices < n {
        QuorumState::Waiting {
            missing_slices: n - online_slices,
        }
    } else {
        QuorumState::Ready
    };
    let mut plan = SliceQuorumPlan {
        model_cid: model.model_cid_hex.to_ascii_lowercase(),
        ctx_size,
        kv_cache_q8,
        required_slices: n,
        online_slices,
        slice_bytes: layout.slice_bytes,
        coordinator_overhead_bytes: layout.coordinator_overhead_bytes,
        local_slices,
        state,
        assignments: Vec::new(),
        tensor_split_weights: Vec::new(),
        plan_fingerprint: [0; 32],
    };
    if plan.state == QuorumState::Ready {
        eligible.sort_unstable_by(|(a, first), (b, second)| {
            b.cmp(a).then_with(|| first.peer_id.cmp(&second.peer_id))
        });
        let mut next_slice = 0;
        let mut assign = |peer_id, slices, backend: &str, overhead| -> Result<()> {
            let layer_start = layer_boundary(next_slice, layout.total_layers, n);
            next_slice += slices;
            let layer_end = layer_boundary(next_slice, layout.total_layers, n);
            let layer_count = layer_end - layer_start;
            let estimated_bytes = layout
                .slice_bytes
                .checked_mul(u64::from(slices))
                .and_then(|bytes| bytes.checked_add(overhead))
                .context("device assignment byte size overflow")?;
            plan.assignments.push(DeviceSliceAssignment {
                peer_id,
                slices,
                layer_start,
                layer_end,
                layer_count,
                estimated_bytes,
                backend: backend.to_string(),
            });
            plan.tensor_split_weights.push(layer_count);
            Ok(())
        };
        let mut remaining = n - local_slices;
        for (available, helper) in eligible {
            if remaining == 0 {
                break;
            }
            let slices = remaining.min(available);
            assign(Some(helper.peer_id.clone()), slices, &helper.backend, 0)?;
            remaining -= slices;
        }
        assign(
            None,
            local_slices,
            local_backend,
            layout.coordinator_overhead_bytes,
        )?;
        if next_slice != n
            || plan.tensor_split_weights.contains(&0)
            || plan.tensor_split_weights.iter().sum::<u32>() != layout.total_layers
        {
            bail!("slice assignments do not cover all model layers");
        }
    }
    plan.plan_fingerprint = slice_fingerprint(&plan)?;
    Ok(plan)
}

impl SliceQuorumPlan {
    /// Transformer-layer weights in device order. A launcher whose runtime
    /// normalizes over the extra output slot must account for that slot on
    /// the final (coordinator) device before passing its launch arguments.
    pub fn tensor_split_arg(&self) -> Option<String> {
        (self.state == QuorumState::Ready && !self.tensor_split_weights.is_empty()).then(|| {
            self.tensor_split_weights
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    /// Adapt the ready layout to the existing signed-plan schema. The caller
    /// supplies authenticated helper keys and can sign with `sign_shard_plan`.
    /// The wire schema still requires at least two stages and caps their count.
    pub fn to_shard_partition_plan(
        &self,
        model_alias: &str,
        coordinator_peer_id: &str,
        coordinator: &NodeIdentity,
        helpers: &[PeerShardCapacity],
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<ShardPartitionPlan> {
        if self.state != QuorumState::Ready
            || !(2..=MAX_SHARD_STAGES).contains(&self.assignments.len())
            || self.plan_fingerprint != slice_fingerprint(self)?
        {
            bail!("expected a ready, fingerprinted multi-stage slice plan");
        }
        if coordinator_peer_id.trim().is_empty() || ttl_ms == 0 || ttl_ms > 24 * 3600 * 1000 {
            bail!("coordinator peer ID and a TTL in 1ms..=24h are required");
        }
        let coordinator_pubkey_hex = hex::encode(coordinator.peer_id_bytes());
        let mut stages = Vec::with_capacity(self.assignments.len());
        let mut next_layer = 0;
        let mut peers = HashSet::new();
        for (idx, assignment) in self.assignments.iter().enumerate() {
            let local = assignment.peer_id.is_none();
            if local != (idx + 1 == self.assignments.len())
                || assignment.layer_start != next_layer
                || assignment.layer_end <= assignment.layer_start
                || assignment.layer_end - assignment.layer_start != assignment.layer_count
            {
                bail!("invalid slice assignment order or layer range");
            }
            let (peer_id, verifying_key_hex) = match assignment.peer_id.as_deref() {
                None => (coordinator_peer_id, coordinator_pubkey_hex.as_str()),
                Some(peer_id) => {
                    let helper = helpers
                        .iter()
                        .find(|helper| helper.peer_id == peer_id)
                        .with_context(|| format!("missing verified key for helper {peer_id}"))?;
                    parse_verifying_key_hex(&helper.verifying_key_hex)?;
                    (peer_id, helper.verifying_key_hex.as_str())
                }
            };
            if !peers.insert(peer_id) {
                bail!("duplicate peer in shard partition plan");
            }
            stages.push(ShardStageAssignment {
                stage_index: idx as u32,
                peer_id: peer_id.to_string(),
                verifying_key_hex: verifying_key_hex.to_string(),
                start_layer: assignment.layer_start,
                end_layer: assignment.layer_end,
                includes_embedding: local,
                includes_lm_head: local,
                estimated_memory_bytes: assignment.estimated_bytes,
            });
            next_layer = assignment.layer_end;
        }
        let trust_tier = ShardTrustTier::TrustedCircle;
        Ok(ShardPartitionPlan {
            schema_version: SHARD_PLAN_SCHEMA_VERSION,
            plan_id: format!("shardplan-{}", uuid::Uuid::new_v4().simple()),
            model_cid_hex: self.model_cid.clone(),
            model_alias: model_alias.to_string(),
            total_layers: next_layer,
            trust_tier,
            trust_label: trust_tier.trust_label().to_string(),
            coordinator_pubkey_hex,
            created_at_ms: now_ms,
            expires_at_ms: now_ms
                .checked_add(ttl_ms)
                .context("shard plan expiry overflow")?,
            stages,
        })
    }
}

/// One contiguous pipeline stage assigned to a single peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardStageAssignment {
    pub stage_index: u32,
    pub peer_id: String,
    pub verifying_key_hex: String,
    pub start_layer: u32,
    /// Exclusive upper bound (`start_layer < end_layer <= total_layers`).
    pub end_layer: u32,
    pub includes_embedding: bool,
    pub includes_lm_head: bool,
    pub estimated_memory_bytes: u64,
}

/// Immutable pipeline partition plan covering every layer `0..total_layers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardPartitionPlan {
    pub schema_version: u32,
    pub plan_id: String,
    pub model_cid_hex: String,
    pub model_alias: String,
    pub total_layers: u32,
    pub trust_tier: ShardTrustTier,
    pub trust_label: String,
    pub coordinator_pubkey_hex: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub stages: Vec<ShardStageAssignment>,
}

/// Coordinator-signed wrapper around [`ShardPartitionPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedShardPartitionPlan {
    pub plan: ShardPartitionPlan,
    pub coordinator_signature_hex: String,
}

/// Per-stage signed execution receipt proving which peer ran which contiguous
/// layers and committing to its exact input and output boundary activations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardStageReceiptBody {
    pub schema_version: u32,
    pub plan_id: String,
    pub job_id: String,
    pub model_cid_hex: String,
    pub stage_index: u32,
    pub start_layer: u32,
    pub end_layer: u32,
    pub peer_id: String,
    pub worker_pubkey_hex: String,
    /// SHA-256 hex of the serialized input tokens/activations received by this
    /// stage (`stage 0` commits to the prompt token buffer).
    pub input_commitment_hex: String,
    /// SHA-256 hex of the serialized output activations/tokens emitted by this
    /// stage (`final stage` commits to the canonical completion output).
    pub output_commitment_hex: String,
    pub completed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedShardStageReceipt {
    pub body: ShardStageReceiptBody,
    pub signature_hex: String,
}

/// Outcome of verifying a complete composite stage-receipt chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositeShardVerification {
    pub plan_id: String,
    pub job_id: String,
    pub stage_count: usize,
    pub trust_label: String,
    pub serving_peers: Vec<String>,
    pub final_output_commitment_hex: String,
}

/// Plan a deterministic, memory-proportional contiguous layer partition across
/// heterogeneous peers.
///
/// Sequencing & safety rules enforced:
/// - Rejects `ShardTrustTier::UntrustedSpotChecked` fail-closed pending ADR.
/// - Requires at least 2 distinct peers (whole-model path handles 1 peer).
/// - Guarantees every stage fits strictly within its peer's
///   `available_memory_bytes`, with exact coverage of `0..total_layers`.
pub fn plan_pipeline_shards(
    coordinator: &NodeIdentity,
    model: &ModelShardSpec,
    peers: &[PeerShardCapacity],
    trust_tier: ShardTrustTier,
    now_ms: u64,
    ttl_ms: u64,
) -> Result<SignedShardPartitionPlan> {
    if trust_tier != ShardTrustTier::TrustedCircle {
        bail!(
            "untrusted sharded execution ({}) is disabled pending partial-compute verification ADR approval",
            trust_tier.trust_label()
        );
    }
    if model.total_layers < 2 {
        bail!("model must have at least 2 layers to partition across peers");
    }
    if model.per_layer_bytes == 0 {
        bail!("per_layer_bytes must be positive");
    }
    if model.model_cid_hex.len() != 64
        || !model.model_cid_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        bail!("model_cid_hex must be a 64-character hex SHA-256 digest");
    }
    if peers.len() < 2 {
        bail!("pipeline sharding requires at least 2 distinct peers");
    }
    if peers.len() > MAX_SHARD_STAGES {
        bail!("at most {MAX_SHARD_STAGES} shard stages are permitted");
    }
    if ttl_ms == 0 || ttl_ms > 24 * 3600 * 1000 {
        bail!("shard plan TTL must be in 1ms..=24h");
    }

    // Validate distinct peers and verifying keys, sorting deterministically by
    // descending available memory (tie-broken by peer_id) so stage 0 and the
    // final stage absorb embedding/lm_head cleanly on the highest-memory peers.
    let mut seen_peers = HashSet::new();
    let mut ordered = Vec::with_capacity(peers.len());
    for peer in peers {
        if peer.peer_id.trim().is_empty() {
            bail!("peer_id cannot be empty");
        }
        if !seen_peers.insert(peer.peer_id.as_str()) {
            bail!(
                "duplicate peer_id '{}' in shard candidate list",
                peer.peer_id
            );
        }
        parse_verifying_key_hex(&peer.verifying_key_hex)
            .with_context(|| format!("invalid verifying_key_hex for peer {}", peer.peer_id))?;
        ordered.push(peer.clone());
    }
    ordered.sort_by(|a, b| {
        b.available_memory_bytes
            .cmp(&a.available_memory_bytes)
            .then_with(|| a.peer_id.cmp(&b.peer_id))
    });

    // Compute exact maximum layers each stage can hold after fixed stage
    // overhead (stage 0 holds embedding, final stage holds lm_head).
    let stage_count = ordered.len();
    let mut max_layers_per_stage = Vec::with_capacity(stage_count);
    let mut total_layer_capacity: u64 = 0;

    for (idx, peer) in ordered.iter().enumerate() {
        let fixed_overhead = (if idx == 0 { model.embedding_bytes } else { 0 }).saturating_add(
            if idx + 1 == stage_count {
                model.lm_head_bytes
            } else {
                0
            },
        );
        if peer.available_memory_bytes <= fixed_overhead {
            bail!(
                "peer {} has insufficient memory ({} bytes) for stage {idx} fixed overhead ({} bytes)",
                peer.peer_id,
                peer.available_memory_bytes,
                fixed_overhead
            );
        }
        let max_layers = (peer.available_memory_bytes - fixed_overhead) / model.per_layer_bytes;
        if max_layers == 0 {
            bail!(
                "peer {} cannot hold even 1 layer after stage {idx} overhead",
                peer.peer_id
            );
        }
        max_layers_per_stage.push(max_layers);
        total_layer_capacity = total_layer_capacity.saturating_add(max_layers);
    }

    if total_layer_capacity < u64::from(model.total_layers) {
        bail!(
            "aggregate cluster layer capacity ({total_layer_capacity}) is below required {} layers",
            model.total_layers
        );
    }

    // Allocate layers proportionally to each peer's remaining layer capacity
    // while guaranteeing every participating stage receives at least 1 layer
    // and never exceeds its own `max_layers_per_stage[i]`.
    let mut assigned: Vec<u32> = vec![1; stage_count];
    let mut remaining = model
        .total_layers
        .checked_sub(stage_count as u32)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "more peers ({stage_count}) than model layers ({})",
                model.total_layers
            )
        })?;

    if remaining > 0 {
        let slack_sum: u64 = max_layers_per_stage
            .iter()
            .map(|cap| cap.saturating_sub(1))
            .sum();
        if slack_sum < u64::from(remaining) {
            bail!("cluster memory slack cannot cover remaining layers");
        }
        // First pass: proportional floor allocation.
        for (idx, cap) in max_layers_per_stage.iter().enumerate() {
            let slack = cap.saturating_sub(1);
            let share =
                ((u128::from(remaining) * u128::from(slack)) / u128::from(slack_sum)) as u32;
            let clamped = share.min(slack.min(u64::from(u32::MAX)) as u32);
            assigned[idx] += clamped;
        }
        let distributed: u32 = assigned.iter().sum();
        remaining = model.total_layers.saturating_sub(distributed);

        // Second pass: round-robin remainder onto peers with free headroom.
        let mut cursor = 0usize;
        while remaining > 0 {
            let cap = max_layers_per_stage[cursor].min(u64::from(u32::MAX)) as u32;
            if assigned[cursor] < cap {
                assigned[cursor] += 1;
                remaining -= 1;
            }
            cursor = (cursor + 1) % stage_count;
        }
    }

    let mut stages = Vec::with_capacity(stage_count);
    let mut next_layer = 0u32;
    for (idx, peer) in ordered.iter().enumerate() {
        let count = assigned[idx];
        let start_layer = next_layer;
        let end_layer = start_layer + count;
        next_layer = end_layer;
        let includes_embedding = idx == 0;
        let includes_lm_head = idx + 1 == stage_count;
        let estimated_memory_bytes = (if includes_embedding {
            model.embedding_bytes
        } else {
            0
        })
        .saturating_add(if includes_lm_head {
            model.lm_head_bytes
        } else {
            0
        })
        .saturating_add(model.per_layer_bytes.saturating_mul(u64::from(count)));
        if estimated_memory_bytes > peer.available_memory_bytes {
            bail!(
                "internal planner invariant violated: stage {idx} exceeds peer {} memory",
                peer.peer_id
            );
        }
        stages.push(ShardStageAssignment {
            stage_index: idx as u32,
            peer_id: peer.peer_id.clone(),
            verifying_key_hex: peer.verifying_key_hex.clone(),
            start_layer,
            end_layer,
            includes_embedding,
            includes_lm_head,
            estimated_memory_bytes,
        });
    }
    debug_assert_eq!(next_layer, model.total_layers);

    let plan = ShardPartitionPlan {
        schema_version: SHARD_PLAN_SCHEMA_VERSION,
        plan_id: format!("shardplan-{}", uuid::Uuid::new_v4().simple()),
        model_cid_hex: model.model_cid_hex.to_ascii_lowercase(),
        model_alias: model.model_alias.clone(),
        total_layers: model.total_layers,
        trust_tier,
        trust_label: trust_tier.trust_label().to_string(),
        coordinator_pubkey_hex: hex::encode(coordinator.peer_id_bytes()),
        created_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(ttl_ms),
        stages,
    };

    sign_shard_plan(coordinator, plan)
}

pub fn sign_shard_plan(
    coordinator: &NodeIdentity,
    plan: ShardPartitionPlan,
) -> Result<SignedShardPartitionPlan> {
    let payload = domain_digest(SHARD_PLAN_DOMAIN, &plan)?;
    let sig = coordinator.signing_key().sign(&payload);
    Ok(SignedShardPartitionPlan {
        plan,
        coordinator_signature_hex: hex::encode(sig.to_bytes()),
    })
}

pub fn verify_shard_plan(signed: &SignedShardPartitionPlan, now_ms: u64) -> Result<()> {
    let plan = &signed.plan;
    if plan.schema_version != SHARD_PLAN_SCHEMA_VERSION {
        bail!("unsupported shard plan schema {}", plan.schema_version);
    }
    if plan.trust_tier != ShardTrustTier::TrustedCircle {
        bail!("untrusted sharded execution is not permitted");
    }
    if now_ms > plan.expires_at_ms {
        bail!("shard partition plan {} is expired", plan.plan_id);
    }
    if plan.stages.len() < 2 || plan.stages.len() > MAX_SHARD_STAGES {
        bail!("invalid stage count {}", plan.stages.len());
    }

    let vk = parse_verifying_key_hex(&plan.coordinator_pubkey_hex)?;
    let sig = parse_signature_hex(&signed.coordinator_signature_hex)?;
    let payload = domain_digest(SHARD_PLAN_DOMAIN, plan)?;
    vk.verify(&payload, &sig)
        .map_err(|_| anyhow::anyhow!("coordinator signature verification failed"))?;

    // Verify exact contiguous coverage of 0..total_layers with zero gaps/overlaps.
    let mut expected_layer = 0u32;
    for (idx, stage) in plan.stages.iter().enumerate() {
        if stage.stage_index != idx as u32 {
            bail!("stage index mismatch at position {idx}");
        }
        if stage.start_layer != expected_layer || stage.end_layer <= stage.start_layer {
            bail!(
                "non-contiguous layer range {}..{} at stage {idx}",
                stage.start_layer,
                stage.end_layer
            );
        }
        expected_layer = stage.end_layer;
    }
    if expected_layer != plan.total_layers {
        bail!(
            "plan covers {} layers, expected {}",
            expected_layer,
            plan.total_layers
        );
    }
    Ok(())
}

pub fn sign_stage_receipt(
    worker: &NodeIdentity,
    body: ShardStageReceiptBody,
) -> Result<SignedShardStageReceipt> {
    let payload = domain_digest(SHARD_STAGE_RECEIPT_DOMAIN, &body)?;
    let sig = worker.signing_key().sign(&payload);
    Ok(SignedShardStageReceipt {
        body,
        signature_hex: hex::encode(sig.to_bytes()),
    })
}

/// Verify an entire composite chain of per-stage signed receipts against a
/// verified [`SignedShardPartitionPlan`], enforcing exact peer attribution,
/// layer boundaries, and activation commitment handoff continuity across every
/// stage boundary.
pub fn verify_composite_shard_chain(
    signed_plan: &SignedShardPartitionPlan,
    receipts: &[SignedShardStageReceipt],
    expected_job_id: &str,
    expected_input_commitment_hex: &str,
    expected_final_output_hex: &str,
    now_ms: u64,
) -> Result<CompositeShardVerification> {
    verify_shard_plan(signed_plan, now_ms)?;
    let plan = &signed_plan.plan;

    if receipts.len() != plan.stages.len() {
        bail!(
            "expected {} stage receipts, received {}",
            plan.stages.len(),
            receipts.len()
        );
    }

    let mut expected_in = expected_input_commitment_hex.to_ascii_lowercase();
    let mut serving_peers = Vec::with_capacity(plan.stages.len());

    for (stage, receipt) in plan.stages.iter().zip(receipts.iter()) {
        let body = &receipt.body;
        if body.schema_version != SHARD_PLAN_SCHEMA_VERSION {
            bail!("unsupported stage receipt schema {}", body.schema_version);
        }
        if body.plan_id != plan.plan_id {
            bail!("stage {} receipt bound to wrong plan_id", stage.stage_index);
        }
        if body.job_id != expected_job_id {
            bail!("stage {} receipt bound to wrong job_id", stage.stage_index);
        }
        if !body.model_cid_hex.eq_ignore_ascii_case(&plan.model_cid_hex) {
            bail!(
                "stage {} receipt bound to wrong model_cid",
                stage.stage_index
            );
        }
        if body.stage_index != stage.stage_index
            || body.start_layer != stage.start_layer
            || body.end_layer != stage.end_layer
        {
            bail!(
                "stage {} layer assignment mismatch in receipt",
                stage.stage_index
            );
        }
        if body.peer_id != stage.peer_id
            || !body
                .worker_pubkey_hex
                .eq_ignore_ascii_case(&stage.verifying_key_hex)
        {
            bail!(
                "stage {} receipt signed by unexpected peer/key",
                stage.stage_index
            );
        }
        if !body.input_commitment_hex.eq_ignore_ascii_case(&expected_in) {
            bail!(
                "activation handoff broken entering stage {}",
                stage.stage_index
            );
        }

        let vk = parse_verifying_key_hex(&stage.verifying_key_hex)?;
        let sig = parse_signature_hex(&receipt.signature_hex)?;
        let payload = domain_digest(SHARD_STAGE_RECEIPT_DOMAIN, body)?;
        vk.verify(&payload, &sig).map_err(|_| {
            anyhow::anyhow!("invalid signature on stage {} receipt", stage.stage_index)
        })?;

        expected_in = body.output_commitment_hex.to_ascii_lowercase();
        serving_peers.push(stage.peer_id.clone());
    }

    if !expected_in.eq_ignore_ascii_case(expected_final_output_hex) {
        bail!("final stage output commitment does not match delivered completion");
    }

    Ok(CompositeShardVerification {
        plan_id: plan.plan_id.clone(),
        job_id: expected_job_id.to_string(),
        stage_count: plan.stages.len(),
        trust_label: plan.trust_label.clone(),
        serving_peers,
        final_output_commitment_hex: expected_in,
    })
}

fn domain_digest<T: Serialize>(domain: &str, value: &T) -> Result<[u8; 32]> {
    let bytes = serde_json::to_vec(value)?;
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(&bytes);
    Ok(hasher.finalize().into())
}

fn parse_verifying_key_hex(raw: &str) -> Result<VerifyingKey> {
    let bytes = hex::decode(raw).context("invalid hex verifying key")?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("verifying key must be 32 bytes"))?;
    VerifyingKey::from_bytes(&arr).map_err(|_| anyhow::anyhow!("invalid Ed25519 verifying key"))
}

fn parse_signature_hex(raw: &str) -> Result<Signature> {
    let bytes = hex::decode(raw).context("invalid hex signature")?;
    let arr: [u8; 64] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("signature must be 64 bytes"))?;
    Ok(Signature::from_bytes(&arr))
}

// ---------------------------------------------------------------------------
// Bounded pure-Rust GGUF header metadata reader for accurate layer partitioning
// ---------------------------------------------------------------------------

const MAX_GGUF_METADATA_KV: u64 = 4_096;
const MAX_GGUF_TENSORS: u64 = 65_536;
const MAX_GGUF_LAYERS: u32 = 4_096;
const MAX_GGUF_KEY_BYTES: u64 = 512;
const MAX_GGUF_STRING_BYTES: u64 = 64 * 1024;
const MAX_GGUF_HEADER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GGUF_ARRAY_ITEMS: u64 = 1_048_576;
const MAX_GGUF_ALIGNMENT: u64 = 64 * 1024;
const GGUF_DEFAULT_ALIGNMENT: u64 = 32;

/// Summary of a local GGUF header, retained for existing pipeline callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GgufShardMetadata {
    pub architecture: String,
    pub block_count: u32,
    pub embedding_length: Option<u32>,
    pub file_size_bytes: u64,
}

/// Inspect the architecture metadata and validate the tensor table without
/// reading any tensor payloads.
pub fn inspect_gguf_shard_metadata(path: &Path) -> Result<GgufShardMetadata> {
    Ok(read_gguf_shards(path)?.metadata)
}

/// Derive the slice model for an already verified local GGUF file. The
/// caller supplies the CID of the verified file.
pub fn inspect_gguf_shard_spec(
    path: &Path,
    model_cid_hex: String,
    model_alias: String,
) -> Result<GgufModelShardSpec> {
    let inspected = read_gguf_shards(path)?;
    let per_layer_bytes = inspected
        .layer_weight_bytes
        .iter()
        .sum::<u64>()
        .div_ceil(u64::from(inspected.metadata.block_count));
    Ok(GgufModelShardSpec {
        model: ModelShardSpec {
            model_cid_hex,
            model_alias,
            total_layers: inspected.metadata.block_count,
            per_layer_bytes,
            embedding_bytes: inspected.embedding_bytes,
            lm_head_bytes: inspected.output_bytes,
        },
        kv_cache: inspected.kv_cache,
        layer_weight_bytes: inspected.layer_weight_bytes,
    })
}

pub(crate) fn inspect_gguf_embedding_only(path: &Path) -> Result<bool> {
    Ok(read_gguf_header(path)?.1.embedding_only)
}

struct GgufHeader {
    metadata: GgufShardMetadata,
    kv_cache: Option<KvCacheGeometry>,
    alignment: u64,
    embedding_only: bool,
}

struct InspectedGguf {
    metadata: GgufShardMetadata,
    kv_cache: Option<KvCacheGeometry>,
    layer_weight_bytes: Vec<u64>,
    embedding_bytes: u64,
    output_bytes: u64,
}

/// Read exactly what the header parser asks for, with no prefetch into tensor
/// data. Skips observe the same bounds as reads, including the real file size.
struct GgufHeaderReader {
    file: File,
    position: u64,
    limit: u64,
    remaining_array_items: u64,
}

impl Read for GgufHeaderReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let allowed = buf.len().min((self.limit - self.position) as usize);
        let read = self.file.read(&mut buf[..allowed])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl GgufHeaderReader {
    fn skip(&mut self, bytes: u64) -> Result<()> {
        let target = self
            .position
            .checked_add(bytes)
            .filter(|target| *target <= self.limit)
            .context("GGUF skip exceeds header or file bounds")?;
        self.file.seek(SeekFrom::Start(target))?;
        self.position = target;
        Ok(())
    }

    fn array_count(&mut self) -> Result<u64> {
        let count = read_u64_le(self)?;
        if count > MAX_GGUF_ARRAY_ITEMS {
            bail!("GGUF array count {count} exceeds safety cap");
        }
        self.remaining_array_items = self
            .remaining_array_items
            .checked_sub(count)
            .context("GGUF aggregate array item limit exceeded")?;
        Ok(count)
    }
}

fn read_gguf_shards(path: &Path) -> Result<InspectedGguf> {
    let (mut reader, header, tensor_count) = read_gguf_header(path)?;
    read_gguf_tensor_table(
        &mut reader,
        tensor_count,
        header.metadata,
        header.kv_cache,
        header.alignment,
    )
}

fn read_gguf_header(path: &Path) -> Result<(GgufHeaderReader, GgufHeader, u64)> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect GGUF file {}", path.display()))?;
    if !meta.is_file() {
        bail!("GGUF path must be a regular non-symlink file");
    }
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let opened = file.metadata()?;
    let file_size_bytes = opened.len();
    if !opened.is_file() || file_size_bytes != meta.len() {
        bail!("GGUF file changed while opening");
    }
    if file_size_bytes > crate::registry::MAX_MODEL_SIZE_BYTES {
        bail!("GGUF file exceeds maximum model size");
    }
    let mut reader = GgufHeaderReader {
        file,
        position: 0,
        limit: file_size_bytes.min(MAX_GGUF_HEADER_BYTES),
        remaining_array_items: 2 * MAX_GGUF_ARRAY_ITEMS,
    };

    let mut magic = [0; 4];
    reader
        .read_exact(&mut magic)
        .context("failed to read GGUF magic")?;
    if &magic != b"GGUF" {
        bail!("file is not a valid GGUF archive");
    }
    let version = read_u32_le(&mut reader)?;
    if version != 2 && version != 3 {
        bail!("unsupported GGUF version {version} (expected 2 or 3)");
    }
    let tensor_count = read_u64_le(&mut reader)?;
    let kv_count = read_u64_le(&mut reader)?;
    if tensor_count > MAX_GGUF_TENSORS || kv_count > MAX_GGUF_METADATA_KV {
        bail!("GGUF tensor or metadata count exceeds safety cap");
    }

    let header = read_gguf_architecture(&mut reader, kv_count, file_size_bytes)?;
    Ok((reader, header, tensor_count))
}

/// Minimum positive and maximum values for a scalar or per-layer array.
type DimensionRange = (u32, u32);

fn read_gguf_architecture(
    reader: &mut GgufHeaderReader,
    kv_count: u64,
    file_size_bytes: u64,
) -> Result<GgufHeader> {
    let mut architecture = None;
    let mut has_chat_template = false;
    let mut alignment = GGUF_DEFAULT_ALIGNMENT;
    let mut numbers = BTreeMap::new();
    let mut seen = HashSet::new();
    for _ in 0..kv_count {
        let key = read_gguf_string(reader, MAX_GGUF_KEY_BYTES)?;
        let value_type = read_u32_le(reader)?;
        if !seen.insert(key.clone()) {
            bail!("duplicate GGUF metadata key");
        }
        match key.as_str() {
            "general.architecture" if value_type == 8 => {
                architecture = Some(read_gguf_string(reader, 128)?);
            }
            "general.architecture" => bail!("GGUF architecture must be a string"),
            "split.count" => {
                if read_gguf_dimension(reader, value_type)? > 1 {
                    bail!("multi-file GGUF cannot be sized from one shard");
                }
            }
            "general.alignment" => {
                alignment = u64::from(read_gguf_dimension(reader, value_type)?);
                if !alignment.is_power_of_two() || alignment > MAX_GGUF_ALIGNMENT {
                    bail!("invalid GGUF tensor alignment");
                }
            }
            "tokenizer.chat_template" if value_type == 8 => {
                let length = read_u64_le(reader)?;
                if length > MAX_GGUF_STRING_BYTES {
                    bail!("GGUF chat template length {length} exceeds safety cap");
                }
                has_chat_template = length != 0;
                reader.skip(length)?;
            }
            _ if key.ends_with(".block_count")
                || key.ends_with(".embedding_length")
                || key.ends_with(".pooling_type") =>
            {
                let number = read_gguf_dimension(reader, value_type)?;
                numbers.insert(key, (number, number));
            }
            _ if [
                ".attention.head_count",
                ".attention.head_count_kv",
                ".attention.key_length",
                ".attention.value_length",
            ]
            .iter()
            .any(|suffix| key.ends_with(suffix)) =>
            {
                numbers.insert(key, read_gguf_dimension_range(reader, value_type)?);
            }
            _ => skip_gguf_value(reader, value_type, 0)?,
        }
    }
    let architecture = architecture
        .or_else(|| {
            let mut block_keys = numbers
                .keys()
                .filter_map(|key| key.strip_suffix(".block_count"));
            let first = block_keys.next()?;
            block_keys.next().is_none().then(|| first.to_string())
        })
        .context("GGUF header missing model architecture")?;
    let dimension = |suffix| numbers.get(&format!("{architecture}.{suffix}")).copied();
    let block_count = dimension("block_count")
        .map(|(_, count)| count)
        .context("GGUF architecture is missing block_count")?;
    if !(1..=MAX_GGUF_LAYERS).contains(&block_count) {
        bail!("GGUF layer count {block_count} exceeds supported range");
    }
    let embedding_length = dimension("embedding_length")
        .map(|(_, width)| width)
        .filter(|width| *width > 0);
    let embedding_only = architecture.contains("bert")
        || (!has_chat_template && dimension("pooling_type").is_some_and(|(_, kind)| kind != 0));
    let heads = dimension("attention.head_count");
    // Absent KV head metadata defaults to full multi-head attention.
    let kv_heads = dimension("attention.head_count_kv").or(heads);
    let inferred_dim = embedding_length
        .zip(heads)
        .and_then(|(width, (heads, _))| (heads > 0).then(|| width.div_ceil(heads)));
    let head_dim = dimension("attention.key_length")
        .map(|(_, width)| width)
        .filter(|width| *width > 0)
        .or(inferred_dim);
    let value_dim = dimension("attention.value_length")
        .map(|(_, width)| width)
        .filter(|width| *width > 0)
        .or(head_dim);
    let kv_cache = match (kv_heads, head_dim, value_dim) {
        (Some((_, n_kv_heads)), Some(head_dim), Some(value_head_dim)) if n_kv_heads > 0 => {
            Some(KvCacheGeometry {
                n_kv_heads,
                head_dim,
                value_head_dim,
            })
        }
        _ => None,
    };
    Ok(GgufHeader {
        metadata: GgufShardMetadata {
            architecture,
            block_count,
            embedding_length,
            file_size_bytes,
        },
        kv_cache,
        alignment,
        embedding_only,
    })
}

fn read_gguf_dimension(reader: &mut GgufHeaderReader, value_type: u32) -> Result<u32> {
    match value_type {
        2 => {
            let mut value = [0; 2];
            reader
                .read_exact(&mut value)
                .context("unexpected EOF reading u16")?;
            Ok(u32::from(u16::from_le_bytes(value)))
        }
        4 => read_u32_le(reader),
        5 => u32::try_from(read_i32_le(reader)?).context("negative GGUF dimension"),
        10 => u32::try_from(read_u64_le(reader)?).context("oversized GGUF dimension"),
        _ => bail!("unsupported GGUF dimension type {value_type}"),
    }
}

fn read_gguf_dimension_range(
    reader: &mut GgufHeaderReader,
    value_type: u32,
) -> Result<DimensionRange> {
    if value_type != 9 {
        let value = read_gguf_dimension(reader, value_type)?;
        return Ok((value, value));
    }
    let elem_type = read_u32_le(reader)?;
    let count = reader.array_count()?;
    if count == 0 || count > u64::from(MAX_GGUF_LAYERS) {
        bail!("invalid GGUF per-layer dimension array length");
    }
    let mut min = u32::MAX;
    let mut max = 0;
    for _ in 0..count {
        let value = read_gguf_dimension(reader, elem_type)?;
        if value != 0 {
            min = min.min(value);
        }
        max = max.max(value);
    }
    Ok((if max == 0 { 0 } else { min }, max))
}

fn read_gguf_tensor_table(
    reader: &mut GgufHeaderReader,
    tensor_count: u64,
    metadata: GgufShardMetadata,
    kv_cache: Option<KvCacheGeometry>,
    alignment: u64,
) -> Result<InspectedGguf> {
    let mut layer_weight_bytes = vec![0_u64; metadata.block_count as usize];
    let mut embedding_bytes = 0_u64;
    let mut output_bytes = 0_u64;
    let mut ranges = Vec::with_capacity(tensor_count as usize);
    let mut names = HashSet::new();
    let mut measured = 0_u64;
    for _ in 0..tensor_count {
        let name = read_gguf_string(reader, MAX_GGUF_KEY_BYTES)?;
        let dims = read_u32_le(reader)?;
        if name.is_empty() || !(1..=4).contains(&dims) {
            bail!("invalid GGUF tensor name or dimensions");
        }
        let width = read_u64_le(reader)?;
        let mut rows = 1_u64;
        for _ in 1..dims {
            let dimension = read_u64_le(reader)?;
            rows = rows
                .checked_mul(dimension)
                .context("GGUF tensor dimension overflow")?;
        }
        let (block, block_bytes) = ggml_tensor_block(read_u32_le(reader)?)?;
        if width == 0 || rows == 0 || width % block != 0 {
            bail!("invalid GGUF tensor block dimensions");
        }
        let bytes = (width / block)
            .checked_mul(block_bytes)
            .and_then(|size| size.checked_mul(rows))
            .context("GGUF tensor byte count overflow")?;
        let offset = read_u64_le(reader)?;
        if offset % alignment != 0 {
            bail!("unaligned GGUF tensor offset");
        }
        ranges.push((
            offset,
            offset
                .checked_add(bytes)
                .context("GGUF tensor offset overflow")?,
        ));

        let budget = if let Some(layer) = name.strip_prefix("blk.") {
            let (index, _) = layer
                .split_once('.')
                .context("invalid GGUF layer tensor name")?;
            let index = index.parse::<usize>().context("invalid GGUF layer index")?;
            layer_weight_bytes
                .get_mut(index)
                .context("GGUF tensor layer index out of bounds")?
        } else if name == "token_embd" || name.starts_with("token_embd.") {
            &mut embedding_bytes
        } else {
            // Output, output normalization and other shared tensors are fixed
            // coordinator weights.
            &mut output_bytes
        };
        *budget = budget
            .checked_add(bytes)
            .context("GGUF weight byte count overflow")?;
        measured = measured
            .checked_add(bytes)
            .context("GGUF weight byte count overflow")?;
        if !names.insert(name) {
            bail!("duplicate GGUF tensor name");
        }
    }
    if !ranges.is_empty() {
        let data_offset = reader.position.div_ceil(alignment) * alignment;
        if data_offset > reader.limit {
            bail!("GGUF aligned tensor data exceeds header or file bounds");
        }
        let payload_size = metadata.file_size_bytes - data_offset;
        ranges.sort_unstable();
        let mut previous_end = 0;
        for (start, end) in ranges {
            if start < previous_end || end > payload_size {
                bail!("GGUF tensor overlaps another tensor or extends past the file");
            }
            previous_end = end;
        }
    }

    let missing_layers = layer_weight_bytes
        .iter()
        .filter(|bytes| **bytes == 0)
        .count() as u64;
    if missing_layers > 0 {
        let fallback = (metadata.file_size_bytes - measured)
            .div_ceil(missing_layers)
            .max(
                metadata
                    .file_size_bytes
                    .div_ceil(u64::from(metadata.block_count)),
            )
            .max(1);
        for bytes in &mut layer_weight_bytes {
            if *bytes == 0 {
                *bytes = fallback;
            }
        }
    }

    Ok(InspectedGguf {
        metadata,
        kv_cache,
        layer_weight_bytes,
        embedding_bytes,
        output_bytes,
    })
}

/// GGML on-disk block geometry (elements, bytes), matching the pinned runtime.
fn ggml_tensor_block(dtype: u32) -> Result<(u64, u64)> {
    Ok(match dtype {
        0 | 26 => (1, 4),      // F32, I32
        1 | 25 | 30 => (1, 2), // F16, I16, BF16
        2 | 20 => (32, 18),    // Q4_0, IQ4_NL
        3 => (32, 20),         // Q4_1
        6 => (32, 22),         // Q5_0
        7 => (32, 24),         // Q5_1
        8 => (32, 34),         // Q8_0
        9 => (32, 36),         // Q8_1
        10 => (256, 84),       // Q2_K
        11 => (256, 110),      // Q3_K
        12 => (256, 144),      // Q4_K
        13 => (256, 176),      // Q5_K
        14 => (256, 210),      // Q6_K
        15 => (256, 292),      // Q8_K
        16 | 35 => (256, 66),  // IQ2_XXS, TQ2_0
        17 => (256, 74),       // IQ2_XS
        18 => (256, 98),       // IQ3_XXS
        19 => (256, 50),       // IQ1_S
        21 => (256, 110),      // IQ3_S
        22 => (256, 82),       // IQ2_S
        23 => (256, 136),      // IQ4_XS
        24 | 43 => (1, 1),     // I8, F8_E4M3
        27 | 28 => (1, 8),     // I64, F64
        29 => (256, 56),       // IQ1_M
        34 => (256, 54),       // TQ1_0
        39 => (32, 17),        // MXFP4
        40 => (64, 36),        // NVFP4
        41 => (128, 18),       // Q1_0
        42 => (64, 18),        // Q2_0
        _ => bail!("unsupported GGML tensor type {dtype}"),
    })
}

/// Weight-only estimate for the existing pipeline API. Use
/// `inspect_gguf_shard_spec` for measured weights and context sizing.
pub fn shard_spec_from_gguf(
    model_cid_hex: String,
    model_alias: String,
    meta: &GgufShardMetadata,
) -> ModelShardSpec {
    // Add 15% KV-cache + scratchpad headroom over raw weight file size.
    let working_bytes = meta
        .file_size_bytes
        .saturating_add(meta.file_size_bytes / 7);
    let embedding_bytes = (working_bytes / 16).max(64 * 1024 * 1024);
    let lm_head_bytes = (working_bytes / 16).max(64 * 1024 * 1024);
    let layers_budget = working_bytes
        .saturating_sub(embedding_bytes)
        .saturating_sub(lm_head_bytes)
        .max(u64::from(meta.block_count));
    let per_layer_bytes = layers_budget
        .div_ceil(u64::from(meta.block_count.max(1)))
        .max(1);

    ModelShardSpec {
        model_cid_hex,
        model_alias,
        total_layers: meta.block_count,
        per_layer_bytes,
        embedding_bytes,
        lm_head_bytes,
    }
}

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0_u8; 4];
    r.read_exact(&mut b).context("unexpected EOF reading u32")?;
    Ok(u32::from_le_bytes(b))
}

fn read_i32_le<R: Read>(r: &mut R) -> Result<i32> {
    let mut b = [0_u8; 4];
    r.read_exact(&mut b).context("unexpected EOF reading i32")?;
    Ok(i32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0_u8; 8];
    r.read_exact(&mut b).context("unexpected EOF reading u64")?;
    Ok(u64::from_le_bytes(b))
}

fn read_gguf_string<R: Read>(r: &mut R, max_len: u64) -> Result<String> {
    let len = read_u64_le(r)?;
    if len > max_len {
        bail!("GGUF string length {len} exceeds safety cap {max_len}");
    }
    let mut buf = vec![0_u8; len as usize];
    r.read_exact(&mut buf)
        .context("unexpected EOF reading GGUF string")?;
    String::from_utf8(buf).context("GGUF string is not valid UTF-8")
}

fn gguf_scalar_byte_size(value_type: u32) -> Option<u64> {
    match value_type {
        0 | 1 | 7 => Some(1), // UINT8, INT8, BOOL
        2 | 3 => Some(2),     // UINT16, INT16
        4..=6 => Some(4),     // UINT32, INT32, FLOAT32
        10..=12 => Some(8),   // UINT64, INT64, FLOAT64
        _ => None,
    }
}

fn skip_gguf_value(r: &mut GgufHeaderReader, value_type: u32, depth: u8) -> Result<()> {
    if depth > 4 {
        bail!("GGUF nested array depth exceeded safety limit");
    }
    if let Some(size) = gguf_scalar_byte_size(value_type) {
        return r.skip(size);
    }
    match value_type {
        8 => {
            let len = read_u64_le(r)?;
            if len > MAX_GGUF_STRING_BYTES {
                bail!("GGUF string skip length {len} exceeds safety cap");
            }
            r.skip(len)
        }
        9 => {
            let elem_type = read_u32_le(r)?;
            let count = r.array_count()?;
            if let Some(size) = gguf_scalar_byte_size(elem_type) {
                r.skip(count * size)
            } else if matches!(elem_type, 8 | 9) {
                for _ in 0..count {
                    skip_gguf_value(r, elem_type, depth + 1)?;
                }
                Ok(())
            } else {
                bail!("unsupported GGUF array element type {elem_type}");
            }
        }
        other => bail!("unsupported GGUF metadata value type {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn sample_70b_model() -> ModelShardSpec {
        // ~42 GiB 70B Q4_K_M model with 80 transformer layers (~500 MiB/layer +
        // 1 GiB embedding + 1 GiB LM head): cannot fit on a single 16 GiB or
        // 32 GiB node, fits cleanly across 5060 Ti (12 GiB free) + M1 Max
        // (24 GiB free) + M5 Max (64 GiB free).
        ModelShardSpec {
            model_cid_hex: "a".repeat(64),
            model_alias: "llama3.3:70b-q4_k_m".to_string(),
            total_layers: 80,
            per_layer_bytes: 500 * 1024 * 1024,
            embedding_bytes: GIB,
            lm_head_bytes: GIB,
        }
    }

    #[test]
    fn plans_heterogeneous_fleet_proportionally_and_verifies_composite_receipt_chain() {
        let coord = NodeIdentity::generate();
        let desktop_5060ti = NodeIdentity::generate();
        let mac_m1_max = NodeIdentity::generate();
        let mac_m5_max = NodeIdentity::generate();

        let peers = vec![
            PeerShardCapacity {
                peer_id: "peer-5060ti".to_string(),
                verifying_key_hex: hex::encode(desktop_5060ti.peer_id_bytes()),
                available_memory_bytes: 12 * GIB,
                backend: "cuda".to_string(),
            },
            PeerShardCapacity {
                peer_id: "peer-m1max".to_string(),
                verifying_key_hex: hex::encode(mac_m1_max.peer_id_bytes()),
                available_memory_bytes: 24 * GIB,
                backend: "metal".to_string(),
            },
            PeerShardCapacity {
                peer_id: "peer-m5max".to_string(),
                verifying_key_hex: hex::encode(mac_m5_max.peer_id_bytes()),
                available_memory_bytes: 64 * GIB,
                backend: "metal".to_string(),
            },
        ];

        let model = sample_70b_model();
        let signed_plan = plan_pipeline_shards(
            &coord,
            &model,
            &peers,
            ShardTrustTier::TrustedCircle,
            1_000,
            60_000,
        )
        .expect("plan should succeed across 100 GiB aggregate memory");

        assert_eq!(signed_plan.plan.stages.len(), 3);
        assert_eq!(signed_plan.plan.stages[0].start_layer, 0);
        assert_eq!(signed_plan.plan.stages[2].end_layer, 80);
        assert_eq!(signed_plan.plan.trust_label, "trusted-circle-sharded");

        // Build chained stage receipts from each assigned peer.
        let identities = [
            ("peer-m5max", &mac_m5_max),
            ("peer-m1max", &mac_m1_max),
            ("peer-5060ti", &desktop_5060ti),
        ];
        let prompt_hash = "1".repeat(64);
        let h1 = "2".repeat(64);
        let h2 = "3".repeat(64);
        let final_hash = "4".repeat(64);
        let boundaries = [(&prompt_hash, &h1), (&h1, &h2), (&h2, &final_hash)];

        let mut receipts = Vec::new();
        for (idx, stage) in signed_plan.plan.stages.iter().enumerate() {
            let id = identities
                .iter()
                .find(|(name, _)| *name == stage.peer_id)
                .unwrap()
                .1;
            let body = ShardStageReceiptBody {
                schema_version: SHARD_PLAN_SCHEMA_VERSION,
                plan_id: signed_plan.plan.plan_id.clone(),
                job_id: "job-70b-1".to_string(),
                model_cid_hex: model.model_cid_hex.clone(),
                stage_index: stage.stage_index,
                start_layer: stage.start_layer,
                end_layer: stage.end_layer,
                peer_id: stage.peer_id.clone(),
                worker_pubkey_hex: hex::encode(id.peer_id_bytes()),
                input_commitment_hex: boundaries[idx].0.clone(),
                output_commitment_hex: boundaries[idx].1.clone(),
                completed_at_ms: 2_000 + idx as u64,
            };
            receipts.push(sign_stage_receipt(id, body).unwrap());
        }

        let verified = verify_composite_shard_chain(
            &signed_plan,
            &receipts,
            "job-70b-1",
            &prompt_hash,
            &final_hash,
            5_000,
        )
        .expect("composite receipt chain must verify");
        assert_eq!(verified.stage_count, 3);
        assert_eq!(verified.trust_label, "trusted-circle-sharded");

        // Tampering with an intermediate activation handoff must fail closed.
        let mut broken = receipts.clone();
        broken[1].body.input_commitment_hex = "9".repeat(64);
        assert!(verify_composite_shard_chain(
            &signed_plan,
            &broken,
            "job-70b-1",
            &prompt_hash,
            &final_hash,
            5_000,
        )
        .is_err());

        // Untrusted sharding remains fail-closed pending ADR.
        assert!(plan_pipeline_shards(
            &coord,
            &model,
            &peers,
            ShardTrustTier::UntrustedSpotChecked,
            1_000,
            60_000,
        )
        .is_err());
    }

    fn write_gguf_string(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn inspects_valid_gguf_v3_header_and_rejects_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qwen-72b.gguf");

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GGUF");
        bytes.extend_from_slice(&3_u32.to_le_bytes()); // version 3
        bytes.extend_from_slice(&0_u64.to_le_bytes()); // no tensor table in this metadata fixture
        bytes.extend_from_slice(&4_u64.to_le_bytes()); // kv_count

        // 1. general.architecture = "qwen2" (type 8 = string)
        write_gguf_string(&mut bytes, "general.architecture");
        bytes.extend_from_slice(&8_u32.to_le_bytes());
        write_gguf_string(&mut bytes, "qwen2");

        // 2. general.tags = ["a", "b"] (type 9 = array of string=8) -> exercises skip_gguf_value
        write_gguf_string(&mut bytes, "general.tags");
        bytes.extend_from_slice(&9_u32.to_le_bytes());
        bytes.extend_from_slice(&8_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        write_gguf_string(&mut bytes, "instruct");
        write_gguf_string(&mut bytes, "chat");

        // 3. qwen2.block_count = 80 (type 4 = u32)
        write_gguf_string(&mut bytes, "qwen2.block_count");
        bytes.extend_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(&80_u32.to_le_bytes());

        // 4. qwen2.embedding_length = 8192 (type 4 = u32)
        write_gguf_string(&mut bytes, "qwen2.embedding_length");
        bytes.extend_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(&8192_u32.to_le_bytes());

        std::fs::write(&path, &bytes).unwrap();

        let meta = inspect_gguf_shard_metadata(&path).expect("valid GGUF header should parse");
        assert_eq!(meta.architecture, "qwen2");
        assert_eq!(meta.block_count, 80);
        assert_eq!(meta.embedding_length, Some(8192));
        assert_eq!(meta.file_size_bytes, bytes.len() as u64);

        let spec = shard_spec_from_gguf("b".repeat(64), "qwen2.5:72b".to_string(), &meta);
        assert_eq!(spec.total_layers, 80);
        assert!(spec.per_layer_bytes > 0);
        let measured =
            inspect_gguf_shard_spec(&path, "b".repeat(64), "qwen2.5:72b".into()).unwrap();
        assert_eq!(
            measured.model.per_layer_bytes,
            meta.file_size_bytes.div_ceil(80)
        );
        assert!(measured.layer_weight_bytes.iter().sum::<u64>() >= meta.file_size_bytes);
        assert_eq!(measured.kv_cache, None);

        // Non-GGUF file fails closed.
        let bad_path = dir.path().join("not-gguf.bin");
        std::fs::write(&bad_path, b"NOT_GGUF_DATA").unwrap();
        assert!(inspect_gguf_shard_metadata(&bad_path).is_err());

        // Excessive KV count fails closed before allocating.
        let evil_path = dir.path().join("evil.gguf");
        let mut evil = Vec::new();
        evil.extend_from_slice(b"GGUF");
        evil.extend_from_slice(&3_u32.to_le_bytes());
        evil.extend_from_slice(&0_u64.to_le_bytes());
        evil.extend_from_slice(&(MAX_GGUF_METADATA_KV + 1).to_le_bytes());
        std::fs::write(&evil_path, &evil).unwrap();
        assert!(inspect_gguf_shard_metadata(&evil_path).is_err());
    }

    const MIB: u64 = 1024 * 1024;

    fn slice_model(layers: u32, per_layer_bytes: u64) -> GgufModelShardSpec {
        GgufModelShardSpec {
            model: ModelShardSpec {
                total_layers: layers,
                per_layer_bytes,
                ..sample_70b_model()
            },
            kv_cache: Some(KvCacheGeometry {
                n_kv_heads: 8,
                head_dim: 128,
                value_head_dim: 128,
            }),
            layer_weight_bytes: Vec::new(),
        }
    }

    fn offer(peer_id: &str, slices: u32, layout: SliceLayout) -> HelperSliceOffer {
        HelperSliceOffer {
            peer_id: peer_id.to_string(),
            usable_bytes: u64::from(slices) * layout.slice_bytes,
            backend: "cuda".to_string(),
        }
    }

    fn local_bytes(slices: u32, layout: SliceLayout) -> u64 {
        layout.coordinator_overhead_bytes + u64::from(slices) * layout.slice_bytes
    }

    #[test]
    fn ninety_four_layers_have_exact_discrete_ranges_and_weights() {
        let model = slice_model(94, 300 * MIB);
        let layout = slice_layout(&model, 8_192, false, Some(10)).unwrap();
        let helpers: Vec<_> = (0..9)
            .map(|i| offer(&format!("helper-{i}"), 1, layout))
            .collect();
        let plan = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(1, layout),
            "metal",
            &helpers,
        )
        .unwrap();
        assert_eq!(plan.state, QuorumState::Ready);
        assert_eq!(
            plan.tensor_split_weights,
            [9, 9, 10, 9, 10, 9, 9, 10, 9, 10]
        );
        let ranges: Vec<_> = plan
            .assignments
            .iter()
            .map(|a| (a.layer_start, a.layer_end))
            .collect();
        assert_eq!(
            ranges,
            [
                (0, 9),
                (9, 18),
                (18, 28),
                (28, 37),
                (37, 47),
                (47, 56),
                (56, 65),
                (65, 75),
                (75, 84),
                (84, 94)
            ]
        );
        assert_eq!(plan.tensor_split_weights.iter().sum::<u32>(), 94);
        let argument = plan.tensor_split_arg().unwrap();
        let weights = argument
            .split(',')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(plan.tensor_split_weights, weights);
        assert_eq!(plan.assignments.last().unwrap().peer_id, None);
        assert_eq!(
            layout.slice_bytes,
            (model.model.per_layer_bytes + layout.kv_bytes_per_layer) * 11,
            "reserve ten layers plus a 10% margin, even when average layers per slice is 9.4"
        );
    }

    #[test]
    fn context_and_q8_change_memory_and_helper_capacity() {
        let model = slice_model(64, 400 * MIB);
        let small = slice_layout(&model, 8_192, false, Some(8)).unwrap();
        let fp16 = slice_layout(&model, 131_072, false, Some(8)).unwrap();
        let q8 = slice_layout(&model, 131_072, true, Some(8)).unwrap();
        assert_eq!(small.kv_bytes_per_layer, 32 * MIB);
        assert_eq!(fp16.kv_bytes_per_layer, 512 * MIB);
        assert_eq!(q8.kv_bytes_per_layer, 272 * MIB);
        assert!(small.slice_bytes < q8.slice_bytes && q8.slice_bytes < fp16.slice_bytes);
        let capacity = |layout: SliceLayout| 12 * GIB / layout.slice_bytes;
        assert!(capacity(q8) > capacity(fp16));
        let default_small = slice_layout(&model, 8_192, false, None).unwrap();
        let default_large = slice_layout(&model, 131_072, false, None).unwrap();
        assert_eq!(default_small.required_slices, 9);
        assert_eq!(default_large.required_slices, 19);
        assert!(slice_layout(&model, 8_192, false, Some(0)).is_err());
        assert!(slice_layout(&model, 8_192, false, Some(65)).is_err());
        let larger = slice_model(256, 2 * GIB);
        assert_eq!(
            slice_layout(&larger, 8_192, false, None)
                .unwrap()
                .required_slices,
            MAX_MODEL_SLICES
        );
        assert!(slice_layout(&larger, 8_192, false, Some(MAX_MODEL_SLICES + 1)).is_err());
    }

    #[test]
    fn twenty_four_slice_quorum_waits_then_packs_exact_layers() {
        let model = slice_model(96, 768 * MIB);
        let layout = slice_layout(&model, 8_192, false, Some(24)).unwrap();
        let mut helpers = vec![offer("second", 5, layout), offer("first", 7, layout)];
        let plan = |helpers: &[HelperSliceOffer]| {
            plan_slice_quorum(
                &model,
                8_192,
                false,
                Some(24),
                local_bytes(6, layout),
                "metal",
                helpers,
            )
            .unwrap()
        };
        let waiting = plan(&helpers);
        assert_eq!(waiting.online_slices, 18);
        assert_eq!(waiting.local_slices, 6);
        assert_eq!(waiting.state, QuorumState::Waiting { missing_slices: 6 });
        assert!(waiting.assignments.is_empty());
        assert!(waiting.tensor_split_weights.is_empty());
        assert_eq!(waiting.tensor_split_arg(), None);

        helpers.push(offer("third", 6, layout));
        let ready = plan(&helpers);
        assert_eq!(ready.online_slices, 24);
        assert_eq!(ready.state, QuorumState::Ready);
        assert_eq!(ready.tensor_split_weights, [28, 24, 20, 24]);
        assert_eq!(ready.tensor_split_arg().as_deref(), Some("28,24,20,24"));
        assert_eq!(ready.assignments.last().unwrap().peer_id, None);
        assert_ne!(waiting.plan_fingerprint, ready.plan_fingerprint);
    }

    #[test]
    fn local_first_packing_keeps_the_fewest_helpers_and_breaks_ties_by_id() {
        let model = slice_model(20, 200 * MIB);
        let layout = slice_layout(&model, 8_192, false, Some(10)).unwrap();
        let mut helpers = vec![
            offer("b", 6, layout),
            offer("a", 6, layout),
            offer("third", 2, layout),
            HelperSliceOffer {
                usable_bytes: layout.slice_bytes - 1,
                ..offer("tiny", 0, layout)
            },
        ];
        let plan = |helpers: &[HelperSliceOffer]| {
            plan_slice_quorum(
                &model,
                8_192,
                false,
                Some(10),
                local_bytes(6, layout),
                "metal",
                helpers,
            )
            .unwrap()
        };
        let ready = plan(&helpers);
        assert_eq!(ready.online_slices, 20);
        assert_eq!(ready.assignments.len(), 2);
        let helper = &ready.assignments[0];
        assert_eq!(helper.peer_id.as_deref(), Some("a"));
        assert_eq!(
            (helper.slices, helper.layer_count, helper.estimated_bytes),
            (4, 8, layout.slice_bytes * 4)
        );
        assert_eq!(ready.assignments[1].slices, 6);
        assert_eq!(ready.assignments[1].backend, "metal");
        assert_eq!(ready.assignments[1].estimated_bytes, local_bytes(6, layout));
        helpers.reverse();
        assert_eq!(ready, plan(&helpers));
    }

    #[test]
    fn fingerprint_is_sensitive_to_order_range_context_and_cache_format() {
        let model = slice_model(20, 200 * MIB);
        let plan = |ctx: u32, q8, a, b| {
            let layout = slice_layout(&model, ctx, q8, Some(10)).unwrap();
            plan_slice_quorum(
                &model,
                ctx,
                q8,
                Some(10),
                local_bytes(2, layout),
                "metal",
                &[offer("a", a, layout), offer("b", b, layout)],
            )
            .unwrap()
        };
        let baseline = plan(8_192, false, 5, 3);
        assert_eq!(baseline.tensor_split_weights, [10, 6, 4]);
        for changed in [
            plan(8_192, false, 3, 5), // Same ranges, changed device order.
            plan(8_192, false, 4, 4), // Same order, changed ranges.
            plan(16_384, false, 5, 3),
            plan(8_192, true, 5, 3),
        ] {
            assert_eq!(changed.state, QuorumState::Ready);
            assert_ne!(baseline.plan_fingerprint, changed.plan_fingerprint);
        }
    }

    #[test]
    fn large_layer_and_coordinator_failures_are_accounted_for() {
        let mut model = slice_model(4, 250 * MIB);
        model.layer_weight_bytes = vec![100 * MIB, 100 * MIB, 100 * MIB, 700 * MIB];
        let layout = slice_layout(&model, 0, false, Some(4)).unwrap();
        assert_eq!(layout.slice_bytes, 770 * MIB);
        let helpers = [offer("large-helper", 4, layout)];
        let blocked = plan_slice_quorum(
            &model,
            0,
            false,
            Some(4),
            local_bytes(0, layout),
            "metal",
            &helpers,
        )
        .unwrap();
        assert!(matches!(blocked.state, QuorumState::Blocked { .. }));
        assert_eq!(blocked.online_slices, 4);
        assert!(blocked.assignments.is_empty());
        let local_only = plan_slice_quorum(
            &model,
            0,
            false,
            Some(4),
            local_bytes(4, layout),
            "metal",
            &helpers,
        )
        .unwrap();
        assert_eq!(local_only.tensor_split_arg().as_deref(), Some("4"));
        assert_eq!(local_only.assignments.len(), 1);
        assert!(plan_slice_quorum(
            &model,
            0,
            false,
            Some(4),
            local_bytes(1, layout),
            "metal",
            &[helpers[0].clone(), helpers[0].clone()]
        )
        .is_err());
        assert!(slice_layout(&model.model, 8_192, false, None).is_err());
        model.kv_cache.as_mut().unwrap().n_kv_heads = u32::MAX;
        model.kv_cache.as_mut().unwrap().head_dim = u32::MAX;
        assert!(slice_layout(&model, u32::MAX, false, None).is_err());
    }

    #[test]
    fn ready_slice_quorum_converts_to_a_verifiable_signed_partition() {
        let model = slice_model(12, 200 * MIB);
        let layout = slice_layout(&model, 8_192, false, Some(4)).unwrap();
        let helper = offer("helper", 2, layout);
        let plan = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(4),
            local_bytes(2, layout),
            "metal",
            std::slice::from_ref(&helper),
        )
        .unwrap();
        let coordinator = NodeIdentity::generate();
        let capacity = PeerShardCapacity {
            peer_id: helper.peer_id,
            verifying_key_hex: hex::encode(NodeIdentity::generate().peer_id_bytes()),
            available_memory_bytes: helper.usable_bytes,
            backend: helper.backend,
        };
        assert!(plan
            .to_shard_partition_plan("model", "local", &coordinator, &[], 1_000, 10_000)
            .is_err());
        let partition = plan
            .to_shard_partition_plan("model", "local", &coordinator, &[capacity], 1_000, 10_000)
            .unwrap();
        assert_eq!(partition.total_layers, 12);
        assert_eq!(partition.stages[0].peer_id, "helper");
        assert!(!partition.stages[0].includes_embedding);
        assert_eq!(partition.stages[1].peer_id, "local");
        assert!(partition.stages[1].includes_embedding && partition.stages[1].includes_lm_head);
        let signed = sign_shard_plan(&coordinator, partition).unwrap();
        verify_shard_plan(&signed, 2_000).unwrap();
    }

    fn write_gguf_u32(buf: &mut Vec<u8>, name: &str, value: u32) {
        write_gguf_string(buf, name);
        buf.extend_from_slice(&4_u32.to_le_bytes());
        buf.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn categorizes_embedding_headers_without_reading_tensor_data() {
        for (architecture, pooling, chat_template, expected) in [
            ("bert", 0, false, true),
            ("qwen2", 1, false, true),
            ("qwen2", 1, true, false),
            ("qwen2", 0, false, false),
        ] {
            let mut header = b"GGUF".to_vec();
            header.extend_from_slice(&3_u32.to_le_bytes());
            header.extend_from_slice(&0_u64.to_le_bytes());
            header.extend_from_slice(&(3 + u64::from(chat_template)).to_le_bytes());
            write_gguf_string(&mut header, "general.architecture");
            header.extend_from_slice(&8_u32.to_le_bytes());
            write_gguf_string(&mut header, architecture);
            write_gguf_u32(&mut header, &format!("{architecture}.block_count"), 4);
            write_gguf_u32(
                &mut header,
                &format!("{architecture}.pooling_type"),
                pooling,
            );
            if chat_template {
                write_gguf_string(&mut header, "tokenizer.chat_template");
                header.extend_from_slice(&8_u32.to_le_bytes());
                write_gguf_string(&mut header, "{{ messages }}");
            }
            let temp = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(temp.path(), header).unwrap();
            assert_eq!(inspect_gguf_embedding_only(temp.path()).unwrap(), expected);
        }
    }

    fn write_tensor_info(buf: &mut Vec<u8>, name: &str, dims: &[u64], dtype: u32, offset: u64) {
        write_gguf_string(buf, name);
        buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
        for dim in dims {
            buf.extend_from_slice(&dim.to_le_bytes());
        }
        buf.extend_from_slice(&dtype.to_le_bytes());
        buf.extend_from_slice(&offset.to_le_bytes());
    }

    fn gguf_tensor_fixture(last_tensor_offset: u64) -> Vec<u8> {
        let mut file = b"GGUF".to_vec();
        file.extend_from_slice(&3_u32.to_le_bytes());
        file.extend_from_slice(&5_u64.to_le_bytes());
        file.extend_from_slice(&7_u64.to_le_bytes());
        write_gguf_string(&mut file, "general.architecture");
        file.extend_from_slice(&8_u32.to_le_bytes());
        write_gguf_string(&mut file, "qwen2");
        write_gguf_u32(&mut file, "qwen2.block_count", 2);
        write_gguf_u32(&mut file, "qwen2.embedding_length", 32);
        write_gguf_u32(&mut file, "qwen2.attention.head_count", 4);
        write_gguf_string(&mut file, "qwen2.attention.head_count_kv");
        file.extend_from_slice(&9_u32.to_le_bytes());
        file.extend_from_slice(&4_u32.to_le_bytes());
        file.extend_from_slice(&2_u64.to_le_bytes());
        file.extend_from_slice(&1_u32.to_le_bytes());
        file.extend_from_slice(&2_u32.to_le_bytes());
        write_gguf_u32(&mut file, "qwen2.attention.value_length", 16);
        // Exercise skipping metadata after the keys previously used for early exit.
        write_gguf_string(&mut file, "tokenizer.ggml.tokens");
        file.extend_from_slice(&9_u32.to_le_bytes());
        file.extend_from_slice(&8_u32.to_le_bytes());
        file.extend_from_slice(&1_u64.to_le_bytes());
        write_gguf_string(&mut file, "hello");

        write_tensor_info(&mut file, "token_embd.weight", &[32, 4], 1, 0);
        write_tensor_info(&mut file, "output.weight", &[32, 3], 1, 256);
        write_tensor_info(&mut file, "output_norm.weight", &[32], 0, 448);
        write_tensor_info(&mut file, "blk.0.attn_q.weight", &[32, 2], 2, 576);
        write_tensor_info(
            &mut file,
            "blk.1.ffn.weight",
            &[32, 4],
            1,
            last_tensor_offset,
        );
        file.resize(file.len().div_ceil(32) * 32 + 896, 0);
        file
    }

    #[test]
    fn gguf_tensor_table_reports_quantized_weights_and_kv_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights.gguf");
        let bytes = gguf_tensor_fixture(640);
        std::fs::write(&path, &bytes).unwrap();
        let inspect = || inspect_gguf_shard_spec(&path, "c".repeat(64), "qwen".to_string());
        let spec = inspect().unwrap();
        assert_eq!(spec.model.total_layers, 2);
        assert_eq!(spec.model.embedding_bytes, 256);
        assert_eq!(spec.model.lm_head_bytes, 320);
        assert_eq!(spec.layer_weight_bytes, [36, 256]);
        assert_eq!(spec.model.per_layer_bytes, 146);
        assert_eq!(
            spec.kv_cache,
            Some(KvCacheGeometry {
                n_kv_heads: 2,
                head_dim: 8,
                value_head_dim: 16
            })
        );
        assert_eq!(slice_bytes_for_context(&spec, 10, false).unwrap(), 960);
        assert_eq!(slice_bytes_for_context(&spec, 10, true).unwrap(), 680);

        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(inspect().is_err(), "truncated tensor payload");
        std::fs::write(&path, gguf_tensor_fixture(576)).unwrap();
        assert!(inspect().is_err(), "overlapping tensors");
        let mut invalid = bytes;
        invalid[8..16].copy_from_slice(&(MAX_GGUF_TENSORS + 1).to_le_bytes());
        std::fs::write(&path, invalid).unwrap();
        assert!(inspect().is_err(), "oversized tensor table");
    }
}
