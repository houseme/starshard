//! Opt-in guard timing. Nothing in this module acquires a map lock.

use crate::{LockProfile, RebalanceTracker, rebalance::elapsed_ns};
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Physical lock observed during a map operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub enum LockTarget {
    /// The gate pinning the current topology.
    Routing,
    /// Active shard directory.
    Directory,
    /// Directory for a migration's source shards.
    PreviousDirectory,
    /// Active data shard, identified by its slot.
    Shard(usize),
    /// Source data shard, identified by its slot before resizing.
    PreviousShard(usize),
}

/// Lock mode of one group of samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub enum LockAccess {
    /// Shared acquisition.
    Read,
    /// Exclusive acquisition.
    Write,
}

/// Completed samples for a lock in a particular layout.
///
/// The recorded generation is the active generation at acquisition. During
/// migration, Previous targets belong to the preceding physical layout.
/// Timings include scheduler and instrumentation overhead. Holds include nested
/// work, so totals from different targets must not be added as wall time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct LockProfileDetail {
    /// Active routing generation, starting at zero.
    pub generation: u64,
    /// Lock being measured.
    pub target: LockTarget,
    /// Shared or exclusive access.
    pub access: LockAccess,
    /// Successfully acquired and subsequently released guards.
    pub acquisitions: u64,
    /// Completed acquisitions that would block on the first sync attempt or
    /// returned Pending with Tokio cooperative budget remaining.
    pub contention_count: u64,
    /// Completed acquisitions that returned Pending only with Tokio's budget
    /// exhausted. These may also have waited for the lock. Counted separately
    /// from contention because a scheduler yield alone can cause Pending.
    pub budget_exhausted: u64,
    /// Tokio futures dropped before acquisition, excluded from other totals.
    pub cancelled: u64,
    /// Successful recoveries of poisoned synchronous locks.
    pub poison_recoveries: u64,
    /// Sum of observed acquisition times.
    pub total_wait_ns: u64,
    /// Maximum observed acquisition time.
    pub max_wait_ns: u64,
    /// Sum of times from acquisition through release.
    pub total_hold_ns: u64,
    /// Maximum time from acquisition through release.
    pub max_hold_ns: u64,
}

/// Bounded grouping for exporting wait times without per-slot labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub enum LockClass {
    /// Layout gate.
    Routing,
    /// Active directory.
    Directory,
    /// Previous directory.
    PreviousDirectory,
    /// All active shards.
    Shard,
    /// All migration sources.
    PreviousShard,
}

/// Cumulative acquisition time grouped by observed cause. A successful
/// acquisition contributes to exactly one wait bucket. These times include
/// scheduling delays. The collector runs after release, outside those buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct LockWaitBreakdown {
    /// Generation of the acquired lock, or the initial generation on cancellation.
    pub generation: u64,
    /// Physical lock group, independent of the number of shards.
    pub class: LockClass,
    /// Read or write.
    pub access: LockAccess,
    /// Completed acquisitions.
    pub acquisitions: u64,
    /// Wait without observed blocking or cooperative yield.
    pub immediate_ns: u64,
    /// Wait with observed contention, even if the task also yielded.
    pub contended_ns: u64,
    /// Wait with only exhausted-budget Pending observations.
    pub budget_ns: u64,
    /// Abandoned attempts, excluded from acquisitions.
    pub cancelled: u64,
    /// Time before cancellation, excluded from successful waits.
    pub cancelled_ns: u64,
    /// Time spent selecting and updating the collector stripe, including
    /// its mutex wait. Excludes start/end clock calls and nested samples.
    pub recording_ns: u64,
}

type Key = (u64, LockTarget, LockAccess);

#[derive(Default)]
struct Counts {
    acquired: u64,
    contended: u64,
    budget_exhausted: u64,
    cancelled: u64,
    recovered: u64,
    wait: u64,
    contended_ns: u64,
    budget_ns: u64,
    cancelled_ns: u64,
    recording_ns: u64,
    max_wait: u64,
    hold: u64,
    max_hold: u64,
}

#[derive(Default)]
struct Stripe {
    epoch: u64,
    generation: u64,
    rows: BTreeMap<Key, Counts>,
}

const STRIPES: usize = 32;

thread_local! {
    // Spread the shared routing/directory traffic over worker-local stripes.
    static WORKER: usize = {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed) % STRIPES
    };
}

#[derive(Default)]
pub(crate) struct Profiler {
    epoch: AtomicU64,
    stripes: OnceLock<Vec<Mutex<Stripe>>>,
}

impl Profiler {
    pub(crate) fn prepare(&self) {
        self.stripes
            .get_or_init(|| (0..STRIPES).map(|_| Mutex::default()).collect());
    }

    pub(crate) fn reset(&self) {
        // In-flight guards from before the reset cannot repopulate the new epoch.
        self.epoch.fetch_add(1, Ordering::AcqRel);
        if let Some(stripes) = self.stripes.get() {
            for stripe in stripes {
                let mut stripe = stripe.lock().unwrap_or_else(|e| e.into_inner());
                if stripe.epoch != self.epoch.load(Ordering::Acquire) {
                    stripe.rows.clear();
                }
            }
        }
    }

    pub(crate) fn start<'a>(
        &'a self,
        tracker: &'a RebalanceTracker,
        target: LockTarget,
        access: LockAccess,
    ) -> Sample<'a> {
        Sample {
            profiler: self,
            tracker,
            epoch: self.epoch.load(Ordering::Acquire),
            key: (tracker.generation.load(Ordering::Relaxed), target, access),
            contended: false,
            budget_exhausted: false,
            recovered: false,
            wait: None,
            start: Instant::now(),
        }
    }

    fn visit(&self, generation: u64, mut visit: impl FnMut(Key, &Counts)) {
        let Some(stripes) = self.stripes.get() else {
            return;
        };
        let epoch = self.epoch.load(Ordering::Acquire);
        for stripe in stripes {
            let stripe = stripe.lock().unwrap_or_else(|e| e.into_inner());
            if stripe.epoch != epoch {
                continue;
            }
            for (&key, row) in &stripe.rows {
                if generation.wrapping_sub(key.0) <= 1 {
                    visit(key, row);
                }
            }
        }
    }

    pub(crate) fn details(&self, generation: u64) -> Vec<LockProfileDetail> {
        let mut results = BTreeMap::new();
        self.visit(generation, |key @ (layout, target, access), row| {
            let stats = results.entry(key).or_insert(LockProfileDetail {
                generation: layout,
                target,
                access,
                acquisitions: 0,
                contention_count: 0,
                budget_exhausted: 0,
                cancelled: 0,
                poison_recoveries: 0,
                total_wait_ns: 0,
                max_wait_ns: 0,
                total_hold_ns: 0,
                max_hold_ns: 0,
            });
            stats.acquisitions = stats.acquisitions.saturating_add(row.acquired);
            stats.contention_count = stats.contention_count.saturating_add(row.contended);
            stats.budget_exhausted = stats.budget_exhausted.saturating_add(row.budget_exhausted);
            stats.cancelled = stats.cancelled.saturating_add(row.cancelled);
            stats.poison_recoveries = stats.poison_recoveries.saturating_add(row.recovered);
            stats.total_wait_ns = stats.total_wait_ns.saturating_add(row.wait);
            stats.max_wait_ns = stats.max_wait_ns.max(row.max_wait);
            stats.total_hold_ns = stats.total_hold_ns.saturating_add(row.hold);
            stats.max_hold_ns = stats.max_hold_ns.max(row.max_hold);
        });
        results.into_values().collect()
    }

    pub(crate) fn breakdown(&self, generation: u64) -> Vec<LockWaitBreakdown> {
        let mut rows = BTreeMap::new();
        self.visit(generation, |(generation, target, access), counts| {
            let class = match target {
                LockTarget::Routing => LockClass::Routing,
                LockTarget::Directory => LockClass::Directory,
                LockTarget::PreviousDirectory => LockClass::PreviousDirectory,
                LockTarget::Shard(_) => LockClass::Shard,
                LockTarget::PreviousShard(_) => LockClass::PreviousShard,
            };
            let row = rows
                .entry((generation, class, access))
                .or_insert(LockWaitBreakdown {
                    generation,
                    class,
                    access,
                    acquisitions: 0,
                    immediate_ns: 0,
                    contended_ns: 0,
                    budget_ns: 0,
                    cancelled: 0,
                    cancelled_ns: 0,
                    recording_ns: 0,
                });
            row.acquisitions = row.acquisitions.saturating_add(counts.acquired);
            row.immediate_ns = row.immediate_ns.saturating_add(
                counts
                    .wait
                    .saturating_sub(counts.contended_ns)
                    .saturating_sub(counts.budget_ns),
            );
            row.contended_ns = row.contended_ns.saturating_add(counts.contended_ns);
            row.budget_ns = row.budget_ns.saturating_add(counts.budget_ns);
            row.cancelled = row.cancelled.saturating_add(counts.cancelled);
            row.cancelled_ns = row.cancelled_ns.saturating_add(counts.cancelled_ns);
            row.recording_ns = row.recording_ns.saturating_add(counts.recording_ns);
        });
        rows.into_values().collect()
    }

    pub(crate) fn summary(&self, generation: u64) -> Vec<LockProfile> {
        let mut rows = BTreeMap::new();
        self.visit(generation, |(layout, target, access), counts| {
            let LockTarget::Shard(id) = target else {
                return;
            };
            if layout != generation || counts.acquired == 0 {
                return;
            }
            let (row, total) = rows.entry(id).or_insert((
                LockProfile {
                    shard_id: id,
                    ..Default::default()
                },
                0_u64,
            ));
            match access {
                LockAccess::Read => row.reads = row.reads.saturating_add(counts.acquired),
                LockAccess::Write => row.writes = row.writes.saturating_add(counts.acquired),
            }
            row.contention_count = row.contention_count.saturating_add(counts.contended);
            row.max_wait_time_ns = row.max_wait_time_ns.max(counts.max_wait);
            *total = total.saturating_add(counts.wait);
        });
        rows.into_values()
            .map(|(mut row, total)| {
                row.avg_wait_time_ns = total / row.reads.saturating_add(row.writes);
                row
            })
            .collect()
    }
}

pub(crate) struct Sample<'a> {
    profiler: &'a Profiler,
    tracker: &'a RebalanceTracker,
    epoch: u64,
    key: Key,
    pub(crate) contended: bool,
    pub(crate) budget_exhausted: bool,
    pub(crate) recovered: bool,
    wait: Option<u64>,
    start: Instant,
}

impl Drop for Sample<'_> {
    fn drop(&mut self) {
        let recording = Instant::now();
        let elapsed = recording
            .duration_since(self.start)
            .as_nanos()
            .min(u64::MAX.into()) as u64;
        let stripe = match self.key.1 {
            LockTarget::Shard(index) | LockTarget::PreviousShard(index) => index % STRIPES,
            _ => WORKER.with(|i| *i),
        };
        let stripes = self.profiler.stripes.get().expect("profiling enabled");
        let mut data = stripes[stripe].lock().unwrap_or_else(|e| e.into_inner());
        if self.profiler.epoch.load(Ordering::Acquire) != self.epoch {
            return;
        }
        if data.epoch != self.epoch {
            data.rows.clear();
            data.epoch = self.epoch;
        }
        let current = self.tracker.generation.load(Ordering::Relaxed);
        if data.generation != current {
            data.rows.retain(|key, _| current.wrapping_sub(key.0) <= 1);
            data.generation = current;
        }
        if current.wrapping_sub(self.key.0) > 1 {
            return;
        }
        let row = data.rows.entry(self.key).or_default();
        let Some(wait) = self.wait else {
            row.cancelled = row.cancelled.saturating_add(1);
            row.cancelled_ns = row.cancelled_ns.saturating_add(elapsed);
            row.recording_ns = row.recording_ns.saturating_add(elapsed_ns(recording));
            return;
        };
        row.acquired = row.acquired.saturating_add(1);
        row.contended = row.contended.saturating_add(u64::from(self.contended));
        row.budget_exhausted = row
            .budget_exhausted
            .saturating_add(u64::from(self.budget_exhausted && !self.contended));
        row.recovered = row.recovered.saturating_add(u64::from(self.recovered));
        row.wait = row.wait.saturating_add(wait);
        row.max_wait = row.max_wait.max(wait);
        if self.contended {
            row.contended_ns = row.contended_ns.saturating_add(wait);
        } else if self.budget_exhausted {
            row.budget_ns = row.budget_ns.saturating_add(wait);
        }
        row.hold = row.hold.saturating_add(elapsed);
        row.max_hold = row.max_hold.max(elapsed);
        row.recording_ns = row.recording_ns.saturating_add(elapsed_ns(recording));
    }
}

// Rust drops fields in declaration order. Unlock before recording this sample,
// including when a callback unwinds or a suspended task is cancelled.
pub(crate) struct Guard<'a, G> {
    guard: G,
    _sample: Option<Sample<'a>>,
}

impl<'a, G> Guard<'a, G> {
    #[inline]
    pub(crate) fn new(guard: G, mut sample: Option<Sample<'a>>) -> Self {
        if let Some(s) = &mut sample {
            let acquired = Instant::now();
            s.wait = Some(
                acquired
                    .duration_since(s.start)
                    .as_nanos()
                    .min(u64::MAX.into()) as u64,
            );
            s.start = acquired;
            s.key.0 = s.tracker.generation.load(Ordering::Relaxed);
        }
        Self {
            guard,
            _sample: sample,
        }
    }
}

impl<G: Deref> Deref for Guard<'_, G> {
    type Target = G::Target;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Guard<'_, G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}
