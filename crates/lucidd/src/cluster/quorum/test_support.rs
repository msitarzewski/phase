// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test doubles for the slice-quorum engine, shared by the cluster, router,
//! worker and HTTP test suites.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use phase_identity::NodeIdentity;
use phase_net::{CapacityOfferReply, PeerId, CAPACITY_OFFER_RATE_LIMITED_REASON};

use super::{
    ModelSource, OfferTransport, QuorumEngine, QuorumHandle, QuorumSettings, SliceableModel,
};
use crate::cluster::offer::{
    build_capacity_offer, peer_id_of, CapacityOfferRequest, HelperCapacity, OfferContext,
    HELPER_HEADROOM_BYTES,
};
use crate::node_config::{NodeConfig, NodeConfigStore};
use crate::shard_plan::{
    slice_layout, GgufModelShardSpec, KvCacheGeometry, ModelShardSpec, SliceLayout,
};

pub(crate) const CTX: u32 = 8192;

/// How a fake helper answers.
#[derive(Debug, Clone)]
pub(crate) enum Behavior {
    Offer {
        slices: u32,
        serving: bool,
    },
    PublicOffer {
        slices: u32,
    },
    Refuse,
    /// Another coordinator's model is loaded on it.
    InUse,
    /// The request fails in transit (missed poll).
    Fail,
    /// A v0.2.0 helper: the protocol is not supported.
    Unsupported,
    /// Offers signed with a different runtime digest.
    OtherRuntime {
        slices: u32,
    },
    /// A serving offer from different hardware.
    Hardware {
        slices: u32,
        backend: &'static str,
        devices: u8,
    },
    /// Asked again inside the helper's rate-limit interval.
    RateLimited,
    /// Answers v2 offers with custom human-readable device metadata.
    NamedOffer {
        slices: u32,
        device_name: &'static str,
        hardware_summary: &'static str,
    },
    /// Legacy v1-only (`rc42`) helper: refuses schema v2 requests and answers v1.
    V1Only {
        slices: u32,
    },
}

pub(crate) struct FakeHelper {
    pub identity: NodeIdentity,
    pub behavior: Behavior,
}

/// Answers capacity-offer requests for a set of fake helpers.
pub(crate) struct FakeTransport {
    pub coordinator: PeerId,
    pub slice_bytes: u64,
    pub helpers: Mutex<HashMap<PeerId, FakeHelper>>,
    pub paths: Mutex<HashMap<PeerId, String>>,
    pub requests: Mutex<Vec<PeerId>>,
}

impl FakeTransport {
    pub(crate) fn set(&self, peer: PeerId, behavior: Behavior) {
        self.helpers
            .lock()
            .unwrap()
            .get_mut(&peer)
            .expect("known fake helper")
            .behavior = behavior;
    }

    pub(crate) fn set_path(&self, peer: PeerId, path: &str) {
        self.paths.lock().unwrap().insert(peer, path.to_string());
    }
}

#[async_trait]
impl OfferTransport for FakeTransport {
    async fn request_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> anyhow::Result<CapacityOfferReply> {
        self.requests.lock().unwrap().push(peer);
        let request = CapacityOfferRequest::decode(&request).expect("engine sends valid requests");
        let (identity, behavior) = {
            let helpers = self.helpers.lock().unwrap();
            let helper = helpers.get(&peer).expect("known fake helper");
            (helper.identity.clone(), helper.behavior.clone())
        };
        let (mut backend, mut devices) = ("cuda", 1);
        let (mut device_name, mut hardware_summary): (Option<String>, Option<String>) =
            (None, None);
        let public_cluster_work = matches!(behavior, Behavior::PublicOffer { .. });
        let (slices, serving, runtime) = match behavior {
            Behavior::Offer { slices, serving } => (
                slices,
                serving,
                crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[1].to_string(),
            ),
            Behavior::PublicOffer { slices } => (
                slices,
                true,
                crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[1].to_string(),
            ),
            Behavior::NamedOffer {
                slices,
                device_name: name,
                hardware_summary: hw,
            } => {
                device_name = Some(name.to_string());
                hardware_summary = Some(hw.to_string());
                (
                    slices,
                    true,
                    crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[1].to_string(),
                )
            }
            Behavior::V1Only { slices } => {
                if request.schema_version != crate::cluster::offer::CAPACITY_OFFER_PAYLOAD_SCHEMA {
                    return Ok(CapacityOfferReply::Refused(format!(
                        "invalid capacity offer request: capacity offer schema {} is not the supported schema 1",
                        request.schema_version
                    )));
                }
                (
                    slices,
                    true,
                    crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[1].to_string(),
                )
            }
            Behavior::OtherRuntime { slices } => (slices, true, "cd".repeat(32)),
            Behavior::Hardware {
                slices,
                backend: other_backend,
                devices: other_devices,
            } => {
                (backend, devices) = (other_backend, other_devices);
                (
                    slices,
                    true,
                    crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[1].to_string(),
                )
            }
            Behavior::RateLimited => {
                return Ok(CapacityOfferReply::Refused(
                    CAPACITY_OFFER_RATE_LIMITED_REASON.to_string(),
                ))
            }
            Behavior::InUse => {
                return Ok(CapacityOfferReply::Refused(
                    crate::shard_worker::SHARD_RPC_IN_USE.into(),
                ))
            }
            Behavior::Refuse => {
                return Ok(CapacityOfferReply::Refused(
                    "node is manually paused".into(),
                ))
            }
            Behavior::Fail => anyhow::bail!("capacity offer response timed out"),
            Behavior::Unsupported => {
                anyhow::bail!("open capacity offer stream: protocol not supported")
            }
        };
        let usable = self.slice_bytes * u64::from(slices) + self.slice_bytes / 2;
        let offer = build_capacity_offer(
            &identity,
            OfferContext {
                coordinator: self.coordinator,
                request: &request,
                capacity: &HelperCapacity {
                    backend: backend.to_string(),
                    safe_working_set_bytes: u64::MAX / 2,
                    max_budget_bytes: u64::MAX / 2,
                    devices,
                },
                operator_budget: Some(usable),
                serving,
                public_cluster_work,
                rpc_runtime_sha256: Some(runtime),
                device_name,
                hardware_summary,
                now_ms: unix_time_ms(),
            },
        )?;
        Ok(CapacityOfferReply::Offer(offer.encode()?))
    }

    async fn peer_transport_paths(&self) -> Option<HashMap<PeerId, String>> {
        Some(self.paths.lock().unwrap().clone())
    }
}

/// A fixed model list that records advertisement changes.
pub(crate) struct FakeModels {
    pub models: Mutex<Vec<SliceableModel>>,
    pub advertised: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl ModelSource for FakeModels {
    async fn sliceable_models(&self) -> Vec<SliceableModel> {
        self.models.lock().unwrap().clone()
    }

    async fn set_advertised(&self, model_cid: &str, advertised: bool) {
        self.advertised
            .lock()
            .unwrap()
            .push((model_cid.to_string(), advertised));
    }
}

/// A 40-layer model with real KV geometry; about 9 slices at 8K context.
pub(crate) fn sliced_model(cid: &str, alias: &str) -> SliceableModel {
    SliceableModel {
        cid: cid.to_string(),
        alias: alias.to_string(),
        spec: Ok(GgufModelShardSpec {
            model: ModelShardSpec {
                model_cid_hex: cid.to_string(),
                model_alias: alias.to_string(),
                total_layers: 40,
                per_layer_bytes: 600 << 20,
                embedding_bytes: 300 << 20,
                lm_head_bytes: 300 << 20,
            },
            kv_cache: Some(KvCacheGeometry {
                n_kv_heads: 8,
                head_dim: 128,
                value_head_dim: 128,
            }),
            layer_weight_bytes: vec![600 << 20; 40],
        }),
    }
}

pub(crate) fn layout_of(model: &SliceableModel) -> SliceLayout {
    slice_layout(model.spec.as_ref().unwrap(), CTX, false, None).unwrap()
}

/// A coordinator and its fake helpers, wired to an engine.
pub(crate) struct Cluster {
    pub handle: QuorumHandle,
    pub engine: QuorumEngine,
    pub transport: Arc<FakeTransport>,
    pub models: Arc<FakeModels>,
    pub helpers: Vec<PeerId>,
    pub node_config: Arc<NodeConfigStore>,
    pub layout: SliceLayout,
    /// Added to the engine's wall clock (offer validity).
    pub clock_skew_ms: Arc<AtomicU64>,
    /// The coordinator's measured safe working set.
    pub local_safe_bytes: Arc<AtomicU64>,
}

/// `local_slices` on the coordinator and one fake helper per entry of
/// `helper_slices`, all serving. Models: one 40-layer model with `cid`.
pub(crate) fn cluster(cid: &str, local_slices: u32, helper_slices: &[u32]) -> Cluster {
    cluster_on(cid, local_slices, helper_slices, "metal", 1)
}

/// [`cluster`] with this coordinator's backend and GPU count.
pub(crate) fn cluster_on(
    cid: &str,
    local_slices: u32,
    helper_slices: &[u32],
    local_backend: &'static str,
    local_devices: u8,
) -> Cluster {
    let coordinator = NodeIdentity::generate();
    let model = sliced_model(cid, "big-model");
    let layout = layout_of(&model);
    let mut helpers = Vec::new();
    let mut fakes = HashMap::new();
    for slices in helper_slices {
        let identity = NodeIdentity::generate();
        let peer = peer_id_of(&identity);
        helpers.push(peer);
        fakes.insert(
            peer,
            FakeHelper {
                identity,
                behavior: Behavior::Offer {
                    slices: *slices,
                    serving: true,
                },
            },
        );
    }
    let paths: HashMap<PeerId, String> = helpers
        .iter()
        .map(|peer| (*peer, "direct".to_string()))
        .collect();
    let transport = Arc::new(FakeTransport {
        coordinator: peer_id_of(&coordinator),
        slice_bytes: layout.slice_bytes,
        helpers: Mutex::new(fakes),
        paths: Mutex::new(paths),
        requests: Mutex::new(Vec::new()),
    });
    let models = Arc::new(FakeModels {
        models: Mutex::new(vec![model]),
        advertised: Mutex::new(Vec::new()),
    });
    let clock_skew_ms = Arc::new(AtomicU64::new(0));
    let skew = clock_skew_ms.clone();
    let handle = QuorumHandle::with_wall_clock(
        QuorumSettings {
            local_peer: peer_id_of(&coordinator),
            helpers: helpers.clone(),
            ctx_size: CTX,
            kv_cache_q8: false,
        },
        Arc::new(move || unix_time_ms() + skew.load(Ordering::SeqCst)),
    );
    let local_safe_bytes = Arc::new(AtomicU64::new(local_safe_for(&layout, local_slices)));
    let local_safe = local_safe_bytes.clone();
    let node_config = NodeConfigStore::in_memory(NodeConfig {
        cluster_enabled: true,
        ..NodeConfig::default()
    });
    let engine = QuorumEngine::new(
        handle.clone(),
        transport.clone(),
        models.clone(),
        Arc::new(move || {
            Some(HelperCapacity {
                backend: local_backend.to_string(),
                safe_working_set_bytes: local_safe.load(Ordering::SeqCst),
                max_budget_bytes: 0,
                devices: local_devices,
            })
        }),
        node_config.clone(),
        Some(crate::runtime_manager::PINNED_GGML_RPC_SERVER_SHA256S[0].to_string()),
    );
    Cluster {
        handle,
        engine,
        transport,
        models,
        helpers,
        node_config,
        layout,
        clock_skew_ms,
        local_safe_bytes,
    }
}

/// A safe working set that holds exactly `slices` slices besides the
/// coordinator's fixed overhead.
fn local_safe_for(layout: &SliceLayout, slices: u32) -> u64 {
    layout.coordinator_overhead_bytes
        + layout.slice_bytes * u64::from(slices)
        + layout.slice_bytes / 2
        + HELPER_HEADROOM_BYTES
}

impl Cluster {
    /// Poll every helper once (no forced repack).
    pub(crate) async fn poll(&self) {
        self.engine.poll_everyone(false).await;
    }

    /// Re-measure the coordinator as holding `slices` slices.
    pub(crate) fn set_local_slices(&self, slices: u32) {
        self.local_safe_bytes
            .store(local_safe_for(&self.layout, slices), Ordering::SeqCst);
    }

    /// Move the engine's wall clock forward (offers age; real time does not).
    pub(crate) fn skew_wall_clock(&self, by: std::time::Duration) {
        self.clock_skew_ms
            .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }

    /// Override a helper's measured RTT in milliseconds (for WAN-routing tests).
    pub(crate) fn set_helper_rtt_ms(&self, idx: usize, rtt_ms: Option<u32>) {
        let mut state = self.handle.lock();
        if let Some(helper) = state.helpers.get_mut(idx) {
            helper.rtt_ms = rtt_ms;
        }
    }
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
