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
use std::io::{BufReader, Read, Seek, SeekFrom};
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

#[allow(clippy::too_many_arguments)]
pub fn plan_slice_quorum(
    spec: &impl SliceModelSpec,
    ctx_size: u32,
    kv_cache_q8: bool,
    override_slices: Option<u32>,
    local_usable_bytes: u64,
    local_backend: &str,
    helpers: &[HelperSliceOffer],
    spread_mode: crate::node_config::ClusterSpreadMode,
) -> Result<SliceQuorumPlan> {
    plan_slice_quorum_with_options(
        spec,
        ctx_size,
        kv_cache_q8,
        override_slices,
        local_usable_bytes,
        local_backend,
        helpers,
        spread_mode,
        false,
        &[],
    )
}

/// Position of `device` (a PeerId or [`THIS_DEVICE`]) in the operator's GPU
/// order. Helpers that are not listed come last; this device comes first.
///
/// [`THIS_DEVICE`]: crate::node_config::THIS_DEVICE
pub(crate) fn gpu_order_rank(gpu_order: &[String], device: &str) -> usize {
    match gpu_order.iter().position(|listed| listed == device) {
        Some(position) => position + 1,
        None if device == crate::node_config::THIS_DEVICE => 0,
        None => usize::MAX,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn plan_slice_quorum_with_options(
    spec: &impl SliceModelSpec,
    ctx_size: u32,
    kv_cache_q8: bool,
    override_slices: Option<u32>,
    local_usable_bytes: u64,
    local_backend: &str,
    helpers: &[HelperSliceOffer],
    spread_mode: crate::node_config::ClusterSpreadMode,
    exclude_local: bool,
    gpu_order: &[String],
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
    let local_effective_bytes = if exclude_local {
        0
    } else {
        local_usable_bytes.saturating_sub(layout.coordinator_overhead_bytes)
    };
    let local_slices = if exclude_local {
        0
    } else {
        capacity(local_effective_bytes)
    };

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

    let state = if exclude_local {
        if local_usable_bytes < layout.coordinator_overhead_bytes {
            QuorumState::Blocked {
                reason: "coordinator cannot fit fixed output overhead".into(),
            }
        } else if online_slices < n {
            QuorumState::Waiting {
                missing_slices: n - online_slices,
            }
        } else {
            QuorumState::Ready
        }
    } else if local_slices == 0 {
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
        // The operator's order first, then the most room.
        let rank = |helper: &HelperSliceOffer| gpu_order_rank(gpu_order, &helper.peer_id);
        eligible.sort_unstable_by(|(a, first), (b, second)| {
            rank(first)
                .cmp(&rank(second))
                .then_with(|| b.cmp(a))
                .then_with(|| first.peer_id.cmp(&second.peer_id))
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
        if exclude_local {
            if spread_mode == crate::node_config::ClusterSpreadMode::Spread
                && eligible.len() > 1
                && n > 1
            {
                let participating_helpers = eligible.len().min(n as usize);
                let count = participating_helpers;
                let mut caps: Vec<u32> = Vec::with_capacity(count);
                let mut weights: Vec<u64> = Vec::with_capacity(count);
                for (avail, helper) in &eligible[..participating_helpers] {
                    caps.push(*avail);
                    weights.push(helper.usable_bytes.max(1));
                }
                let mut assigned = vec![1_u32; count];
                let mut remaining = n - (count as u32);
                while remaining > 0 {
                    let mut active: Vec<usize> =
                        (0..count).filter(|&i| assigned[i] < caps[i]).collect();
                    if active.is_empty() {
                        break;
                    }
                    let (active_budget, weight_sum) = loop {
                        let weight_sum: u128 = active.iter().map(|&i| u128::from(weights[i])).sum();
                        let active_assigned: u32 = active.iter().map(|&i| assigned[i]).sum();
                        let active_budget = active_assigned + remaining;
                        let before = active.len();
                        active.retain(|&i| {
                            u128::from(assigned[i]) * weight_sum
                                < u128::from(active_budget) * u128::from(weights[i])
                        });
                        if active.len() == before || active.is_empty() {
                            break (active_budget, weight_sum);
                        }
                    };
                    if active.is_empty() || weight_sum == 0 {
                        break;
                    }
                    let mut granted_any = false;
                    for &i in &active {
                        let ideal_floor = ((u128::from(active_budget) * u128::from(weights[i]))
                            / weight_sum) as u32;
                        if ideal_floor > assigned[i] {
                            let headroom = caps[i] - assigned[i];
                            let add = (ideal_floor - assigned[i]).min(headroom).min(remaining);
                            if add > 0 {
                                assigned[i] += add;
                                remaining -= add;
                                granted_any = true;
                            }
                        }
                    }
                    if remaining == 0 {
                        break;
                    }
                    if !granted_any {
                        active.sort_unstable_by(|&a, &b| {
                            let rem_a =
                                (u128::from(active_budget) * u128::from(weights[a])) % weight_sum;
                            let rem_b =
                                (u128::from(active_budget) * u128::from(weights[b])) % weight_sum;
                            rem_b
                                .cmp(&rem_a)
                                .then_with(|| weights[b].cmp(&weights[a]))
                                .then_with(|| a.cmp(&b))
                        });
                        for i in active {
                            if remaining == 0 {
                                break;
                            }
                            if assigned[i] < caps[i] {
                                assigned[i] += 1;
                                remaining -= 1;
                            }
                        }
                    }
                }
                for (idx, (_, helper)) in eligible[..participating_helpers].iter().enumerate() {
                    assign(
                        Some(helper.peer_id.clone()),
                        assigned[idx],
                        &helper.backend,
                        0,
                    )?;
                }
            } else {
                let mut remaining = n;
                for (available, helper) in eligible {
                    if remaining == 0 {
                        break;
                    }
                    let slices = remaining.min(available);
                    assign(Some(helper.peer_id.clone()), slices, &helper.backend, 0)?;
                    remaining -= slices;
                }
            }
            plan.local_slices = 0;
            assign(None, 0, local_backend, layout.coordinator_overhead_bytes)?;
        } else if spread_mode == crate::node_config::ClusterSpreadMode::Spread
            && !eligible.is_empty()
            && n > 1
        {
            let participating_helpers = eligible.len().min((n - 1) as usize);
            let count = participating_helpers + 1;
            let mut caps: Vec<u32> = Vec::with_capacity(count);
            let mut weights: Vec<u64> = Vec::with_capacity(count);
            for (avail, helper) in &eligible[..participating_helpers] {
                caps.push(*avail);
                weights.push(helper.usable_bytes.max(1));
            }
            caps.push(local_slices);
            weights.push(local_effective_bytes.max(1));

            // Guarantee Local gets at least 1 slice (for the output head) and
            // every participating online helper gets at least 1 slice.
            let mut assigned = vec![1_u32; count];
            let mut remaining = n - (count as u32);
            while remaining > 0 {
                let mut active: Vec<usize> =
                    (0..count).filter(|&i| assigned[i] < caps[i]).collect();
                if active.is_empty() {
                    break;
                }
                let (active_budget, weight_sum) = loop {
                    let weight_sum: u128 = active.iter().map(|&i| u128::from(weights[i])).sum();
                    let active_assigned: u32 = active.iter().map(|&i| assigned[i]).sum();
                    let active_budget = active_assigned + remaining;
                    let before = active.len();
                    active.retain(|&i| {
                        u128::from(assigned[i]) * weight_sum
                            < u128::from(active_budget) * u128::from(weights[i])
                    });
                    if active.len() == before || active.is_empty() {
                        break (active_budget, weight_sum);
                    }
                };
                if active.is_empty() || weight_sum == 0 {
                    break;
                }
                let mut granted_any = false;
                for &i in &active {
                    let ideal_floor =
                        ((u128::from(active_budget) * u128::from(weights[i])) / weight_sum) as u32;
                    if ideal_floor > assigned[i] {
                        let headroom = caps[i] - assigned[i];
                        let add = (ideal_floor - assigned[i]).min(headroom).min(remaining);
                        if add > 0 {
                            assigned[i] += add;
                            remaining -= add;
                            granted_any = true;
                        }
                    }
                }
                if remaining == 0 {
                    break;
                }
                if !granted_any {
                    active.sort_unstable_by(|&a, &b| {
                        let rem_a =
                            (u128::from(active_budget) * u128::from(weights[a])) % weight_sum;
                        let rem_b =
                            (u128::from(active_budget) * u128::from(weights[b])) % weight_sum;
                        rem_b
                            .cmp(&rem_a)
                            .then_with(|| weights[b].cmp(&weights[a]))
                            .then_with(|| a.cmp(&b))
                    });
                    for i in active {
                        if remaining == 0 {
                            break;
                        }
                        if assigned[i] < caps[i] {
                            assigned[i] += 1;
                            remaining -= 1;
                        }
                    }
                }
            }

            for (idx, (_, helper)) in eligible[..participating_helpers].iter().enumerate() {
                assign(
                    Some(helper.peer_id.clone()),
                    assigned[idx],
                    &helper.backend,
                    0,
                )?;
            }
            let assigned_local = assigned[participating_helpers];
            plan.local_slices = assigned_local;
            assign(
                None,
                assigned_local,
                local_backend,
                layout.coordinator_overhead_bytes,
            )?;
        } else {
            // Helpers ordered ahead of this device fill up first, but never
            // take its last slice: the output head needs one here.
            let local_rank = gpu_order_rank(gpu_order, crate::node_config::THIS_DEVICE);
            let ahead: u32 = eligible
                .iter()
                .filter(|(_, helper)| rank(helper) < local_rank)
                .fold(0, |sum, (slices, _)| sum.saturating_add(*slices));
            let local_slices = local_slices.min(n - ahead.min(n - 1));
            let mut remaining = n - local_slices;
            for (available, helper) in eligible {
                if remaining == 0 {
                    break;
                }
                let slices = remaining.min(available);
                assign(Some(helper.peer_id.clone()), slices, &helper.backend, 0)?;
                remaining -= slices;
            }
            plan.local_slices = local_slices;
            assign(
                None,
                local_slices,
                local_backend,
                layout.coordinator_overhead_bytes,
            )?;
        }
        let weights_valid = if exclude_local {
            plan.tensor_split_weights.len() >= 2
                && plan.tensor_split_weights[..plan.tensor_split_weights.len() - 1]
                    .iter()
                    .all(|&w| w > 0)
                && *plan.tensor_split_weights.last().unwrap_or(&1) == 0
        } else {
            !plan.tensor_split_weights.contains(&0)
        };
        if next_slice != n
            || !weights_valid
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
/// ggml's `GGML_MAX_NAME`: tensor names must be shorter.
const GGML_MAX_NAME_BYTES: usize = 64;
const LLAMA_CPP_INCOMPATIBLE_PREFIX: &str = "llama.cpp incompatible GGUF:";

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

/// A draft head carries its own late layers but not the model's first one.
/// Reading the layers, not the name, also catches a renamed head and keeps
/// full models that include theirs.
fn is_draft_head(gguf: &InspectedGguf) -> bool {
    let first = gguf.tensors.iter().filter_map(|t| t.layer).min();
    first.is_some_and(|layer| layer > 0)
}

/// Whether a GGUF file holds only a draft head for another model. `name`, its
/// file name without the extension, decides only when it cannot be read.
pub fn is_draft_head_file(path: &Path, name: &str) -> bool {
    read_gguf_shards(path).map_or_else(
        |_| crate::runtime_manager::is_mtp_draft_filename(name),
        |gguf| is_draft_head(&gguf),
    )
}

/// Return a diagnostic reason when a GGUF header uses a metadata layout that
/// `llama.cpp` cannot load (such as Ollama's native `qwen3vl` blobs missing
/// `qwen3vl.rope.dimension_sections`), or when it holds only a draft head for
/// another model. Non-GGUF or unreadable files return `None` so callers that
/// only guard against known incompatible GGUFs do not reject unrelated
/// fixtures.
pub fn gguf_llama_cpp_incompatibility(path: &Path) -> Option<String> {
    match read_gguf_shards(path) {
        Ok(inspected) => is_draft_head(&inspected).then(|| {
            format!(
                "{LLAMA_CPP_INCOMPATIBLE_PREFIX} it holds only a draft head for another model, not a model that runs on its own"
            )
        }),
        Err(error) => {
            let msg = error.to_string();
            msg.contains(LLAMA_CPP_INCOMPATIBLE_PREFIX).then_some(msg)
        }
    }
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
    let (file, file_size_bytes) = open_gguf_file(path)?;
    let (header, _) = read_gguf_metadata(&mut GgufHeaderReader::new(file, file_size_bytes, false))?;
    Ok(header.embedding_only)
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
    alignment: u64,
    /// Absolute file offset of the aligned tensor data section.
    data_offset: u64,
    /// Every tensor in tensor-table order.
    tensors: Vec<GgufTensorExtent>,
}

/// One tensor's exact payload extent, as validated by the tensor table.
struct GgufTensorExtent {
    name: String,
    /// `Some(n)` for a `blk.<n>.` tensor, `None` for a shared tensor.
    layer: Option<u32>,
    /// Offset relative to the tensor data section.
    offset: u64,
    bytes: u64,
}

/// Read exactly what the header parser asks for, with no prefetch into tensor
/// data. Skips observe the same bounds as reads, including the real file size.
struct GgufHeaderReader<R> {
    file: R,
    file_size_bytes: u64,
    position: u64,
    limit: u64,
    remaining_array_items: u64,
    /// When sealing: the SHA-256 of every byte consumed so far. Skips then
    /// read instead of seeking, so the parsed header is exactly the hashed
    /// file prefix and nothing is read twice.
    digest: Option<Sha256>,
}

impl<R: Read> Read for GgufHeaderReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let allowed = buf.len().min((self.limit - self.position) as usize);
        let read = self.file.read(&mut buf[..allowed])?;
        self.position += read as u64;
        if let Some(digest) = &mut self.digest {
            digest.update(&buf[..read]);
        }
        Ok(read)
    }
}

impl<R: Read + Seek> GgufHeaderReader<R> {
    fn new(file: R, file_size_bytes: u64, hashed: bool) -> Self {
        Self {
            file,
            file_size_bytes,
            position: 0,
            limit: file_size_bytes.min(MAX_GGUF_HEADER_BYTES),
            remaining_array_items: 2 * MAX_GGUF_ARRAY_ITEMS,
            digest: hashed.then(Sha256::new),
        }
    }

    fn skip(&mut self, bytes: u64) -> Result<()> {
        let target = self
            .position
            .checked_add(bytes)
            .filter(|target| *target <= self.limit)
            .context("GGUF skip exceeds header or file bounds")?;
        // Small skips (e.g. hundreds of thousands of short tokenizer strings)
        // stay inside `BufReader`'s RAM buffer via `read_exact` instead of
        // issuing `lseek` + buffer-discard `read` syscalls per token.
        const DIRECT_SEEK_THRESHOLD_BYTES: u64 = 16 * 1024;
        if self.digest.is_none() && bytes > DIRECT_SEEK_THRESHOLD_BYTES {
            self.file.seek(SeekFrom::Start(target))?;
            self.position = target;
            return Ok(());
        }
        let mut scratch = [0_u8; 8 * 1024];
        while self.position < target {
            let chunk = (target - self.position).min(scratch.len() as u64) as usize;
            self.read_exact(&mut scratch[..chunk])
                .context("unexpected EOF skipping GGUF metadata")?;
        }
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
    let (file, file_size_bytes) = open_gguf_file(path)?;
    read_gguf_header(&mut GgufHeaderReader::new(file, file_size_bytes, false))
}

/// Open a regular, non-symlink GGUF file within the model size cap, wrapped in
/// a 256 KiB `BufReader` so metadata arrays (256K+ tokenizer tokens/merges)
/// parse in milliseconds instead of issuing per-token `read`/`lseek` syscalls.
fn open_gguf_file(path: &Path) -> Result<(BufReader<File>, u64)> {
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
    Ok((BufReader::with_capacity(256 * 1024, file), file_size_bytes))
}

/// Parse only the GGUF header and KV metadata, leaving the reader at the start
/// of the tensor table.
fn read_gguf_metadata<R: Read + Seek>(
    reader: &mut GgufHeaderReader<R>,
) -> Result<(GgufHeader, u64)> {
    let mut magic = [0; 4];
    reader
        .read_exact(&mut magic)
        .context("failed to read GGUF magic")?;
    if &magic != b"GGUF" {
        bail!("file is not a valid GGUF archive");
    }
    let version = read_u32_le(reader)?;
    if version != 2 && version != 3 {
        bail!("unsupported GGUF version {version} (expected 2 or 3)");
    }
    let tensor_count = read_u64_le(reader)?;
    let kv_count = read_u64_le(reader)?;
    if tensor_count > MAX_GGUF_TENSORS || kv_count > MAX_GGUF_METADATA_KV {
        bail!("GGUF tensor or metadata count exceeds safety cap");
    }

    let file_size_bytes = reader.file_size_bytes;
    let header = read_gguf_architecture(reader, kv_count, file_size_bytes)?;
    Ok((header, tensor_count))
}

/// Parse the header and tensor table, leaving the reader just past the
/// tensor table.
fn read_gguf_header<R: Read + Seek>(reader: &mut GgufHeaderReader<R>) -> Result<InspectedGguf> {
    let (header, tensor_count) = read_gguf_metadata(reader)?;
    read_gguf_tensor_table(
        reader,
        tensor_count,
        header.metadata,
        header.kv_cache,
        header.alignment,
    )
}

/// Minimum positive and maximum values for a scalar or per-layer array.
type DimensionRange = (u32, u32);

fn read_gguf_architecture(
    reader: &mut GgufHeaderReader<impl Read + Seek>,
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
            // As in ggml's `gguf_init_from_reader`: a u32 power of two.
            "general.alignment" if value_type == 4 => {
                alignment = u64::from(read_u32_le(reader)?);
                if !alignment.is_power_of_two() || alignment > MAX_GGUF_ALIGNMENT {
                    bail!("invalid GGUF tensor alignment");
                }
            }
            "general.alignment" => bail!("GGUF general.alignment must be a u32"),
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
    // Ollama's native Go/GGML engine builds qwen3vl/qwen3vlmoe blobs without
    // `<arch>.rope.dimension_sections`, which llama.cpp requires at model load.
    if matches!(architecture.as_str(), "qwen3vl" | "qwen3vlmoe")
        && !seen.contains(&format!("{architecture}.rope.dimension_sections"))
    {
        bail!(
            "{LLAMA_CPP_INCOMPATIBLE_PREFIX} architecture '{architecture}' is missing '{architecture}.rope.dimension_sections'"
        );
    }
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

fn read_gguf_dimension(
    reader: &mut GgufHeaderReader<impl Read + Seek>,
    value_type: u32,
) -> Result<u32> {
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
    reader: &mut GgufHeaderReader<impl Read + Seek>,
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
    reader: &mut GgufHeaderReader<impl Read + Seek>,
    tensor_count: u64,
    metadata: GgufShardMetadata,
    kv_cache: Option<KvCacheGeometry>,
    alignment: u64,
) -> Result<InspectedGguf> {
    let mut layer_weight_bytes = vec![0_u64; metadata.block_count as usize];
    let mut embedding_bytes = 0_u64;
    let mut output_bytes = 0_u64;
    let mut tensors = Vec::with_capacity(tensor_count as usize);
    let mut names = HashSet::new();
    let mut measured = 0_u64;
    // As in ggml's `gguf_init_from_reader`, every tensor starts exactly where
    // the previous one's padded payload ends, in tensor-table order.
    let mut expected_offset = 0_u64;
    for index in 0..tensor_count {
        let name = read_gguf_string(reader, MAX_GGUF_KEY_BYTES)?;
        let dims = read_u32_le(reader)?;
        if name.is_empty() || name.len() >= GGML_MAX_NAME_BYTES || !(1..=4).contains(&dims) {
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
        if offset != expected_offset {
            bail!("GGUF tensor {index} has offset {offset}, expected {expected_offset}");
        }
        expected_offset = bytes
            .div_ceil(alignment)
            .checked_mul(alignment)
            .and_then(|padded| offset.checked_add(padded))
            .context("GGUF tensor offset overflow")?;

        let mut layer = None;
        // Qwen4 (`qwen4exp`) per-layer n-gram embedding tables are tens of GiB
        // on disk and streamed lazily via mmap (`--lazy-mode auto`) rather than
        // pinned into GPU VRAM. Validate their full byte extent in `tensors`
        // and `measured`, but bound their VRAM working-set contribution so the
        // cluster planner doesn't falsely reject Qwen4 on coordinator memory.
        let is_lazy_ple =
            name == "per_layer_token_embd" || name.starts_with("per_layer_token_embd.");
        let (budget, accounted_bytes) = if let Some(rest) = name.strip_prefix("blk.") {
            let (index, _) = rest
                .split_once('.')
                .context("invalid GGUF layer tensor name")?;
            let index = index.parse::<u32>().context("invalid GGUF layer index")?;
            layer = Some(index);
            (
                layer_weight_bytes
                    .get_mut(index as usize)
                    .context("GGUF tensor layer index out of bounds")?,
                bytes,
            )
        } else if is_lazy_ple {
            (&mut embedding_bytes, bytes.min(128 * 1024 * 1024))
        } else if name == "token_embd" || name.starts_with("token_embd.") {
            (&mut embedding_bytes, bytes)
        } else {
            // Output, output normalization and other shared tensors are fixed
            // coordinator weights.
            (&mut output_bytes, bytes)
        };
        *budget = budget
            .checked_add(accounted_bytes)
            .context("GGUF weight byte count overflow")?;
        measured = measured
            .checked_add(bytes)
            .context("GGUF weight byte count overflow")?;
        if !names.insert(name.clone()) {
            bail!("duplicate GGUF tensor name");
        }
        tensors.push(GgufTensorExtent {
            name,
            layer,
            offset,
            bytes,
        });
    }
    let data_offset = reader
        .position
        .div_ceil(alignment)
        .checked_mul(alignment)
        .context("GGUF tensor data offset overflow")?;
    if let Some(last) = tensors.last() {
        if data_offset > reader.limit {
            bail!("GGUF aligned tensor data exceeds header or file bounds");
        }
        // Offsets are contiguous, so the last tensor ends after every other.
        if last.offset + last.bytes > metadata.file_size_bytes - data_offset {
            bail!("GGUF tensor extends past the file");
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
        alignment,
        data_offset,
        tensors,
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

fn skip_gguf_value(
    r: &mut GgufHeaderReader<impl Read + Seek>,
    value_type: u32,
    depth: u8,
) -> Result<()> {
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

// ---------------------------------------------------------------------------
// Content-addressed layer fragments of an unmodified GGUF (virtual byte ranges)
// ---------------------------------------------------------------------------
//
// A fragment is the ordered list of exact tensor byte ranges for one part of
// the original file: its header (`[0, data_offset)`), its shared non-layer
// tensors, or one transformer block. Nothing is repackaged. Every byte keeps
// its original aligned offset, so any holder of the verified GGUF can serve
// any fragment, and a fragment's SHA-256 is the digest of exactly those bytes
// in that order. Alignment padding between tensors belongs to no fragment.
// Design: `memory-bank/releases/lucid-v0.2/layer-fragment-sharding-rfc.md`.

pub const FRAGMENT_MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const FRAGMENT_MANIFEST_DOMAIN: &str = "phase/lucid-fragment-manifest/v1";
const FRAGMENT_HASH_BUFFER_BYTES: usize = 1024 * 1024;

/// An absolute byte range `[offset, offset + len)` of the GGUF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileByteRange {
    pub offset: u64,
    pub len: u64,
}

impl FileByteRange {
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }
}

/// One tensor's payload inside a fragment, at its absolute file offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentTensor {
    pub name: String,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum FragmentKind {
    /// `[0, data_offset)`: magic, metadata and the complete tensor table.
    Header,
    /// Every tensor outside `blk.<n>.`: embeddings, output norm, LM head.
    Shared,
    /// Every `blk.<layer>.` tensor of one transformer block.
    Block { layer: u32 },
}

/// One content-addressed fragment: the header, the shared tensors, or one
/// transformer block of the original GGUF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerFragmentSpec {
    pub kind: FragmentKind,
    /// Ascending, non-adjacent absolute ranges. The fragment's content stream
    /// is their concatenation in this order.
    pub ranges: Vec<FileByteRange>,
    /// Tensors in ascending offset order; empty for the header.
    pub tensors: Vec<FragmentTensor>,
    pub byte_len: u64,
    /// Lowercase hex SHA-256 of the content stream. Only
    /// [`seal_gguf_fragment_layout`] sets it, from a file matching the CID.
    pub sha256_hex: Option<String>,
}

impl LayerFragmentSpec {
    fn from_tensors(kind: FragmentKind, mut tensors: Vec<FragmentTensor>) -> Result<Self> {
        tensors.sort_unstable_by_key(|tensor| tensor.offset);
        let ranges = coalesce_ranges(tensors.iter().map(|tensor| FileByteRange {
            offset: tensor.offset,
            len: tensor.len,
        }));
        Ok(Self {
            kind,
            byte_len: range_bytes(&ranges)?,
            ranges,
            tensors,
            sha256_hex: None,
        })
    }

    /// The fragment's 32-byte content ID (for `/phase/blob/1.0.0`) once sealed.
    pub fn content_id(&self) -> Option<[u8; 32]> {
        hex::decode(self.sha256_hex.as_deref()?)
            .ok()?
            .try_into()
            .ok()
    }
}

/// Plan-independent fragment layout of one verified GGUF revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GgufFragmentLayout {
    pub model_cid_hex: String,
    pub architecture: String,
    pub file_size_bytes: u64,
    pub alignment: u64,
    pub data_offset: u64,
    pub header: LayerFragmentSpec,
    pub shared: LayerFragmentSpec,
    /// One fragment per transformer block, in layer order.
    pub layers: Vec<LayerFragmentSpec>,
}

impl GgufFragmentLayout {
    /// Header, shared tensors, then every block in layer order.
    pub fn fragments(&self) -> impl Iterator<Item = &LayerFragmentSpec> {
        std::iter::once(&self.header)
            .chain(std::iter::once(&self.shared))
            .chain(&self.layers)
    }

    fn fragments_mut(&mut self) -> impl Iterator<Item = &mut LayerFragmentSpec> {
        std::iter::once(&mut self.header)
            .chain(std::iter::once(&mut self.shared))
            .chain(self.layers.iter_mut())
    }

    /// Every fragment carries a digest. That alone proves nothing: only a
    /// [`SealedGgufFragmentLayout`] has digests computed from the file.
    pub fn has_digests(&self) -> bool {
        self.fragments()
            .all(|fragment| fragment.sha256_hex.is_some())
    }
}

/// A fragment layout whose digests [`seal_gguf_fragment_layout`] computed
/// from a file whose whole SHA-256 is the model CID. Nothing else can build
/// one, and it cannot be deserialized, so holding one proves the digests
/// came from the verified bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedGgufFragmentLayout(GgufFragmentLayout);

impl SealedGgufFragmentLayout {
    pub fn layout(&self) -> &GgufFragmentLayout {
        &self.0
    }

    /// Pair this verified layout with a ready slice plan of the same model.
    pub fn manifest_for(&self, plan: &SliceQuorumPlan) -> Result<SealedFragmentManifest> {
        build_fragment_manifest(&self.0, plan).map(SealedFragmentManifest)
    }
}

/// A [`ModelFragmentManifest`] built from a [`SealedGgufFragmentLayout`];
/// the only manifest [`sign_fragment_manifest`] accepts.
///
/// ```compile_fail
/// # use lucidd::shard_plan::{ModelFragmentManifest, SealedFragmentManifest};
/// # fn forge(claimed: ModelFragmentManifest) -> SealedFragmentManifest {
/// SealedFragmentManifest(claimed) // private: digests cannot be asserted
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedFragmentManifest(ModelFragmentManifest);

impl SealedFragmentManifest {
    pub fn manifest(&self) -> &ModelFragmentManifest {
        &self.0
    }
}

/// Read the fragment layout from the header and tensor table only. Fragment
/// digests stay unset; use [`seal_gguf_fragment_layout`] to compute them.
pub fn inspect_gguf_fragment_layout(
    path: &Path,
    model_cid_hex: &str,
) -> Result<GgufFragmentLayout> {
    let model_cid_hex = normalized_digest_hex(model_cid_hex)?;
    fragment_layout(read_gguf_shards(path)?, model_cid_hex)
}

/// Parse the layout and hash the file in one forward pass with no seeks.
/// The header bytes the parser reads are the bytes hashed into the
/// whole-file digest, which must equal `model_cid_hex`, so every fragment
/// digest and extent is bound to the verified model revision.
pub fn seal_gguf_fragment_layout(
    path: &Path,
    model_cid_hex: &str,
) -> Result<SealedGgufFragmentLayout> {
    let model_cid_hex = normalized_digest_hex(model_cid_hex)?;
    let (file, file_size_bytes) = open_gguf_file(path)?;
    seal_fragment_layout(
        GgufHeaderReader::new(file, file_size_bytes, true),
        model_cid_hex,
    )
}

fn seal_fragment_layout<R: Read + Seek>(
    mut reader: GgufHeaderReader<R>,
    model_cid_hex: String,
) -> Result<SealedGgufFragmentLayout> {
    let inspected = read_gguf_header(&mut reader)?;
    let mut layout = fragment_layout(inspected, model_cid_hex)?;
    let prefix = reader
        .digest
        .take()
        .context("sealing needs a hashing header reader")?;
    let digests = hash_fragment_streams(&mut reader.file, &layout, reader.position, prefix)?;
    for (fragment, digest) in layout.fragments_mut().zip(digests) {
        fragment.sha256_hex = Some(hex::encode(digest));
    }
    Ok(SealedGgufFragmentLayout(layout))
}

fn fragment_layout(inspected: InspectedGguf, model_cid_hex: String) -> Result<GgufFragmentLayout> {
    let InspectedGguf {
        metadata,
        alignment,
        data_offset,
        tensors,
        ..
    } = inspected;
    if tensors.is_empty() {
        bail!("GGUF has no tensors to fragment");
    }
    let mut shared = Vec::new();
    let mut blocks: Vec<Vec<FragmentTensor>> =
        (0..metadata.block_count).map(|_| Vec::new()).collect();
    for tensor in tensors {
        let fragment_tensor = FragmentTensor {
            offset: data_offset
                .checked_add(tensor.offset)
                .context("GGUF tensor offset overflow")?,
            name: tensor.name,
            len: tensor.bytes,
        };
        match tensor.layer {
            Some(layer) => blocks
                .get_mut(layer as usize)
                .context("GGUF tensor layer index out of bounds")?
                .push(fragment_tensor),
            None => shared.push(fragment_tensor),
        }
    }
    if shared.is_empty() {
        bail!("GGUF has no shared embedding or output tensors");
    }
    if let Some(layer) = blocks.iter().position(Vec::is_empty) {
        bail!("GGUF layer {layer} has no tensors and cannot be fragmented");
    }
    let layers = blocks
        .into_iter()
        .enumerate()
        .map(|(layer, tensors)| {
            LayerFragmentSpec::from_tensors(
                FragmentKind::Block {
                    layer: layer as u32,
                },
                tensors,
            )
        })
        .collect::<Result<_>>()?;
    Ok(GgufFragmentLayout {
        model_cid_hex,
        architecture: metadata.architecture,
        file_size_bytes: metadata.file_size_bytes,
        alignment,
        data_offset,
        header: header_fragment(data_offset),
        shared: LayerFragmentSpec::from_tensors(FragmentKind::Shared, shared)?,
        layers,
    })
}

fn header_fragment(data_offset: u64) -> LayerFragmentSpec {
    LayerFragmentSpec {
        kind: FragmentKind::Header,
        ranges: vec![FileByteRange {
            offset: 0,
            len: data_offset,
        }],
        tensors: Vec::new(),
        byte_len: data_offset,
        sha256_hex: None,
    }
}

/// Continue one forward pass from `start`, where `prefix` already hashes
/// bytes `[0, start)`: the whole-file SHA-256 must equal the layout's model
/// CID, and each fragment hasher sees exactly its ranges. `start` never
/// exceeds `data_offset`, so only the header fragment began before it.
fn hash_fragment_streams(
    reader: &mut impl Read,
    layout: &GgufFragmentLayout,
    start: u64,
    prefix: Sha256,
) -> Result<Vec<[u8; 32]>> {
    if start > layout.data_offset {
        bail!("GGUF header extends past its data section");
    }
    let mut segments: Vec<(u64, u64, usize)> = layout
        .fragments()
        .enumerate()
        .flat_map(|(index, fragment)| {
            fragment
                .ranges
                .iter()
                .map(move |range| (range.offset, range.end(), index))
        })
        .collect();
    segments.sort_unstable();
    let mut hashers = vec![Sha256::new(); layout.layers.len() + 2];
    let mut whole = prefix.clone();
    hashers[0] = prefix;
    let mut buffer = vec![0_u8; FRAGMENT_HASH_BUFFER_BYTES];
    let mut position = start;
    let mut next = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let chunk = &buffer[..read];
        whole.update(chunk);
        let chunk_end = position + read as u64;
        while let Some(&(start, end, index)) = segments.get(next) {
            if start >= chunk_end {
                break;
            }
            let (from, to) = (start.max(position), end.min(chunk_end));
            if from < to {
                hashers[index].update(&chunk[(from - position) as usize..(to - position) as usize]);
            }
            if end > chunk_end {
                break;
            }
            next += 1;
        }
        position = chunk_end;
        if position > layout.file_size_bytes {
            bail!("GGUF file grew while it was hashed");
        }
    }
    if position != layout.file_size_bytes || next != segments.len() {
        bail!("GGUF file changed size while it was hashed");
    }
    if hex::encode(whole.finalize()) != layout.model_cid_hex {
        bail!(
            "GGUF file does not match model CID {}",
            layout.model_cid_hex
        );
    }
    Ok(hashers
        .into_iter()
        .map(|hasher| hasher.finalize().into())
        .collect())
}

/// The block bytes of one discrete slice of a [`SliceQuorumPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceFragmentSpec {
    pub slice_index: u32,
    pub layer_start: u32,
    pub layer_end: u32,
    /// Coalesced ranges of every block tensor in `layer_start..layer_end`.
    pub ranges: Vec<FileByteRange>,
    pub byte_len: u64,
}

/// What one plan participant must hold, paired by index with
/// [`SliceQuorumPlan::assignments`]. Peer identities stay out of the
/// manifest: the plan fingerprint commits to them without listing them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentFragments {
    /// The coordinator, always last, also holds the header and shared tensors.
    pub coordinator: bool,
    pub slice_start: u32,
    pub slice_end: u32,
    pub layer_start: u32,
    pub layer_end: u32,
    /// Bytes of every fragment this participant holds.
    pub fragment_bytes: u64,
}

/// Content-addressed fragments of one verified GGUF, bound to one ready
/// slice plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFragmentManifest {
    pub schema_version: u32,
    pub model_cid_hex: String,
    pub architecture: String,
    pub file_size_bytes: u64,
    pub alignment: u64,
    pub data_offset: u64,
    pub total_layers: u32,
    /// The planner's sizing target behind `required_slices`.
    pub slice_target_bytes: u64,
    pub required_slices: u32,
    /// Bytes the plan reserves per slice (weights, KV cache and margin).
    pub slice_bytes: u64,
    /// The `SliceQuorumPlan::plan_fingerprint` this manifest pairs with.
    pub plan_fingerprint_hex: String,
    pub header: LayerFragmentSpec,
    pub shared: LayerFragmentSpec,
    pub layers: Vec<LayerFragmentSpec>,
    pub slices: Vec<SliceFragmentSpec>,
    /// Helpers in tensor-split order, then the coordinator.
    pub assignments: Vec<AssignmentFragments>,
}

/// Pair a fragment layout with a ready slice plan of the same model.
pub fn build_fragment_manifest(
    layout: &GgufFragmentLayout,
    plan: &SliceQuorumPlan,
) -> Result<ModelFragmentManifest> {
    // Bound every count that sizes an allocation or a loop before using it.
    // `required_slices` is outside the plan fingerprint, so it is checked
    // against the layout here rather than trusted.
    if plan.state != QuorumState::Ready
        || !(1..=MAX_SHARD_STAGES).contains(&plan.assignments.len())
        || plan.plan_fingerprint != slice_fingerprint(plan)?
    {
        bail!("expected a ready, fingerprinted slice plan with 1..={MAX_SHARD_STAGES} devices");
    }
    if plan.model_cid != layout.model_cid_hex {
        bail!("the slice plan is for a different model");
    }
    let total_layers = u32::try_from(layout.layers.len()).context("too many GGUF layers")?;
    let slices = plan.required_slices;
    if !(1..=total_layers.min(MAX_MODEL_SLICES)).contains(&slices)
        || plan.assignments.last().map(|device| device.layer_end) != Some(total_layers)
    {
        bail!("the slice plan does not cover this model's layers");
    }
    let mut assignments = Vec::with_capacity(plan.assignments.len());
    let mut slice_start = 0_u32;
    for (index, device) in plan.assignments.iter().enumerate() {
        let coordinator = device.peer_id.is_none();
        let slice_end = slice_start
            .checked_add(device.slices)
            .filter(|end| *end <= slices)
            .context("slice assignment exceeds the plan's slices")?;
        if coordinator != (index + 1 == plan.assignments.len())
            || device.slices == 0
            || device.layer_start != layer_boundary(slice_start, total_layers, slices)
            || device.layer_end != layer_boundary(slice_end, total_layers, slices)
        {
            bail!("slice assignment {index} does not match the plan's slice boundaries");
        }
        assignments.push(AssignmentFragments {
            coordinator,
            slice_start,
            slice_end,
            layer_start: device.layer_start,
            layer_end: device.layer_end,
            fragment_bytes: assignment_bytes(
                &layout.layers,
                [&layout.header, &layout.shared],
                device.layer_start,
                device.layer_end,
                coordinator,
            )?,
        });
        slice_start = slice_end;
    }
    let manifest = ModelFragmentManifest {
        schema_version: FRAGMENT_MANIFEST_SCHEMA_VERSION,
        model_cid_hex: layout.model_cid_hex.clone(),
        architecture: layout.architecture.clone(),
        file_size_bytes: layout.file_size_bytes,
        alignment: layout.alignment,
        data_offset: layout.data_offset,
        total_layers,
        slice_target_bytes: DEFAULT_SLICE_TARGET_BYTES,
        required_slices: slices,
        slice_bytes: plan.slice_bytes,
        plan_fingerprint_hex: hex::encode(plan.plan_fingerprint),
        header: layout.header.clone(),
        shared: layout.shared.clone(),
        layers: layout.layers.clone(),
        slices: (0..slices)
            .map(|index| slice_fragment(&layout.layers, index, slices))
            .collect::<Result<_>>()?,
        assignments,
    };
    manifest.validate()?;
    Ok(manifest)
}

fn slice_fragment(
    layers: &[LayerFragmentSpec],
    slice_index: u32,
    slices: u32,
) -> Result<SliceFragmentSpec> {
    let total_layers = layers.len() as u32;
    let layer_start = layer_boundary(slice_index, total_layers, slices);
    let layer_end = layer_boundary(slice_index + 1, total_layers, slices);
    let mut ranges: Vec<_> = layers
        .get(layer_start as usize..layer_end as usize)
        .context("slice is outside the model's layers")?
        .iter()
        .flat_map(|fragment| fragment.ranges.iter().copied())
        .collect();
    ranges.sort_unstable_by_key(|range| range.offset);
    let ranges = coalesce_ranges(ranges);
    Ok(SliceFragmentSpec {
        slice_index,
        layer_start,
        layer_end,
        byte_len: range_bytes(&ranges)?,
        ranges,
    })
}

/// Bytes a participant holds: its blocks, plus the header and shared
/// tensors (`fixed`) for the coordinator.
fn assignment_bytes(
    layers: &[LayerFragmentSpec],
    fixed: [&LayerFragmentSpec; 2],
    layer_start: u32,
    layer_end: u32,
    coordinator: bool,
) -> Result<u64> {
    let fixed: &[&LayerFragmentSpec] = if coordinator { &fixed } else { &[] };
    layers
        .get(layer_start as usize..layer_end as usize)
        .context("assignment is outside the model's layers")?
        .iter()
        .chain(fixed.iter().copied())
        .try_fold(0_u64, |total, fragment| {
            total.checked_add(fragment.byte_len)
        })
        .context("assignment byte count overflow")
}

impl ModelFragmentManifest {
    /// Header, shared tensors, then every block in layer order.
    pub fn fragments(&self) -> impl Iterator<Item = &LayerFragmentSpec> {
        std::iter::once(&self.header)
            .chain(std::iter::once(&self.shared))
            .chain(&self.layers)
    }

    /// Every fragment carries a digest; see [`SealedFragmentManifest`] for
    /// digests that were computed from the file.
    pub fn has_digests(&self) -> bool {
        self.fragments()
            .all(|fragment| fragment.sha256_hex.is_some())
    }

    /// Domain-separated SHA-256 of the canonical manifest encoding.
    pub fn digest(&self) -> Result<[u8; 32]> {
        domain_digest(FRAGMENT_MANIFEST_DOMAIN, self)
    }

    /// The fragments assignment `index` must hold before its load.
    pub fn assignment_fragments(&self, index: usize) -> Option<Vec<&LayerFragmentSpec>> {
        let assignment = self.assignments.get(index)?;
        let mut fragments = Vec::new();
        if assignment.coordinator {
            fragments.extend([&self.header, &self.shared]);
        }
        fragments.extend(
            self.layers
                .get(assignment.layer_start as usize..assignment.layer_end as usize)?,
        );
        Some(fragments)
    }

    /// Check every structural invariant a receiver relies on: bounded
    /// counts, unique tensor names, exact tensor extents that tile the data
    /// section as GGUF requires, canonical coalesced ranges, and slices and
    /// assignments that cover every layer exactly once.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != FRAGMENT_MANIFEST_SCHEMA_VERSION {
            bail!(
                "unsupported fragment manifest schema {}",
                self.schema_version
            );
        }
        if normalized_digest_hex(&self.model_cid_hex)? != self.model_cid_hex
            || normalized_digest_hex(&self.plan_fingerprint_hex)? != self.plan_fingerprint_hex
        {
            bail!("manifest digests must be lowercase hex");
        }
        if self.file_size_bytes > crate::registry::MAX_MODEL_SIZE_BYTES
            || !self.alignment.is_power_of_two()
            || self.alignment > MAX_GGUF_ALIGNMENT
            || self.data_offset == 0
            || !self.data_offset.is_multiple_of(self.alignment)
            || self.data_offset > self.file_size_bytes
        {
            bail!("invalid GGUF geometry in fragment manifest");
        }
        let layers = self.total_layers;
        if !(1..=MAX_GGUF_LAYERS).contains(&layers) || self.layers.len() != layers as usize {
            bail!("fragment manifest must carry one fragment per layer");
        }
        let slices = self.required_slices;
        if !(1..=layers.min(MAX_MODEL_SLICES)).contains(&slices)
            || self.slices.len() != slices as usize
        {
            bail!("fragment manifest must carry one entry per plan slice");
        }
        if !(1..=MAX_SHARD_STAGES).contains(&self.assignments.len()) {
            bail!("fragment manifest has an invalid assignment count");
        }
        let tensor_count: usize = self.fragments().map(|f| f.tensors.len()).sum();
        if tensor_count as u64 > MAX_GGUF_TENSORS {
            bail!("fragment manifest lists too many tensors");
        }
        let header = LayerFragmentSpec {
            sha256_hex: self.header.sha256_hex.clone(),
            ..header_fragment(self.data_offset)
        };
        if self.header != header {
            bail!("header fragment must be exactly [0, data_offset)");
        }
        check_sha256_hex(&self.header)?;
        self.check_tensor_fragment(&self.shared, FragmentKind::Shared)?;
        for (layer, fragment) in self.layers.iter().enumerate() {
            let kind = FragmentKind::Block {
                layer: layer as u32,
            };
            self.check_tensor_fragment(fragment, kind)?;
        }
        // Names are unique, and in offset order the tensors tile the data
        // section the way ggml requires of a tensor table: each starts where
        // the previous padded payload ends. No byte is in two fragments.
        let mut names = HashSet::with_capacity(tensor_count);
        let mut extents = Vec::with_capacity(tensor_count);
        for tensor in self.fragments().flat_map(|fragment| &fragment.tensors) {
            if !names.insert(tensor.name.as_str()) {
                bail!("fragment manifest lists a tensor name twice");
            }
            extents.push((tensor.offset, tensor.len));
        }
        extents.sort_unstable();
        let mut expected_offset = self.data_offset;
        for (offset, len) in extents {
            if offset != expected_offset {
                bail!("fragment tensors do not tile the GGUF data section");
            }
            expected_offset = len
                .div_ceil(self.alignment)
                .checked_mul(self.alignment)
                .and_then(|padded| offset.checked_add(padded))
                .context("fragment tensor offset overflow")?;
        }

        for (index, slice) in self.slices.iter().enumerate() {
            if *slice != slice_fragment(&self.layers, index as u32, slices)? {
                bail!("slice {index} does not match its layers");
            }
        }
        let mut next_slice = 0;
        for (index, assignment) in self.assignments.iter().enumerate() {
            let last = index + 1 == self.assignments.len();
            if assignment.coordinator != last
                || assignment.slice_start != next_slice
                || assignment.slice_end <= assignment.slice_start
                || assignment.slice_end > slices
                || assignment.layer_start != layer_boundary(assignment.slice_start, layers, slices)
                || assignment.layer_end != layer_boundary(assignment.slice_end, layers, slices)
                || assignment.fragment_bytes
                    != assignment_bytes(
                        &self.layers,
                        [&self.header, &self.shared],
                        assignment.layer_start,
                        assignment.layer_end,
                        assignment.coordinator,
                    )?
            {
                bail!("assignment {index} does not match the plan's slices");
            }
            next_slice = assignment.slice_end;
        }
        if next_slice != slices {
            bail!("assignments do not cover every slice");
        }
        Ok(())
    }

    /// A shared or block fragment lists real tensor extents of its kind, and
    /// its ranges are exactly those extents, coalesced.
    fn check_tensor_fragment(
        &self,
        fragment: &LayerFragmentSpec,
        kind: FragmentKind,
    ) -> Result<()> {
        if fragment.kind != kind || fragment.tensors.is_empty() {
            bail!("{kind:?} fragment is malformed");
        }
        let mut previous_end = self.data_offset;
        for tensor in &fragment.tensors {
            let end = tensor
                .offset
                .checked_add(tensor.len)
                .filter(|end| *end <= self.file_size_bytes);
            let layer = tensor
                .name
                .strip_prefix("blk.")
                .and_then(|rest| rest.split_once('.'))
                .and_then(|(index, _)| index.parse::<u32>().ok());
            let right_kind = match kind {
                FragmentKind::Block { layer: expected } => layer == Some(expected),
                FragmentKind::Shared => !tensor.name.starts_with("blk."),
                FragmentKind::Header => false,
            };
            if !right_kind
                || tensor.name.is_empty()
                || tensor.name.len() >= GGML_MAX_NAME_BYTES
                || tensor.len == 0
                || tensor.offset < previous_end
                || !(tensor.offset - self.data_offset).is_multiple_of(self.alignment)
            {
                bail!("{kind:?} fragment has an invalid tensor extent");
            }
            previous_end = end.context("fragment tensor extends past the file")?;
        }
        let ranges = coalesce_ranges(fragment.tensors.iter().map(|tensor| FileByteRange {
            offset: tensor.offset,
            len: tensor.len,
        }));
        if fragment.ranges != ranges || fragment.byte_len != range_bytes(&ranges)? {
            bail!("{kind:?} fragment ranges do not match its tensors");
        }
        check_sha256_hex(fragment)
    }
}

fn check_sha256_hex(fragment: &LayerFragmentSpec) -> Result<()> {
    match &fragment.sha256_hex {
        Some(digest) if normalized_digest_hex(digest)? != *digest => {
            bail!("fragment digests must be lowercase hex")
        }
        _ => Ok(()),
    }
}

/// Coordinator-signed fragment manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedModelFragmentManifest {
    pub manifest: ModelFragmentManifest,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
}

/// Sign a manifest built from a [`SealedGgufFragmentLayout`] with the
/// coordinator's node identity. A hand-assembled [`ModelFragmentManifest`]
/// cannot be signed, whatever digests it claims.
pub fn sign_fragment_manifest(
    signer: &NodeIdentity,
    manifest: SealedFragmentManifest,
) -> Result<SignedModelFragmentManifest> {
    let SealedFragmentManifest(manifest) = manifest;
    let signature = signer.signing_key().sign(&manifest.digest()?);
    Ok(SignedModelFragmentManifest {
        manifest,
        signer_pubkey_hex: hex::encode(signer.peer_id_bytes()),
        signature_hex: hex::encode(signature.to_bytes()),
    })
}

/// Verify a manifest against the coordinator key the caller already trusts
/// (the enrolled Tier-1 coordinator), never against the key it carries.
pub fn verify_fragment_manifest(
    signed: &SignedModelFragmentManifest,
    trusted_signer_hex: &str,
) -> Result<()> {
    let key = parse_verifying_key_hex(trusted_signer_hex)?;
    if !signed
        .signer_pubkey_hex
        .eq_ignore_ascii_case(trusted_signer_hex)
    {
        bail!("fragment manifest is not signed by the trusted coordinator");
    }
    let signature = parse_signature_hex(&signed.signature_hex)?;
    key.verify(&signed.manifest.digest()?, &signature)
        .map_err(|_| anyhow::anyhow!("fragment manifest signature verification failed"))?;
    signed.manifest.validate()?;
    if !signed.manifest.has_digests() {
        bail!("fragment manifest carries fragments without digests");
    }
    Ok(())
}

/// Merge exactly adjacent ranges of an offset-sorted sequence.
fn coalesce_ranges(sorted: impl IntoIterator<Item = FileByteRange>) -> Vec<FileByteRange> {
    let mut merged: Vec<FileByteRange> = Vec::new();
    for range in sorted {
        match merged.last_mut() {
            Some(last) if last.end() == range.offset => {
                last.len = last.len.saturating_add(range.len);
            }
            _ => merged.push(range),
        }
    }
    merged
}

fn range_bytes(ranges: &[FileByteRange]) -> Result<u64> {
    ranges
        .iter()
        .try_fold(0_u64, |total, range| total.checked_add(range.len))
        .context("fragment byte count overflow")
}

fn normalized_digest_hex(raw: &str) -> Result<String> {
    if raw.len() != 64 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("expected a 64-character hex SHA-256 digest");
    }
    Ok(raw.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Trusted-Source Slice Hydration Manifest (v0.2.0-rc30)
// ---------------------------------------------------------------------------

/// Schema version for [`SliceHydrationManifest`] and [`CachedModelTensorIndex`].
pub const SLICE_HYDRATION_SCHEMA_VERSION: u16 = 1;
/// Minimum tensor size included in slice hydration manifests (100 KiB).
/// Covers >99.9% of transformer/MoE layer weights while keeping manifest sizes tiny.
pub const SLICE_HYDRATION_MIN_TENSOR_BYTES: u64 = 100 * 1024;
/// Upstream `ggml-rpc` `HASH_THRESHOLD` (10 MiB) above which `ggml-rpc-server -c`
/// also probes its FNV-1a-64 on-disk cache.
pub const GGML_RPC_HASH_CACHE_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024;
/// Upper bound on tensors in a single helper hydration manifest.
pub const SLICE_HYDRATION_MAX_TENSORS: usize = 4096;
/// Upper bound on total bytes in a single helper hydration manifest (256 GiB).
pub const SLICE_HYDRATION_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024 * 1024;
/// Maximum TTL for a coordinator-signed hydration manifest (10 minutes).
pub const SLICE_HYDRATION_MAX_TTL_MS: u64 = 10 * 60 * 1000;
/// Clock skew tolerated between coordinator and helper when verifying a manifest.
pub const SLICE_HYDRATION_MAX_CLOCK_SKEW_MS: u64 = 15_000;
const SLICE_HYDRATION_DOMAIN: &str = "phase/lucid-slice-hydration/v1";

/// Strict HTTPS host allowlist for direct helper HTTP Range slice hydration.
pub const TRUSTED_HYDRATION_HOSTS: &[&str] = &[
    "huggingface.co",
    "hf.co",
    "cdn-lfs.huggingface.co",
    "cdn-lfs-us-1.huggingface.co",
    "cdn-lfs-eu-1.huggingface.co",
    "cas-bridge.xethub.hf.co",
];

/// Standard FNV-1a 64-bit initial offset basis (`ggml-rpc.cpp:fnv_hash`).
pub const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// Standard FNV-1a 64-bit prime (`ggml-rpc.cpp:fnv_hash`).
pub const FNV1A_64_PRIME: u64 = 0x0100_0000_01b3;

/// Incrementally update an FNV-1a 64-bit hash over `bytes`, matching `ggml-rpc`.
#[inline]
pub fn fnv1a_64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    hash
}

/// Compute the full FNV-1a 64-bit hash of `bytes`, matching `ggml-rpc`.
#[inline]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_update(FNV1A_64_OFFSET_BASIS, bytes)
}

/// One layer tensor eligible for zero-push trusted-source hydration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SliceTensorEntry {
    pub name: String,
    pub layer: u32,
    /// Exact byte offset from the start of the GGUF file.
    pub offset: u64,
    /// Exact tensor payload length in bytes.
    pub size: u64,
    /// Lowercase 64-hex SHA-256 of the raw tensor bytes (fail-closed verification).
    pub sha256_hex: String,
    /// Lowercase 16-hex FNV-1a-64 of the raw tensor bytes when `size > 10 MiB`
    /// so helpers also warm `ggml-rpc-server -c`'s native cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fnv64_hex: Option<String>,
}

/// Local coordinator cache of per-tensor digests for a verified GGUF file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachedModelTensorIndex {
    pub schema_version: u16,
    pub model_cid_hex: String,
    pub file_size_bytes: u64,
    pub total_layers: u32,
    pub tensors: Vec<SliceTensorEntry>,
}

/// Coordinator-issued hydration manifest scoped to one enrolled helper's
/// assigned layer slice (`layer_start..layer_end`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SliceHydrationManifest {
    pub schema_version: u16,
    pub model_cid_hex: String,
    pub coordinator_peer_id: String,
    pub helper_peer_id: String,
    /// Optional immutable HTTPS source URL (strictly allowlisted + SSRF guarded).
    /// When `None`, helpers still check their local verified GGUF catalog and slice cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub tensors: Vec<SliceTensorEntry>,
}

impl SliceHydrationManifest {
    pub fn digest(&self) -> Result<[u8; 32]> {
        domain_digest(SLICE_HYDRATION_DOMAIN, self)
    }

    pub fn total_bytes(&self) -> Result<u64> {
        self.tensors
            .iter()
            .try_fold(0_u64, |acc, t| acc.checked_add(t.size))
            .context("slice hydration manifest byte count overflow")
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SLICE_HYDRATION_SCHEMA_VERSION {
            bail!(
                "unsupported slice hydration manifest schema {}",
                self.schema_version
            );
        }
        if normalized_digest_hex(&self.model_cid_hex)? != self.model_cid_hex {
            bail!("slice hydration model_cid_hex must be lowercase 64-hex");
        }
        if self.coordinator_peer_id.trim().is_empty() || self.helper_peer_id.trim().is_empty() {
            bail!("slice hydration peer IDs must be non-empty");
        }
        if self.expires_at_ms <= self.issued_at_ms
            || self.expires_at_ms - self.issued_at_ms > SLICE_HYDRATION_MAX_TTL_MS
        {
            bail!("slice hydration manifest TTL is out of bounds");
        }
        if let Some(url) = self.source_url.as_deref() {
            validate_trusted_hydration_url(url)?;
        }
        if self.tensors.is_empty() || self.tensors.len() > SLICE_HYDRATION_MAX_TENSORS {
            bail!(
                "slice hydration tensor count {} is outside 1..={}",
                self.tensors.len(),
                SLICE_HYDRATION_MAX_TENSORS
            );
        }
        let mut seen_names = HashSet::with_capacity(self.tensors.len());
        let mut total_bytes = 0_u64;
        for entry in &self.tensors {
            if entry.name.is_empty() || entry.name.len() >= GGML_MAX_NAME_BYTES {
                bail!("invalid tensor name in slice hydration manifest");
            }
            if !seen_names.insert(entry.name.as_str()) {
                bail!("duplicate tensor name in slice hydration manifest");
            }
            if entry.size < SLICE_HYDRATION_MIN_TENSOR_BYTES
                || entry.size > crate::registry::MAX_MODEL_SIZE_BYTES
            {
                bail!("slice hydration tensor size out of bounds");
            }
            if entry.offset.checked_add(entry.size).is_none() {
                bail!("slice hydration tensor range overflow");
            }
            if normalized_digest_hex(&entry.sha256_hex)? != entry.sha256_hex {
                bail!("slice hydration tensor sha256_hex must be lowercase 64-hex");
            }
            if let Some(fnv) = entry.fnv64_hex.as_deref() {
                if fnv.len() != 16
                    || !fnv
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    bail!("slice hydration tensor fnv64_hex must be lowercase 16-hex");
                }
            }
            total_bytes = total_bytes
                .checked_add(entry.size)
                .context("slice hydration total byte count overflow")?;
        }
        if total_bytes > SLICE_HYDRATION_MAX_TOTAL_BYTES {
            bail!("slice hydration manifest exceeds total byte ceiling");
        }
        Ok(())
    }
}

/// Coordinator-signed hydration manifest sent over `/phase/shard-hydrate/1.0.0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedSliceHydrationManifest {
    pub manifest: SliceHydrationManifest,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
}

/// Validate that a hydration URL uses HTTPS on a strictly allowlisted host
/// (rejecting credentials, non-443 ports, raw IPs, and private/local domains).
pub fn validate_trusted_hydration_url(raw: &str) -> Result<reqwest::Url> {
    if raw.len() > 2048 {
        bail!("hydration source URL exceeds maximum length");
    }
    let url = reqwest::Url::parse(raw).context("invalid hydration source URL")?;
    if url.scheme() != "https" {
        bail!("hydration source URL must use https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("hydration source URL must not embed credentials");
    }
    if let Some(port) = url.port() {
        if port != 443 {
            bail!("hydration source URL must use standard HTTPS port 443");
        }
    }
    let host = url
        .host_str()
        .context("hydration source URL missing host")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        bail!("hydration source host is not a public allowlisted domain");
    }
    let allowed = TRUSTED_HYDRATION_HOSTS.iter().any(|allowed_host| {
        host == *allowed_host
            || (allowed_host == &"hf.co" && host.ends_with(".hf.co"))
            || (allowed_host == &"huggingface.co" && host.ends_with(".huggingface.co"))
    });
    if !allowed {
        bail!("hydration source host is not in the trusted allowlist");
    }
    Ok(url)
}

/// True only for globally routable public IP addresses (SSRF guard for helper
/// HTTPS range fetches and redirects).
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000;
            let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
            let is_reserved_0 = octets[0] == 0;
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !is_cgnat
                && !is_benchmark
                && !is_reserved_0
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_ula
                && !is_link_local
        }
    }
}

/// Build (or load from `<cache_dir>/slice-manifests/<model_cid>.json`) the
/// per-tensor SHA-256 + FNV-1a-64 index for every `blk.<layer>.*` tensor
/// `>= SLICE_HYDRATION_MIN_TENSOR_BYTES`.
pub fn build_or_load_tensor_index(
    gguf_path: &Path,
    model_cid_hex: &str,
    cache_dir: Option<&Path>,
) -> Result<CachedModelTensorIndex> {
    let model_cid_hex = normalized_digest_hex(model_cid_hex)?;
    let (mut file, file_size_bytes) = open_gguf_file(gguf_path)?;

    let cache_path = cache_dir.map(|dir| {
        dir.join("slice-manifests")
            .join(format!("{model_cid_hex}.json"))
    });
    if let Some(ref path) = cache_path {
        if let Ok(raw) = std::fs::read(path) {
            if let Ok(cached) = serde_json::from_slice::<CachedModelTensorIndex>(&raw) {
                if cached.schema_version == SLICE_HYDRATION_SCHEMA_VERSION
                    && cached.model_cid_hex == model_cid_hex
                    && cached.file_size_bytes == file_size_bytes
                    && !cached.tensors.is_empty()
                {
                    return Ok(cached);
                }
            }
        }
    }

    let inspected = read_gguf_header(&mut GgufHeaderReader::new(
        &mut file,
        file_size_bytes,
        false,
    ))?;
    drop(file);
    let total_layers = inspected.metadata.block_count;
    let data_offset = inspected.data_offset;
    let work: Vec<(String, u32, u64, u64)> = inspected
        .tensors
        .into_iter()
        .filter_map(|tensor| {
            let layer = tensor.layer?;
            if tensor.bytes < SLICE_HYDRATION_MIN_TENSOR_BYTES {
                return None;
            }
            let abs_offset = data_offset.checked_add(tensor.offset)?;
            Some((tensor.name, layer, abs_offset, tensor.bytes))
        })
        .collect();

    // Hash tensors in parallel across up to 8 CPU cores so a 36 GiB GGUF indexes
    // in ~5-8s instead of ~55s single-threaded, preserving deterministic order.
    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(work.len().max(1));
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<Result<SliceTensorEntry>>>> =
        std::sync::Mutex::new((0..work.len()).map(|_| None).collect());

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let work_ref = &work;
            let next_ref = &next_idx;
            let res_ref = &results;
            scope.spawn(move || {
                let mut local_file = match File::open(gguf_path) {
                    Ok(f) => f,
                    Err(err) => {
                        let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx < work_ref.len() {
                            if let Ok(mut guard) = res_ref.lock() {
                                guard[idx] = Some(Err(anyhow::Error::from(err)));
                            }
                        }
                        return;
                    }
                };
                let mut buf = vec![0_u8; 4 * 1024 * 1024];
                loop {
                    let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= work_ref.len() {
                        break;
                    }
                    let (ref name, layer, abs_offset, size) = work_ref[idx];
                    let outcome = (|| -> Result<SliceTensorEntry> {
                        local_file
                            .seek(SeekFrom::Start(abs_offset))
                            .context("seek to GGUF tensor payload failed")?;
                        let mut remaining = size;
                        let mut sha = Sha256::new();
                        let compute_fnv = size > GGML_RPC_HASH_CACHE_THRESHOLD_BYTES;
                        let mut fnv = FNV1A_64_OFFSET_BASIS;
                        while remaining > 0 {
                            let chunk = usize::try_from(remaining.min(buf.len() as u64))
                                .unwrap_or(buf.len());
                            local_file
                                .read_exact(&mut buf[..chunk])
                                .context("unexpected EOF reading GGUF tensor payload")?;
                            sha.update(&buf[..chunk]);
                            if compute_fnv {
                                fnv = fnv1a_64_update(fnv, &buf[..chunk]);
                            }
                            remaining -= chunk as u64;
                        }
                        Ok(SliceTensorEntry {
                            name: name.clone(),
                            layer,
                            offset: abs_offset,
                            size,
                            sha256_hex: hex::encode(sha.finalize()),
                            fnv64_hex: compute_fnv.then(|| format!("{fnv:016x}")),
                        })
                    })();
                    if let Ok(mut guard) = res_ref.lock() {
                        guard[idx] = Some(outcome);
                    }
                }
            });
        }
    });

    let mut entries = Vec::with_capacity(work.len());
    for slot in results
        .into_inner()
        .map_err(|_| anyhow::anyhow!("tensor index results lock poisoned"))?
    {
        let entry = slot.context("missing parallel tensor index slot")??;
        entries.push(entry);
    }

    let index = CachedModelTensorIndex {
        schema_version: SLICE_HYDRATION_SCHEMA_VERSION,
        model_cid_hex,
        file_size_bytes,
        total_layers,
        tensors: entries,
    };

    if let Some(ref path) = cache_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(encoded) = serde_json::to_vec(&index) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &encoded).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    Ok(index)
}

/// Filter a [`CachedModelTensorIndex`] down to one helper's assigned layer range.
pub fn build_slice_hydration_manifest(
    index: &CachedModelTensorIndex,
    coordinator_peer_id: &str,
    helper_peer_id: &str,
    layer_start: u32,
    layer_end: u32,
    source_url: Option<String>,
    now_ms: u64,
) -> Result<SliceHydrationManifest> {
    if layer_start >= layer_end || layer_end > index.total_layers {
        bail!("invalid layer range {layer_start}..{layer_end} for hydration manifest");
    }
    let tensors: Vec<SliceTensorEntry> = index
        .tensors
        .iter()
        .filter(|entry| entry.layer >= layer_start && entry.layer < layer_end)
        // The tunnel sends larger tensors whole, so a saved copy goes unused.
        .filter(|entry| {
            entry.size <= crate::worker_llama::rpc_peers::LUCID_RPC_DEDUP_MAX_PAYLOAD_BYTES as u64
        })
        .cloned()
        .collect();
    let manifest = SliceHydrationManifest {
        schema_version: SLICE_HYDRATION_SCHEMA_VERSION,
        model_cid_hex: index.model_cid_hex.clone(),
        coordinator_peer_id: coordinator_peer_id.to_string(),
        helper_peer_id: helper_peer_id.to_string(),
        source_url,
        issued_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(SLICE_HYDRATION_MAX_TTL_MS),
        tensors,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Sign a [`SliceHydrationManifest`] with the coordinator's Ed25519 identity.
pub fn sign_slice_hydration_manifest(
    signer: &NodeIdentity,
    manifest: SliceHydrationManifest,
) -> Result<SignedSliceHydrationManifest> {
    manifest.validate()?;
    let signature = signer.signing_key().sign(&manifest.digest()?);
    Ok(SignedSliceHydrationManifest {
        manifest,
        signer_pubkey_hex: hex::encode(signer.verifying_key().to_bytes()),
        signature_hex: hex::encode(signature.to_bytes()),
    })
}

/// Verify a coordinator-signed [`SignedSliceHydrationManifest`] on the helper.
/// Strictly checks Ed25519 signature -> coordinator `PeerId`, audience `helper_peer`,
/// expiry window, allowlisted HTTPS source URL, and tensor bounds.
pub fn verify_slice_hydration_manifest(
    signed: &SignedSliceHydrationManifest,
    expected_coordinator: &phase_net::PeerId,
    expected_helper: &phase_net::PeerId,
    now_ms: u64,
) -> Result<()> {
    let manifest = &signed.manifest;
    manifest.validate()?;
    if manifest.coordinator_peer_id != expected_coordinator.to_string() {
        bail!("slice hydration manifest coordinator PeerId mismatch");
    }
    if manifest.helper_peer_id != expected_helper.to_string() {
        bail!("slice hydration manifest helper PeerId mismatch");
    }
    if manifest.issued_at_ms > now_ms.saturating_add(SLICE_HYDRATION_MAX_CLOCK_SKEW_MS) {
        bail!("slice hydration manifest is not yet valid");
    }
    if manifest.expires_at_ms <= now_ms {
        bail!("slice hydration manifest has expired");
    }
    let key = parse_verifying_key_hex(&signed.signer_pubkey_hex)?;
    let libp2p_pub =
        phase_net::libp2p_identity::ed25519::PublicKey::try_from_bytes(&key.to_bytes())
            .map_err(|_| anyhow::anyhow!("invalid Ed25519 signer key"))?;
    let derived_peer =
        phase_net::PeerId::from(phase_net::libp2p_identity::PublicKey::from(libp2p_pub));
    if &derived_peer != expected_coordinator {
        bail!("slice hydration signer key does not match coordinator PeerId");
    }
    let signature = parse_signature_hex(&signed.signature_hex)?;
    key.verify_strict(&manifest.digest()?, &signature)
        .map_err(|_| anyhow::anyhow!("slice hydration manifest signature verification failed"))?;
    Ok(())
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
            crate::node_config::ClusterSpreadMode::LocalFirst,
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
                crate::node_config::ClusterSpreadMode::LocalFirst,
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
                crate::node_config::ClusterSpreadMode::LocalFirst,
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
    fn a_gpu_order_fills_devices_first_to_last_and_keeps_the_last_slice_here() {
        use crate::node_config::{ClusterSpreadMode, THIS_DEVICE};

        let filled = |order: &[&str], needed: u32, exclude_local: bool| {
            let model = slice_model(40, 200 * MIB);
            let layout = slice_layout(&model, 8_192, false, Some(needed)).unwrap();
            let helpers = [
                offer("imac", 2, layout),
                offer("m1max", 3, layout),
                offer("rtx", 2, layout),
            ];
            let order: Vec<String> = order.iter().map(|id| id.to_string()).collect();
            let plan = plan_slice_quorum_with_options(
                &model,
                8_192,
                false,
                Some(needed),
                local_bytes(3, layout),
                "metal",
                &helpers,
                ClusterSpreadMode::LocalFirst,
                exclude_local,
                &order,
            )
            .unwrap();
            assert_eq!(plan.state, QuorumState::Ready);
            let last = plan.assignments.last().unwrap();
            assert_eq!(
                (last.peer_id.as_deref(), last.slices),
                (None, plan.local_slices)
            );
            plan.assignments
                .iter()
                .map(|device| {
                    let id = device.peer_id.clone();
                    (id.unwrap_or_else(|| THIS_DEVICE.into()), device.slices)
                })
                .collect::<Vec<_>>()
        };
        let gives = |expected: &[(&str, u32)]| {
            expected
                .iter()
                .map(|(id, slices)| (id.to_string(), *slices))
                .collect::<Vec<_>>()
        };

        let order = ["rtx", THIS_DEVICE, "m1max", "imac"];
        assert_eq!(filled(&order, 2, false), gives(&[("rtx", 1), ("local", 1)]));
        assert_eq!(filled(&order, 5, false), gives(&[("rtx", 2), ("local", 3)]));
        assert_eq!(
            filled(&order, 7, false),
            gives(&[("rtx", 2), ("m1max", 2), ("local", 3)])
        );
        assert_eq!(
            filled(&order, 10, false),
            gives(&[("rtx", 2), ("m1max", 3), ("imac", 2), ("local", 3)])
        );
        // Last in the order, this device still keeps the output head's slice.
        assert_eq!(
            filled(&["imac", "rtx", "m1max", THIS_DEVICE], 5, false),
            gives(&[("imac", 2), ("rtx", 2), ("local", 1)])
        );
        // Unlisted: this device goes first, helpers after the listed ones.
        assert_eq!(
            filled(&["imac"], 7, false),
            gives(&[("imac", 2), ("m1max", 2), ("local", 3)])
        );
        // Without an order: this device, then the helper with the most room.
        assert_eq!(filled(&[], 5, false), gives(&[("m1max", 2), ("local", 3)]));
        assert_eq!(
            filled(&order, 4, true),
            gives(&[("rtx", 2), ("m1max", 2), ("local", 0)])
        );
    }

    #[test]
    fn spread_mode_distributes_slices_proportionally_and_falls_back_to_local_when_alone() {
        use crate::node_config::ClusterSpreadMode;

        let model = slice_model(40, 200 * MIB);
        let layout = slice_layout(&model, 8_192, false, Some(10)).unwrap();
        let helpers = vec![offer("helper-a", 6, layout), offer("helper-b", 6, layout)];

        // LocalFirst keeps everything local when local can hold all 10 slices.
        let local_first = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(12, layout),
            "metal",
            &helpers,
            ClusterSpreadMode::LocalFirst,
        )
        .unwrap();
        assert_eq!(local_first.state, QuorumState::Ready);
        assert_eq!(local_first.assignments.len(), 1);
        assert_eq!(local_first.local_slices, 10);

        // Spread distributes proportionally across Local (12) + helper-a (6) + helper-b (6)
        // => 50% local (5 slices), 25% helper-a (3 or 2), 25% helper-b (2 or 3).
        let spread = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(12, layout),
            "metal",
            &helpers,
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(spread.state, QuorumState::Ready);
        assert_eq!(spread.assignments.len(), 3);
        assert_eq!(spread.assignments.last().unwrap().peer_id, None);
        assert_eq!(spread.local_slices, 5);
        assert_eq!(spread.assignments[2].slices, 5);
        assert_eq!(
            spread.assignments[0].slices + spread.assignments[1].slices,
            5
        );
        assert!(spread.assignments[0].slices >= 2 && spread.assignments[1].slices >= 2);
        assert_eq!(spread.tensor_split_weights.iter().sum::<u32>(), 40);
        assert_ne!(spread.plan_fingerprint, local_first.plan_fingerprint);

        // Input order independence in Spread mode.
        let mut reversed = helpers.clone();
        reversed.reverse();
        let spread_rev = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(12, layout),
            "metal",
            &reversed,
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(spread, spread_rev);

        // Extreme asymmetry: huge local (40 slices) + tiny helper (1 slice) still gives
        // helper 1 slice and keeps local >= 1 (9 slices).
        let tiny_helper = vec![offer("tiny", 1, layout)];
        let asym = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(40, layout),
            "metal",
            &tiny_helper,
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(asym.assignments.len(), 2);
        assert_eq!(asym.assignments[0].slices, 1);
        assert_eq!(asym.assignments[1].slices, 9);
        assert_eq!(asym.local_slices, 9);

        // Reverse extreme asymmetry: tiny local (1 slice) + huge helper (40 slices)
        // guarantees local keeps at least 1 slice for the output head.
        let huge_helper = vec![offer("huge", 40, layout)];
        let rev_asym = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(1, layout),
            "metal",
            &huge_helper,
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(rev_asym.assignments.len(), 2);
        assert_eq!(rev_asym.assignments[0].slices, 9);
        assert_eq!(rev_asym.assignments[1].slices, 1);
        assert_eq!(rev_asym.local_slices, 1);

        // More helpers than slices: local gets 1, top (n - 1) helpers get 1 each.
        let two_slice_layout = slice_layout(&model, 8_192, false, Some(2)).unwrap();
        let many_helpers = vec![
            offer("h1", 2, two_slice_layout),
            offer("h2", 2, two_slice_layout),
            offer("h3", 2, two_slice_layout),
        ];
        let tight = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(2),
            local_bytes(2, two_slice_layout),
            "metal",
            &many_helpers,
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(tight.assignments.len(), 2);
        assert_eq!(tight.assignments[0].peer_id.as_deref(), Some("h1"));
        assert_eq!(tight.assignments[0].slices, 1);
        assert_eq!(tight.assignments[1].peer_id, None);
        assert_eq!(tight.assignments[1].slices, 1);

        // Smooth local-only fallback when no helpers are online or required_slices == 1.
        let alone = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(10),
            local_bytes(10, layout),
            "metal",
            &[],
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(alone.assignments.len(), 1);
        assert_eq!(alone.local_slices, 10);

        let one_slice = slice_layout(&model, 8_192, false, Some(1)).unwrap();
        let single = plan_slice_quorum(
            &model,
            8_192,
            false,
            Some(1),
            local_bytes(1, one_slice),
            "metal",
            &[offer("h1", 1, one_slice)],
            ClusterSpreadMode::Spread,
        )
        .unwrap();
        assert_eq!(single.assignments.len(), 1);
        assert_eq!(single.local_slices, 1);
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
                crate::node_config::ClusterSpreadMode::LocalFirst,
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
            crate::node_config::ClusterSpreadMode::LocalFirst,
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
            crate::node_config::ClusterSpreadMode::LocalFirst,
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
            &[helpers[0].clone(), helpers[0].clone()],
            crate::node_config::ClusterSpreadMode::LocalFirst,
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
            crate::node_config::ClusterSpreadMode::LocalFirst,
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

    /// Tensors in file order: (name, dims, GGML type, payload bytes, offset
    /// relative to the data section). The order is deliberately not
    /// canonical: shared tensors sit between blocks, and two block tensors
    /// leave alignment padding (12 and 24 bytes) after them.
    const FRAGMENT_FIXTURE: [(&str, &[u64], u32, u64, u64); 9] = [
        ("token_embd.weight", &[32, 8], 1, 512, 0),
        ("blk.0.attn_norm.weight", &[5], 0, 20, 512),
        ("blk.0.attn_q.weight", &[32, 4], 2, 72, 544),
        ("blk.1.attn_norm.weight", &[8], 0, 32, 640),
        ("output.weight", &[32, 3], 1, 192, 672),
        ("blk.1.attn_q.weight", &[32, 2], 1, 128, 864),
        ("blk.2.ffn_down.weight", &[32, 4], 1, 256, 992),
        ("output_norm.weight", &[32], 0, 128, 1248),
        ("blk.2.attn_norm.weight", &[8], 0, 32, 1376),
    ];
    const FRAGMENT_PADDING_BYTE: u8 = 0xee;

    /// A three-layer GGUF v3 file with distinct bytes in every tensor and
    /// `0xee` in every alignment gap. Returns the bytes and the data offset.
    fn fragment_fixture() -> (Vec<u8>, u64) {
        let mut file = b"GGUF".to_vec();
        file.extend_from_slice(&3_u32.to_le_bytes());
        file.extend_from_slice(&(FRAGMENT_FIXTURE.len() as u64).to_le_bytes());
        file.extend_from_slice(&3_u64.to_le_bytes());
        write_gguf_string(&mut file, "general.architecture");
        file.extend_from_slice(&8_u32.to_le_bytes());
        write_gguf_string(&mut file, "llama");
        write_gguf_u32(&mut file, "llama.block_count", 3);
        write_gguf_u32(&mut file, "llama.embedding_length", 32);
        let mut next = 0_u64;
        for (name, dims, dtype, bytes, offset) in FRAGMENT_FIXTURE {
            assert_eq!(
                offset,
                next.div_ceil(32) * 32,
                "fixture offsets are aligned"
            );
            write_tensor_info(&mut file, name, dims, dtype, offset);
            next = offset + bytes;
        }
        file.resize(file.len().div_ceil(32) * 32, 0);
        let data_offset = file.len() as u64;
        for (index, (_, _, _, bytes, offset)) in FRAGMENT_FIXTURE.into_iter().enumerate() {
            file.resize((data_offset + offset) as usize, FRAGMENT_PADDING_BYTE);
            file.extend((0..bytes).map(|byte| ((index as u64 * 37 + byte * 11) % 251) as u8));
        }
        (file, data_offset)
    }

    fn write_fragment_fixture(
        dir: &tempfile::TempDir,
    ) -> (std::path::PathBuf, Vec<u8>, u64, String) {
        let (bytes, data_offset) = fragment_fixture();
        let path = dir.path().join("fragments.gguf");
        std::fs::write(&path, &bytes).unwrap();
        let cid = hex::encode(Sha256::digest(&bytes));
        (path, bytes, data_offset, cid)
    }

    /// A ready two-slice plan: `helper-a` holds layer 0 and the coordinator
    /// holds layers 1 and 2 plus the shared tensors.
    fn fragment_fixture_plan(path: &Path, cid: &str, helper: &str) -> SliceQuorumPlan {
        let spec = inspect_gguf_shard_spec(path, cid.to_string(), "fixture".into()).unwrap();
        assert_eq!(spec.layer_weight_bytes, [92, 160, 288]);
        assert_eq!(
            (spec.model.embedding_bytes, spec.model.lm_head_bytes),
            (512, 320)
        );
        let layout = slice_layout(&spec, 0, false, Some(2)).unwrap();
        assert_eq!(layout.slice_bytes, 493, "448 bytes of layers 1..3 plus 10%");
        plan_slice_quorum(
            &spec,
            0,
            false,
            Some(2),
            layout.coordinator_overhead_bytes + layout.slice_bytes,
            "metal",
            &[HelperSliceOffer {
                peer_id: helper.to_string(),
                usable_bytes: layout.slice_bytes,
                backend: "cuda".into(),
            }],
            crate::node_config::ClusterSpreadMode::LocalFirst,
        )
        .unwrap()
    }

    fn range(offset: u64, len: u64) -> FileByteRange {
        FileByteRange { offset, len }
    }

    #[test]
    fn fragment_layout_covers_every_tensor_exactly_once_without_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let (path, bytes, d, cid) = write_fragment_fixture(&dir);
        let layout = inspect_gguf_fragment_layout(&path, &cid).unwrap();
        assert_eq!(
            (
                layout.architecture.as_str(),
                layout.alignment,
                layout.data_offset
            ),
            ("llama", 32, d)
        );
        assert_eq!(layout.file_size_bytes, bytes.len() as u64);
        assert!(!layout.has_digests());

        // Golden extents: header is the exact file prefix, padding is in no
        // fragment, and only exactly adjacent tensors coalesce.
        assert_eq!(layout.header.ranges, [range(0, d)]);
        assert!(layout.header.tensors.is_empty());
        assert_eq!(
            layout.shared.ranges,
            [range(d, 512), range(d + 672, 192), range(d + 1248, 128)]
        );
        let ranges: Vec<_> = layout.layers.iter().map(|f| f.ranges.clone()).collect();
        assert_eq!(
            ranges,
            [
                vec![range(d + 512, 20), range(d + 544, 72)],
                vec![range(d + 640, 32), range(d + 864, 128)],
                vec![range(d + 992, 256), range(d + 1376, 32)],
            ]
        );
        let lens: Vec<_> = layout.fragments().map(|f| f.byte_len).collect();
        assert_eq!(lens, [d, 832, 92, 160, 288]);
        for (layer, fragment) in layout.layers.iter().enumerate() {
            assert_eq!(
                fragment.kind,
                FragmentKind::Block {
                    layer: layer as u32
                }
            );
            assert!(fragment
                .tensors
                .iter()
                .all(|tensor| tensor.name.starts_with(&format!("blk.{layer}."))));
        }

        // Every tensor appears once, at its exact extent.
        let mut listed: Vec<_> = layout
            .fragments()
            .flat_map(|f| f.tensors.iter())
            .map(|t| (t.name.as_str(), t.offset - d, t.len))
            .collect();
        listed.sort_unstable_by_key(|(_, offset, _)| *offset);
        let expected: Vec<_> = FRAGMENT_FIXTURE
            .iter()
            .map(|(name, _, _, len, offset)| (*name, *offset, *len))
            .collect();
        assert_eq!(listed, expected);

        // No byte is in two fragments; the only uncovered bytes are padding.
        let mut all: Vec<_> = layout
            .fragments()
            .flat_map(|f| f.ranges.iter().copied())
            .collect();
        all.sort_unstable_by_key(|r| r.offset);
        assert_eq!(all.first().unwrap().offset, 0);
        assert_eq!(all.last().unwrap().end(), bytes.len() as u64);
        let gaps: Vec<_> = all
            .windows(2)
            .filter(|pair| pair[0].end() != pair[1].offset)
            .map(|pair| {
                assert!(pair[0].end() < pair[1].offset, "fragments overlap");
                pair[0].end()..pair[1].offset
            })
            .collect();
        assert_eq!(gaps, [d + 532..d + 544, d + 616..d + 640]);
        for gap in gaps {
            assert!(bytes[gap.start as usize..gap.end as usize]
                .iter()
                .all(|byte| *byte == FRAGMENT_PADDING_BYTE));
        }

        // A block without tensors cannot be fragmented.
        let (mut missing, _) = fragment_fixture();
        let at = missing
            .windows(17)
            .position(|w| w == b"llama.block_count")
            .unwrap();
        // The key is followed by its u32 type tag, then the value.
        missing[at + 21..at + 25].copy_from_slice(&4_u32.to_le_bytes());
        std::fs::write(&path, &missing).unwrap();
        let error = inspect_gguf_fragment_layout(&path, &cid).unwrap_err();
        assert!(error.to_string().contains("layer 3 has no tensors"));
        assert!(inspect_gguf_fragment_layout(&path, "not-a-cid").is_err());
    }

    #[test]
    fn manifest_pairs_one_to_one_with_a_ready_slice_plan() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, d, cid) = write_fragment_fixture(&dir);
        let plan = fragment_fixture_plan(&path, &cid, "helper-a");
        assert_eq!(plan.state, QuorumState::Ready);
        let layout = inspect_gguf_fragment_layout(&path, &cid).unwrap();
        let manifest = build_fragment_manifest(&layout, &plan).unwrap();

        assert_eq!(manifest.assignments.len(), plan.assignments.len());
        for (fragments, device) in manifest.assignments.iter().zip(&plan.assignments) {
            assert_eq!(fragments.coordinator, device.peer_id.is_none());
            assert_eq!(
                (fragments.layer_start, fragments.layer_end),
                (device.layer_start, device.layer_end)
            );
            assert_eq!(fragments.slice_end - fragments.slice_start, device.slices);
        }
        assert_eq!(
            manifest.assignments,
            [
                AssignmentFragments {
                    coordinator: false,
                    slice_start: 0,
                    slice_end: 1,
                    layer_start: 0,
                    layer_end: 1,
                    fragment_bytes: 92,
                },
                AssignmentFragments {
                    coordinator: true,
                    slice_start: 1,
                    slice_end: 2,
                    layer_start: 1,
                    layer_end: 3,
                    fragment_bytes: 448 + d + 832,
                },
            ]
        );
        assert_eq!(
            manifest.slices,
            [
                SliceFragmentSpec {
                    slice_index: 0,
                    layer_start: 0,
                    layer_end: 1,
                    ranges: vec![range(d + 512, 20), range(d + 544, 72)],
                    byte_len: 92,
                },
                // Layer 1's attn_q and layer 2's ffn_down are adjacent.
                SliceFragmentSpec {
                    slice_index: 1,
                    layer_start: 1,
                    layer_end: 3,
                    ranges: vec![range(d + 640, 32), range(d + 864, 384), range(d + 1376, 32)],
                    byte_len: 448,
                },
            ]
        );
        assert_eq!(
            (
                manifest.required_slices,
                manifest.slice_bytes,
                manifest.total_layers
            ),
            (2, 493, 3)
        );
        assert_eq!(manifest.slice_target_bytes, DEFAULT_SLICE_TARGET_BYTES);
        assert_eq!(
            manifest.plan_fingerprint_hex,
            hex::encode(plan.plan_fingerprint)
        );
        let kinds = |index| {
            manifest
                .assignment_fragments(index)
                .unwrap()
                .iter()
                .map(|f| f.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(kinds(0), [FragmentKind::Block { layer: 0 }]);
        assert_eq!(
            kinds(1),
            [
                FragmentKind::Header,
                FragmentKind::Shared,
                FragmentKind::Block { layer: 1 },
                FragmentKind::Block { layer: 2 },
            ]
        );
        assert!(manifest.assignment_fragments(2).is_none());
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(!json.contains("helper-a"), "peer IDs stay out of manifests");

        // Plans that do not pair with this layout are refused.
        let mut waiting = plan.clone();
        waiting.state = QuorumState::Waiting { missing_slices: 1 };
        assert!(build_fragment_manifest(&layout, &waiting).is_err());
        let mut stale = plan.clone();
        stale.assignments[0].peer_id = Some("helper-b".into());
        assert!(
            build_fragment_manifest(&layout, &stale).is_err(),
            "fingerprint"
        );
        let mut other_model = layout.clone();
        other_model.model_cid_hex = "f".repeat(64);
        assert!(build_fragment_manifest(&other_model, &plan).is_err());

        // A receiver rejects any manifest that breaks an invariant.
        manifest.validate().unwrap();
        let broken = |edit: &dyn Fn(&mut ModelFragmentManifest)| {
            let mut copy = manifest.clone();
            edit(&mut copy);
            copy.validate().is_err()
        };
        assert!(broken(&|m| m.slices[1].ranges[1].len -= 1));
        assert!(broken(&|m| m.layers[0].tensors[1].offset = d + 640));
        assert!(broken(
            &|m| m.layers[0].tensors[1].name = "blk.1.attn_q.weight".into()
        ));
        assert!(broken(&|m| m.shared.ranges.reverse()));
        assert!(broken(&|m| m.header.ranges[0].len -= 32));
        assert!(broken(&|m| m.assignments[0].coordinator = true));
        assert!(broken(&|m| m.assignments[1].fragment_bytes -= 1));
        assert!(broken(&|m| m.assignments.truncate(1)));
        assert!(broken(&|m| m.layers.truncate(2)));
        assert!(broken(&|m| m.file_size_bytes = d + 1000));
        assert!(broken(&|m| m.model_cid_hex.make_ascii_uppercase()));
        // Each of these keeps every extent, range and total consistent, so only
        // the named check can reject it.
        let refusal = |edit: &dyn Fn(&mut ModelFragmentManifest)| {
            let mut copy = manifest.clone();
            edit(&mut copy);
            copy.validate().unwrap_err().to_string()
        };
        let duplicate = refusal(&|m| m.layers[2].tensors[1].name = "blk.2.ffn_down.weight".into());
        assert!(duplicate.contains("tensor name twice"), "{duplicate}");
        let overlong = refusal(&|m| {
            m.layers[2].tensors[1].name = format!("blk.2.{}", "x".repeat(GGML_MAX_NAME_BYTES - 6));
        });
        assert!(overlong.contains("invalid tensor extent"), "{overlong}");
        // The last tensor moved one alignment unit later, inside a larger
        // file: nothing overlaps, but the data section has a gap.
        let gap = refusal(&|m| {
            m.file_size_bytes += 64;
            m.layers[2].tensors[1].offset += 32;
            m.layers[2].ranges[1].offset += 32;
            m.slices[1].ranges[2].offset += 32;
        });
        assert!(gap.contains("do not tile"), "{gap}");
    }

    #[test]
    fn sealed_fragment_digests_match_sha256_of_the_exact_file_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (path, bytes, d, cid) = write_fragment_fixture(&dir);
        let sealed = seal_gguf_fragment_layout(&path, &cid.to_ascii_uppercase()).unwrap();
        let sealed = sealed.layout();
        assert!(sealed.has_digests());
        assert_eq!(sealed.model_cid_hex, cid);
        for fragment in sealed.fragments() {
            let mut hasher = Sha256::new();
            for range in &fragment.ranges {
                hasher.update(&bytes[range.offset as usize..range.end() as usize]);
            }
            let expected: [u8; 32] = hasher.finalize().into();
            assert_eq!(fragment.sha256_hex, Some(hex::encode(expected)));
            assert_eq!(fragment.content_id(), Some(expected));
        }
        let header: [u8; 32] = Sha256::digest(&bytes[..d as usize]).into();
        assert_eq!(sealed.header.content_id(), Some(header));
        // Hashing does not depend on how reads are chunked.
        let unsealed = inspect_gguf_fragment_layout(&path, &cid).unwrap();
        let hash = |reader: &mut dyn Read, start: u64, prefix: Sha256| {
            hash_fragment_streams(&mut &mut *reader, &unsealed, start, prefix).unwrap()
        };
        let digests = hash(&mut std::io::Cursor::new(&bytes), 0, Sha256::new());
        let mut trickle = TrickleReader(std::io::Cursor::new(&bytes));
        assert_eq!(hash(&mut trickle, 0, Sha256::new()), digests);
        // Resuming inside the header with its prefix already hashed, as
        // sealing does after the parser, gives the same digests.
        let parsed = 100;
        let mut prefix = Sha256::new();
        prefix.update(&bytes[..parsed]);
        let mut rest = std::io::Cursor::new(&bytes[parsed..]);
        assert_eq!(hash(&mut rest, parsed as u64, prefix), digests);
        let mut resealed = unsealed.clone();
        for (fragment, digest) in resealed.fragments_mut().zip(&digests) {
            fragment.sha256_hex = Some(hex::encode(digest));
        }
        assert_eq!(resealed, *sealed);

        // Metadata the parser skips is read and hashed, not sought past: this
        // fixture's tokenizer array is skipped, yet its CID still matches.
        let skipping = gguf_tensor_fixture(640);
        let skipping_path = dir.path().join("skipping.gguf");
        std::fs::write(&skipping_path, &skipping).unwrap();
        let skipping_cid = hex::encode(Sha256::digest(&skipping));
        let sealed_skipping = seal_gguf_fragment_layout(&skipping_path, &skipping_cid).unwrap();
        let header_end = sealed_skipping.layout().data_offset as usize;
        let header: [u8; 32] = Sha256::digest(&skipping[..header_end]).into();
        assert_eq!(sealed_skipping.layout().header.content_id(), Some(header));

        // A file that is not the CID's revision never yields digests.
        let error = seal_gguf_fragment_layout(&path, &"0".repeat(64)).unwrap_err();
        assert!(error.to_string().contains("does not match model CID"));
        let mut tampered = bytes.clone();
        tampered[(d + 1000) as usize] ^= 1;
        std::fs::write(&path, &tampered).unwrap();
        assert!(seal_gguf_fragment_layout(&path, &cid).is_err());
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(seal_gguf_fragment_layout(&path, &cid).is_err(), "truncated");
    }

    /// Returns at most seven bytes per read, so ranges straddle many chunks.
    struct TrickleReader<R>(R);

    impl<R: Read> Read for TrickleReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let len = buf.len().min(7);
            self.0.read(&mut buf[..len])
        }
    }

    #[test]
    fn manifest_digest_is_deterministic_and_binds_every_range() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _, cid) = write_fragment_fixture(&dir);
        let plan = fragment_fixture_plan(&path, &cid, "helper-a");
        let build = || {
            let sealed = seal_gguf_fragment_layout(&path, &cid).unwrap();
            sealed.manifest_for(&plan).unwrap().manifest().clone()
        };
        let manifest = build();
        let digest = manifest.digest().unwrap();
        assert_eq!(build().digest().unwrap(), digest);
        let decoded: ModelFragmentManifest =
            serde_json::from_slice(&serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_eq!(decoded.digest().unwrap(), digest);
        // Golden: a change to this value is a wire-format change and needs a
        // new FRAGMENT_MANIFEST_SCHEMA_VERSION.
        assert_eq!(
            hex::encode(digest),
            "06f898760e8c777f31d0d974e8775956a9f3f912cd23c22b1504ba07f89a8b78"
        );

        let other_helper = fragment_fixture_plan(&path, &cid, "helper-b");
        let sealed = seal_gguf_fragment_layout(&path, &cid).unwrap();
        let rebound = sealed.manifest_for(&other_helper).unwrap();
        assert_ne!(
            rebound.manifest().digest().unwrap(),
            digest,
            "bound to the plan"
        );
        let mut moved = manifest.clone();
        moved.layers[2].ranges[1].offset += 1;
        assert_ne!(moved.digest().unwrap(), digest);
        let mut redigested = manifest.clone();
        redigested.layers[1].sha256_hex = Some("0".repeat(64));
        assert_ne!(redigested.digest().unwrap(), digest);
    }

    #[test]
    fn signed_manifest_verifies_only_for_the_trusted_coordinator() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _, cid) = write_fragment_fixture(&dir);
        let plan = fragment_fixture_plan(&path, &cid, "helper-a");
        let sealed = seal_gguf_fragment_layout(&path, &cid).unwrap();
        let manifest = sealed.manifest_for(&plan).unwrap();
        assert_eq!(
            *manifest.manifest(),
            build_fragment_manifest(sealed.layout(), &plan).unwrap()
        );
        let coordinator = NodeIdentity::generate();
        let trusted = hex::encode(coordinator.peer_id_bytes());
        let signed = sign_fragment_manifest(&coordinator, manifest.clone()).unwrap();
        verify_fragment_manifest(&signed, &trusted).unwrap();
        let decoded: SignedModelFragmentManifest =
            serde_json::from_str(&serde_json::to_string(&signed).unwrap()).unwrap();
        verify_fragment_manifest(&decoded, &trusted).unwrap();

        let intruder = NodeIdentity::generate();
        let impostor = sign_fragment_manifest(&intruder, manifest.clone()).unwrap();
        assert!(verify_fragment_manifest(&impostor, &trusted).is_err());
        let mut relabeled = impostor.clone();
        relabeled.signer_pubkey_hex.clone_from(&trusted);
        assert!(verify_fragment_manifest(&relabeled, &trusted).is_err());
        assert!(verify_fragment_manifest(&signed, &hex::encode(intruder.peer_id_bytes())).is_err());

        let mut tampered = signed.clone();
        tampered.manifest.layers[0].ranges[0].len += 1;
        assert!(verify_fragment_manifest(&tampered, &trusted).is_err());
        let mut swapped = signed.clone();
        swapped.manifest.layers[2].sha256_hex = signed.manifest.layers[1].sha256_hex.clone();
        assert!(verify_fragment_manifest(&swapped, &trusted).is_err());
        // Signing takes only a `SealedFragmentManifest`, which nothing but
        // a sealed layout builds (the type's `compile_fail` doctest).
    }

    /// Serves `before` until the first seek, then `after`: a file replaced
    /// between parsing its header and rewinding to hash it.
    struct ReplacedOnSeek {
        before: std::io::Cursor<Vec<u8>>,
        after: std::io::Cursor<Vec<u8>>,
        replaced: bool,
    }

    impl Read for ReplacedOnSeek {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.replaced {
                self.after.read(buf)
            } else {
                self.before.read(buf)
            }
        }
    }

    impl Seek for ReplacedOnSeek {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.replaced = true;
            self.after.seek(position)
        }
    }

    #[test]
    fn sealing_hashes_the_header_it_parsed_without_rewinding() {
        let (genuine, _) = fragment_fixture();
        let size = genuine.len() as u64;
        let cid = hex::encode(Sha256::digest(&genuine));
        // A same-size forgery that moves each norm into the other layer.
        let mut forged = genuine.clone();
        for name in [b"blk.1.attn_norm.weight", b"blk.2.attn_norm.weight"] {
            let at = genuine.windows(name.len()).position(|w| w == name).unwrap();
            forged[at + 4] = if name[4] == b'1' { b'2' } else { b'1' };
        }
        let layout_of = |bytes: &[u8]| {
            let mut reader =
                GgufHeaderReader::new(std::io::Cursor::new(bytes.to_vec()), size, false);
            fragment_layout(read_gguf_header(&mut reader).unwrap(), cid.clone()).unwrap()
        };
        assert_ne!(layout_of(&forged), layout_of(&genuine));

        // Parsing the forgery and then rewinding onto the genuine bytes would
        // pass the CID check with the forged extents. One forward pass hashes
        // the forged header instead.
        let mut swapped = ReplacedOnSeek {
            before: std::io::Cursor::new(forged),
            after: std::io::Cursor::new(genuine.clone()),
            replaced: false,
        };
        let error =
            seal_fragment_layout(GgufHeaderReader::new(&mut swapped, size, true), cid.clone())
                .unwrap_err();
        assert!(error.to_string().contains("does not match model CID"));
        assert!(!swapped.replaced, "sealing never seeks");

        let mut honest = ReplacedOnSeek {
            before: std::io::Cursor::new(genuine.clone()),
            after: std::io::Cursor::new(Vec::new()),
            replaced: false,
        };
        let sealed =
            seal_fragment_layout(GgufHeaderReader::new(&mut honest, size, true), cid.clone())
                .unwrap();
        assert!(!honest.replaced);
        assert_eq!(sealed.layout().layers, {
            let mut expected = layout_of(&genuine);
            let mut plain = std::io::Cursor::new(&genuine);
            let digests = hash_fragment_streams(&mut plain, &expected, 0, Sha256::new()).unwrap();
            for (fragment, digest) in expected.fragments_mut().zip(digests) {
                fragment.sha256_hex = Some(hex::encode(digest));
            }
            expected.layers
        });
    }

    /// Two 64-byte F32 tensors with the given names and data offsets, and an
    /// optional `general.alignment` entry (GGUF type tag, value bytes).
    fn two_tensor_gguf(alignment: Option<(u32, &[u8])>, tensors: [(&str, u64); 2]) -> Vec<u8> {
        let mut file = b"GGUF".to_vec();
        file.extend_from_slice(&3_u32.to_le_bytes());
        file.extend_from_slice(&2_u64.to_le_bytes());
        file.extend_from_slice(&(2 + u64::from(alignment.is_some())).to_le_bytes());
        write_gguf_string(&mut file, "general.architecture");
        file.extend_from_slice(&8_u32.to_le_bytes());
        write_gguf_string(&mut file, "llama");
        write_gguf_u32(&mut file, "llama.block_count", 1);
        if let Some((kind, value)) = alignment {
            write_gguf_string(&mut file, "general.alignment");
            file.extend_from_slice(&kind.to_le_bytes());
            file.extend_from_slice(value);
        }
        for (name, offset) in tensors {
            write_tensor_info(&mut file, name, &[16], 0, offset);
        }
        file.resize(file.len().div_ceil(64) * 64 + 256, 0x5a);
        file
    }

    const TWO_TENSORS: [(&str, u64); 2] =
        [("token_embd.weight", 0), ("blk.0.attn_norm.weight", 64)];

    #[test]
    fn gguf_alignment_tensor_order_and_names_follow_ggml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("table.gguf");
        let inspect = |bytes: Vec<u8>| {
            std::fs::write(&path, bytes).unwrap();
            inspect_gguf_fragment_layout(&path, &"d".repeat(64))
        };
        assert_eq!(
            inspect(two_tensor_gguf(None, TWO_TENSORS))
                .unwrap()
                .alignment,
            32
        );
        for alignment in [32_u32, 64] {
            let layout = inspect(two_tensor_gguf(
                Some((4, &alignment.to_le_bytes())),
                TWO_TENSORS,
            ))
            .unwrap();
            assert_eq!(layout.alignment, u64::from(alignment));
        }
        // ggml accepts general.alignment only as a u32 power of two.
        for (kind, value) in [
            (10_u32, &32_u64.to_le_bytes()[..]),
            (2, &32_u16.to_le_bytes()[..]),
            (5, &32_i32.to_le_bytes()[..]),
            (4, &48_u32.to_le_bytes()[..]),
            (4, &0_u32.to_le_bytes()[..]),
        ] {
            assert!(
                inspect(two_tensor_gguf(Some((kind, value)), TWO_TENSORS)).is_err(),
                "alignment of type {kind}"
            );
        }

        // Each tensor must start where the previous padded one ends, in
        // table order: a reordered table or a gap fails even without overlap.
        let reordered = [("token_embd.weight", 64), ("blk.0.attn_norm.weight", 0)];
        let error = inspect(two_tensor_gguf(None, reordered)).unwrap_err();
        assert!(error.to_string().contains("has offset 64, expected 0"));
        let gap = [("token_embd.weight", 0), ("blk.0.attn_norm.weight", 128)];
        let error = inspect(two_tensor_gguf(None, gap)).unwrap_err();
        assert!(error.to_string().contains("has offset 128, expected 64"));
        std::fs::write(&path, two_tensor_gguf(None, reordered)).unwrap();
        assert!(inspect_gguf_shard_spec(&path, "d".repeat(64), "m".into()).is_err());

        // Names are unique and shorter than GGML_MAX_NAME.
        let duplicate = [
            ("blk.0.attn_norm.weight", 0),
            ("blk.0.attn_norm.weight", 64),
        ];
        let error = inspect(two_tensor_gguf(None, duplicate)).unwrap_err();
        assert!(error.to_string().contains("duplicate GGUF tensor name"));
        for (len, ok) in [
            (GGML_MAX_NAME_BYTES - 1, true),
            (GGML_MAX_NAME_BYTES, false),
        ] {
            let name = format!("blk.0.{}", "x".repeat(len - 6));
            let tensors = [("token_embd.weight", 0), (name.as_str(), 64)];
            assert_eq!(
                inspect(two_tensor_gguf(None, tensors)).is_ok(),
                ok,
                "{len}-byte name"
            );
        }
    }

    /// Gate M3 smoke test on a real model:
    /// `LUCID_FRAGMENT_GGUF=/path/model.gguf cargo test -p lucidd --lib
    /// real_gguf -- --ignored --nocapture`. Also seals the file (one full
    /// read) when `LUCID_FRAGMENT_SEAL=1`.
    #[test]
    #[ignore = "needs LUCID_FRAGMENT_GGUF pointing at a real GGUF"]
    fn real_gguf_fragment_layout_tiles_its_data_section() {
        let path = std::path::PathBuf::from(
            std::env::var("LUCID_FRAGMENT_GGUF").expect("set LUCID_FRAGMENT_GGUF"),
        );
        let started = std::time::Instant::now();
        let layout = inspect_gguf_fragment_layout(&path, &"0".repeat(64)).unwrap();
        let mut extents: Vec<_> = layout
            .fragments()
            .flat_map(|fragment| &fragment.tensors)
            .map(|tensor| (tensor.offset, tensor.len))
            .collect();
        extents.sort_unstable();
        let mut expected = layout.data_offset;
        for (offset, len) in &extents {
            assert_eq!(*offset, expected);
            expected = offset + len.div_ceil(layout.alignment) * layout.alignment;
        }
        let (last_offset, last_len) = extents.last().unwrap();
        assert!(last_offset + last_len <= layout.file_size_bytes);
        println!(
            "{}: {} layers, {} tensors, header {} B, shared {} B, inspected in {:?}",
            layout.architecture,
            layout.layers.len(),
            extents.len(),
            layout.header.byte_len,
            layout.shared.byte_len,
            started.elapsed()
        );
        if std::env::var("LUCID_FRAGMENT_SEAL").as_deref() == Ok("1") {
            let started = std::time::Instant::now();
            let mut file = File::open(&path).unwrap();
            let mut hasher = Sha256::new();
            std::io::copy(&mut file, &mut hasher).unwrap();
            let cid = hex::encode(hasher.finalize());
            let sealed = seal_gguf_fragment_layout(&path, &cid).unwrap();
            let mut unsealed = sealed.layout().clone();
            for fragment in unsealed.fragments_mut() {
                fragment.sha256_hex = None;
            }
            assert_eq!(unsealed.model_cid_hex, cid);
            assert_eq!(
                (unsealed.header, unsealed.shared, unsealed.layers),
                (layout.header, layout.shared, layout.layers)
            );
            println!("sealed {cid} in {:?}", started.elapsed());
        }
    }

    #[test]
    fn manifest_construction_bounds_counts_before_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _, _, cid) = write_fragment_fixture(&dir);
        let plan = fragment_fixture_plan(&path, &cid, "helper-a");
        let layout = inspect_gguf_fragment_layout(&path, &cid).unwrap();

        // `required_slices` is outside the plan fingerprint. Three billion
        // slices whose boundaries still land on the plan's layer ranges would
        // otherwise size the per-slice vector.
        let mut huge = plan.clone();
        huge.required_slices = 3_000_000_000;
        huge.assignments[0].slices = 1_000_000_000;
        huge.assignments[1].slices = 2_000_000_000;
        assert_eq!(slice_fingerprint(&huge).unwrap(), plan.plan_fingerprint);
        assert_eq!(layer_boundary(1_000_000_000, 3, 3_000_000_000), 1);
        let error = build_fragment_manifest(&layout, &huge).unwrap_err();
        assert!(error.to_string().contains("does not cover"), "{error}");

        let mut crowded = plan.clone();
        crowded.assignments = std::iter::repeat_n(plan.assignments[0].clone(), MAX_SHARD_STAGES)
            .chain(std::iter::once(plan.assignments[1].clone()))
            .collect();
        crowded.plan_fingerprint = slice_fingerprint(&crowded).unwrap();
        let error = build_fragment_manifest(&layout, &crowded).unwrap_err();
        assert!(error.to_string().contains("1..=16 devices"), "{error}");

        // Received manifests are bounded the same way before any work.
        let manifest = build_fragment_manifest(&layout, &plan).unwrap();
        let mut oversized = manifest.clone();
        oversized.required_slices = u32::MAX;
        let error = oversized.validate().unwrap_err();
        assert!(
            error.to_string().contains("one entry per plan slice"),
            "{error}"
        );
        let mut many = manifest.clone();
        many.assignments = vec![manifest.assignments[0].clone(); MAX_SHARD_STAGES + 1];
        let error = many.validate().unwrap_err();
        assert!(error.to_string().contains("assignment count"), "{error}");
    }

    #[test]
    fn rejects_qwen3vl_gguf_without_rope_dimension_sections() {
        fn build_qwen3vl_gguf(include_rope_sections: bool) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"GGUF");
            bytes.extend_from_slice(&3_u32.to_le_bytes());
            bytes.extend_from_slice(&0_u64.to_le_bytes()); // tensor_count
            let kv_count: u64 = if include_rope_sections { 3 } else { 2 };
            bytes.extend_from_slice(&kv_count.to_le_bytes());
            let push_str = |buf: &mut Vec<u8>, s: &str| {
                buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
            };
            push_str(&mut bytes, "general.architecture");
            bytes.extend_from_slice(&8_u32.to_le_bytes());
            push_str(&mut bytes, "qwen3vl");

            push_str(&mut bytes, "qwen3vl.block_count");
            bytes.extend_from_slice(&4_u32.to_le_bytes());
            bytes.extend_from_slice(&36_u32.to_le_bytes());

            if include_rope_sections {
                push_str(&mut bytes, "qwen3vl.rope.dimension_sections");
                bytes.extend_from_slice(&9_u32.to_le_bytes()); // array
                bytes.extend_from_slice(&5_u32.to_le_bytes()); // i32
                bytes.extend_from_slice(&3_u64.to_le_bytes());
                for section in [24_i32, 20, 20] {
                    bytes.extend_from_slice(&section.to_le_bytes());
                }
            }
            bytes
        }

        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("ollama-qwen3vl.gguf");
        std::fs::write(&bad_path, build_qwen3vl_gguf(false)).unwrap();
        let reason = gguf_llama_cpp_incompatibility(&bad_path)
            .expect("qwen3vl without rope.dimension_sections must be flagged");
        assert!(
            reason.contains("qwen3vl.rope.dimension_sections"),
            "{reason}"
        );
        assert!(inspect_gguf_shard_metadata(&bad_path).is_err());

        let good_path = dir.path().join("llamacpp-qwen3vl.gguf");
        std::fs::write(&good_path, build_qwen3vl_gguf(true)).unwrap();
        assert_eq!(gguf_llama_cpp_incompatibility(&good_path), None);
    }

    #[test]
    fn qwen4exp_lazy_per_layer_token_embd_does_not_inflate_coordinator_output_bytes() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GGUF");
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        bytes.extend_from_slice(&3_u64.to_le_bytes()); // tensor_count
        bytes.extend_from_slice(&2_u64.to_le_bytes()); // kv_count
        write_gguf_string(&mut bytes, "general.architecture");
        bytes.extend_from_slice(&8_u32.to_le_bytes());
        write_gguf_string(&mut bytes, "qwen4exp");
        write_gguf_string(&mut bytes, "qwen4exp.block_count");
        bytes.extend_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());

        // 1. blk.0.attn_q.weight: 64 bytes (16 f32) at offset 0
        write_tensor_info(&mut bytes, "blk.0.attn_q.weight", &[16], 0, 0);
        // 2. output.weight: 128 bytes (32 f32) at offset 64
        write_tensor_info(&mut bytes, "output.weight", &[32], 0, 64);
        // 3. per_layer_token_embd.weight: 256 MiB lazy mmap table (F32: 1024 x 65536)
        let ple_offset = 192_u64;
        let ple_bytes = 256_u64 * 1024 * 1024;
        write_tensor_info(
            &mut bytes,
            "per_layer_token_embd.weight",
            &[1024, 65536],
            0,
            ple_offset,
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Qwen4-35B-A3B.gguf");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = std::io::BufWriter::new(file);
        std::io::Write::write_all(&mut writer, &bytes).unwrap();
        let header_end = bytes.len() as u64;
        let data_offset = header_end.div_ceil(GGUF_DEFAULT_ALIGNMENT) * GGUF_DEFAULT_ALIGNMENT;
        let file = writer.into_inner().unwrap();
        file.set_len(data_offset + ple_offset + ple_bytes).unwrap();

        let spec = inspect_gguf_shard_spec(&path, "cid".into(), "Qwen4-35B-A3B".into())
            .expect("qwen4exp GGUF should inspect cleanly");
        assert_eq!(spec.model.lm_head_bytes, 128);
        assert_eq!(spec.model.embedding_bytes, 128 * 1024 * 1024);
    }

    #[test]
    fn fnv1a_64_matches_standard_test_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn trusted_hydration_url_and_ssrf_guard_rejects_unsafe_targets() {
        assert!(validate_trusted_hydration_url(
            "https://huggingface.co/ggml-org/Qwen4-35B-A3B-GGUF/resolve/deadbeef/model.gguf"
        )
        .is_ok());
        assert!(validate_trusted_hydration_url(
            "https://cas-bridge.xethub.hf.co/xet-bridge-us/blob"
        )
        .is_ok());
        // Reject HTTP, non-443 ports, credentials, raw IPs, local & untrusted domains.
        assert!(validate_trusted_hydration_url("http://huggingface.co/a/b").is_err());
        assert!(validate_trusted_hydration_url("https://huggingface.co:8443/a/b").is_err());
        assert!(validate_trusted_hydration_url("https://user:pass@huggingface.co/a/b").is_err());
        assert!(validate_trusted_hydration_url("https://127.0.0.1/model.gguf").is_err());
        assert!(validate_trusted_hydration_url("https://localhost/model.gguf").is_err());
        assert!(validate_trusted_hydration_url("https://evil.example.com/model.gguf").is_err());

        // SSRF IP classification
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_public_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("10.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("192.168.1.5".parse().unwrap()));
        assert!(!is_public_ip("172.16.0.2".parse().unwrap()));
        assert!(!is_public_ip("100.64.0.1".parse().unwrap()));
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("fc00::1".parse().unwrap()));
        assert!(!is_public_ip("fe80::1".parse().unwrap()));
    }

    #[test]
    fn slice_hydration_manifest_signs_verifies_and_rejects_tampering() {
        let coord = NodeIdentity::generate();
        let helper = NodeIdentity::generate();
        let other = NodeIdentity::generate();
        let coord_peer = crate::cluster::offer::peer_id_of(&coord);
        let helper_peer = crate::cluster::offer::peer_id_of(&helper);
        let other_peer = crate::cluster::offer::peer_id_of(&other);

        let now = 1_800_000_000_000_u64;
        let index = CachedModelTensorIndex {
            schema_version: SLICE_HYDRATION_SCHEMA_VERSION,
            model_cid_hex: "a".repeat(64),
            file_size_bytes: 2 * 1024 * 1024,
            total_layers: 4,
            tensors: vec![
                SliceTensorEntry {
                    name: "blk.0.attn_q.weight".into(),
                    layer: 0,
                    offset: 4096,
                    size: 256 * 1024,
                    sha256_hex: "b".repeat(64),
                    fnv64_hex: None,
                },
                // Too large for the tunnel to skip, so never copied ahead.
                SliceTensorEntry {
                    name: "blk.1.ffn_down_exps.weight".into(),
                    layer: 1,
                    offset: 1024 * 1024,
                    size: 600 * 1024 * 1024,
                    sha256_hex: "e".repeat(64),
                    fnv64_hex: None,
                },
                SliceTensorEntry {
                    name: "blk.2.attn_q.weight".into(),
                    layer: 2,
                    offset: 512 * 1024,
                    size: 256 * 1024,
                    sha256_hex: "c".repeat(64),
                    fnv64_hex: None,
                },
            ],
        };
        let manifest = build_slice_hydration_manifest(
            &index,
            &coord_peer.to_string(),
            &helper_peer.to_string(),
            0,
            2,
            Some("https://huggingface.co/ggml-org/demo/resolve/abc/demo.gguf".into()),
            now,
        )
        .unwrap();
        assert_eq!(manifest.tensors.len(), 1);
        assert_eq!(manifest.tensors[0].name, "blk.0.attn_q.weight");

        let signed = sign_slice_hydration_manifest(&coord, manifest).unwrap();
        assert!(
            verify_slice_hydration_manifest(&signed, &coord_peer, &helper_peer, now + 1000).is_ok()
        );

        // Wrong coordinator or helper peer rejected
        assert!(
            verify_slice_hydration_manifest(&signed, &other_peer, &helper_peer, now + 1000)
                .is_err()
        );
        assert!(
            verify_slice_hydration_manifest(&signed, &coord_peer, &other_peer, now + 1000).is_err()
        );

        // Expired manifest rejected
        assert!(verify_slice_hydration_manifest(
            &signed,
            &coord_peer,
            &helper_peer,
            now + SLICE_HYDRATION_MAX_TTL_MS + 1
        )
        .is_err());

        // Tampered tensor digest rejected
        let mut tampered = signed.clone();
        tampered.manifest.tensors[0].sha256_hex = "d".repeat(64);
        assert!(
            verify_slice_hydration_manifest(&tampered, &coord_peer, &helper_peer, now + 1000)
                .is_err()
        );
    }
}
