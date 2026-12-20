// SPDX-License-Identifier: AGPL-3.0-or-later

//! Operator keep-warm pins for coordinator-served models.
//!
//! An operator can pin models (`node.toml` `pinned_cluster_models`). While the
//! node both provides and runs the trusted-circle cluster, the worker then:
//! - never idle-unloads a loaded instance of a pinned model
//!   ([`LlamaCppWorker::watch_idle_models`]),
//! - prefers unpinned models when it must evict one at its resident cap, and
//! - re-warms a pinned model after a restart, or once its slice quorum is
//!   ready again after a helper rejoins
//!   ([`LlamaCppWorker::watch_pinned_cluster_models`]).
//!
//! Re-warming runs one load at a time, only while the shared GPU queue is
//! idle, yields immediately to foreground demand, never displaces another
//! loaded model, and backs off after failed loads or rapid post-warm crashes,
//! so a pin cannot thrash, starve local work or overcommit memory.
//! Public dispatch of sharded/cluster models is unchanged: it only borrows an
//! instance that is already warm, so strangers still cannot cold-load or evict
//! sharded cluster models.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use tokio::sync::{oneshot, watch, Notify};

use super::{resolve_model_path, Inner, LlamaCppWorker, WorkerError};
use crate::cluster::quorum::SpawnPlan;
use crate::node_config::NodeConfig;

/// Retry delays after consecutive failed warm loads of one pinned model.
/// The last delay repeats; a change to the pin list starts over.
pub const KEEP_WARM_RETRY_BACKOFF: [Duration; 4] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// How often the reconciler re-checks pinned models without a wake-up.
pub const KEEP_WARM_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// How long a newly warmed model must stay healthy before its failure backoff
/// is cleared, preventing a chronically crashing model from bypassing the
/// supervisor's 3-in-60s crash budget.
pub const KEEP_WARM_STABLE_WINDOW: Duration = Duration::from_secs(60);

/// What the operator's keep-warm pins ask of the worker right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepWarmTargets {
    /// The operator's canonical pin list. A change resets the retry backoff.
    pub pins: Vec<String>,
    /// Sorted lowercase-hex CIDs of pinned models this node holds. Loaded
    /// generation instances of these are exempt from idle unload. Empty
    /// unless providing and the cluster are both on, and never under Tor.
    pub model_cids: Vec<String>,
    /// Whether missing targets may be (re)loaded now: the node is not paused.
    pub hydrate: bool,
}

/// Resolve the operator's pins against the models this node holds, given as
/// `(alias, cid_hex)` pairs. Pins name aliases or CIDs; both are matched.
pub fn resolve_keep_warm_targets(
    config: &NodeConfig,
    local_models: impl IntoIterator<Item = (String, String)>,
    paused: bool,
    tor_locked: bool,
) -> KeepWarmTargets {
    let pins = config.pinned_cluster_models.clone();
    if tor_locked || !config.cluster_keep_warm_active() {
        return KeepWarmTargets {
            pins,
            ..KeepWarmTargets::default()
        };
    }
    let mut model_cids: Vec<String> = local_models
        .into_iter()
        .filter(|(alias, cid)| {
            config.is_model_approved_for_keep_warm(alias, cid)
                && (config.is_cluster_model_pinned(alias) || config.is_cluster_model_pinned(cid))
        })
        .map(|(_, cid)| cid.to_ascii_lowercase())
        .collect();
    model_cids.sort();
    model_cids.dedup();
    model_cids.truncate(crate::node_config::MAX_PINNED_CLUSTER_MODELS);
    KeepWarmTargets {
        pins,
        model_cids,
        hydrate: !paused,
    }
}

type TargetsSource = Arc<dyn Fn() -> BoxFuture<'static, KeepWarmTargets> + Send + Sync>;

/// Live source of keep-warm targets, plus the hooks around re-warming.
#[derive(Clone)]
pub struct KeepWarmPins {
    targets: TargetsSource,
    changes: Option<watch::Receiver<u64>>,
    on_warm: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl KeepWarmPins {
    pub fn new(
        targets: impl Fn() -> BoxFuture<'static, KeepWarmTargets> + Send + Sync + 'static,
    ) -> Self {
        Self {
            targets: Arc::new(targets),
            changes: None,
            on_warm: None,
        }
    }

    /// Re-check as soon as `changes` moves (for example
    /// [`crate::node_config::NodeConfigStore::subscribe_changes`]), so a pin,
    /// an unpin or a cluster/providing toggle applies without waiting for
    /// the next poll.
    pub fn with_changes(mut self, changes: watch::Receiver<u64>) -> Self {
        self.changes = Some(changes);
        self
    }

    /// Called after the reconciler warmed a pinned model, for example to
    /// re-advertise it to the Public Pool without waiting for the next
    /// periodic catalog refresh.
    pub fn with_on_warm(mut self, on_warm: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_warm = Some(Arc::new(on_warm));
        self
    }

    pub(super) async fn targets(&self) -> KeepWarmTargets {
        (self.targets)().await
    }

    pub(super) fn changes(&self) -> Option<watch::Receiver<u64>> {
        self.changes.clone()
    }

    fn notify_warm(&self) {
        if let Some(on_warm) = &self.on_warm {
            on_warm();
        }
    }
}

impl std::fmt::Debug for KeepWarmPins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeepWarmPins(..)")
    }
}

/// Permit held for one background warm load, paired with an optional
/// preemption signal (e.g. from [`crate::router::queue::SlotPermit`]) that
/// flips to `true` when foreground Local or Trusted Circle work needs the GPU.
pub struct KeepWarmPermit {
    _guard: Box<dyn Send>,
    preempt: Option<watch::Receiver<bool>>,
}

impl KeepWarmPermit {
    pub fn new(guard: Box<dyn Send>, preempt: Option<watch::Receiver<bool>>) -> Self {
        Self {
            _guard: guard,
            preempt,
        }
    }
}

/// Admission for one background warm load: a preemptible guard held for the
/// whole load (for example an idle background slot of the shared GPU queue),
/// or `None` when the device is busy and the load must wait.
pub type KeepWarmAdmission = Arc<dyn Fn() -> Option<KeepWarmPermit> + Send + Sync>;

/// Remember the current keep-warm CIDs for eviction ordering.
pub(super) fn record_keep_warm_cids(inner: &Inner, cids: &[String]) {
    let mut current = inner
        .keep_warm_cids
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current.len() != cids.len() || !cids.iter().all(|cid| current.contains(cid)) {
        *current = cids.iter().cloned().collect();
    }
}

pub(super) fn is_keep_warm(inner: &Inner, key: &str) -> bool {
    inner
        .keep_warm_cids
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// Resolve when `changes` moves; never when absent. A closed channel is
/// dropped so polling continues on the interval alone.
pub(super) async fn changed_or_pending(changes: &mut Option<watch::Receiver<u64>>) {
    let Some(receiver) = changes.as_mut() else {
        return std::future::pending().await;
    };
    if receiver.changed().await.is_err() {
        *changes = None;
    }
}

/// Where one pinned model stands for the reconciler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinnedStatus {
    /// Loaded with the current plan (a crashed child is the supervisor's job).
    Warm,
    /// Not held as a verified local file.
    Unavailable,
    /// Its slice quorum is not ready; quorum updates wake the reconciler.
    NotReady,
    /// Loading it now would evict or retire another loaded model.
    Blocked,
    /// Missing and loadable.
    Cold,
}

fn pinned_status(inner: &Inner, cid: &str) -> PinnedStatus {
    if resolve_model_path(&inner.config.model_dir, cid).is_err() {
        return PinnedStatus::Unavailable;
    }
    let plan = match &inner.config.cluster_quorum {
        Some(quorum) => match quorum.spawn_plan(cid) {
            SpawnPlan::Ready(plan) => Some(plan),
            SpawnPlan::NotReady(_) => return PinnedStatus::NotReady,
            SpawnPlan::Unmanaged => None,
        },
        None => None,
    };
    let fingerprint = plan.as_ref().map(|plan| plan.fingerprint());
    if inner
        .loaded_models
        .get(cid)
        .is_some_and(|model| !model.is_failed() && model.plan_fingerprint == fingerprint)
    {
        return PinnedStatus::Warm;
    }
    // A slice-planned load retires every other slice-planned RPC model,
    // since helpers serve one RPC session at a time.
    if plan.as_ref().is_some_and(|plan| plan.uses_helpers())
        && inner.loaded_models.iter().any(|entry| {
            entry.key() != cid
                && entry.value().uses_rpc_offload
                && entry.value().plan_fingerprint.is_some()
        })
    {
        return PinnedStatus::Blocked;
    }
    // At the resident cap a load evicts the least recently used model.
    let others = inner
        .loaded_models
        .iter()
        .filter(|entry| entry.key() != cid)
        .count();
    if others >= inner.config.max_loaded_models.max(1) {
        return PinnedStatus::Blocked;
    }
    PinnedStatus::Cold
}

/// Per-model retry state after failed warm loads or rapid post-warm crashes.
#[derive(Debug, Default)]
pub(super) struct KeepWarmBackoff {
    failures: HashMap<String, (usize, Instant)>,
    /// When a model last completed warm hydration; cleared once it stays
    /// healthy for [`KEEP_WARM_STABLE_WINDOW`]. If it crashes before that
    /// window elapses, the crash counts toward exponential backoff.
    warmed_since: HashMap<String, Instant>,
}

impl KeepWarmBackoff {
    fn ready(&self, cid: &str, now: Instant) -> bool {
        self.failures
            .get(cid)
            .is_none_or(|(_, retry_at)| now >= *retry_at)
    }

    /// Record a failed load (or rapid post-warm crash) at `now`; returns the
    /// delay before the next try.
    fn record_failure(&mut self, cid: &str, now: Instant) -> Duration {
        self.warmed_since.remove(cid);
        let failures = self.failures.get(cid).map_or(0, |(failures, _)| *failures) + 1;
        let delay = KEEP_WARM_RETRY_BACKOFF[(failures - 1).min(KEEP_WARM_RETRY_BACKOFF.len() - 1)];
        self.failures
            .insert(cid.to_string(), (failures, now + delay));
        delay
    }

    fn note_warmed(&mut self, cid: &str, now: Instant) {
        self.warmed_since.insert(cid.to_string(), now);
    }

    fn observe_warm(&mut self, cid: &str, now: Instant) {
        if self
            .warmed_since
            .get(cid)
            .is_none_or(|since| now.saturating_duration_since(*since) >= KEEP_WARM_STABLE_WINDOW)
        {
            self.failures.remove(cid);
            self.warmed_since.remove(cid);
        }
    }

    /// If a model we recently warmed is already dead/cold before staying
    /// healthy for [`KEEP_WARM_STABLE_WINDOW`], treat it as a crash failure
    /// so crash-looping models back off instead of restarting forever.
    fn observe_not_warm(&mut self, cid: &str, now: Instant) {
        if let Some(since) = self.warmed_since.remove(cid) {
            if now.saturating_duration_since(since) < KEEP_WARM_STABLE_WINDOW {
                self.record_failure(cid, now);
            }
        }
    }

    fn reset(&mut self) {
        self.failures.clear();
        self.warmed_since.clear();
    }

    fn retain(&mut self, targets: &HashSet<&str>) {
        self.failures
            .retain(|cid, _| targets.contains(cid.as_str()));
        self.warmed_since
            .retain(|cid, _| targets.contains(cid.as_str()));
    }

    #[cfg(test)]
    fn clear(&mut self, cid: &str) {
        self.failures.remove(cid);
        self.warmed_since.remove(cid);
    }

    #[cfg(test)]
    fn failures(&self, cid: &str) -> usize {
        self.failures.get(cid).map_or(0, |(failures, _)| *failures)
    }
}

/// Outcome of one spawned keep-warm hydration task.
enum WarmLoadOutcome {
    Warmed,
    /// Yielded cleanly to foreground demand or explicit cancellation (no backoff penalty).
    Cancelled,
    Failed(WorkerError),
}

/// A warm load the reconciler started and has not yet observed finishing.
struct InFlightWarmLoad {
    cid: String,
    cancel: watch::Sender<bool>,
    result: oneshot::Receiver<WarmLoadOutcome>,
}

/// What one reconciler pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TickOutcome {
    /// The worker is gone.
    Stopped,
    /// Keep-warm is off, paused or has nothing to hold.
    Inactive,
    /// A warm load of this model is still running.
    Loading(String),
    /// A warm load of this model was started.
    Started(String),
    /// Every target is warm or has to wait (backoff, quorum, capacity, a
    /// busy device).
    Idle,
}

/// Background re-warming of pinned models: single-flight, never displacing
/// another model, with per-model backoff.
pub(super) struct KeepWarmReconciler {
    worker: Weak<Inner>,
    pins: KeepWarmPins,
    admission: Option<KeepWarmAdmission>,
    backoff: KeepWarmBackoff,
    last_pins: Option<Vec<String>>,
    in_flight: Option<InFlightWarmLoad>,
    /// Signalled when a started load finishes, so its outcome is handled
    /// (and a warm model re-advertised) without waiting for the next poll.
    pub(super) load_finished: Arc<Notify>,
}

impl KeepWarmReconciler {
    pub(super) fn new(
        worker: Weak<Inner>,
        pins: KeepWarmPins,
        admission: Option<KeepWarmAdmission>,
    ) -> Self {
        Self {
            worker,
            pins,
            admission,
            backoff: KeepWarmBackoff::default(),
            last_pins: None,
            in_flight: None,
            load_finished: Arc::new(Notify::new()),
        }
    }

    /// One pass: observe a finished load, then start at most one new one.
    pub(super) async fn tick(&mut self, now: Instant) -> TickOutcome {
        let targets = self.pins.targets().await;
        let Some(inner) = self.worker.upgrade() else {
            return TickOutcome::Stopped;
        };
        record_keep_warm_cids(&inner, &targets.model_cids);
        if self.last_pins.as_ref() != Some(&targets.pins) {
            // An explicit pin change deserves a fresh attempt.
            self.backoff.reset();
            self.last_pins = Some(targets.pins.clone());
        }
        let wanted: HashSet<&str> = targets.model_cids.iter().map(String::as_str).collect();
        let worker = LlamaCppWorker {
            inner: inner.clone(),
        };
        let active = targets.hydrate && !wanted.is_empty() && worker.rpc_offload_permitted();

        if let Some(load) = self.in_flight.as_mut() {
            match load.result.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => {
                    if active && wanted.contains(load.cid.as_str()) {
                        return TickOutcome::Loading(load.cid.clone());
                    }
                    // Unpinned, paused or opted out mid-load: signal the
                    // per-load cancellation watch immediately (even before
                    // `active_load_cancel` is registered) so the load aborts
                    // without committing residency.
                    if !*load.cancel.borrow() {
                        let _ = load.cancel.send(true);
                        tracing::info!(model = %load.cid, "cancelled keep-warm load of a model that is no longer pinned or active");
                    }
                    return TickOutcome::Loading(load.cid.clone());
                }
                Ok(result) => {
                    let cid = load.cid.clone();
                    self.in_flight = None;
                    let still_wanted = active && wanted.contains(cid.as_str());
                    self.finish(&cid, result, still_wanted, now);
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    let cid = load.cid.clone();
                    self.in_flight = None;
                    self.finish(
                        &cid,
                        WarmLoadOutcome::Failed(WorkerError::Other("keep-warm load ended".into())),
                        false,
                        now,
                    );
                }
            }
        }

        // Retry state only lives as long as the pin (and keep-warm) does.
        self.backoff.retain(&wanted);
        if !active {
            return TickOutcome::Inactive;
        }
        // Never queue behind, or compete with, another model's cold load.
        if worker.loading_model_id().is_some() {
            return TickOutcome::Idle;
        }
        for cid in &targets.model_cids {
            match pinned_status(&inner, cid) {
                PinnedStatus::Warm => {
                    self.backoff.observe_warm(cid, now);
                    continue;
                }
                PinnedStatus::Unavailable | PinnedStatus::NotReady | PinnedStatus::Blocked => {
                    continue;
                }
                PinnedStatus::Cold => {
                    self.backoff.observe_not_warm(cid, now);
                }
            }
            if !self.backoff.ready(cid, now) {
                continue;
            }
            let permit = match &self.admission {
                Some(admit) => match admit() {
                    Some(permit) => Some(permit),
                    // The device is busy; try again on the next pass.
                    None => return TickOutcome::Idle,
                },
                None => None,
            };
            self.start(worker, cid.clone(), permit);
            return TickOutcome::Started(cid.clone());
        }
        TickOutcome::Idle
    }

    fn start(&mut self, worker: LlamaCppWorker, cid: String, permit: Option<KeepWarmPermit>) {
        let (result_tx, result_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let finished = self.load_finished.clone();
        let model = cid.clone();
        let preempt_cancel_tx = cancel_tx.clone();
        tracing::info!(model = %cid, "warming pinned model");
        tokio::spawn(async move {
            let (guard, preempt_rx) = match permit {
                Some(KeepWarmPermit { _guard, preempt }) => (Some(_guard), preempt),
                None => (None, None),
            };
            let _guard = guard;
            let preempt_task = preempt_rx.map(|mut rx| {
                if *rx.borrow() {
                    let _ = preempt_cancel_tx.send(true);
                }
                tokio::spawn(async move {
                    if rx.wait_for(|preempted| *preempted).await.is_ok() {
                        let _ = preempt_cancel_tx.send(true);
                    }
                })
            });
            let result = worker
                .activate_model_keep_warm(&model, cancel_rx.clone())
                .await;
            if let Some(handle) = preempt_task {
                handle.abort();
            }
            let outcome = match result {
                Ok(()) => WarmLoadOutcome::Warmed,
                Err(_) if *cancel_rx.borrow() => WarmLoadOutcome::Cancelled,
                Err(error) => WarmLoadOutcome::Failed(error),
            };
            let _ = result_tx.send(outcome);
            finished.notify_one();
        });
        self.in_flight = Some(InFlightWarmLoad {
            cid,
            cancel: cancel_tx,
            result: result_rx,
        });
    }

    fn finish(&mut self, cid: &str, outcome: WarmLoadOutcome, still_wanted: bool, now: Instant) {
        match outcome {
            WarmLoadOutcome::Warmed => {
                self.backoff.note_warmed(cid, now);
                tracing::info!(model = %cid, "pinned model is warm");
                if still_wanted {
                    self.pins.notify_warm();
                }
            }
            WarmLoadOutcome::Cancelled => {
                tracing::info!(
                    model = %cid,
                    "keep-warm load yielded to foreground demand or pin change"
                );
            }
            WarmLoadOutcome::Failed(error) => {
                let retry_in = self.backoff.record_failure(cid, now);
                tracing::warn!(
                    model = %cid,
                    %error,
                    retry_in_secs = retry_in.as_secs(),
                    "keep-warm load of pinned model failed"
                );
            }
        }
    }

    /// Wait until a started load has finished (tests).
    #[cfg(test)]
    async fn wait_in_flight(&mut self) {
        if self.in_flight.is_some() {
            self.load_finished.notified().await;
        }
    }
}

impl LlamaCppWorker {
    /// Keep pinned models warm: (re)load each missing pinned model this node
    /// holds, one at a time, once its slice quorum is ready and loading it
    /// would neither evict nor retire another loaded model. `admission`
    /// gates each load on the shared device (for example an idle GPU queue
    /// slot, held for the whole load). Wakes on settings changes and quorum
    /// updates as well as every [`KEEP_WARM_POLL_INTERVAL`]. Returns `None`
    /// without keep-warm pins configured. Holds the worker weakly.
    pub fn watch_pinned_cluster_models(
        &self,
        admission: Option<KeepWarmAdmission>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let pins = self.inner.config.keep_warm.clone()?;
        let mut changes = pins.changes();
        let mut quorum_updates = self
            .inner
            .config
            .cluster_quorum
            .as_ref()
            .map(crate::cluster::quorum::QuorumHandle::subscribe);
        let mut reconciler = KeepWarmReconciler::new(Arc::downgrade(&self.inner), pins, admission);
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(KEEP_WARM_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let load_finished = reconciler.load_finished.clone();
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = changed_or_pending(&mut changes) => {}
                    _ = changed_or_pending(&mut quorum_updates) => {}
                    _ = load_finished.notified() => {}
                }
                if reconciler.tick(Instant::now()).await == TickOutcome::Stopped {
                    break;
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fake_instance;
    use super::super::{LlamaCppConfig, LoadedModel};
    use super::*;
    use phase_identity::NodeIdentity;

    const PINNED: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const OTHER: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    type SharedTargets = Arc<std::sync::Mutex<KeepWarmTargets>>;

    fn pins_from(shared: &SharedTargets) -> KeepWarmPins {
        let shared = shared.clone();
        KeepWarmPins::new(move || {
            let targets = shared.lock().unwrap().clone();
            Box::pin(async move { targets })
        })
    }

    fn targets(cids: &[&str], hydrate: bool) -> KeepWarmTargets {
        KeepWarmTargets {
            pins: cids.iter().map(|cid| cid.to_string()).collect(),
            model_cids: cids.iter().map(|cid| cid.to_string()).collect(),
            hydrate,
        }
    }

    /// A worker whose model directory holds `cids` as files, and whose
    /// `llama-server` does not exist, so every warm load fails fast.
    fn worker_with_files(
        dir: &tempfile::TempDir,
        cids: &[&str],
        shared: &SharedTargets,
        configure: impl FnOnce(&mut LlamaCppConfig),
    ) -> LlamaCppWorker {
        for cid in cids {
            std::fs::write(dir.path().join(format!("{cid}.gguf")), b"GGUF").unwrap();
        }
        let mut config = LlamaCppConfig {
            server_binary_path: dir.path().join("missing-llama-server"),
            model_dir: dir.path().to_path_buf(),
            keep_warm: Some(pins_from(shared)),
            ..LlamaCppConfig::default()
        };
        configure(&mut config);
        LlamaCppWorker::new(NodeIdentity::generate(), config)
    }

    fn reconciler(worker: &LlamaCppWorker) -> KeepWarmReconciler {
        KeepWarmReconciler::new(
            Arc::downgrade(&worker.inner),
            worker.inner.config.keep_warm.clone().unwrap(),
            None,
        )
    }

    fn insert(worker: &LlamaCppWorker, key: &str, model: Arc<LoadedModel>) {
        worker.inner.loaded_models.insert(key.to_string(), model);
    }

    #[test]
    fn targets_follow_pins_opt_ins_pause_and_tor() {
        let local = || {
            vec![
                ("qwen3:latest".to_string(), PINNED.to_string()),
                ("other".to_string(), OTHER.to_string()),
                ("by-cid".to_string(), "ab".repeat(32)),
            ]
        };
        let mut cfg = NodeConfig {
            pinned_cluster_models: vec!["qwen3".into(), "ab".repeat(32), "absent".into()],
            ..NodeConfig::default()
        };
        // Opt-ins off: pins are remembered but nothing is held warm.
        let off = resolve_keep_warm_targets(&cfg, local(), false, false);
        assert_eq!(off.pins, cfg.pinned_cluster_models);
        assert!(off.model_cids.is_empty());
        assert!(!off.hydrate);

        cfg.providing_enabled = true;
        cfg.cluster_enabled = true;
        let on = resolve_keep_warm_targets(&cfg, local(), false, false);
        let mut expected = vec![PINNED.to_string(), "ab".repeat(32)];
        expected.sort();
        assert_eq!(on.model_cids, expected);
        assert!(on.hydrate);

        // Paused: still exempt from idle unload, but never (re)loaded.
        let paused = resolve_keep_warm_targets(&cfg, local(), true, false);
        assert_eq!(paused.model_cids, expected);
        assert!(!paused.hydrate);

        // Tor Join-Only never keeps anything warm.
        let tor = resolve_keep_warm_targets(&cfg, local(), false, true);
        assert!(tor.model_cids.is_empty());
        assert!(!tor.hydrate);
    }

    #[test]
    fn backoff_follows_the_schedule_and_caps() {
        let mut backoff = KeepWarmBackoff::default();
        let start = Instant::now();
        assert!(backoff.ready(PINNED, start));
        let delays: Vec<u64> = (0..6)
            .map(|_| backoff.record_failure(PINNED, start).as_secs())
            .collect();
        assert_eq!(delays, [15, 30, 60, 300, 300, 300]);
        assert!(!backoff.ready(PINNED, start + Duration::from_secs(299)));
        assert!(backoff.ready(PINNED, start + Duration::from_secs(300)));
        assert!(backoff.ready(OTHER, start));
        backoff.clear(PINNED);
        assert_eq!(backoff.record_failure(PINNED, start).as_secs(), 15);
    }

    #[tokio::test]
    async fn idle_watcher_keeps_pinned_models_and_unloads_them_once_unpinned() {
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                idle_unload_timeout: Some(Duration::from_millis(60)),
                keep_warm: Some(pins_from(&shared)),
                ..LlamaCppConfig::default()
            },
        );
        let (pinned, pinned_stopped) = fake_instance(None, 1, true);
        let (other, other_stopped) = fake_instance(None, 2, false);
        let (embedding, embedding_stopped) = fake_instance(None, 3, false);
        drop((pinned_stopped, other_stopped, embedding_stopped));
        insert(&worker, PINNED, pinned);
        insert(&worker, OTHER, other);
        // Only the generation instance of a pinned model is held warm.
        let embedding_key = format!("{PINNED}\u{0}emb");
        insert(&worker, &embedding_key, embedding);

        let watcher = worker.watch_idle_models().expect("idle watcher enabled");
        for _ in 0..60 {
            if !worker.inner.loaded_models.contains_key(OTHER)
                && !worker.inner.loaded_models.contains_key(&embedding_key)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!worker.inner.loaded_models.contains_key(OTHER));
        assert!(!worker.inner.loaded_models.contains_key(&embedding_key));
        // Several idle timeouts later the pinned model is still loaded.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            worker.inner.loaded_models.contains_key(PINNED),
            "a pinned model is exempt from idle unload"
        );

        // Unpinning (or turning keep-warm off) restores normal idle unload.
        *shared.lock().unwrap() = KeepWarmTargets::default();
        for _ in 0..60 {
            if !worker.inner.loaded_models.contains_key(PINNED) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!worker.inner.loaded_models.contains_key(PINNED));
        watcher.abort();
    }

    #[tokio::test]
    async fn lru_eviction_prefers_unpinned_models() {
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                max_loaded_models: 2,
                keep_warm: Some(pins_from(&shared)),
                ..LlamaCppConfig::default()
            },
        );
        let (pinned, pinned_stopped) = fake_instance(None, 1, false);
        let (other, other_stopped) = fake_instance(None, 2, false);
        // The pinned model is the least recently used one.
        *other.last_used.lock().await = std::time::Instant::now() + Duration::from_secs(600);
        drop((pinned_stopped, other_stopped));
        insert(&worker, PINNED, pinned);
        insert(&worker, OTHER, other);
        record_keep_warm_cids(&worker.inner, &[PINNED.to_string()]);

        worker.evict_lru_if_at_cap("incoming").await;
        assert!(worker.inner.loaded_models.contains_key(PINNED));
        assert!(!worker.inner.loaded_models.contains_key(OTHER));

        // With only pinned models left, the cap still holds.
        let (second, second_stopped) = fake_instance(None, 3, false);
        drop(second_stopped);
        let second_key = "3".repeat(64);
        insert(&worker, &second_key, second);
        record_keep_warm_cids(&worker.inner, &[PINNED.to_string(), second_key.clone()]);
        worker.evict_lru_if_at_cap("incoming").await;
        assert_eq!(worker.inner.loaded_models.len(), 1);
        assert!(worker.inner.loaded_models.contains_key(&second_key));
    }

    #[tokio::test]
    async fn switching_models_keeps_pinned_models_loaded() {
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let worker = LlamaCppWorker::new(
            NodeIdentity::generate(),
            LlamaCppConfig {
                keep_warm: Some(pins_from(&shared)),
                ..LlamaCppConfig::default()
            },
        );
        let (pinned, pinned_stopped) = fake_instance(None, 1, true);
        let (other, other_stopped) = fake_instance(None, 2, false);
        drop((pinned_stopped, other_stopped));
        insert(&worker, PINNED, pinned);
        insert(&worker, OTHER, other);
        record_keep_warm_cids(&worker.inner, &[PINNED.to_string()]);

        assert_eq!(worker.unload_idle_other_models(Some("target")).await, 1);
        assert!(worker.inner.loaded_models.contains_key(PINNED));
        assert!(!worker.inner.loaded_models.contains_key(OTHER));

        // Unpinned, it is released like any other idle model.
        record_keep_warm_cids(&worker.inner, &[]);
        assert_eq!(worker.unload_idle_other_models(None).await, 1);
        assert!(worker.inner.loaded_models.is_empty());
    }

    #[tokio::test]
    async fn reconciler_is_gated_on_opt_ins_pause_and_availability() {
        let dir = tempfile::tempdir().unwrap();
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(KeepWarmTargets::default()));
        let worker = worker_with_files(&dir, &[PINNED], &shared, |_| {});
        let mut reconciler = reconciler(&worker);
        let now = Instant::now();

        // Nothing pinned (or keep-warm off).
        assert_eq!(reconciler.tick(now).await, TickOutcome::Inactive);
        // Paused: pins are known but nothing is loaded.
        *shared.lock().unwrap() = targets(&[PINNED], false);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Inactive);
        assert!(reconciler.in_flight.is_none());
        // A pinned model this node does not hold as a file is skipped.
        *shared.lock().unwrap() = targets(&[OTHER], true);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert!(reconciler.in_flight.is_none());
        assert_eq!(reconciler.backoff.failures(OTHER), 0);

        // Already warm: nothing to do.
        let (warm, warm_stopped) = fake_instance(None, 1, false);
        *shared.lock().unwrap() = targets(&[PINNED], true);
        insert(&worker, PINNED, warm);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert!(reconciler.in_flight.is_none());
        drop(warm_stopped);
    }

    #[tokio::test]
    async fn reconciler_backs_off_after_failed_loads_and_resets_on_pin_change() {
        let dir = tempfile::tempdir().unwrap();
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let worker = worker_with_files(&dir, &[PINNED], &shared, |_| {});
        let mut reconciler = reconciler(&worker);
        let start = Instant::now();

        assert_eq!(
            reconciler.tick(start).await,
            TickOutcome::Started(PINNED.into())
        );
        reconciler.wait_in_flight().await;
        // The failure is recorded and the model is not retried at once.
        assert_eq!(reconciler.tick(start).await, TickOutcome::Idle);
        assert_eq!(reconciler.backoff.failures(PINNED), 1);
        assert!(reconciler.in_flight.is_none());
        assert_eq!(
            reconciler.tick(start + Duration::from_secs(14)).await,
            TickOutcome::Idle
        );

        // After 15 s it tries again; the next delay doubles.
        let retry = start + Duration::from_secs(15);
        assert_eq!(
            reconciler.tick(retry).await,
            TickOutcome::Started(PINNED.into())
        );
        reconciler.wait_in_flight().await;
        assert_eq!(reconciler.tick(retry).await, TickOutcome::Idle);
        assert_eq!(reconciler.backoff.failures(PINNED), 2);
        assert_eq!(
            reconciler.tick(retry + Duration::from_secs(29)).await,
            TickOutcome::Idle
        );

        // An explicit pin change starts over immediately.
        shared.lock().unwrap().pins.push("another-pin".into());
        assert_eq!(
            reconciler.tick(retry + Duration::from_secs(1)).await,
            TickOutcome::Started(PINNED.into())
        );
        reconciler.wait_in_flight().await;

        // Unpinning drops its retry state and stops hydrating it.
        *shared.lock().unwrap() = KeepWarmTargets::default();
        assert_eq!(
            reconciler.tick(retry + Duration::from_secs(2)).await,
            TickOutcome::Inactive
        );
        assert_eq!(reconciler.backoff.failures(PINNED), 0);
    }

    #[tokio::test]
    async fn reconciler_never_displaces_loaded_models_or_skips_a_busy_device() {
        let dir = tempfile::tempdir().unwrap();
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let worker = worker_with_files(&dir, &[PINNED], &shared, |config| {
            config.max_loaded_models = 1;
        });
        let now = Instant::now();

        // At the resident cap a load would evict another model: wait.
        let (other, other_stopped) = fake_instance(None, 1, false);
        insert(&worker, OTHER, other);
        let mut reconciler = reconciler(&worker);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert!(reconciler.in_flight.is_none());
        assert_eq!(reconciler.backoff.failures(PINNED), 0);
        worker.inner.loaded_models.remove(OTHER);
        drop(other_stopped);

        // A busy device (admission refused) defers the load without penalty.
        let admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = admitted.clone();
        let mut gated = KeepWarmReconciler::new(
            Arc::downgrade(&worker.inner),
            worker.inner.config.keep_warm.clone().unwrap(),
            Some(Arc::new(move || {
                gate.load(std::sync::atomic::Ordering::SeqCst)
                    .then(|| KeepWarmPermit::new(Box::new(()), None))
            })),
        );
        assert_eq!(gated.tick(now).await, TickOutcome::Idle);
        assert!(gated.in_flight.is_none());
        admitted.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(gated.tick(now).await, TickOutcome::Started(PINNED.into()));
        gated.wait_in_flight().await;
    }

    #[tokio::test]
    async fn reconciler_waits_for_a_ready_quorum_and_never_retires_another_sharded_model() {
        use crate::cluster::quorum::test_support::cluster;

        let dir = tempfile::tempdir().unwrap();
        let shared: SharedTargets = Arc::new(std::sync::Mutex::new(targets(&[PINNED], true)));
        let cluster = cluster(PINNED, 3, &[4, 4]);
        let worker = worker_with_files(&dir, &[PINNED], &shared, |config| {
            config.cluster_quorum = Some(cluster.handle.clone());
        });
        let mut reconciler = reconciler(&worker);
        let now = Instant::now();

        // The quorum has not been evaluated yet: not ready, no penalty.
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert_eq!(reconciler.backoff.failures(PINNED), 0);
        cluster.poll().await;
        cluster.poll().await;
        let SpawnPlan::Ready(plan) = cluster.handle.spawn_plan(PINNED) else {
            panic!("quorum ready");
        };
        assert!(plan.uses_helpers());

        // Another slice-planned model holds the helpers: never retire it.
        let (sharded, sharded_stopped) = fake_instance(Some([7; 32]), 1, true);
        insert(&worker, OTHER, sharded);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert!(reconciler.in_flight.is_none());

        // A warm instance of the current plan is left alone; one of an
        // older plan is not warm.
        worker.inner.loaded_models.remove(OTHER);
        drop(sharded_stopped);
        let (current, current_stopped) = fake_instance(Some(plan.fingerprint()), 2, true);
        insert(&worker, PINNED, current);
        assert_eq!(reconciler.tick(now).await, TickOutcome::Idle);
        assert!(reconciler.in_flight.is_none());
        drop(current_stopped);
    }

    #[test]
    fn resolve_targets_respects_per_model_provide_approval_and_caps_resolved_cids() {
        let mut cfg = NodeConfig {
            providing_enabled: true,
            cluster_enabled: true,
            approved_provide_models: vec!["model-b".into()],
            pinned_cluster_models: vec!["model-a".into(), "model-b".into()],
            ..NodeConfig::default()
        };
        let resolved = resolve_keep_warm_targets(
            &cfg,
            vec![
                ("model-a".into(), PINNED.into()),
                ("model-b".into(), OTHER.into()),
            ],
            false,
            false,
        );
        assert_eq!(resolved.model_cids, vec![OTHER.to_string()]);

        // Unpinning by equivalent identifiers removes alias pins too.
        assert!(cfg.unpin_cluster_model_equivalents(&["model-a".into(), PINNED.into()]));
        assert!(!cfg.is_cluster_model_pinned("model-a"));
        assert!(cfg.is_cluster_model_pinned("model-b"));
    }

    #[test]
    fn rapid_post_warm_crash_accumulates_backoff_until_stable_window_elapses() {
        let mut backoff = KeepWarmBackoff::default();
        let t0 = Instant::now();
        backoff.note_warmed(PINNED, t0);
        // Crash 10s after warming (< KEEP_WARM_STABLE_WINDOW): counts as failure 1.
        backoff.observe_not_warm(PINNED, t0 + Duration::from_secs(10));
        assert_eq!(backoff.failures(PINNED), 1);
        assert!(!backoff.ready(PINNED, t0 + Duration::from_secs(20)));
        assert!(backoff.ready(PINNED, t0 + Duration::from_secs(25)));

        // Staying healthy past KEEP_WARM_STABLE_WINDOW clears failure history.
        let t1 = t0 + Duration::from_secs(30);
        backoff.note_warmed(PINNED, t1);
        backoff.observe_warm(PINNED, t1 + KEEP_WARM_STABLE_WINDOW);
        assert_eq!(backoff.failures(PINNED), 0);
    }
}
