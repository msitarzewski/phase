// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test doubles for the slice-quorum engine, shared by the cluster, router
//! and HTTP test suites.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use phase_identity::NodeIdentity;
use phase_net::{CapacityOfferReply, PeerId};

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
    Refuse,
    /// The request fails in transit (missed poll).
    Fail,
    /// A v0.2.0 helper: the protocol is not supported.
    Unsupported,
    /// Offers signed with a different runtime digest.
    OtherRuntime {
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
        let (slices, serving, runtime) = match behavior {
            Behavior::Offer { slices, serving } => (slices, serving, "ab".repeat(32)),
            Behavior::OtherRuntime { slices } => (slices, true, "cd".repeat(32)),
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
                    backend: "cuda".to_string(),
                    safe_working_set_bytes: u64::MAX / 2,
                },
                operator_budget: Some(usable),
                serving,
                rpc_runtime_sha256: Some(runtime),
                now_ms: unix_time_ms(),
            },
        )?;
        Ok(CapacityOfferReply::Offer(offer.encode()?))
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
}

/// `local_slices` on the coordinator and one fake helper per entry of
/// `helper_slices`, all serving. Models: one 40-layer model with `cid`.
pub(crate) fn cluster(cid: &str, local_slices: u32, helper_slices: &[u32]) -> Cluster {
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
    let transport = Arc::new(FakeTransport {
        coordinator: peer_id_of(&coordinator),
        slice_bytes: layout.slice_bytes,
        helpers: Mutex::new(fakes),
        requests: Mutex::new(Vec::new()),
    });
    let models = Arc::new(FakeModels {
        models: Mutex::new(vec![model]),
        advertised: Mutex::new(Vec::new()),
    });
    let handle = QuorumHandle::new(QuorumSettings {
        local_peer: peer_id_of(&coordinator),
        helpers: helpers.clone(),
        ctx_size: CTX,
        kv_cache_q8: false,
    });
    let local_safe = layout.coordinator_overhead_bytes
        + layout.slice_bytes * u64::from(local_slices)
        + layout.slice_bytes / 2
        + HELPER_HEADROOM_BYTES;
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
                backend: "metal".to_string(),
                safe_working_set_bytes: local_safe,
            })
        }),
        node_config.clone(),
        Some("ab".repeat(32)),
    );
    Cluster {
        handle,
        engine,
        transport,
        models,
        helpers,
        node_config,
        layout,
    }
}

impl Cluster {
    /// Poll every helper once (no forced repack).
    pub(crate) async fn poll(&self) {
        self.engine.poll_once(true, false).await;
    }
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
