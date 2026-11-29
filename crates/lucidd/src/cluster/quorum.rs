// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coordinator-side slice-quorum engine.
//!
//! The engine asks each configured trusted-circle helper for a signed
//! capacity offer ([`super::offer`]), keeps a stable view of which helpers
//! can be relied on, and plans every local llama.cpp model with
//! [`plan_slice_quorum`]. A model is available only while its plan is
//! ready: every slice it needs is held by this node or a counted helper.
//!
//! ## Helper stability
//!
//! - A helper counts after [`STABLE_OFFERS_TO_COUNT`] consecutive valid
//!   offers with its RPC server serving.
//! - It stops counting after [`MISSED_POLLS_TO_DROP`] missed polls, at once
//!   when it refuses (cluster off, paused, not enrolled), when it runs a
//!   different runtime build, or when a live tunnel to it is lost.
//! - A helper whose capacity a load could not use (it failed to attach) is
//!   excluded for [`LOAD_FAILURE_EXCLUSION`].
//!
//! ## Repacking
//!
//! - A helper of the active plan drops: the plan is replaced by the best
//!   plan without it, or the model waits. The worker unloads the old plan.
//! - A helper joins while the model waits: replan, the model becomes ready.
//! - A helper joins while the model is ready: nothing moves mid-session.
//!   The model is repacked only once it has been idle for
//!   [`IDLE_REPACK_AFTER`] and the new plan needs fewer helpers, or when the
//!   operator asks (`POST /api/lucid/cluster/rebalance`).
//!
//! Public views carry labels (`Helper 1`), slice counts and backend names
//! only: never PeerIds or addresses.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use phase_net::{CapacityOfferReply, Discovery, PeerId};
use serde::Serialize;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::offer::{
    effective_helper_budget, verify_capacity_offer, CapacityOfferRequest, HelperCapacity,
    VerifiedCapacityOffer,
};
use crate::node_config::NodeConfigStore;
use crate::shard_plan::{
    inspect_gguf_shard_spec, plan_slice_quorum, GgufModelShardSpec, HelperSliceOffer, QuorumState,
    SliceQuorumPlan,
};

/// Poll interval for helpers that already count.
pub const QUORUM_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Poll interval for helpers that do not count yet, so a helper that comes
/// online is noticed quickly. Above the helper-side 5 s rate limit.
pub const PENDING_POLL_INTERVAL: Duration = Duration::from_secs(6);
/// Consecutive valid offers before a helper counts.
pub const STABLE_OFFERS_TO_COUNT: u32 = 2;
/// Consecutive missed polls before a counted helper stops counting.
pub const MISSED_POLLS_TO_DROP: u32 = 3;
/// How long a helper that failed a load stays excluded.
pub const LOAD_FAILURE_EXCLUSION: Duration = Duration::from_secs(10 * 60);
/// Idle time after which a ready model may be repacked onto fewer helpers.
pub const IDLE_REPACK_AFTER: Duration = Duration::from_secs(10 * 60);
/// Prefix of every refusal for a model whose quorum is not ready. HTTP maps
/// it to `503` + `Retry-After`.
pub const QUORUM_REFUSAL_PREFIX: &str = "cluster quorum not met";
/// Helpers one coordinator plans with (16 RPC devices minus itself).
pub const MAX_QUORUM_HELPERS: usize = 15;
/// How often the engine wakes to check which helpers are due.
const ENGINE_TICK: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_OFFER_REQUESTS: usize = phase_net::MAX_OUTBOUND_CAPACITY_OFFERS;

/// What a helper looks like from the coordinator, for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperStatus {
    /// Counts toward quorums.
    Online,
    /// Not (or no longer) answering reliably, not serving, or excluded.
    Stale,
    /// Answered, but refused (cluster mode off, paused, not enrolled).
    Refused,
    /// Runs a LUCID or runtime version this coordinator cannot plan with.
    UpdateRequired,
}

/// A model's quorum state as the HTTP surfaces report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicQuorumState {
    Waiting,
    Ready,
    Loading,
    Blocked,
}

/// One helper row of a model's quorum view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelperQuorumView {
    pub label: String,
    /// Slices held in the active plan, or what the helper could hold while
    /// the model waits.
    pub slices: u32,
    pub backend: Option<String>,
    pub status: HelperStatus,
}

/// The `/api/lucid/cluster` `quorum[]` entry for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelQuorumView {
    pub model: String,
    pub model_cid: String,
    pub ctx_size: u32,
    pub required_slices: u32,
    pub online_slices: u32,
    pub state: PublicQuorumState,
    pub reason: Option<String>,
    pub slice_bytes: u64,
    pub local_slices: u32,
    pub helpers: Vec<HelperQuorumView>,
}

/// The ready plan a model is (or will be) loaded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSlicePlan {
    pub model_cid: String,
    pub plan: SliceQuorumPlan,
    /// Helpers in `--rpc` / tensor-split order (the coordinator follows).
    pub helpers: Vec<PeerId>,
}

impl ActiveSlicePlan {
    pub fn fingerprint(&self) -> [u8; 32] {
        self.plan.plan_fingerprint
    }

    pub fn uses_helpers(&self) -> bool {
        !self.helpers.is_empty()
    }

    /// The `--tensor-split` for the pinned llama.cpp (b12651) with full
    /// offload, or `None` when no helper takes part.
    ///
    /// llama.cpp divides layer positions by `n_layer + 1` under full offload:
    /// the output layer is an extra slot, placed on the last device. Plain
    /// layer counts would therefore shift layers between devices. Adding the
    /// output slot to the coordinator's weight makes the cumulative split
    /// points land exactly on the planned layer boundaries, so each device
    /// gets exactly its planned layers and the coordinator also keeps the
    /// output head.
    pub fn launch_tensor_split(&self) -> Option<String> {
        if !self.uses_helpers() {
            return None;
        }
        let mut weights = self.plan.tensor_split_weights.clone();
        let last = weights.last_mut()?;
        *last = last.checked_add(1)?;
        Some(
            weights
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

/// How the worker should spawn a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnPlan {
    /// Slice planning does not manage this node (manual split, cluster off).
    Unmanaged,
    Ready(ActiveSlicePlan),
    NotReady(String),
}

/// What the router should do with a local model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteQuorum {
    Unmanaged,
    Ready { uses_helpers: bool },
    NotReady { reason: String },
}

/// Aggregate, metadata-only telemetry for the Activity Monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuorumTelemetry {
    pub required: u32,
    pub online: u32,
    pub state: PublicQuorumState,
    pub local_slices: u32,
    /// Slices per configured helper. Never serialized: the HTTP layer
    /// matches its own traffic rows by peer and shows only the count.
    #[serde(skip)]
    pub helper_slices: Vec<(PeerId, u32)>,
}

impl QuorumTelemetry {
    /// Slices `peer` holds (or would hold) in this model's plan.
    pub fn slices_for(&self, peer: &PeerId) -> Option<u32> {
        self.helper_slices
            .iter()
            .find(|(helper, _)| helper == peer)
            .map(|(_, slices)| *slices)
    }
}

/// Fixed inputs of the engine.
#[derive(Debug, Clone)]
pub struct QuorumSettings {
    /// This coordinator.
    pub local_peer: PeerId,
    /// Helpers to plan with, in operator order (the worker's RPC peer set).
    pub helpers: Vec<PeerId>,
    pub ctx_size: u32,
    pub kv_cache_q8: bool,
}

/// Shared quorum state. Cheap to clone; consulted by the worker, the router
/// and the HTTP layer, and driven by [`QuorumEngine`].
#[derive(Clone)]
pub struct QuorumHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for QuorumHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuorumHandle")
            .field("helpers", &self.shared.settings.helpers.len())
            .finish_non_exhaustive()
    }
}

struct Shared {
    settings: QuorumSettings,
    state: Mutex<EngineState>,
    updates: watch::Sender<u64>,
    rebalance: Notify,
}

struct EngineState {
    helpers: Vec<HelperRecord>,
    models: BTreeMap<String, ModelEntry>,
    /// The coordinator's own measured capacity; `None` until probed.
    local: Option<HelperCapacity>,
    /// Operator rebalances asked for, and the last one carried out.
    rebalance_requested: u64,
    rebalance_completed: u64,
}

struct HelperRecord {
    peer: PeerId,
    consecutive_ok: u32,
    missed: u32,
    counted: bool,
    offer: Option<VerifiedCapacityOffer>,
    status: HelperStatus,
    excluded_until: Option<Instant>,
    last_polled: Option<Instant>,
}

impl HelperRecord {
    fn new(peer: PeerId) -> Self {
        Self {
            peer,
            consecutive_ok: 0,
            missed: 0,
            counted: false,
            offer: None,
            status: HelperStatus::Stale,
            excluded_until: None,
            last_polled: None,
        }
    }

    fn excluded(&self, now: Instant) -> bool {
        self.excluded_until.is_some_and(|until| now < until)
    }

    fn usable(&self, now: Instant) -> bool {
        self.counted && !self.excluded(now)
    }

    fn drop_now(&mut self, status: HelperStatus) {
        self.counted = false;
        self.consecutive_ok = 0;
        self.missed = MISSED_POLLS_TO_DROP;
        self.status = status;
    }

    fn due(&self, now: Instant) -> bool {
        let interval = if self.counted {
            QUORUM_POLL_INTERVAL
        } else {
            PENDING_POLL_INTERVAL
        };
        self.last_polled
            .is_none_or(|last| now.duration_since(last) >= interval)
    }
}

struct ModelEntry {
    alias: String,
    spec: Result<GgufModelShardSpec, String>,
    override_slices: Option<u32>,
    candidate: Result<SliceQuorumPlan, String>,
    active: Option<ActiveSlicePlan>,
    loading: Option<[u8; 32]>,
    last_used: Instant,
    advertised: Option<bool>,
}

/// One poll result for one helper.
enum PollOutcome {
    Offer(VerifiedCapacityOffer),
    Refused,
    UpdateRequired,
    Missed,
}

impl QuorumHandle {
    pub fn new(mut settings: QuorumSettings) -> Self {
        settings.helpers.truncate(MAX_QUORUM_HELPERS);
        let helpers = settings
            .helpers
            .iter()
            .copied()
            .map(HelperRecord::new)
            .collect();
        let (updates, _) = watch::channel(0);
        Self {
            shared: Arc::new(Shared {
                settings,
                state: Mutex::new(EngineState {
                    helpers,
                    models: BTreeMap::new(),
                    local: None,
                    rebalance_requested: 0,
                    rebalance_completed: 0,
                }),
                updates,
                rebalance: Notify::new(),
            }),
        }
    }

    pub fn settings(&self) -> &QuorumSettings {
        &self.shared.settings
    }

    fn lock(&self) -> MutexGuard<'_, EngineState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Notified after every evaluation.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.updates.subscribe()
    }

    fn publish(&self) {
        self.shared
            .updates
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// The plan to spawn `model_cid` with. Every model is managed while the
    /// engine runs: one it has not evaluated yet is not ready.
    pub fn spawn_plan(&self, model_cid: &str) -> SpawnPlan {
        let state = self.lock();
        match state.models.get(model_cid) {
            Some(entry) => match &entry.active {
                Some(active) => SpawnPlan::Ready(active.clone()),
                None => SpawnPlan::NotReady(refusal_reason(entry)),
            },
            None => SpawnPlan::NotReady(format!(
                "{QUORUM_REFUSAL_PREFIX}: this model's slice quorum is still being evaluated"
            )),
        }
    }

    /// What the router should do with local model `model_cid`.
    pub fn route_quorum(&self, model_cid: &str) -> RouteQuorum {
        match self.spawn_plan(model_cid) {
            SpawnPlan::Unmanaged => RouteQuorum::Unmanaged,
            SpawnPlan::Ready(plan) => RouteQuorum::Ready {
                uses_helpers: plan.uses_helpers(),
            },
            SpawnPlan::NotReady(reason) => RouteQuorum::NotReady { reason },
        }
    }

    /// Whether `/api/tags` must leave `model_cid` out: the engine plans it
    /// and its quorum is not ready. Models the engine does not plan (for
    /// example content installed only for sharing) are never hidden.
    pub fn hides(&self, model_cid: &str) -> bool {
        self.lock()
            .models
            .get(model_cid)
            .is_some_and(|entry| entry.active.is_none())
    }

    /// The `quorum[]` array of `/api/lucid/cluster`.
    pub fn snapshot(&self) -> Vec<ModelQuorumView> {
        let state = self.lock();
        let now = Instant::now();
        state
            .models
            .iter()
            .map(|(cid, entry)| model_view(&self.shared.settings, &state, cid, entry, now))
            .collect()
    }

    /// Metadata-only telemetry for one model: the one currently loaded when
    /// `resident` names a planned model (by alias or CID), otherwise the
    /// first planned model.
    pub fn telemetry(&self, resident: &[String]) -> Option<QuorumTelemetry> {
        let views = self.snapshot();
        let view = views
            .iter()
            .find(|view| resident.contains(&view.model_cid) || resident.contains(&view.model))
            .or_else(|| views.first())?;
        // Views list helpers in `state.helpers` order.
        let peers: Vec<PeerId> = self.lock().helpers.iter().map(|h| h.peer).collect();
        Some(QuorumTelemetry {
            required: view.required_slices,
            online: view.online_slices,
            state: view.state,
            local_slices: view.local_slices,
            helper_slices: peers
                .into_iter()
                .zip(view.helpers.iter().map(|helper| helper.slices))
                .collect(),
        })
    }

    /// Ask for an immediate poll and repack, and wait (bounded) until that
    /// repack has been carried out.
    pub async fn rebalance(&self, wait: Duration) {
        let mut updates = self.subscribe();
        let target = {
            let mut state = self.lock();
            state.rebalance_requested += 1;
            state.rebalance_requested
        };
        self.shared.rebalance.notify_one();
        let _ = tokio::time::timeout(wait, async {
            while self.lock().rebalance_completed < target {
                if updates.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    /// A request is about to use `model_cid` (keeps it from being repacked).
    pub fn report_used(&self, model_cid: &str) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            entry.last_used = Instant::now();
        }
    }

    /// The worker started loading `model_cid` with plan `fingerprint`.
    pub fn report_loading(&self, model_cid: &str, fingerprint: [u8; 32]) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            entry.loading = Some(fingerprint);
            entry.last_used = Instant::now();
        }
        self.publish();
    }

    /// The load of plan `fingerprint` finished (successfully or not).
    pub fn report_loaded(&self, model_cid: &str, fingerprint: [u8; 32]) {
        if let Some(entry) = self.lock().models.get_mut(model_cid) {
            if entry.loading == Some(fingerprint) {
                entry.loading = None;
            }
        }
        self.publish();
    }

    /// A load with plan `fingerprint` failed because `failed` helpers did
    /// not attach after offering capacity: exclude them and replan.
    pub fn report_load_failed(&self, model_cid: &str, fingerprint: [u8; 32], failed: &[PeerId]) {
        let now = Instant::now();
        {
            let mut state = self.lock();
            for helper in state.helpers.iter_mut() {
                if failed.contains(&helper.peer) {
                    helper.excluded_until = Some(now + LOAD_FAILURE_EXCLUSION);
                    helper.drop_now(HelperStatus::Stale);
                }
            }
            if let Some(entry) = state.models.get_mut(model_cid) {
                if entry.loading == Some(fingerprint) {
                    entry.loading = None;
                }
            }
            let settings = self.shared.settings.clone();
            reevaluate(&settings, &mut state, now, false);
        }
        self.publish();
    }

    /// Live tunnels to `lost` helpers ended outside llama-server's control:
    /// they stop counting at once, and affected plans are replaced.
    pub fn report_helpers_lost(&self, lost: &[PeerId]) {
        if lost.is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut state = self.lock();
            for helper in state.helpers.iter_mut() {
                if lost.contains(&helper.peer) {
                    helper.drop_now(HelperStatus::Stale);
                }
            }
            let settings = self.shared.settings.clone();
            reevaluate(&settings, &mut state, now, false);
        }
        self.publish();
    }
}

fn refusal_reason(entry: &ModelEntry) -> String {
    match &entry.candidate {
        Ok(plan) => match &plan.state {
            QuorumState::Ready => {
                format!("{QUORUM_REFUSAL_PREFIX}: this model's slice plan is being replaced")
            }
            QuorumState::Waiting { .. } => format!(
                "{QUORUM_REFUSAL_PREFIX}: {}/{} slices online",
                plan.online_slices.min(plan.required_slices),
                plan.required_slices
            ),
            QuorumState::Blocked { reason } => format!("{QUORUM_REFUSAL_PREFIX}: {reason}"),
        },
        Err(reason) => format!("{QUORUM_REFUSAL_PREFIX}: {reason}"),
    }
}

fn model_view(
    settings: &QuorumSettings,
    state: &EngineState,
    cid: &str,
    entry: &ModelEntry,
    now: Instant,
) -> ModelQuorumView {
    let (required, online, slice_bytes, local_slices) = match &entry.candidate {
        Ok(plan) => (
            plan.required_slices,
            plan.online_slices.min(plan.required_slices),
            plan.slice_bytes,
            plan.local_slices.min(plan.required_slices),
        ),
        Err(_) => (0, 0, 0, 0),
    };
    let shown = entry.active.as_ref().map(|active| &active.plan);
    let helpers = state
        .helpers
        .iter()
        .enumerate()
        .map(|(index, helper)| {
            let peer = helper.peer.to_string();
            let slices = match shown {
                Some(plan) => plan
                    .assignments
                    .iter()
                    .find(|device| device.peer_id.as_deref() == Some(peer.as_str()))
                    .map_or(0, |device| device.slices),
                None if helper.usable(now) && slice_bytes > 0 => {
                    helper.offer.as_ref().map_or(0, |offer| {
                        (offer.usable_bytes() / slice_bytes).min(u64::from(required)) as u32
                    })
                }
                None => 0,
            };
            HelperQuorumView {
                label: format!("Helper {}", index + 1),
                slices,
                backend: helper
                    .offer
                    .as_ref()
                    .map(|offer| offer.offer().backend.clone()),
                status: if helper.excluded(now) {
                    HelperStatus::Stale
                } else {
                    helper.status
                },
            }
        })
        .collect();
    let (state_label, reason) = match (&entry.active, &entry.candidate) {
        (Some(active), _) if entry.loading == Some(active.fingerprint()) => {
            (PublicQuorumState::Loading, None)
        }
        (Some(_), _) => (PublicQuorumState::Ready, None),
        (None, Ok(plan)) => match &plan.state {
            QuorumState::Blocked { reason } => (PublicQuorumState::Blocked, Some(reason.clone())),
            QuorumState::Waiting { missing_slices } => (
                PublicQuorumState::Waiting,
                Some(format!("waiting for {missing_slices} more slices")),
            ),
            QuorumState::Ready => (PublicQuorumState::Waiting, None),
        },
        (None, Err(reason)) => (PublicQuorumState::Blocked, Some(reason.clone())),
    };
    ModelQuorumView {
        model: entry.alias.clone(),
        model_cid: cid.to_string(),
        ctx_size: settings.ctx_size,
        required_slices: required,
        online_slices: online,
        state: state_label,
        reason,
        slice_bytes,
        local_slices,
        helpers,
    }
}

/// Replan every model from the current helper view and apply the repacking
/// policy. Returns `(model_cid, available)` for every model whose network
/// advertisement must change.
fn reevaluate(
    settings: &QuorumSettings,
    state: &mut EngineState,
    now: Instant,
    force: bool,
) -> Vec<(String, bool)> {
    let EngineState {
        helpers,
        models,
        local,
        ..
    } = state;
    let usable: Vec<PeerId> = helpers
        .iter()
        .filter(|helper| helper.usable(now) && helper.offer.is_some())
        .map(|helper| helper.peer)
        .collect();
    let mut changes = Vec::new();
    for (cid, entry) in models.iter_mut() {
        entry.candidate = plan_model(
            settings,
            helpers,
            local.as_ref(),
            &entry.spec,
            entry.override_slices,
            now,
        );
        let next = match (&entry.active, entry.candidate.as_ref()) {
            (_, Err(_)) => None,
            (None, Ok(plan)) => ready_plan(cid, plan),
            (Some(active), Ok(plan)) => {
                let helpers_ok = active.helpers.iter().all(|peer| usable.contains(peer));
                let reshaped = active.plan.required_slices != plan.required_slices
                    || active.plan.slice_bytes != plan.slice_bytes
                    || active.plan.local_slices > plan.local_slices;
                let idle = now.duration_since(entry.last_used) >= IDLE_REPACK_AFTER;
                let candidate = ready_plan(cid, plan);
                let fewer = candidate
                    .as_ref()
                    .is_some_and(|next| next.helpers.len() < active.helpers.len());
                if !helpers_ok || reshaped || force || (idle && fewer) {
                    candidate
                } else {
                    Some(active.clone())
                }
            }
        };
        if entry.active.as_ref().map(ActiveSlicePlan::fingerprint)
            != next.as_ref().map(ActiveSlicePlan::fingerprint)
        {
            entry.loading = None;
        }
        let available = next.is_some();
        entry.active = next;
        if entry.advertised != Some(available) {
            changes.push((cid.clone(), available));
        }
    }
    changes
}

fn ready_plan(cid: &str, plan: &SliceQuorumPlan) -> Option<ActiveSlicePlan> {
    if plan.state != QuorumState::Ready {
        return None;
    }
    let helpers = plan
        .assignments
        .iter()
        .filter_map(|device| device.peer_id.as_deref()?.parse().ok())
        .collect();
    Some(ActiveSlicePlan {
        model_cid: cid.to_string(),
        plan: plan.clone(),
        helpers,
    })
}

/// A local llama.cpp model the engine plans.
#[derive(Debug, Clone)]
pub struct SliceableModel {
    pub cid: String,
    pub alias: String,
    pub spec: Result<GgufModelShardSpec, String>,
}

/// Where capacity offers come from.
#[async_trait]
pub trait OfferTransport: Send + Sync {
    async fn request_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> anyhow::Result<CapacityOfferReply>;
}

#[async_trait]
impl OfferTransport for Discovery {
    async fn request_offer(
        &self,
        peer: PeerId,
        request: Vec<u8>,
    ) -> anyhow::Result<CapacityOfferReply> {
        self.request_capacity_offer(peer, request).await
    }
}

/// The models to plan, and the network advertisement switch for them.
#[async_trait]
pub trait ModelSource: Send + Sync {
    async fn sliceable_models(&self) -> Vec<SliceableModel>;
    /// Start or stop advertising `model_cid` to the network.
    async fn set_advertised(&self, model_cid: &str, advertised: bool);
}

/// [`ModelSource`] over the local registry and verified model directory.
pub struct RegistryModels {
    registry: Arc<crate::registry::ModelRegistry>,
    verified_model_dir: PathBuf,
    specs: tokio::sync::Mutex<HashMap<String, Result<GgufModelShardSpec, String>>>,
}

impl RegistryModels {
    pub fn new(registry: Arc<crate::registry::ModelRegistry>, verified_model_dir: PathBuf) -> Self {
        Self {
            registry,
            verified_model_dir,
            specs: tokio::sync::Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ModelSource for RegistryModels {
    async fn sliceable_models(&self) -> Vec<SliceableModel> {
        let mut models = Vec::new();
        for caps in self.registry.local_models_async().await {
            if !crate::router::tools::backend_supports_tool_calling(&caps.backend) {
                // Only llama.cpp models are split across RPC helpers.
                continue;
            }
            let cid = caps.model_cid.to_hex();
            let mut specs = self.specs.lock().await;
            if !specs.contains_key(&cid) {
                let path = self.verified_model_dir.join(format!("{cid}.gguf"));
                let (cid_arg, alias) = (cid.clone(), caps.model_id.clone());
                let spec = tokio::task::spawn_blocking(move || {
                    inspect_gguf_shard_spec(&path, cid_arg, alias).map_err(|error| {
                        tracing::warn!(%error, "could not read a model's layer layout for slicing");
                        "this model's layer layout could not be read".to_string()
                    })
                })
                .await
                .unwrap_or_else(|_| Err("layer layout inspection failed".to_string()));
                specs.insert(cid.clone(), spec);
            }
            models.push(SliceableModel {
                spec: specs[&cid].clone(),
                cid,
                alias: caps.model_id.clone(),
            });
        }
        models
    }

    async fn set_advertised(&self, model_cid: &str, advertised: bool) {
        let Ok(cid) = crate::registry::ModelCid::from_hex(model_cid) else {
            return;
        };
        if let Err(error) = self
            .registry
            .set_network_advertisement(&cid, advertised)
            .await
        {
            tracing::warn!(%error, advertised, "could not change a model's network advertisement");
        }
    }
}

/// Drives a [`QuorumHandle`]: polls helpers and replans.
pub struct QuorumEngine {
    handle: QuorumHandle,
    transport: Arc<dyn OfferTransport>,
    models: Arc<dyn ModelSource>,
    local: Arc<dyn Fn() -> Option<HelperCapacity> + Send + Sync>,
    node_config: Arc<NodeConfigStore>,
    /// SHA-256 of this node's pinned RPC server binary, when known. Helpers
    /// reporting a different build are not planned with.
    runtime_sha256: Option<String>,
}

impl QuorumEngine {
    pub fn new(
        handle: QuorumHandle,
        transport: Arc<dyn OfferTransport>,
        models: Arc<dyn ModelSource>,
        local: Arc<dyn Fn() -> Option<HelperCapacity> + Send + Sync>,
        node_config: Arc<NodeConfigStore>,
        runtime_sha256: Option<String>,
    ) -> Self {
        Self {
            handle,
            transport,
            models,
            local,
            node_config,
            runtime_sha256,
        }
    }

    /// Run until the process exits.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let (requested, rebalance) = {
                    let state = self.handle.lock();
                    let requested = state.rebalance_requested;
                    (requested, requested != state.rebalance_completed)
                };
                self.poll_once(rebalance, rebalance).await;
                if rebalance {
                    self.handle.lock().rebalance_completed = requested;
                    self.handle.publish();
                }
                tokio::select! {
                    () = tokio::time::sleep(ENGINE_TICK) => {}
                    () = self.handle.shared.rebalance.notified() => {}
                }
            }
        })
    }

    /// One evaluation: poll the helpers that are due (every helper with
    /// `poll_all`), refresh the local capacity and model list, replan, and
    /// publish. `repack` moves ready models onto the best current plan even
    /// mid-session (an operator rebalance).
    pub async fn poll_once(&self, poll_all: bool, repack: bool) {
        let now = Instant::now();
        let due: Vec<PeerId> = {
            let state = self.handle.lock();
            state
                .helpers
                .iter()
                .filter(|helper| poll_all || helper.due(now))
                .map(|helper| helper.peer)
                .collect()
        };
        let settings = self.handle.settings().clone();
        let outcomes: Vec<(PeerId, PollOutcome)> = futures::stream::iter(due)
            .map(|peer| {
                let settings = &settings;
                async move { (peer, self.poll_helper(settings, peer).await) }
            })
            .buffer_unordered(MAX_CONCURRENT_OFFER_REQUESTS)
            .collect()
            .await;
        let overrides = self.node_config.snapshot().cluster_slice_overrides;
        let models = self.models.sliceable_models().await;
        let local = (self.local)();

        let (changes, withheld) = {
            let mut state = self.handle.lock();
            let polled_at = Instant::now();
            for (peer, outcome) in outcomes {
                if let Some(helper) = state.helpers.iter_mut().find(|h| h.peer == peer) {
                    helper.last_polled = Some(polled_at);
                    apply_outcome(helper, outcome);
                }
            }
            // A probe that is momentarily locked (or being refreshed) keeps
            // the last measurement rather than unplanning every model.
            if local.is_some() {
                state.local = local;
            }
            let mut next_models = BTreeMap::new();
            for model in models {
                let override_slices = overrides.get(&model.cid).copied();
                let entry = match state.models.remove(&model.cid) {
                    Some(mut entry) => {
                        entry.alias = model.alias;
                        entry.spec = model.spec;
                        entry.override_slices = override_slices;
                        entry
                    }
                    None => ModelEntry {
                        alias: model.alias,
                        spec: model.spec,
                        override_slices,
                        candidate: Err("not evaluated yet".to_string()),
                        active: None,
                        loading: None,
                        last_used: polled_at,
                        advertised: None,
                    },
                };
                next_models.insert(model.cid, entry);
            }
            state.models = next_models;
            let changes = reevaluate(&settings, &mut state, polled_at, repack);
            // Content activation re-advertises a model on its own, so the
            // withdrawal of a model that is not ready is re-asserted.
            let withheld: Vec<String> = state
                .models
                .iter()
                .filter(|(_, entry)| entry.active.is_none() && entry.advertised == Some(false))
                .map(|(cid, _)| cid.clone())
                .collect();
            (changes, withheld)
        };
        for cid in withheld {
            self.models.set_advertised(&cid, false).await;
        }
        for (cid, advertised) in changes {
            self.models.set_advertised(&cid, advertised).await;
            if let Some(entry) = self.handle.lock().models.get_mut(&cid) {
                entry.advertised = Some(advertised);
            }
        }
        self.handle.publish();
    }

    async fn poll_helper(&self, settings: &QuorumSettings, peer: PeerId) -> PollOutcome {
        let Ok(request) = CapacityOfferRequest::random() else {
            return PollOutcome::Missed;
        };
        let Ok(bytes) = request.encode() else {
            return PollOutcome::Missed;
        };
        match self.transport.request_offer(peer, bytes).await {
            Ok(CapacityOfferReply::Offer(payload)) => {
                match verify_capacity_offer(
                    &payload,
                    &peer,
                    &settings.local_peer,
                    &request,
                    unix_time_ms(),
                ) {
                    Ok(offer) => {
                        let runtime_matches = match (
                            self.runtime_sha256.as_deref(),
                            offer.offer().rpc_runtime_sha256.as_deref(),
                        ) {
                            (Some(ours), Some(theirs)) => ours == theirs,
                            _ => true,
                        };
                        if runtime_matches {
                            PollOutcome::Offer(offer)
                        } else {
                            PollOutcome::UpdateRequired
                        }
                    }
                    Err(super::offer::CapacityOfferError::VersionMismatch { .. }) => {
                        PollOutcome::UpdateRequired
                    }
                    Err(error) => {
                        tracing::warn!(peer = %peer, %error, "rejecting an invalid capacity offer");
                        PollOutcome::Missed
                    }
                }
            }
            Ok(CapacityOfferReply::Refused(_)) => PollOutcome::Refused,
            Err(error) => {
                let text = error.to_string().to_ascii_lowercase();
                if text.contains("unsupported") || text.contains("not support") {
                    // A v0.2.0 helper: no capacity-offer protocol.
                    PollOutcome::UpdateRequired
                } else {
                    PollOutcome::Missed
                }
            }
        }
    }
}

fn apply_outcome(helper: &mut HelperRecord, outcome: PollOutcome) {
    match outcome {
        PollOutcome::Offer(offer) if offer.offer().serving => {
            helper.missed = 0;
            helper.consecutive_ok = helper.consecutive_ok.saturating_add(1);
            helper.offer = Some(offer);
            if helper.consecutive_ok >= STABLE_OFFERS_TO_COUNT {
                helper.counted = true;
            }
            helper.status = if helper.counted {
                HelperStatus::Online
            } else {
                HelperStatus::Stale
            };
        }
        PollOutcome::Offer(offer) => {
            // The helper answers but its RPC server is down: it cannot hold
            // slices right now.
            helper.offer = Some(offer);
            helper.drop_now(HelperStatus::Stale);
        }
        PollOutcome::Refused => {
            helper.offer = None;
            helper.drop_now(HelperStatus::Refused);
        }
        PollOutcome::UpdateRequired => {
            helper.offer = None;
            helper.drop_now(HelperStatus::UpdateRequired);
        }
        PollOutcome::Missed => {
            helper.consecutive_ok = 0;
            helper.missed = helper.missed.saturating_add(1);
            if helper.missed >= MISSED_POLLS_TO_DROP {
                helper.counted = false;
                helper.offer = None;
                helper.status = HelperStatus::Stale;
            }
        }
    }
}

fn plan_model(
    settings: &QuorumSettings,
    helpers: &[HelperRecord],
    local: Option<&HelperCapacity>,
    spec: &Result<GgufModelShardSpec, String>,
    override_slices: Option<u32>,
    now: Instant,
) -> Result<SliceQuorumPlan, String> {
    let spec = spec.as_ref().map_err(Clone::clone)?;
    let local =
        local.ok_or_else(|| "this device's memory has not been measured yet".to_string())?;
    let offers: Vec<HelperSliceOffer> = helpers
        .iter()
        .filter(|helper| helper.usable(now))
        .filter_map(|helper| {
            let offer = helper.offer.as_ref()?;
            Some(HelperSliceOffer {
                peer_id: helper.peer.to_string(),
                usable_bytes: offer.usable_bytes(),
                backend: offer.offer().backend.clone(),
            })
        })
        .collect();
    plan_slice_quorum(
        spec,
        settings.ctx_size,
        settings.kv_cache_q8,
        override_slices,
        effective_helper_budget(None, local.safe_working_set_bytes),
        &local.backend,
        &offers,
    )
    .map_err(|error| error.to_string())
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
