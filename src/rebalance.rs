//! Rebalance configuration, progress, telemetry, and supervised worker handles.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// Routing strategy for foreground or supervised resizing. Manual advancement can switch
/// between the two protocols at any committed batch boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RebalanceMode {
    /// Pin the layout exclusively for each bounded batch.
    #[default]
    Exclusive,
    /// Move entries under shared routing, then retire empty slots exclusively.
    Shared,
}

/// Cumulative wall-clock samples for one generation. Concurrent assistants
/// contribute separately, so the sum can exceed generation wall time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct RebalanceTimings {
    /// Layout generation these counters belong to.
    pub generation: u64,
    /// Batches committing moves under shared routing.
    pub shared_batches: usize,
    /// Exclusive batches including retirement and staged replacement.
    pub exclusive_batches: usize,
    /// Time waiting for routing and the Tokio migration serializer.
    pub wait_ns: u64,
    /// Time holding shared routing, including waiting on data locks.
    pub shared_ns: u64,
    /// Time holding exclusive routing.
    pub exclusive_ns: u64,
    /// Sum of wait, shared and exclusive intervals.
    pub total_ns: u64,
    /// Longest shared interval, including source preparation.
    pub max_shared_ns: u64,
    /// Longest routing wait for one batch, including upgrades.
    pub max_wait_ns: u64,
    /// Longest complete batch, measured through commitment.
    pub max_total_ns: u64,
}

impl RebalanceTimings {
    fn record(&mut self, mode: RebalanceMode, wait: u64, shared: u64, exclusive: u64) {
        match mode {
            RebalanceMode::Shared => self.shared_batches += 1,
            RebalanceMode::Exclusive => self.exclusive_batches += 1,
        }
        let total = wait.saturating_add(shared).saturating_add(exclusive);
        self.wait_ns = self.wait_ns.saturating_add(wait);
        self.shared_ns = self.shared_ns.saturating_add(shared);
        self.exclusive_ns = self.exclusive_ns.saturating_add(exclusive);
        self.total_ns = self.total_ns.saturating_add(total);
        self.max_wait_ns = self.max_wait_ns.max(wait);
        self.max_shared_ns = self.max_shared_ns.max(shared);
        self.max_total_ns = self.max_total_ns.max(total);
    }
}

/// Rebalance execution options.
#[derive(Clone, Debug)]
pub struct RebalanceOptions {
    /// Request cooperative batches from `rebalance_to`; it still returns only
    /// after completion. Use `spawn_rebalance` for a supervised background task.
    pub background: bool,
    /// Maximum entries moved per cooperative batch. Zero is treated as one.
    pub batch_size: usize,
    /// Cooperative pause budget, checked between entry commits; zero disables it.
    /// Lock waits and user Hash/Clone/Drop cannot be preempted. Telemetry reports
    /// observed overruns rather than promising a hard real-time bound.
    pub max_pause_ns: u64,
}
impl Default for RebalanceOptions {
    fn default() -> Self {
        Self {
            background: false,
            batch_size: 1024,
            max_pause_ns: 0,
        }
    }
}

/// Rebalance execution report.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct RebalanceReport {
    /// Previous shard slot count.
    pub from_shards: usize,
    /// New shard slot count.
    pub to_shards: usize,
    /// Entries moved by the reported execution.
    pub moved_entries: usize,
    /// Elapsed execution time in milliseconds.
    pub elapsed_ms: u128,
}

/// Compatibility status; idle status resets its shard counters.
#[derive(Clone, Debug, PartialEq)]
pub struct RebalanceStatus {
    /// `idle` or `migrating`; a paused migration remains `migrating`.
    pub state: &'static str,
    /// Fraction of fully drained source shards.
    pub progress: f64,
    /// Fully drained source shards.
    pub moved_shards: usize,
    /// Source shard count.
    pub total_shards: usize,
}

/// Result of a bounded entry migration batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct RebalanceBatchReport {
    /// Entries physically promoted by this batch (excluding foreground writes).
    pub moved_entries: usize,
    /// Source slots fully drained in this batch.
    pub completed_shards: usize,
    /// Batch duration under the routing guard (shared for assisted moves).
    pub elapsed_ns: u64,
    /// Entry or time budget stopped a still-incomplete migration.
    pub budget_exhausted: bool,
    /// This migration has completed.
    pub complete: bool,
}

/// Detailed current or most recently completed migration telemetry.
/// Entry and source-slot counts are published together at batch boundaries,
/// including partial batches that unwind or are cancelled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct RebalanceTelemetry {
    /// Monotonically increasing migration identifier.
    pub generation: u64,
    /// Previous shard count.
    pub from_shards: usize,
    /// Destination shard count.
    pub to_shards: usize,
    /// Logical entry count observed when migration began.
    pub initial_entries: usize,
    /// Entries moved by migration batches; foreground promotion is excluded.
    pub moved_entries: usize,
    /// Fully drained source slots, retained after completion.
    pub completed_shards: usize,
    /// Original source slot count.
    pub total_shards: usize,
    /// Published batches, including partially committed batches that unwind.
    pub batches: usize,
    /// Most recent exclusive interval, zero for a shared move.
    pub last_pause_ns: u64,
    /// Maximum exclusive routing interval.
    pub max_pause_ns: u64,
    /// Batches that exceeded their requested time budget.
    pub budget_overruns: usize,
    /// Wall time since migration began, frozen at completion.
    pub elapsed_ns: u64,
    /// Explicitly paused at a safe batch boundary.
    pub paused: bool,
    /// A supervised worker owns this generation.
    pub worker_running: bool,
    /// Whether both-generation migration has finished.
    pub complete: bool,
}

/// Outcome returned by a supervised rebalance worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebalanceOutcome {
    /// False when cancelled or superseded; remaining data stays reachable.
    pub completed: bool,
    /// Work performed by this worker before stopping.
    pub report: RebalanceReport,
}

/// Failure to start or join a rebalance worker.
#[derive(Debug)]
pub enum RebalanceError {
    /// Invalid requested shard count.
    InvalidShardCount(crate::ShardCountError),
    /// A supervised worker already owns the migration.
    WorkerAlreadyRunning,
    /// An active migration targets a different shard count.
    TargetMismatch {
        /// Current destination shard count.
        active: usize,
        /// Requested destination shard count.
        requested: usize,
    },
    /// The operating system rejected thread creation.
    Spawn(std::io::Error),
    /// No Tokio runtime is entered for asynchronous worker creation.
    RuntimeUnavailable,
    /// User code panicked inside the worker. Committed entries remain reachable.
    WorkerPanicked,
    /// The asynchronous task was aborted, for example by runtime shutdown.
    /// Committed entries remain reachable and migration can be resumed.
    WorkerCancelled,
}
impl std::fmt::Display for RebalanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidShardCount(error) => error.fmt(f),
            Self::WorkerAlreadyRunning => f.write_str("a rebalance worker is already running"),
            Self::TargetMismatch { active, requested } => write!(
                f,
                "active migration targets {active} shards, requested {requested}"
            ),
            Self::Spawn(error) => write!(f, "cannot start rebalance worker: {error}"),
            Self::RuntimeUnavailable => {
                f.write_str("a Tokio runtime is required to spawn rebalance")
            }
            Self::WorkerPanicked => f.write_str("rebalance worker panicked"),
            Self::WorkerCancelled => f.write_str("rebalance worker task was cancelled"),
        }
    }
}
impl std::error::Error for RebalanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidShardCount(error) => Some(error),
            Self::Spawn(error) => Some(error),
            _ => None,
        }
    }
}
impl From<crate::ShardCountError> for RebalanceError {
    fn from(error: crate::ShardCountError) -> Self {
        Self::InvalidShardCount(error)
    }
}

pub(crate) fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

#[derive(Debug, Default)]
struct Progress {
    migrating: bool,
    started: Option<Instant>,
    worker_generation: Option<u64>,
    telemetry: RebalanceTelemetry,
    timings: RebalanceTimings,
}

impl Progress {
    fn finish(&mut self) {
        self.migrating = false;
        self.telemetry.paused = false;
        self.telemetry.complete = true;
        if let Some(started) = self.started.take() {
            self.telemetry.elapsed_ns = elapsed_ns(started);
        }
    }
}

/// Serializes generation, pause, and progress metadata.
#[derive(Debug)]
pub(crate) struct RebalanceTracker {
    state: Mutex<Progress>,
    // The top three bits disable direct access. The remaining bits hold
    // the Linux point directory's active shard count (zero when disabled).
    routing: AtomicU32,
    // Profiling must not serialize every shard acquisition on the tracker mutex.
    #[cfg(feature = "advanced")]
    pub(crate) generation: std::sync::atomic::AtomicU64,
    changed: Condvar,
    #[cfg(feature = "async")]
    notified: tokio::sync::Notify,
}
impl RebalanceTracker {
    const LAYOUT_MASK: u32 = (1 << 29) - 1;
    pub(crate) const PUBLISHED: u32 = 1 << 29;
    #[cfg(feature = "async")]
    pub(crate) const PUBLISHING: u32 = 1 << 30;
    #[cfg(feature = "advanced")]
    pub(crate) const PROFILING: u32 = 1 << 31;

    pub(crate) fn set_flag(&self, mask: u32, enabled: bool) {
        debug_assert_eq!(mask & Self::LAYOUT_MASK, 0);
        if enabled {
            self.routing.fetch_or(mask, Ordering::Release);
        } else {
            self.routing.fetch_and(!mask, Ordering::Release);
        }
    }

    // Routed callers all see the same count. Only exclusive routing may
    // change it, and must first retire the preceding layout. Keep concurrent
    // changes to profiling and explicit publication intact.
    #[cfg(target_os = "linux")]
    pub(crate) fn remember_layout(&self, count: usize) {
        const { assert!(crate::MAX_SHARDS <= Self::LAYOUT_MASK as usize) };
        let old = self.routing.fetch_or(count as u32, Ordering::Release) & Self::LAYOUT_MASK;
        debug_assert!(old == 0 || old as usize == count);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn retire_layout(&self) -> bool {
        self.routing.fetch_and(!Self::LAYOUT_MASK, Ordering::AcqRel) & Self::LAYOUT_MASK != 0
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn point_layout(&self) -> usize {
        let state = self.routing.load(Ordering::Acquire);
        if state <= Self::LAYOUT_MASK {
            state as usize
        } else {
            0
        }
    }

    // The caller already selected a nonzero layout. Comparing the whole
    // word also rejects any publication or profiling flag set since then.
    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn matches_point_layout(&self, count: usize) -> bool {
        debug_assert!((1..=crate::MAX_SHARDS).contains(&count));
        self.routing.load(Ordering::Acquire) == count as u32
    }

    #[inline]
    pub(crate) fn plain(&self) -> bool {
        self.routing.load(Ordering::Acquire) <= Self::LAYOUT_MASK
    }

    #[cfg(feature = "advanced")]
    #[inline]
    pub(crate) fn profiling(&self) -> bool {
        self.routing.load(Ordering::Acquire) & Self::PROFILING != 0
    }

    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(Progress::default()),
            routing: AtomicU32::new(0),
            #[cfg(feature = "advanced")]
            generation: std::sync::atomic::AtomicU64::new(0),
            changed: Condvar::new(),
            #[cfg(feature = "async")]
            notified: tokio::sync::Notify::new(),
        }
    }
    #[cfg(test)]
    pub(crate) fn begin(&self, total_shards: usize) {
        self.begin_with_counts(total_shards, total_shards, 0);
    }
    pub(crate) fn begin_with_counts(&self, from: usize, to: usize, initial_entries: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let generation = state.telemetry.generation.wrapping_add(1);
        #[cfg(feature = "advanced")]
        self.generation.store(generation, Ordering::Relaxed);
        state.migrating = true;
        state.started = Some(Instant::now());
        state.timings = RebalanceTimings {
            generation,
            ..Default::default()
        };
        state.telemetry = RebalanceTelemetry {
            generation,
            from_shards: from,
            to_shards: to,
            initial_entries,
            total_shards: from,
            ..RebalanceTelemetry::default()
        };
        drop(state);
        self.wake();
    }
    /// Publish a successfully staged stop-the-world generation in one update.
    /// The original routing-lock acquisition time includes copying and hashing;
    /// staging failures leave the preceding generation's telemetry untouched.
    pub(crate) fn finish_staged(
        &self,
        from: usize,
        to: usize,
        moved_entries: usize,
        started: Instant,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = elapsed_ns(started);
        let generation = state.telemetry.generation.wrapping_add(1);
        #[cfg(feature = "advanced")]
        self.generation.store(generation, Ordering::Relaxed);
        state.migrating = false;
        state.started = None;
        state.timings = RebalanceTimings {
            generation,
            ..Default::default()
        };
        state.telemetry = RebalanceTelemetry {
            generation,
            from_shards: from,
            to_shards: to,
            initial_entries: moved_entries,
            moved_entries,
            completed_shards: from,
            total_shards: from,
            batches: 1,
            last_pause_ns: elapsed,
            max_pause_ns: elapsed,
            elapsed_ns: elapsed,
            complete: true,
            ..RebalanceTelemetry::default()
        };
        state
            .timings
            .record(RebalanceMode::Exclusive, 0, 0, elapsed);
        drop(state);
        self.wake();
    }
    pub(crate) fn timings(&self) -> RebalanceTimings {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).timings
    }
    fn record_batch(
        &self,
        generation: u64,
        budget: u64,
        report: &RebalanceBatchReport,
        clock: &BatchClock,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.telemetry.generation != generation {
            return;
        }
        let (shared, exclusive) = match clock.mode {
            RebalanceMode::Shared => (report.elapsed_ns, 0),
            RebalanceMode::Exclusive => (clock.probe_ns, report.elapsed_ns),
        };
        state
            .timings
            .record(clock.mode, clock.wait_ns, shared, exclusive);
        let telemetry = &mut state.telemetry;
        telemetry.moved_entries += report.moved_entries;
        telemetry.completed_shards += report.completed_shards;
        telemetry.batches += 1;
        telemetry.last_pause_ns = exclusive;
        telemetry.max_pause_ns = telemetry.max_pause_ns.max(exclusive);
        telemetry.budget_overruns += usize::from(budget != 0 && report.elapsed_ns > budget);
        if report.complete {
            state.finish();
            drop(state);
            self.wake();
        }
    }
    pub(crate) fn is_migrating(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .migrating
    }
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.finish();
        drop(state);
        self.wake();
    }
    pub(crate) fn snapshot(&self) -> RebalanceStatus {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (moved, total) = if state.migrating {
            (
                state.telemetry.completed_shards,
                state.telemetry.total_shards,
            )
        } else {
            (0, 0)
        };
        RebalanceStatus {
            state: if state.migrating { "migrating" } else { "idle" },
            progress: if total == 0 {
                0.0
            } else {
                moved as f64 / total as f64
            },
            moved_shards: moved,
            total_shards: total,
        }
    }
    pub(crate) fn telemetry(&self) -> RebalanceTelemetry {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut result = state.telemetry.clone();
        if let Some(started) = state.started {
            result.elapsed_ns = elapsed_ns(started);
        }
        result.worker_running = state.worker_generation == Some(result.generation);
        result
    }
    pub(crate) fn pause(&self, paused: bool) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.migrating {
            return false;
        }
        if state.telemetry.paused == paused {
            return true;
        }
        state.telemetry.paused = paused;
        drop(state);
        self.wake();
        true
    }
    pub(crate) fn has_worker(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worker_generation
            .is_some()
    }
    pub(crate) fn claim_worker(&self, generation: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.worker_generation.is_some() || state.telemetry.generation != generation {
            return false;
        }
        state.worker_generation = Some(generation);
        true
    }
    pub(crate) fn release_worker(&self, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.worker_generation == Some(generation) {
            state.worker_generation = None;
        }
        drop(state);
        self.wake();
    }
    fn wake(&self) {
        self.changed.notify_all();
        #[cfg(feature = "async")]
        self.notified.notify_waiters();
    }
    pub(crate) fn wait_ready(&self, generation: u64, control: &WorkerControl) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.migrating
            && state.telemetry.generation == generation
            && state.telemetry.paused
            && !control.cancelled()
        {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.migrating && state.telemetry.generation == generation && !control.cancelled()
    }
    #[cfg(feature = "async")]
    pub(crate) async fn wait_ready_async(&self, generation: u64, control: &WorkerControl) -> bool {
        loop {
            let notified = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if control.cancelled()
                    || state.telemetry.generation != generation
                    || !state.migrating
                {
                    return false;
                }
                if !state.telemetry.paused {
                    return true;
                }
                // notify_waiters covers a future from creation, even before
                // its first poll. Register under the pause mutex to avoid a gap.
                self.notified.notified()
            };
            notified.await;
        }
    }
}

pub(crate) struct BatchClock {
    since: Instant,
    wait_ns: u64,
    probe_ns: u64,
    mode: RebalanceMode,
}
impl BatchClock {
    pub(crate) fn new() -> Self {
        Self {
            since: Instant::now(),
            wait_ns: 0,
            probe_ns: 0,
            mode: RebalanceMode::Exclusive,
        }
    }
    pub(crate) fn acquired(&mut self, mode: RebalanceMode) {
        self.wait_ns = self.wait_ns.saturating_add(elapsed_ns(self.since));
        self.since = Instant::now();
        self.mode = mode;
    }
    pub(crate) fn upgrade(&mut self) {
        self.probe_ns = elapsed_ns(self.since);
        self.since = Instant::now();
    }
}

/// Publish progress once before routing unlock, even during unwinding or
/// Tokio cancellation. Only the owner of exclusive routing advances the cursor.
pub(crate) struct BatchTimer<'a> {
    tracker: &'a RebalanceTracker,
    generation: u64,
    clock: BatchClock,
    pub(crate) report: &'a mut RebalanceBatchReport,
    budget: u64,
}
impl<'a> BatchTimer<'a> {
    pub(crate) fn new(
        tracker: &'a RebalanceTracker,
        generation: u64,
        budget: u64,
        report: &'a mut RebalanceBatchReport,
        clock: BatchClock,
    ) -> Self {
        Self {
            tracker,
            generation,
            clock,
            report,
            budget,
        }
    }

    pub(crate) fn expired(&self) -> bool {
        self.budget != 0 && elapsed_ns(self.clock.since) >= self.budget
    }
}
impl Drop for BatchTimer<'_> {
    fn drop(&mut self) {
        // The caller, telemetry and adaptive worker must see the same interval.
        self.report.elapsed_ns = elapsed_ns(self.clock.since);
        self.tracker
            .record_batch(self.generation, self.budget, self.report, &self.clock);
    }
}

pub(crate) struct WorkerControl {
    cancelled: AtomicBool,
}
impl WorkerControl {
    pub(crate) fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
        }
    }
    fn cancel(&self, tracker: &RebalanceTracker) {
        // Order cancellation against the worker's condvar unlock-and-wait.
        let state = tracker.state.lock().unwrap_or_else(|e| e.into_inner());
        self.cancelled.store(true, Ordering::Release);
        drop(state);
        tracker.wake();
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}
pub(crate) struct WorkerLease {
    pub(crate) tracker: Arc<RebalanceTracker>,
    pub(crate) generation: u64,
}
impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.tracker.release_worker(self.generation);
    }
}

/// Supervised thread worker. Drop requests cancellation without joining.
/// Cancellation is observed at a batch boundary; remaining data stays reachable.
pub struct RebalanceHandle {
    pub(crate) control: Arc<WorkerControl>,
    pub(crate) tracker: Arc<RebalanceTracker>,
    pub(crate) worker: Option<std::thread::JoinHandle<RebalanceOutcome>>,
}
impl RebalanceHandle {
    /// Idempotently request cancellation; use join to observe termination.
    pub fn cancel(&self) {
        self.control.cancel(&self.tracker);
    }
    /// Wait for completion or cancellation, surfacing a worker panic.
    pub fn join(mut self) -> Result<RebalanceOutcome, RebalanceError> {
        self.worker
            .take()
            .expect("worker handle is consumed once")
            .join()
            .map_err(|_| RebalanceError::WorkerPanicked)
    }
}
impl Drop for RebalanceHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Supervised Tokio worker. Drop requests cancellation and aborts pending awaits.
#[cfg(feature = "async")]
pub struct AsyncRebalanceHandle {
    pub(crate) control: Arc<WorkerControl>,
    pub(crate) tracker: Arc<RebalanceTracker>,
    pub(crate) worker: Option<tokio::task::JoinHandle<RebalanceOutcome>>,
}
#[cfg(feature = "async")]
impl AsyncRebalanceHandle {
    /// Idempotently request cancellation at the next safe batch boundary.
    pub fn cancel(&self) {
        self.control.cancel(&self.tracker);
    }
    /// Await completion or cooperative cancellation. Runtime shutdown or task
    /// abortion returns `WorkerCancelled`; a user panic returns `WorkerPanicked`.
    pub async fn join(mut self) -> Result<RebalanceOutcome, RebalanceError> {
        let result = self
            .worker
            .as_mut()
            .expect("worker handle is consumed once")
            .await;
        self.worker.take();
        result.map_err(|error| {
            if error.is_panic() {
                RebalanceError::WorkerPanicked
            } else {
                RebalanceError::WorkerCancelled
            }
        })
    }
}
#[cfg(feature = "async")]
impl Drop for AsyncRebalanceHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = &self.worker {
            worker.abort();
        }
    }
}

/// Declared before routing so retired payloads drop after unlock, even on
/// unwind or cancellation. Ordinary moves retire only a key. Large values
/// and old tables need storage only on conflicts or destination growth.
pub(crate) struct MigrationBatch<K, V, S> {
    pub(crate) pending: Vec<K>,
    retired_keys: Vec<K>,
    retired_values: Vec<V>,
    retired_maps: Vec<crate::core::types::ShardTable<K, V, S>>,
}

pub(crate) struct Route {
    pub(crate) destination: usize,
    hash: u64,
    from: usize,
}

impl<K, V, S> MigrationBatch<K, V, S>
where
    K: Eq + std::hash::Hash + Clone,
    V: Clone,
    S: std::hash::BuildHasher + Clone,
{
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::new(),
            retired_keys: Vec::new(),
            retired_values: Vec::new(),
            retired_maps: Vec::new(),
        }
    }

    /// False on cancellation, even if a partial window is ready.
    #[must_use]
    pub(crate) fn prepare(
        &mut self,
        source: &crate::core::types::ShardTable<K, V, S>,
        remaining: usize,
        timer: &BatchTimer<'_>,
        control: Option<&WorkerControl>,
    ) -> bool {
        // Timed calls may have to discard uncommitted key copies on exit.
        // Stage a small window at a time so a single large source does not
        // spend the entire pause allowance just cloning its keys.
        let mut count = remaining.min(source.len());
        if timer.budget != 0 {
            count = count.min(128);
        }
        self.pending.reserve(count);
        for key in source.keys().take(count) {
            self.pending.push(key.clone());
            // A user clone can block. A worker cancelled during preparation
            // must not copy the entire source or commit its first entry.
            if control.is_some_and(WorkerControl::cancelled) {
                return false;
            }
            if timer.expired() {
                break;
            }
        }
        self.retired_keys.reserve(self.pending.len());
        true
    }

    // Group the prepared window without holding either data lock. Splitting
    // into small runs amortizes lock traffic without monopolizing hot shards.
    pub(crate) fn group_targets(&mut self, hasher: &S, count: usize) -> Vec<Route> {
        let mut routes: Vec<_> = self
            .pending
            .iter()
            .enumerate()
            .map(|(from, key)| {
                let hash = hasher.hash_one(key);
                Route {
                    destination: (hash % count as u64) as usize,
                    hash,
                    from,
                }
            })
            .collect();
        routes.sort_unstable_by_key(|route| route.destination);
        // Apply each permutation cycle once. Large keys stay in the original
        // allocation and the cached hashes remain aligned with pending.pop().
        for start in 0..routes.len() {
            let mut to = start;
            while routes[to].from != start {
                let from = routes[to].from;
                self.pending.swap(to, from);
                routes[to].from = to;
                to = from;
            }
            routes[to].from = to;
        }
        routes
    }

    pub(crate) fn move_run(
        &mut self,
        active: &mut crate::core::types::ShardData<K, V, S>,
        source: &mut crate::core::types::ShardData<K, V, S>,
        reserve: usize,
        routes: &[Route],
        timer: &mut BatchTimer<'_>,
        control: Option<&WorkerControl>,
    ) {
        // Timed runs check their deadline between commits. Both guards stay
        // held, so unique tables cannot become shared during the run. Keep
        // the per-key path for untimed batches to limit foreground stalls
        // and for retained tables to avoid detaching on a raced miss.
        if timer.budget != 0 && routes.len() > 1 && !source.is_retained() && !active.is_retained() {
            let source = &mut **source;
            let mut active = &mut **active;
            self.commit_run(routes, timer, control, |batch, hash| {
                let key = batch.pending.pop().expect("selected a prepared key");
                batch.move_key(&mut active, source, key, reserve, hash)
            });
        } else {
            self.commit_run(routes, timer, control, |batch, hash| {
                batch.move_one(active, source, reserve, hash)
            });
        }
    }

    fn commit_run(
        &mut self,
        routes: &[Route],
        timer: &mut BatchTimer<'_>,
        control: Option<&WorkerControl>,
        mut commit: impl FnMut(&mut Self, u64) -> bool,
    ) {
        for route in routes.iter().rev() {
            if control.is_some_and(WorkerControl::cancelled) {
                break;
            }
            timer.report.moved_entries += usize::from(commit(self, route.hash));
            if timer.expired() {
                timer.report.budget_exhausted = true;
                break;
            }
        }
    }

    pub(crate) fn move_one(
        &mut self,
        active: &mut crate::core::types::ShardData<K, V, S>,
        source: &mut crate::core::types::ShardData<K, V, S>,
        reserve: usize,
        hash: u64,
    ) -> bool {
        let key = self.pending.pop().expect("selected a prepared key");
        // A foreground promotion or removal can beat a shared assistant.
        // Avoid detaching a retained Cow table on such misses.
        if source.is_retained() && crate::core::helpers::lookup(source, &key, hash).is_none() {
            self.retired_keys.push(key);
            return false;
        }
        self.move_key(active, source, key, reserve, hash)
    }

    fn move_key(
        &mut self,
        active: &mut impl std::ops::DerefMut<Target = crate::core::types::ShardTable<K, V, S>>,
        source: &mut crate::core::types::ShardTable<K, V, S>,
        key: K,
        reserve: usize,
        hash: u64,
    ) -> bool {
        use hashbrown::hash_map::RawEntryMut;
        let source = match source
            .raw_entry_mut()
            .from_key_hashed_nocheck(crate::core::types::table_hash(hash), &key)
        {
            RawEntryMut::Occupied(entry) => entry,
            RawEntryMut::Vacant(_) => {
                // A cloned shard builder can have a different seed.
                let RawEntryMut::Occupied(entry) = source.raw_entry_mut().from_key(&key) else {
                    self.retired_keys.push(key);
                    return false;
                };
                entry
            }
        };
        let active = &mut **active;
        // Only empty targets can grow without hashing resident keys.
        if active.capacity() == 0 {
            active.reserve(reserve);
        }
        let mut staged = if active.len() == active.capacity() {
            self.retired_maps.reserve(1);
            let mut map = active.clone();
            map.reserve(1);
            Some(map)
        } else {
            None
        };

        // The occupied handle borrows only the source map. Reuse the prepared
        // key as the destination key, with no further user Hash/Eq after removal.
        let destination = staged.as_mut().unwrap_or(&mut *active).entry(key);
        if matches!(destination, hashbrown::hash_map::Entry::Occupied(_)) {
            self.retired_values.reserve(1);
        }
        let (retired_key, value) = source.remove_entry();
        match destination {
            hashbrown::hash_map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            hashbrown::hash_map::Entry::Occupied(_) => self.retired_values.push(value),
        }
        if let Some(replacement) = staged {
            self.retired_maps
                .push(std::mem::replace(active, replacement));
        }
        self.retired_keys.push(retired_key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[cfg(target_os = "linux")]
    #[test]
    fn layout_publication_and_retirement_preserve_independent_routing_flags() {
        let tracker = RebalanceTracker::new();
        assert_eq!(tracker.point_layout(), 0);
        tracker.remember_layout(crate::MAX_SHARDS);
        tracker.remember_layout(crate::MAX_SHARDS);
        assert!(tracker.plain());
        assert_eq!(tracker.point_layout(), crate::MAX_SHARDS);
        assert!(tracker.matches_point_layout(crate::MAX_SHARDS));
        tracker.set_flag(RebalanceTracker::PUBLISHED, true);
        assert!(!tracker.matches_point_layout(crate::MAX_SHARDS));
        assert_eq!(tracker.point_layout(), 0);
        assert!(tracker.retire_layout());
        assert!(!tracker.retire_layout());
        assert!(!tracker.plain());
        tracker.remember_layout(17);
        assert_eq!(tracker.point_layout(), 0);
        tracker.set_flag(RebalanceTracker::PUBLISHED, false);
        assert_eq!(tracker.point_layout(), 17);
        assert!(!tracker.matches_point_layout(crate::MAX_SHARDS));
        assert!(tracker.matches_point_layout(17));
        #[cfg(feature = "advanced")]
        {
            tracker.set_flag(RebalanceTracker::PROFILING, true);
            assert!(!tracker.matches_point_layout(17));
            assert!(tracker.retire_layout());
            assert!(tracker.profiling());
            tracker.set_flag(RebalanceTracker::PROFILING, false);
            assert_eq!(tracker.point_layout(), 0);
        }
    }

    #[test]
    fn concurrent_status_reads_never_mix_migration_generations() {
        let tracker = RebalanceTracker::new();
        let start = Barrier::new(5);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..2000 {
                    for total in [64, 1] {
                        tracker.begin(total);
                        let generation = tracker.telemetry().generation;
                        for _ in 0..total {
                            let mut report = RebalanceBatchReport::default();
                            let batch = BatchTimer::new(
                                &tracker,
                                generation,
                                0,
                                &mut report,
                                BatchClock::new(),
                            );
                            batch.report.completed_shards = 1;
                        }
                        tracker.finish();
                    }
                }
            });
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..40_000 {
                        let status = tracker.snapshot();
                        assert!(status.moved_shards <= status.total_shards, "{status:?}");
                        assert!((0.0..=1.0).contains(&status.progress), "{status:?}");
                        if status.state == "idle" {
                            assert_eq!(status.moved_shards, 0);
                            assert_eq!(status.total_shards, 0);
                            assert_eq!(status.progress, 0.0);
                        } else {
                            assert_eq!(status.state, "migrating");
                            assert!([1, 64].contains(&status.total_shards));
                            assert_eq!(
                                status.progress,
                                status.moved_shards as f64 / status.total_shards as f64
                            );
                        }
                    }
                });
            }
        });
        assert!(!tracker.is_migrating());
        assert_eq!(tracker.snapshot().total_shards, 0);
    }
}
