// SPDX-License-Identifier: AGPL-3.0-or-later

//! Fair, bounded FIFO admission for model execution slots.
//!
//! One [`SlotQueue`] is shared by every path that can start work on this
//! node's worker: local HTTP dispatch through the [`super::Router`], the v2
//! live relay and the v1 batch relay. A GPU worker gets one active slot by
//! default, so a local chat and a remote job never double-book
//! `llama-server` (which would stall the first request into its hang
//! watchdog). Work that cannot start right away waits in arrival order
//! instead of failing immediately.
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
//! A freed slot goes to the oldest waiter that is allowed to run. Remote
//! waiters held back only by the remote ceiling do not block an eligible
//! local waiter behind them. A new arrival is only admitted immediately when
//! no earlier waiter could take the slot, so nobody overtakes the queue.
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
    Peer(PeerId),
}

impl QueueCaller {
    fn is_remote(self) -> bool {
        matches!(self, Self::Peer(_))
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
    exclusive: bool,
    next_waiter_id: u64,
    waiters: VecDeque<Waiter>,
    queued_by_caller: HashMap<QueueCaller, usize>,
    /// Waiters from remote peers, bounded inside `max_queue_depth`.
    queued_remote: usize,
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

    fn activate(&mut self, caller: QueueCaller) {
        self.active_total += 1;
        if caller.is_remote() {
            self.active_remote += 1;
        }
    }

    fn deactivate(&mut self, remote: bool) {
        debug_assert!(self.active_total > 0, "slot permit underflow");
        self.active_total = self.active_total.saturating_sub(1);
        if remote {
            debug_assert!(self.active_remote > 0, "remote slot permit underflow");
            self.active_remote = self.active_remote.saturating_sub(1);
        }
    }

    fn queued(&self, caller: QueueCaller) -> usize {
        self.queued_by_caller.get(&caller).copied().unwrap_or(0)
    }

    fn release_queued(&mut self, caller: QueueCaller) {
        if caller.is_remote() {
            self.queued_remote = self.queued_remote.saturating_sub(1);
        }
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
    /// v1 batch relay, which has no channel for progress updates.
    pub fn try_acquire(self: &Arc<Self>, caller: QueueCaller) -> Option<SlotPermit> {
        let mut state = self.lock_state();
        self.promote_locked(&mut state);
        let remote_limit = self.remote_limit();
        if !state.can_activate(caller, self.config.max_active_slots, remote_limit) {
            return None;
        }
        state.activate(caller);
        Some(self.permit(caller))
    }

    /// An exclusive device lease for another workload sharing this GPU.
    /// Earlier eligible waiters keep their priority. Dropping the permit
    /// returns the queue to its usual concurrency.
    pub fn try_acquire_exclusive(self: &Arc<Self>, caller: QueueCaller) -> Option<SlotPermit> {
        let mut state = self.lock_state();
        self.promote_locked(&mut state);
        if state.active_total != 0
            || !state.can_activate(caller, self.config.max_active_slots, self.remote_limit())
        {
            return None;
        }
        state.activate(caller);
        state.exclusive = true;
        let mut permit = self.permit(caller);
        permit.exclusive = true;
        Some(permit)
    }

    /// Take a free slot, or join the queue. Fails when the queue or the
    /// caller's share of it is full, or for a remote caller while the remote
    /// ceiling is `0`.
    pub fn admit(self: &Arc<Self>, caller: QueueCaller) -> Result<Admission, QueueRejection> {
        let mut state = self.lock_state();
        // Earlier waiters that became eligible (for example after a policy
        // reload raised the remote ceiling) go first.
        self.promote_locked(&mut state);
        let remote_limit = self.remote_limit();
        if caller.is_remote() && remote_limit == 0 {
            // Never queue work that could not be promoted.
            return Err(QueueRejection::RemoteClosed);
        }
        if state.can_activate(caller, self.config.max_active_slots, remote_limit) {
            state.activate(caller);
            return Ok(Admission::Ready(self.permit(caller)));
        }
        if state.waiters.len() >= self.config.max_queue_depth
            || (caller.is_remote() && state.queued_remote >= self.max_queued_remote())
        {
            return Err(QueueRejection::QueueFull);
        }
        let caller_cap = match caller {
            QueueCaller::Local => self.config.max_queued_local,
            QueueCaller::Peer(_) => self.config.max_queued_per_peer,
        };
        if state.queued(caller) >= caller_cap {
            return Err(QueueRejection::CallerLimit);
        }

        state.next_waiter_id = state.next_waiter_id.wrapping_add(1);
        let id = state.next_waiter_id;
        let position = u32::try_from(state.waiters.len() + 1).unwrap_or(u32::MAX);
        let (grant_tx, grant_rx) = oneshot::channel();
        let (status_tx, status_rx) = watch::channel(QueueStatus {
            position,
            depth: position,
        });
        state.waiters.push_back(Waiter {
            id,
            caller,
            grant: grant_tx,
            status: status_tx,
        });
        *state.queued_by_caller.entry(caller).or_default() += 1;
        if caller.is_remote() {
            state.queued_remote += 1;
        }
        state.publish_positions();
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

    fn permit(self: &Arc<Self>, caller: QueueCaller) -> SlotPermit {
        SlotPermit {
            queue: Some(Arc::clone(self)),
            remote: caller.is_remote(),
            exclusive: false,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, QueueState> {
        // The guarded data is plain counters and channels; a panic while
        // holding the lock cannot leave an invariant half-applied that
        // reading through the poison would expose.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand free slots to the oldest eligible waiters, then re-number.
    /// Called with the lock held; never awaits.
    fn promote_locked(self: &Arc<Self>, state: &mut QueueState) {
        let remote_limit = self.remote_limit();
        let max_active = self.config.max_active_slots;
        while let Some(waiter) = state
            .waiters
            .iter()
            .position(|waiter| state.can_activate(waiter.caller, max_active, remote_limit))
            .and_then(|index| state.waiters.remove(index))
        {
            state.release_queued(waiter.caller);
            state.activate(waiter.caller);
            if let Err(mut returned) = waiter.grant.send(self.permit(waiter.caller)) {
                // The waiter went away between being chosen and the handoff.
                // Undo the activation here, under the lock (dropping an armed
                // permit would re-enter this mutex), and try the next waiter.
                returned.queue = None;
                state.deactivate(returned.remote);
            }
        }
        state.publish_positions();
    }
}

/// One active execution slot. Dropping it frees the slot and hands it to
/// the next eligible waiter.
#[must_use = "dropping a SlotPermit releases the slot immediately"]
pub struct SlotPermit {
    queue: Option<Arc<SlotQueue>>,
    remote: bool,
    exclusive: bool,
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
        let mut state = queue.lock_state();
        state.deactivate(self.remote);
        if self.exclusive {
            state.exclusive = false;
        }
        queue.promote_locked(&mut state);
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
    async fn waiters_are_served_in_arrival_order() {
        let queue = one_slot();
        let running = ready(queue.admit(QueueCaller::Local));
        let mut first = queued(queue.admit(QueueCaller::Local));
        let peer = PeerId::random();
        let mut second = queued(queue.admit(QueueCaller::Peer(peer)));
        let mut third = queued(queue.admit(QueueCaller::Local));
        assert_eq!(
            positions(&[&first, &second, &third]),
            [(1, 3), (2, 3), (3, 3)]
        );
        assert_eq!(queue.stats().queued, 3);

        drop(running);
        let running = first.granted().await.expect("first waiter is served first");
        assert_eq!(positions(&[&second, &third]), [(1, 2), (2, 2)]);
        drop(running);
        let running = second.granted().await.expect("then the second");
        drop(running);
        let running = third.granted().await.expect("then the third");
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
                position: 2,
                depth: 2,
            })
        );
        assert_eq!(positions(&[&second, &third]), [(1, 2), (2, 2)]);
        // The peer's share has room again.
        let again = queued(queue.admit(peer));
        assert_eq!(
            positions(&[&second, &third, &again]),
            [(1, 3), (2, 3), (3, 3)]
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
            max_queued_local: 64,
            ..SlotQueueConfig::default()
        });
        let mut tasks = Vec::new();
        for index in 0..200_u64 {
            let queue = Arc::clone(&queue);
            tasks.push(tokio::spawn(async move {
                match queue.admit(QueueCaller::Local) {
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
}
