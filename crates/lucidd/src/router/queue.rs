// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bounded, tier-prioritized FIFO admission for model execution slots.
//!
//! One [`SlotQueue`] is shared by every path that can start work on this
//! node's worker: local HTTP dispatch through the [`super::Router`], the v2
//! live relay and the v1 batch relay. A GPU worker gets one active slot by
//! default, so a local chat and a remote job never double-book
//! `llama-server` (which would stall the first request into its hang
//! watchdog). Work that cannot start right away waits in arrival order
//! within its priority tier instead of failing immediately.
//!
//! ## Bounds
//!
//! - `max_active_slots` caps concurrent executions across all callers.
//! - Remote callers are additionally capped by the operator's current
//!   `max_concurrent_remote_jobs`, read on every admission and every wakeup,
//!   so a policy reload takes effect without restarting. A ceiling of `0`
//!   closes remote admission entirely (local work is unaffected).
//! - The waiting queue is bounded overall (`max_queue_depth`) and per caller
//!   (`max_queued_per_peer`, `max_queued_local`): one peer can never fill
//!   the queue and lock everyone else out. Remote waiters together may hold
//!   at most `max_queue_depth - max_queued_local` positions, so peers can
//!   never fill the line ahead of this node's own requests.
//! - A waiter gives up after `max_queue_wait` (callers clamp it to their job
//!   deadline).
//!
//! ## Ordering
//!
//! A freed slot goes to the highest-priority eligible waiter, FIFO within
//! each tier: Local > Trusted Circle > Public Pool. A newly arriving caller
//! cannot overtake an eligible waiter in its own or a higher tier.
//! Higher tiers can displace queued Public Pool jobs when the queue is full.
//! Active Public Pool leases receive a cancellation signal when they block
//! higher-tier work; they retain the slot until execution has stopped and
//! their RAII guard is dropped.
//!
//! ## No leaks
//!
//! The state lives behind a short-held `std::sync::Mutex` that is never held
//! across an `.await`. [`QueueTicket`] and [`SlotPermit`] are RAII guards:
//! dropping a ticket removes its waiter and re-numbers everyone behind it;
//! dropping a permit hands the slot to the next live waiter. A handoff that
//! races with the waiter going away is undone under the same lock, so a slot
//! can never be lost.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use phase_net::PeerId;
use phase_protocol::ProgressUpdate;
use serde::Serialize;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant as TokioInstant;

pub const DEFAULT_MAX_ACTIVE_SLOTS: usize = 1;
pub const DEFAULT_MAX_QUEUE_DEPTH: usize = 16;
pub const DEFAULT_MAX_QUEUED_PER_PEER: usize = 2;
pub const DEFAULT_MAX_QUEUED_LOCAL: usize = 4;
pub const DEFAULT_MAX_QUEUE_WAIT: Duration = Duration::from_secs(120);

/// `ProgressUpdate::kind` for a job waiting in the queue.
pub const QUEUED_PROGRESS_KIND: &str = "queued";
/// `ProgressUpdate::kind` for a job that left the queue and is starting.
pub const DISPATCHED_PROGRESS_KIND: &str = "dispatched";
/// Public refusal reason when the queue (or the caller's share) is full.
pub const QUEUE_FULL_REASON: &str = "busy: queue full";
/// Public failure reason when a queued job gave up waiting.
pub const QUEUE_WAIT_TIMEOUT_REASON: &str = "busy: queue wait timed out";
/// Public refusal reason while the remote ceiling is `0`.
pub const REMOTE_CLOSED_REASON: &str = "busy: not accepting remote jobs";

const QUEUED_MESSAGE_PREFIX: &str = "Waiting for an open slot (position ";
const DISPATCHED_MESSAGE: &str = "Slot acquired; preparing the model";
/// Largest position/depth accepted from a queued progress message. Local
/// queues are far smaller; this only bounds what a remote peer may claim.
const MAX_REPORTED_QUEUE_DEPTH: u32 = 65_535;

/// Operator-owned queue bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotQueueConfig {
    /// Concurrent executions across local and remote callers.
    pub max_active_slots: usize,
    /// Waiters across all callers.
    pub max_queue_depth: usize,
    /// Waiters per remote peer.
    pub max_queued_per_peer: usize,
    /// Waiters for this node's own (HTTP) callers.
    pub max_queued_local: usize,
    /// Longest a waiter stays queued before giving up.
    pub max_queue_wait: Duration,
}

impl Default for SlotQueueConfig {
    fn default() -> Self {
        Self {
            max_active_slots: DEFAULT_MAX_ACTIVE_SLOTS,
            max_queue_depth: DEFAULT_MAX_QUEUE_DEPTH,
            max_queued_per_peer: DEFAULT_MAX_QUEUED_PER_PEER,
            max_queued_local: DEFAULT_MAX_QUEUED_LOCAL,
            max_queue_wait: DEFAULT_MAX_QUEUE_WAIT,
        }
    }
}

/// Who is asking for a slot. Remote callers are keyed by the libp2p peer
/// that delivered the job, which is what the per-peer queue share counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueCaller {
    Local,
    /// Legacy spelling for a Trusted Circle caller.
    Peer(PeerId),
    TrustedCircle(PeerId),
    PublicPool(PeerId),
}

impl QueueCaller {
    fn is_remote(self) -> bool {
        !matches!(self, Self::Local)
    }

    fn is_public(self) -> bool {
        matches!(self, Self::PublicPool(_))
    }

    // Lower values run first.
    fn priority(self) -> u8 {
        match self {
            Self::Local => 0,
            Self::Peer(_) | Self::TrustedCircle(_) => 1,
            Self::PublicPool(_) => 2,
        }
    }

    // A peer's quota is shared between tiers (including if trust changes
    // while its earlier requests are still waiting).
    fn quota_key(self) -> Self {
        match self {
            Self::Local => Self::Local,
            Self::Peer(peer) | Self::TrustedCircle(peer) | Self::PublicPool(peer) => {
                Self::Peer(peer)
            }
        }
    }
}

/// A waiter's 1-based place in line and the current queue length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueStatus {
    pub position: u32,
    pub depth: u32,
}

/// Aggregate, metadata-only queue counters for telemetry. No caller
/// identities are exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QueueStats {
    pub active_slots: usize,
    pub max_slots: usize,
    pub queued: usize,
    pub max_queue_depth: usize,
}

/// Why a caller was not queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueueRejection {
    /// Every queue position is taken.
    #[error("{QUEUE_FULL_REASON}")]
    QueueFull,
    /// This caller already holds its share of queue positions.
    #[error("{QUEUE_FULL_REASON}")]
    CallerLimit,
    /// The operator's remote ceiling is `0`: remote jobs are not accepted.
    #[error("{REMOTE_CLOSED_REASON}")]
    RemoteClosed,
    /// A legacy batch request refused rather than joining the general queue.
    #[error("busy: max concurrent remote jobs reached")]
    Busy,
}

/// Outcome of [`SlotQueue::admit`].
pub enum Admission {
    /// A slot was free; run now.
    Ready(SlotPermit),
    /// Wait for a slot with this ticket.
    Queued(QueueTicket),
}

type RemoteLimit = Arc<dyn Fn() -> usize + Send + Sync>;

/// The shared slot table and waiting line. See the module docs.
pub struct SlotQueue {
    config: SlotQueueConfig,
    remote_limit: RemoteLimit,
    state: Mutex<QueueState>,
    preempt_notify: tokio::sync::Notify,
}

impl std::fmt::Debug for SlotQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotQueue")
            .field("config", &self.config)
            .field("stats", &self.stats())
            .finish()
    }
}

#[derive(Default)]
struct QueueState {
    active_total: usize,
    active_remote: usize,
    /// Live public leases, in activation order. A signaled lease still
    /// counts as active until its owner has finished cancellation/cleanup.
    active_public: Vec<(u64, watch::Sender<bool>)>,
    next_lease_id: u64,
    exclusive: bool,
    next_waiter_id: u64,
    waiters: VecDeque<Waiter>,
    queued_by_caller: HashMap<QueueCaller, usize>,
    /// Waiters from remote peers, bounded inside `max_queue_depth`.
    queued_remote: usize,
    /// Active higher-tier callers awaiting public preemption; while non-zero,
    /// `promote_eligible_locked` never promotes queued PublicPool waiters.
    preempt_waiters: usize,
}

struct Waiter {
    id: u64,
    caller: QueueCaller,
    grant: oneshot::Sender<SlotPermit>,
    status: watch::Sender<QueueStatus>,
}

impl QueueState {
    fn can_activate(&self, caller: QueueCaller, max_active: usize, remote_limit: usize) -> bool {
        !self.exclusive
            && self.active_total < max_active
            && (!caller.is_remote() || self.active_remote < remote_limit)
    }

    fn activate(&mut self, caller: QueueCaller) -> Option<(u64, watch::Receiver<bool>)> {
        self.active_total += 1;
        if caller.is_remote() {
            self.active_remote += 1;
        }
        if caller.is_public() {
            self.next_lease_id = self.next_lease_id.wrapping_add(1);
            let id = self.next_lease_id;
            let (tx, rx) = watch::channel(false);
            self.active_public.push((id, tx));
            Some((id, rx))
        } else {
            None
        }
    }

    fn deactivate(&mut self, permit: &SlotPermit) {
        debug_assert!(self.active_total > 0, "slot permit underflow");
        self.active_total = self.active_total.saturating_sub(1);
        if permit.remote {
            debug_assert!(self.active_remote > 0, "remote slot permit underflow");
            self.active_remote = self.active_remote.saturating_sub(1);
        }
        if let Some((id, _)) = &permit.public_lease {
            self.active_public.retain(|(active_id, _)| active_id != id);
        }
        if permit.exclusive {
            self.exclusive = false;
        }
    }

    fn queued(&self, caller: QueueCaller) -> usize {
        self.queued_by_caller
            .get(&caller.quota_key())
            .copied()
            .unwrap_or(0)
    }

    fn release_queued(&mut self, caller: QueueCaller) {
        if caller.is_remote() {
            self.queued_remote = self.queued_remote.saturating_sub(1);
        }
        let caller = caller.quota_key();
        if let Some(count) = self.queued_by_caller.get_mut(&caller) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.queued_by_caller.remove(&caller);
            }
        }
    }

    /// Tell every waiter its current 1-based position. Waiters whose
    /// position and depth are unchanged are not woken.
    fn publish_positions(&self) {
        let depth = u32::try_from(self.waiters.len()).unwrap_or(u32::MAX);
        for (index, waiter) in self.waiters.iter().enumerate() {
            let status = QueueStatus {
                position: u32::try_from(index + 1).unwrap_or(u32::MAX),
                depth,
            };
            waiter.status.send_if_modified(|current| {
                if *current == status {
                    false
                } else {
                    *current = status;
                    true
                }
            });
        }
    }
}

impl SlotQueue {
    /// A queue whose remote ceiling is `remote_limit()`, consulted on every
    /// admission and wakeup. `0` admits no remote work at all, matching the
    /// policy engine, which pauses remote serving at that ceiling.
    pub fn new(
        config: SlotQueueConfig,
        remote_limit: impl Fn() -> usize + Send + Sync + 'static,
    ) -> Arc<Self> {
        let config = SlotQueueConfig {
            max_active_slots: config.max_active_slots.max(1),
            ..config
        };
        Arc::new(Self {
            config,
            remote_limit: Arc::new(remote_limit),
            state: Mutex::new(QueueState::default()),
            preempt_notify: tokio::sync::Notify::new(),
        })
    }

    /// A queue whose remote ceiling follows the live policy.
    pub fn with_policy(
        config: SlotQueueConfig,
        policy: Arc<crate::policy::PolicyEngine>,
    ) -> Arc<Self> {
        Self::new(config, move || {
            policy.config().max_concurrent_remote_jobs as usize
        })
    }

    pub fn config(&self) -> SlotQueueConfig {
        self.config
    }

    /// Current metadata-only counters.
    pub fn stats(&self) -> QueueStats {
        let state = self.lock_state();
        QueueStats {
            active_slots: state.active_total,
            max_slots: self.config.max_active_slots,
            queued: state.waiters.len(),
            max_queue_depth: self.config.max_queue_depth,
        }
    }

    /// Take a slot only if one is free right now; never queue. Used by the
    /// non-queueing callers. A higher tier can request public cancellation,
    /// but must retry to acquire a slot if it does not wait with a ticket.
    pub fn try_acquire(self: &Arc<Self>, caller: QueueCaller) -> Option<SlotPermit> {
        let mut state = self.lock_state();
        self.promote_eligible_locked(&mut state, caller.priority());
        let remote_limit = self.remote_limit();
        let permit = state
            .can_activate(caller, self.config.max_active_slots, remote_limit)
            .then(|| self.permit(&mut state, caller));
        self.promote_locked(&mut state);
        if permit.is_none() {
            self.signal_preemption_locked(&state, Some(caller));
        }
        permit
    }

    /// Take an idle slot for low-priority background work (such as keep-warm
    /// hydration) atomically ONLY when no slots are active and no callers are
    /// waiting. Never preempts existing work (including Public Pool jobs),
    /// does not count against remote limits, and returns a preemptible permit
    /// whose [`SlotPermit::preemption_signal`] fires as soon as a Local or
    /// Trusted Circle caller needs the GPU.
    pub fn try_acquire_background_idle(self: &Arc<Self>) -> Option<SlotPermit> {
        let mut state = self.lock_state();
        if state.exclusive
            || state.active_total != 0
            || !state.waiters.is_empty()
            || self.config.max_active_slots == 0
        {
            return None;
        }
        state.active_total += 1;
        state.next_lease_id = state.next_lease_id.wrapping_add(1);
        let id = state.next_lease_id;
        let (tx, rx) = watch::channel(false);
        state.active_public.push((id, tx));
        Some(SlotPermit {
            queue: Some(self.clone()),
            remote: false,
            exclusive: false,
            public_lease: Some((id, rx)),
        })
    }

    /// An exclusive device lease for another workload sharing this GPU.
    /// Public requests deliberately cannot take exclusive workload leases.
    /// Dropping the permit returns the queue to its usual concurrency.
    pub fn try_acquire_exclusive(self: &Arc<Self>, caller: QueueCaller) -> Option<SlotPermit> {
        if caller.is_public() {
            return None;
        }
        let mut state = self.lock_state();
        self.promote_eligible_locked(&mut state, caller.priority());
        if state.active_total != 0
            || !state.can_activate(caller, self.config.max_active_slots, self.remote_limit())
        {
            self.promote_locked(&mut state);
            // An exclusive caller needs every public lease to finish, not
            // just a single ordinary slot.
            if state.active_total == state.active_public.len()
                && (!caller.is_remote() || self.remote_limit() > 0)
            {
                for (_, signal) in &state.active_public {
                    signal.send_replace(true);
                }
            }
            return None;
        }
        let mut permit = self.permit(&mut state, caller);
        state.exclusive = true;
        permit.exclusive = true;
        Some(permit)
    }

    /// Acquire a slot (normal or exclusive) for a higher-tier caller, waiting
    /// briefly for active public-pool jobs to yield after preemption instead of
    /// letting queued public jobs jump ahead and starve local GPU workloads.
    /// Returns `None` immediately when non-public work holds the GPU.
    pub async fn acquire_preempting_public(
        self: &Arc<Self>,
        caller: QueueCaller,
        exclusive: bool,
        wait: Duration,
    ) -> Option<SlotPermit> {
        if caller.is_public() {
            return if exclusive {
                None
            } else {
                self.try_acquire(caller)
            };
        }
        let immediate = if exclusive {
            self.try_acquire_exclusive(caller)
        } else {
            self.try_acquire(caller)
        };
        if immediate.is_some() {
            return immediate;
        }
        {
            let mut state = self.lock_state();
            let public_blocks = if exclusive {
                !state.active_public.is_empty() && state.active_total == state.active_public.len()
            } else {
                !state.active_public.is_empty()
            };
            if !public_blocks || (caller.is_remote() && self.remote_limit() == 0) {
                return None;
            }
            state.preempt_waiters += 1;
            for (_, signal) in &state.active_public {
                signal.send_replace(true);
            }
        }
        struct PreemptWaitGuard {
            queue: Arc<SlotQueue>,
        }
        impl Drop for PreemptWaitGuard {
            fn drop(&mut self) {
                let mut state = self.queue.lock_state();
                state.preempt_waiters = state.preempt_waiters.saturating_sub(1);
                self.queue.promote_locked(&mut state);
            }
        }
        let _guard = PreemptWaitGuard {
            queue: Arc::clone(self),
        };
        let deadline = TokioInstant::now() + wait;
        loop {
            let notified = self.preempt_notify.notified();
            let acquired = if exclusive {
                self.try_acquire_exclusive(caller)
            } else {
                self.try_acquire(caller)
            };
            if acquired.is_some() {
                return acquired;
            }
            {
                let state = self.lock_state();
                if state.active_public.is_empty() {
                    return None;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return if exclusive {
                    self.try_acquire_exclusive(caller)
                } else {
                    self.try_acquire(caller)
                };
            }
        }
    }

    /// Take a free slot, or join the queue. Fails when the queue or the
    /// caller's share of it is full, or for a remote caller while the remote
    /// ceiling is `0`.
    pub fn admit(self: &Arc<Self>, caller: QueueCaller) -> Result<Admission, QueueRejection> {
        self.admit_inner(caller, true)
    }

    /// Legacy batch calls normally refuse rather than queue (the wire
    /// protocol cannot send progress). Allow a higher-tier batch call to
    /// wait when active public work can release sufficient capacity; it
    /// then receives the same ordered handoff as live calls.
    pub fn admit_batch(self: &Arc<Self>, caller: QueueCaller) -> Result<Admission, QueueRejection> {
        self.admit_inner(caller, false)
    }

    fn admit_inner(
        self: &Arc<Self>,
        caller: QueueCaller,
        allow_general_queue: bool,
    ) -> Result<Admission, QueueRejection> {
        let mut state = self.lock_state();
        let remote_limit = self.remote_limit();
        if caller.is_remote() && remote_limit == 0 {
            // Never queue work that could not be promoted.
            self.promote_locked(&mut state);
            return Err(QueueRejection::RemoteClosed);
        }
        // Earlier waiters of the same or higher tier that became eligible
        // (for example on a policy reload) go first.
        self.promote_eligible_locked(&mut state, caller.priority());
        if state.can_activate(caller, self.config.max_active_slots, remote_limit) {
            let permit = self.permit(&mut state, caller);
            self.promote_locked(&mut state);
            return Ok(Admission::Ready(permit));
        }
        if !allow_general_queue {
            let public_active = state.active_public.len();
            let public_blocks = !caller.is_public()
                && public_active > 0
                && state.active_total - public_active < self.config.max_active_slots
                && (!caller.is_remote() || state.active_remote - public_active < remote_limit);
            if !public_blocks {
                self.promote_locked(&mut state);
                return Err(QueueRejection::Busy);
            }
        }
        let caller_cap = if caller.is_remote() {
            self.config.max_queued_per_peer
        } else {
            self.config.max_queued_local
        };
        let full = state.waiters.len() >= self.config.max_queue_depth
            || (caller.is_remote() && state.queued_remote >= self.max_queued_remote());
        if full {
            if !caller.is_public()
                && state.queued(caller) < caller_cap
                && state
                    .waiters
                    .back()
                    .is_some_and(|waiter| waiter.caller.is_public())
            {
                // A lower-priority public backlog must not be able to occupy
                // all of a Trusted Circle caller's available queue capacity.
                // Dropping the grant sender cleanly closes that public ticket.
                if let Some(waiter) = state.waiters.pop_back() {
                    state.release_queued(waiter.caller);
                }
            } else {
                self.promote_locked(&mut state);
                return Err(QueueRejection::QueueFull);
            }
        }
        if state.queued(caller) >= caller_cap {
            self.promote_locked(&mut state);
            return Err(QueueRejection::CallerLimit);
        }

        state.next_waiter_id = state.next_waiter_id.wrapping_add(1);
        let id = state.next_waiter_id;
        let index = state
            .waiters
            .iter()
            .position(|waiter| waiter.caller.priority() > caller.priority())
            .unwrap_or(state.waiters.len());
        let position = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let depth = u32::try_from(state.waiters.len() + 1).unwrap_or(u32::MAX);
        let (grant_tx, grant_rx) = oneshot::channel();
        let (status_tx, status_rx) = watch::channel(QueueStatus { position, depth });
        state.waiters.insert(
            index,
            Waiter {
                id,
                caller,
                grant: grant_tx,
                status: status_tx,
            },
        );
        *state
            .queued_by_caller
            .entry(caller.quota_key())
            .or_default() += 1;
        if caller.is_remote() {
            state.queued_remote += 1;
        }
        self.promote_locked(&mut state);
        Ok(Admission::Queued(QueueTicket {
            queue: Arc::clone(self),
            id,
            grant: grant_rx,
            status: status_rx,
            enqueued_at: TokioInstant::now(),
        }))
    }

    /// Whether the remote ceiling still covers every remote job holding a
    /// slot, including the caller's own. Checked again after a queue wait,
    /// right before dispatch: a ceiling lowered while the job waited (or to
    /// `0`) stops it before it reaches the worker. Running work is not
    /// affected.
    pub fn remote_dispatch_allowed(&self) -> bool {
        let remote_limit = self.remote_limit();
        let state = self.lock_state();
        remote_limit > 0 && state.active_remote <= remote_limit
    }

    fn remote_limit(&self) -> usize {
        (self.remote_limit)()
    }

    /// Queue positions remote peers may hold together; the rest of
    /// `max_queue_depth` stays reserved for this node's own callers.
    fn max_queued_remote(&self) -> usize {
        self.config
            .max_queue_depth
            .saturating_sub(self.config.max_queued_local)
    }

    fn permit(self: &Arc<Self>, state: &mut QueueState, caller: QueueCaller) -> SlotPermit {
        SlotPermit {
            queue: Some(Arc::clone(self)),
            remote: caller.is_remote(),
            exclusive: false,
            public_lease: state.activate(caller),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, QueueState> {
        // The guarded data is plain counters and channels; a panic while
        // holding the lock cannot leave an invariant half-applied that
        // reading through the poison would expose.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand free slots to eligible waiters, then re-number and signal any
    /// public work blocking higher priorities. Never awaits.
    fn promote_locked(self: &Arc<Self>, state: &mut QueueState) {
        self.promote_eligible_locked(state, u8::MAX);
        self.signal_preemption_locked(state, None);
    }

    /// Promote within the given maximum (numerical) priority. During a new
    /// arrival, this prevents lower tiers from claiming a newly eligible slot
    /// before the higher-priority arrival itself is considered.
    fn promote_eligible_locked(self: &Arc<Self>, state: &mut QueueState, through_priority: u8) {
        let remote_limit = self.remote_limit();
        let max_active = self.config.max_active_slots;
        while let Some(waiter) = state
            .waiters
            .iter()
            .position(|waiter| {
                waiter.caller.priority() <= through_priority
                    && (!waiter.caller.is_public() || state.preempt_waiters == 0)
                    && state.can_activate(waiter.caller, max_active, remote_limit)
            })
            .and_then(|index| state.waiters.remove(index))
        {
            state.release_queued(waiter.caller);
            let permit = self.permit(state, waiter.caller);
            if let Err(mut returned) = waiter.grant.send(permit) {
                // The waiter went away between being chosen and the handoff.
                // Undo the activation here, under the lock (dropping an armed
                // permit would re-enter this mutex), and try the next waiter.
                returned.queue = None;
                state.deactivate(&returned);
            }
        }
        state.publish_positions();
    }

    /// Signal only as many public leases as would be needed to satisfy the
    /// higher-priority demand. Already-signaled permits are counted as
    /// prospective releases here, but remain active in the actual table.
    fn signal_preemption_locked(&self, state: &QueueState, additional: Option<QueueCaller>) {
        if state.active_public.is_empty() {
            return;
        }
        let remote_limit = self.remote_limit();
        let mut available = state
            .active_public
            .iter()
            .filter(|(_, signal)| !*signal.borrow())
            .map(|(_, signal)| signal)
            .collect::<Vec<_>>()
            .into_iter();
        let pending = state.active_public.len() - available.len();
        let mut active_total = state.active_total.saturating_sub(pending);
        let mut active_remote = state.active_remote.saturating_sub(pending);
        for priority in 0..=1 {
            let callers = state
                .waiters
                .iter()
                .map(|waiter| waiter.caller)
                .chain(additional)
                .filter(|caller| caller.priority() == priority);
            for caller in callers {
                if caller.is_remote() && remote_limit == 0 {
                    continue;
                }
                let needed_slots = (active_total + 1).saturating_sub(self.config.max_active_slots);
                let needed_remote = if caller.is_remote() {
                    (active_remote + 1).saturating_sub(remote_limit)
                } else {
                    0
                };
                let needed = needed_slots.max(needed_remote);
                // If even every public release would not unblock this
                // caller, it is waiting on non-public work instead.
                if needed > available.len() {
                    continue;
                }
                for signal in available.by_ref().take(needed) {
                    signal.send_replace(true);
                }
                active_total = active_total.saturating_sub(needed) + 1;
                active_remote =
                    active_remote.saturating_sub(needed) + usize::from(caller.is_remote());
            }
        }
    }
}

/// One active execution slot. Dropping it frees the slot and hands it to
/// the next eligible waiter.
#[must_use = "dropping a SlotPermit releases the slot immediately"]
pub struct SlotPermit {
    queue: Option<Arc<SlotQueue>>,
    remote: bool,
    exclusive: bool,
    public_lease: Option<(u64, watch::Receiver<bool>)>,
}

impl SlotPermit {
    /// A public lease's cancellation signal. Clone before moving the permit
    /// into execution; cancellation must stop the worker before the permit
    /// is dropped. Local and Trusted Circle leases have no such signal.
    pub fn preemption_signal(&self) -> Option<watch::Receiver<bool>> {
        self.public_lease.as_ref().map(|(_, signal)| signal.clone())
    }
}

/// Wait for public preemption, cancel-safely; for a non-public permit (or a
/// public permit normally released without preemption), this never resolves.
pub async fn wait_for_preemption(signal: Option<watch::Receiver<bool>>) {
    if let Some(mut signal) = signal {
        if signal.wait_for(|requested| *requested).await.is_ok() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

impl std::fmt::Debug for SlotPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotPermit")
            .field("remote", &self.remote)
            .field("armed", &self.queue.is_some())
            .finish()
    }
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        let Some(queue) = self.queue.take() else {
            return;
        };
        {
            let mut state = queue.lock_state();
            state.deactivate(self);
            queue.promote_locked(&mut state);
        }
        queue.preempt_notify.notify_waiters();
    }
}

/// What a waiting [`QueueTicket`] observed next.
#[derive(Debug)]
pub enum TicketUpdate {
    /// The slot is ours.
    Granted(SlotPermit),
    /// Our position or the queue length changed.
    Moved(QueueStatus),
    /// The slot can no longer arrive.
    Closed,
}

/// Signal that a granted slot can no longer arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("slot queue closed")]
pub struct QueueClosed;

/// A place in line. Dropping it leaves the queue; a slot handed over
/// concurrently is released again by the permit's own drop.
#[must_use = "dropping a QueueTicket leaves the queue immediately"]
pub struct QueueTicket {
    queue: Arc<SlotQueue>,
    id: u64,
    grant: oneshot::Receiver<SlotPermit>,
    status: watch::Receiver<QueueStatus>,
    enqueued_at: TokioInstant,
}

impl std::fmt::Debug for QueueTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueueTicket")
            .field("id", &self.id)
            .field("status", &*self.status.borrow())
            .finish()
    }
}

impl QueueTicket {
    /// The latest published position.
    pub fn status(&self) -> QueueStatus {
        *self.status.borrow()
    }

    /// Wait for the next position change. `None` once this waiter left the
    /// line (its slot was granted); callers should then await
    /// [`Self::granted`]. Cancel-safe.
    pub async fn status_changed(&mut self) -> Option<QueueStatus> {
        self.status.changed().await.ok()?;
        Some(*self.status.borrow_and_update())
    }

    /// Wait for the slot. Cancel-safe: polling by reference never loses a
    /// handed-over permit.
    pub async fn granted(&mut self) -> Result<SlotPermit, QueueClosed> {
        (&mut self.grant).await.map_err(|_| QueueClosed)
    }

    /// Wait for the slot or the next position change, whichever comes
    /// first; the slot wins a tie. Cancel-safe, so it can sit in a
    /// `tokio::select!` next to heartbeats, deadlines and cancellation.
    pub async fn next_update(&mut self) -> TicketUpdate {
        let grant = &mut self.grant;
        let status = &mut self.status;
        tokio::select! {
            biased;
            granted = grant => {
                return granted.map_or(TicketUpdate::Closed, TicketUpdate::Granted);
            }
            changed = status.changed() => {
                if changed.is_ok() {
                    return TicketUpdate::Moved(*status.borrow_and_update());
                }
            }
        }
        // Our waiter left the line, which only happens once the handoff was
        // made (or this ticket is being dropped): the grant is resolved.
        (&mut self.grant)
            .await
            .map_or(TicketUpdate::Closed, TicketUpdate::Granted)
    }

    /// Deadline wins ties, even when a slot has already been handed off.
    pub(super) async fn next_update_before(
        &mut self,
        deadline: TokioInstant,
    ) -> Option<TicketUpdate> {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => None,
            // A sub-millisecond deadline may pass before the timer wakes.
            update = self.next_update() => (TokioInstant::now() < deadline).then_some(update),
        }
    }

    /// When this waiter should give up: `max_queue_wait` after it joined,
    /// or `job_deadline` if that is sooner.
    pub fn wait_deadline(&self, job_deadline: Option<TokioInstant>) -> TokioInstant {
        let own = self.enqueued_at + self.queue.config.max_queue_wait;
        job_deadline.map_or(own, |deadline| deadline.min(own))
    }

    /// Re-check eligibility now (heartbeat hook), so a raised remote ceiling
    /// is honoured without waiting for some other slot to free.
    pub fn refresh(&self) {
        let mut state = self.queue.lock_state();
        self.queue.promote_locked(&mut state);
    }
}

impl Drop for QueueTicket {
    fn drop(&mut self) {
        let mut state = self.queue.lock_state();
        if let Some(index) = state.waiters.iter().position(|waiter| waiter.id == self.id) {
            if let Some(waiter) = state.waiters.remove(index) {
                state.release_queued(waiter.caller);
            }
        }
        // Re-number the waiters behind us. If our slot was already handed
        // over, the permit still sits in `self.grant`; it is dropped (and the
        // slot released) after this function returns and the lock is free.
        self.queue.promote_locked(&mut state);
    }
}

/// The progress event a queued job reports. Position and depth are encoded
/// in the message because `ProgressUpdate` is part of the frozen v0.2.0
/// event schema.
pub fn queued_progress(status: QueueStatus) -> ProgressUpdate {
    ProgressUpdate {
        kind: QUEUED_PROGRESS_KIND.to_string(),
        fraction: None,
        message: Some(queued_message(status)),
    }
}

/// The human-readable text for a queue position.
pub fn queued_message(status: QueueStatus) -> String {
    format!(
        "{QUEUED_MESSAGE_PREFIX}{} of {})",
        status.position, status.depth
    )
}

/// The progress event a job reports when it leaves the queue.
pub fn dispatched_progress() -> ProgressUpdate {
    ProgressUpdate {
        kind: DISPATCHED_PROGRESS_KIND.to_string(),
        fraction: None,
        message: Some(DISPATCHED_MESSAGE.to_string()),
    }
}

/// Strictly parse a queued progress event, local or relayed from a peer.
/// Anything that is not exactly the [`queued_progress`] shape with sane
/// numbers yields `None`, so peer-supplied text never reaches a client.
pub fn parse_queued_progress(progress: &ProgressUpdate) -> Option<QueueStatus> {
    if progress.kind != QUEUED_PROGRESS_KIND {
        return None;
    }
    let rest = progress
        .message
        .as_deref()?
        .strip_prefix(QUEUED_MESSAGE_PREFIX)?
        .strip_suffix(')')?;
    let (position, depth) = rest.split_once(" of ")?;
    let parse = |digits: &str| -> Option<u32> {
        if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    };
    let (position, depth) = (parse(position)?, parse(depth)?);
    (1 <= position && position <= depth && depth <= MAX_REPORTED_QUEUE_DEPTH)
        .then_some(QueueStatus { position, depth })
}

/// Test doubles shared by the router and HTTP test suites.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use phase_protocol::{JobHandle, JobSpec, JobStream, SignedManifest, WorkerError};

    use crate::echo::EchoWorker;

    /// Echo worker whose stream waits for one `release` permit before
    /// producing anything, so a test decides exactly when a slot frees.
    #[derive(Clone)]
    pub(crate) struct HeldWorker {
        release: Arc<tokio::sync::Semaphore>,
        calls: Arc<AtomicUsize>,
        inner: EchoWorker,
    }

    impl HeldWorker {
        pub(crate) fn new() -> Self {
            Self {
                release: Arc::new(tokio::sync::Semaphore::new(0)),
                calls: Arc::new(AtomicUsize::new(0)),
                inner: EchoWorker::new(),
            }
        }

        /// Let one held (or future) job stream run.
        pub(crate) fn release_one(&self) {
            self.release.add_permits(1);
        }

        /// How many jobs reached the worker.
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl phase_protocol::Worker for HeldWorker {
        fn supported_kinds(&self) -> &[phase_protocol::JobSpecKind] {
            &[phase_protocol::JobSpecKind::Inference]
        }

        async fn execute(
            &self,
            job: SignedManifest<JobSpec>,
        ) -> Result<(JobHandle, JobStream), WorkerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (handle, mut inner) = self.inner.execute(job).await?;
            let release = Arc::clone(&self.release);
            let stream: JobStream = Box::pin(async_stream::stream! {
                if let Ok(permit) = release.acquire().await {
                    permit.forget();
                }
                while let Some(event) = futures::StreamExt::next(&mut inner).await {
                    yield event;
                }
            });
            Ok((handle, stream))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn queue(config: SlotQueueConfig) -> Arc<SlotQueue> {
        SlotQueue::new(config, || usize::MAX)
    }

    fn one_slot() -> Arc<SlotQueue> {
        queue(SlotQueueConfig::default())
    }

    fn ready(admission: Result<Admission, QueueRejection>) -> SlotPermit {
        match admission {
            Ok(Admission::Ready(permit)) => permit,
            Ok(Admission::Queued(_)) => panic!("expected an immediate slot, got queued"),
            Err(error) => panic!("expected an immediate slot, got {error}"),
        }
    }

    fn queued(admission: Result<Admission, QueueRejection>) -> QueueTicket {
        match admission {
            Ok(Admission::Queued(ticket)) => ticket,
            Ok(Admission::Ready(_)) => panic!("expected to queue, got a slot"),
            Err(error) => panic!("expected to queue, got {error}"),
        }
    }

    fn positions(tickets: &[&QueueTicket]) -> Vec<(u32, u32)> {
        tickets
            .iter()
            .map(|ticket| {
                let status = ticket.status();
                (status.position, status.depth)
            })
            .collect()
    }

    #[tokio::test]
    async fn image_lease_excludes_every_text_slot_and_releases_waiters() {
        let queue = queue(SlotQueueConfig {
            max_active_slots: 4,
            ..Default::default()
        });
        let ordinary = queue.try_acquire(QueueCaller::Local).unwrap();
        assert!(queue.try_acquire_exclusive(QueueCaller::Local).is_none());
        drop(ordinary);
        let image = queue.try_acquire_exclusive(QueueCaller::Local).unwrap();
        assert!(queue.try_acquire(QueueCaller::Local).is_none());
        assert!(queue
            .try_acquire(QueueCaller::Peer(PeerId::random()))
            .is_none());
        let mut waiter = queued(queue.admit(QueueCaller::Local));
        drop(image);
        assert!(matches!(
            waiter.next_update().await,
            TicketUpdate::Granted(_)
        ));
    }

    #[tokio::test]
    async fn waiters_are_served_by_tier_then_arrival_order() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut first = queued(queue.admit(QueueCaller::Local));
        let peer = PeerId::random();
        let mut second = queued(queue.admit(QueueCaller::Peer(peer)));
        let mut third = queued(queue.admit(QueueCaller::Local));
        assert_eq!(
            positions(&[&first, &second, &third]),
            [(1, 3), (3, 3), (2, 3)]
        );
        assert_eq!(queue.stats().queued, 3);

        drop(running);
        let running = first.granted().await.expect("oldest local first");
        assert_eq!(positions(&[&second, &third]), [(2, 2), (1, 2)]);
        drop(running);
        let running = third.granted().await.expect("next local");
        drop(running);
        let running = second.granted().await.expect("then trusted");
        assert_eq!(
            queue.stats(),
            QueueStats {
                active_slots: 1,
                max_slots: 1,
                queued: 0,
                max_queue_depth: DEFAULT_MAX_QUEUE_DEPTH,
            }
        );
        drop(running);
        assert_eq!(queue.stats().active_slots, 0);
    }

    #[tokio::test]
    async fn all_three_tiers_are_ordered_with_fifo_inside_each_tier() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut public_first = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let mut trusted_first = queued(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        let mut public_second = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let mut local = queued(queue.admit(QueueCaller::Local));
        let mut trusted_second = queued(queue.admit(QueueCaller::Peer(PeerId::random())));
        assert_eq!(
            positions(&[
                &public_first,
                &trusted_first,
                &public_second,
                &local,
                &trusted_second,
            ]),
            [(4, 5), (2, 5), (5, 5), (1, 5), (3, 5)]
        );

        drop(running);
        for ticket in [
            &mut local,
            &mut trusted_first,
            &mut trusted_second,
            &mut public_first,
            &mut public_second,
        ] {
            let permit = tokio::time::timeout(Duration::from_secs(1), ticket.granted())
                .await
                .expect("highest priority ticket must run next")
                .expect("ticket granted");
            assert_eq!(queue.stats().active_slots, 1);
            drop(permit);
        }
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 0);
    }

    #[tokio::test]
    async fn new_trusted_arrival_precedes_public_waiter_when_remote_ceiling_rises() {
        let limit = Arc::new(AtomicUsize::new(1));
        let queue = SlotQueue::new(
            SlotQueueConfig {
                max_active_slots: 3,
                ..Default::default()
            },
            {
                let limit = Arc::clone(&limit);
                move || limit.load(Ordering::SeqCst)
            },
        );
        let first = ready(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        let mut public = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        limit.store(2, Ordering::SeqCst);
        let second = ready(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        assert_eq!(queue.stats().active_slots, 2);
        assert_eq!(queue.stats().queued, 1);
        drop(first);
        let public = public.granted().await.unwrap();
        assert!(!*public.preemption_signal().unwrap().borrow());
        drop(second);
        drop(public);
        assert_eq!(queue.stats().active_slots, 0);
    }

    #[tokio::test]
    async fn local_preempts_public_without_releasing_the_slot_early() {
        let queue = one_slot();
        let public = ready(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let signal = public.preemption_signal().expect("public is preemptible");
        let mut second_public = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        assert!(!*signal.borrow(), "other public work does not preempt");
        let mut trusted = queued(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        tokio::time::timeout(Duration::from_secs(1), wait_for_preemption(Some(signal)))
            .await
            .expect("trusted arrival signals active public lease");
        let mut local = queued(queue.admit(QueueCaller::Local));
        assert_eq!(
            positions(&[&second_public, &trusted, &local]),
            [(3, 3), (2, 3), (1, 3)]
        );
        assert_eq!(queue.stats().active_slots, 1);
        assert!(
            queue.try_acquire(QueueCaller::Local).is_none(),
            "preempting work cannot enter until the public worker has stopped"
        );
        drop(public);

        let local = local.granted().await.unwrap();
        assert!(local.preemption_signal().is_none());
        drop(local);
        let trusted = trusted.granted().await.unwrap();
        assert!(trusted.preemption_signal().is_none());
        drop(trusted);
        let public = second_public.granted().await.unwrap();
        assert!(!*public.preemption_signal().unwrap().borrow());
        drop(public);
        let state = queue.lock_state();
        assert_eq!(state.active_total, 0);
        assert_eq!(state.active_remote, 0);
        assert!(state.active_public.is_empty());
    }

    #[tokio::test]
    async fn public_revocation_cancels_only_enough_leases_for_higher_tier_demand() {
        let queue = SlotQueue::new(
            SlotQueueConfig {
                max_active_slots: 3,
                ..SlotQueueConfig::default()
            },
            || 2,
        );
        let public_first = ready(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let public_second = ready(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let local = ready(queue.admit(QueueCaller::Local));
        let mut trusted_waiter = queued(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        let signal_first = public_first.preemption_signal().unwrap();
        let signal_second = public_second.preemption_signal().unwrap();
        assert!(*signal_first.borrow());
        assert!(
            !*signal_second.borrow(),
            "one release satisfies one request"
        );
        trusted_waiter.refresh();
        assert!(
            !*signal_second.borrow(),
            "repeated wakeups cannot over-preempt"
        );
        drop(public_first);
        let trusted = trusted_waiter.granted().await.unwrap();

        // The active remote ceiling is still full; a new local request
        // preempts just the remaining public lease.
        let mut local_waiter = queued(queue.admit(QueueCaller::Local));
        assert!(*signal_second.borrow());
        drop(public_second);
        let next_local = local_waiter.granted().await.unwrap();
        assert_eq!(queue.stats().active_slots, 3);
        drop(trusted);
        drop(local);
        drop(next_local);
        assert_eq!(queue.stats().active_slots, 0);
        let state = queue.lock_state();
        assert_eq!(state.active_remote, 0);
        assert!(state.active_public.is_empty());
    }

    #[tokio::test]
    async fn legacy_batch_queues_for_public_preemption_but_not_general_contention() {
        let queue = one_slot();
        let public = ready(queue.admit_batch(QueueCaller::PublicPool(PeerId::random())));
        let mut next_public = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let mut trusted = queued(queue.admit_batch(QueueCaller::TrustedCircle(PeerId::random())));
        assert!(*public.preemption_signal().unwrap().borrow());
        assert_eq!(positions(&[&next_public, &trusted]), [(2, 2), (1, 2)]);
        drop(public);
        let trusted = trusted.granted().await.unwrap();
        assert_eq!(
            queue
                .admit_batch(QueueCaller::TrustedCircle(PeerId::random()))
                .err(),
            Some(QueueRejection::Busy),
            "trusted contention keeps legacy immediate-busy behavior"
        );
        assert_eq!(
            queue
                .admit_batch(QueueCaller::PublicPool(PeerId::random()))
                .err(),
            Some(QueueRejection::Busy)
        );
        drop(trusted);
        drop(next_public.granted().await.unwrap());
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 0);
    }

    #[tokio::test]
    async fn public_queue_saturation_does_not_block_trusted_admission() {
        let queue = queue(SlotQueueConfig {
            max_queue_depth: 3,
            max_queued_local: 1,
            ..Default::default()
        });
        let running = ready(queue.admit(QueueCaller::Local));
        let mut public_first = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let mut public_evicted = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        assert_eq!(
            queue.admit(QueueCaller::PublicPool(PeerId::random())).err(),
            Some(QueueRejection::QueueFull)
        );
        let mut trusted = queued(queue.admit(QueueCaller::TrustedCircle(PeerId::random())));
        assert_eq!(public_evicted.granted().await.unwrap_err(), QueueClosed);
        assert_eq!(positions(&[&public_first, &trusted]), [(2, 2), (1, 2)]);
        drop(running);
        drop(trusted.granted().await.unwrap());
        drop(public_first.granted().await.unwrap());
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 0);
        let state = queue.lock_state();
        assert!(state.queued_by_caller.is_empty());
        assert_eq!(state.queued_remote, 0);
        assert_eq!(state.active_remote, 0);
        assert!(state.active_public.is_empty());
    }

    #[tokio::test]
    async fn preempting_an_unclaimed_public_handoff_returns_the_slot() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut public = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        drop(running);
        // The public lease has been granted but is still in the ticket.
        let mut local = queued(queue.admit(QueueCaller::Local));
        let public = public.granted().await.unwrap();
        assert!(*public.preemption_signal().unwrap().borrow());
        drop(public);
        let local = local.granted().await.unwrap();
        drop(local);
        let state = queue.lock_state();
        assert_eq!(state.active_total, 0);
        assert_eq!(state.active_remote, 0);
        assert!(state.active_public.is_empty());
    }

    #[tokio::test]
    async fn failed_public_handoff_removes_its_preemption_record() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut closed = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let mut public = queued(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        closed.grant.close();
        drop(running);
        let running = public.granted().await.unwrap();
        let mut local = queued(queue.admit(QueueCaller::Local));
        assert!(*running.preemption_signal().unwrap().borrow());
        assert_eq!(queue.lock_state().active_public.len(), 1);
        drop(running);
        drop(local.granted().await.unwrap());
        assert!(queue.lock_state().active_public.is_empty());
        assert_eq!(queue.stats().active_slots, 0);
    }

    #[test]
    fn per_peer_wait_cap_is_shared_between_tiers() {
        let queue = one_slot();
        let _running = ready(queue.admit(QueueCaller::Local));
        let peer = PeerId::random();
        let _public = queued(queue.admit(QueueCaller::PublicPool(peer)));
        let _trusted = queued(queue.admit(QueueCaller::TrustedCircle(peer)));
        assert_eq!(
            queue.admit(QueueCaller::Peer(peer)).err(),
            Some(QueueRejection::CallerLimit)
        );
    }

    #[test]
    fn a_new_arrival_never_overtakes_the_queue() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let first = queued(queue.admit(QueueCaller::Local));
        drop(running);
        // The freed slot went to the waiter, not to whoever asks next.
        assert_eq!(queue.stats().active_slots, 1);
        assert!(queue.try_acquire(QueueCaller::Local).is_none());
        let _late = queued(queue.admit(QueueCaller::Local));
        drop(first);
    }

    #[test]
    fn per_peer_and_local_shares_are_bounded() {
        let queue = one_slot();
        let _running = ready(queue.admit(QueueCaller::Local));
        let noisy = QueueCaller::Peer(PeerId::random());
        let _a = queued(queue.admit(noisy));
        let _b = queued(queue.admit(noisy));
        assert_eq!(
            queue.admit(noisy).err(),
            Some(QueueRejection::CallerLimit),
            "a third waiter from one peer is refused"
        );
        // Other callers still get in line.
        let _other = queued(queue.admit(QueueCaller::Peer(PeerId::random())));
        let _local: Vec<_> = (0..DEFAULT_MAX_QUEUED_LOCAL)
            .map(|_| queued(queue.admit(QueueCaller::Local)))
            .collect();
        assert_eq!(
            queue.admit(QueueCaller::Local).err(),
            Some(QueueRejection::CallerLimit)
        );
        assert_eq!(QueueRejection::CallerLimit.to_string(), QUEUE_FULL_REASON);
    }

    #[test]
    fn total_queue_depth_is_bounded() {
        let queue = queue(SlotQueueConfig {
            max_queue_depth: 3,
            max_queued_local: 8,
            ..SlotQueueConfig::default()
        });
        let _running = ready(queue.admit(QueueCaller::Local));
        let _waiters: Vec<_> = (0..3)
            .map(|_| queued(queue.admit(QueueCaller::Local)))
            .collect();
        assert_eq!(
            queue.admit(QueueCaller::Local).err(),
            Some(QueueRejection::QueueFull)
        );
        assert_eq!(QueueRejection::QueueFull.to_string(), QUEUE_FULL_REASON);
        assert_eq!(queue.stats().queued, 3);
    }

    #[test]
    fn remote_waiters_always_leave_room_for_local_callers() {
        let queue = one_slot();
        let _running = ready(queue.admit(QueueCaller::Local));
        let remote_room = DEFAULT_MAX_QUEUE_DEPTH - DEFAULT_MAX_QUEUED_LOCAL;
        // Many peers, each within its own share, fill only the remote room.
        let _remote: Vec<_> = (0..remote_room / DEFAULT_MAX_QUEUED_PER_PEER)
            .flat_map(|_| {
                let peer = QueueCaller::Peer(PeerId::random());
                (0..DEFAULT_MAX_QUEUED_PER_PEER).map(move |_| peer)
            })
            .map(|peer| queued(queue.admit(peer)))
            .collect();
        assert_eq!(queue.stats().queued, remote_room);
        assert_eq!(
            queue.admit(QueueCaller::Peer(PeerId::random())).err(),
            Some(QueueRejection::QueueFull),
            "peers cannot take the positions reserved for local callers"
        );
        let _local: Vec<_> = (0..DEFAULT_MAX_QUEUED_LOCAL)
            .map(|_| queued(queue.admit(QueueCaller::Local)))
            .collect();
        assert_eq!(queue.stats().queued, DEFAULT_MAX_QUEUE_DEPTH);
        assert_eq!(
            queue.admit(QueueCaller::Local).err(),
            Some(QueueRejection::QueueFull)
        );
        // Leaving frees remote room again.
        drop(_remote);
        assert_eq!(queue.lock_state().queued_remote, 0);
        let _again = queued(queue.admit(QueueCaller::Peer(PeerId::random())));
    }

    #[test]
    fn a_zero_remote_ceiling_refuses_peers_but_never_blocks_local_work() {
        let limit = Arc::new(AtomicUsize::new(1));
        let queue = SlotQueue::new(
            SlotQueueConfig {
                max_active_slots: 2,
                ..SlotQueueConfig::default()
            },
            {
                let limit = Arc::clone(&limit);
                move || limit.load(Ordering::SeqCst)
            },
        );
        let remote = ready(queue.admit(QueueCaller::Peer(PeerId::random())));
        let waiting_remote = queued(queue.admit(QueueCaller::Peer(PeerId::random())));
        assert!(queue.remote_dispatch_allowed());

        limit.store(0, Ordering::SeqCst);
        assert_eq!(
            queue.admit(QueueCaller::Peer(PeerId::random())).err(),
            Some(QueueRejection::RemoteClosed)
        );
        assert_eq!(
            QueueRejection::RemoteClosed.to_string(),
            REMOTE_CLOSED_REASON
        );
        assert!(queue
            .try_acquire(QueueCaller::Peer(PeerId::random()))
            .is_none());
        assert!(!queue.remote_dispatch_allowed());
        // Local work still gets the free slot.
        let local = ready(queue.admit(QueueCaller::Local));
        drop(local);

        // A freed slot is not handed to the waiting peer while the ceiling is 0.
        drop(remote);
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 1);
        assert!(queue.try_acquire(QueueCaller::Local).is_some());

        limit.store(1, Ordering::SeqCst);
        waiting_remote.refresh();
        assert_eq!(queue.stats().queued, 0);
        assert_eq!(queue.stats().active_slots, 1);
    }

    #[tokio::test]
    async fn leaving_the_queue_renumbers_the_rest_and_frees_the_callers_share() {
        let queue = one_slot();
        let _running = ready(queue.admit(QueueCaller::Local));
        let peer = QueueCaller::Peer(PeerId::random());
        let first = queued(queue.admit(peer));
        let second = queued(queue.admit(peer));
        let mut third = queued(queue.admit(QueueCaller::Local));
        assert_eq!(queue.admit(peer).err(), Some(QueueRejection::CallerLimit));

        drop(first);
        assert_eq!(
            third.status_changed().await,
            Some(QueueStatus {
                position: 1,
                depth: 2,
            })
        );
        assert_eq!(positions(&[&second, &third]), [(2, 2), (1, 2)]);
        // The peer's share has room again.
        let again = queued(queue.admit(peer));
        assert_eq!(
            positions(&[&second, &third, &again]),
            [(2, 3), (1, 3), (3, 3)]
        );
        drop(second);
        drop(again);
        assert_eq!(positions(&[&third]), [(1, 1)]);
        assert_eq!(queue.stats().queued, 1);
    }

    #[tokio::test]
    async fn a_waiter_that_leaves_during_the_handoff_does_not_leak_the_slot() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut abandoned = queued(queue.admit(QueueCaller::Local));
        let mut next = queued(queue.admit(QueueCaller::Local));

        // Close the first waiter's receiver while it is still in line: the
        // handoff to it fails and must fall through to the next waiter.
        abandoned.grant.close();
        drop(running);
        let permit = next.granted().await.expect("slot skips the closed waiter");
        assert_eq!(queue.stats().active_slots, 1);
        drop(permit);
        drop(abandoned);
        assert_eq!(queue.stats().active_slots, 0);
        assert_eq!(queue.stats().queued, 0);
        assert!(queue.try_acquire(QueueCaller::Local).is_some());
    }

    #[tokio::test]
    async fn dropping_a_ticket_after_the_handoff_releases_the_slot() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let granted_but_unclaimed = queued(queue.admit(QueueCaller::Local));
        let mut next = queued(queue.admit(QueueCaller::Local));
        drop(running);
        // The permit now sits in the ticket's channel. Dropping the ticket
        // drops it, which must pass the slot on.
        assert_eq!(queue.stats().active_slots, 1);
        drop(granted_but_unclaimed);
        let permit = next.granted().await.expect("slot passes on");
        drop(permit);
        assert_eq!(queue.stats().active_slots, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_cancellations_never_leak_slots() {
        let queue = queue(SlotQueueConfig {
            max_active_slots: 2,
            max_queue_depth: 64,
            max_queued_local: 32,
            ..SlotQueueConfig::default()
        });
        let mut tasks = Vec::new();
        for index in 0..200_u64 {
            let queue = Arc::clone(&queue);
            tasks.push(tokio::spawn(async move {
                let caller = match index % 5 {
                    0 | 1 => QueueCaller::PublicPool(PeerId::random()),
                    2 => QueueCaller::TrustedCircle(PeerId::random()),
                    _ => QueueCaller::Local,
                };
                match queue.admit(caller) {
                    Ok(Admission::Ready(permit)) => {
                        tokio::task::yield_now().await;
                        drop(permit);
                    }
                    Ok(Admission::Queued(mut ticket)) => {
                        if index % 3 == 0 {
                            // Abandon while queued (possibly mid-handoff).
                            tokio::task::yield_now().await;
                            drop(ticket);
                        } else if let Ok(Ok(permit)) =
                            tokio::time::timeout(Duration::from_secs(5), ticket.granted()).await
                        {
                            tokio::task::yield_now().await;
                            drop(permit);
                        }
                    }
                    Err(_) => {}
                }
            }));
        }
        for task in tasks {
            task.await.expect("task");
        }
        let stats = queue.stats();
        assert_eq!(stats.active_slots, 0, "{stats:?}");
        assert_eq!(stats.queued, 0, "{stats:?}");
        let state = queue.lock_state();
        assert_eq!(state.active_remote, 0);
        assert!(state.active_public.is_empty());
        assert_eq!(state.queued_remote, 0);
        assert!(state.queued_by_caller.is_empty());
    }

    #[test]
    fn remote_ceiling_follows_the_live_limit_and_does_not_block_local_waiters() {
        let limit = Arc::new(AtomicUsize::new(1));
        let queue = SlotQueue::new(
            SlotQueueConfig {
                max_active_slots: 3,
                ..SlotQueueConfig::default()
            },
            {
                let limit = Arc::clone(&limit);
                move || limit.load(Ordering::SeqCst)
            },
        );
        let remote = ready(queue.admit(QueueCaller::Peer(PeerId::random())));
        let waiting_remote = queued(queue.admit(QueueCaller::Peer(PeerId::random())));
        // A local caller behind a remote waiter held back only by the remote
        // ceiling still gets one of the free slots.
        let _local = ready(queue.admit(QueueCaller::Local));
        assert_eq!(waiting_remote.status().position, 1);

        // Raising the ceiling admits the waiting remote on the next check.
        limit.store(2, Ordering::SeqCst);
        waiting_remote.refresh();
        assert_eq!(queue.stats().active_slots, 3);
        assert_eq!(queue.stats().queued, 0);
        drop(remote);
        drop(waiting_remote);
        assert_eq!(queue.stats().active_slots, 1);
    }

    #[test]
    fn wait_deadline_is_clamped_to_the_job_deadline() {
        let queue = one_slot();
        let _running = ready(queue.admit(QueueCaller::Local));
        let ticket = queued(queue.admit(QueueCaller::Local));
        let own = ticket.wait_deadline(None);
        let sooner = TokioInstant::now() + Duration::from_secs(1);
        assert_eq!(ticket.wait_deadline(Some(sooner)), sooner);
        assert_eq!(
            ticket.wait_deadline(Some(own + Duration::from_secs(60))),
            own
        );
    }

    #[test]
    fn queued_progress_round_trips_and_rejects_anything_else() {
        let status = QueueStatus {
            position: 3,
            depth: 7,
        };
        let progress = queued_progress(status);
        assert_eq!(progress.kind, "queued");
        assert_eq!(
            progress.message.as_deref(),
            Some("Waiting for an open slot (position 3 of 7)")
        );
        assert_eq!(parse_queued_progress(&progress), Some(status));

        for message in [
            "Waiting for an open slot (position 0 of 7)",
            "Waiting for an open slot (position 8 of 7)",
            "Waiting for an open slot (position +3 of 7)",
            "Waiting for an open slot (position 3 of 999999)",
            "Waiting for an open slot (position 3 of 7) <script>",
            "please visit example.invalid (position 3 of 7)",
        ] {
            let hostile = ProgressUpdate {
                kind: "queued".to_string(),
                fraction: None,
                message: Some(message.to_string()),
            };
            assert_eq!(parse_queued_progress(&hostile), None, "{message}");
        }
        assert_eq!(parse_queued_progress(&dispatched_progress()), None);
    }

    #[test]
    fn background_idle_slot_never_preempts_public_and_yields_to_local() {
        let queue = one_slot();
        // While a Public Pool job is active, background idle admission fails
        // without signalling preemption on the public permit.
        let public = ready(queue.admit(QueueCaller::PublicPool(PeerId::random())));
        let public_preempt = public.preemption_signal().expect("public signal");
        assert!(queue.try_acquire_background_idle().is_none());
        assert!(!*public_preempt.borrow());
        drop(public);

        // When completely idle, background admission succeeds and exposes a
        // preemption signal that fires immediately when a Local caller asks.
        let bg = queue
            .try_acquire_background_idle()
            .expect("idle background slot");
        let bg_preempt = bg.preemption_signal().expect("background signal");
        assert!(!*bg_preempt.borrow());
        assert!(queue.try_acquire(QueueCaller::Local).is_none());
        assert!(*bg_preempt.borrow());
        drop(bg);
        assert_eq!(queue.stats().active_slots, 0);
    }
}
