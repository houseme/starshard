//! Bounded migration and supervised background execution.
use super::*;
use crate::rebalance::{BatchClock, BatchTimer, MigrationBatch, WorkerControl, WorkerLease};
use std::time::Instant;

impl<K, V, S> ShardedHashMap<K, V, S>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
    S: BuildHasher + Clone + Send + Sync,
{
    /// Compatibility status; a paused migration remains `migrating`.
    pub fn rebalance_status(&self) -> RebalanceStatus {
        self.rebalance_tracker.snapshot()
    }
    /// Detailed counters for the current or last completed generation.
    pub fn rebalance_telemetry(&self) -> RebalanceTelemetry {
        self.rebalance_tracker.telemetry()
    }
    /// Observe wait, shared work and exclusive pauses for this generation.
    pub fn rebalance_timings(&self) -> RebalanceTimings {
        self.rebalance_tracker.timings()
    }

    /// Pause after any in-flight batch commits. Data remains readable and writable.
    pub fn pause_rebalance(&self) -> bool {
        let _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "pause_rebalance"
        );
        self.rebalance_tracker.pause(true)
    }
    /// Allow manual or supervised advancement to resume.
    pub fn resume_rebalance(&self) -> bool {
        self.rebalance_tracker.pause(false)
    }
    /// Start online migration without moving entries. Existing migrations are retained.
    pub fn start_rebalance_online(&self, new_shard_count: usize) -> Result<(), ShardCountError> {
        let target = strict_shard_count(new_shard_count, MAX_SHARDS)?;
        let mut _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_rebalance"
        );
        if self.rebalance_tracker.is_migrating() || target == self.shard_count() {
            return Ok(());
        }
        let current = self.begin_online(target, &mut _routing);
        drop(_routing);
        tracing::info!(
            from_shards = current,
            to_shards = target,
            "rebalance started"
        );
        Ok(())
    }

    // Caller owns routing exclusively and has ruled out an active migration.
    fn begin_online(&self, target: usize, published: &mut Option<StdShardVec<K, V, S>>) -> usize {
        self.invalidate_points();
        let mut active = write_lock!(self, LockTarget::Directory, &self.shards, "shards");
        let mut previous = write_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "previous_shards"
        );
        let current = active.len();
        *published = None;
        #[cfg(target_os = "linux")]
        self.detach_direct(&mut active);
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, false);
        *previous = Some(std::mem::replace(&mut *active, vec![None; target]));
        self.previous_shard_count.store(current, Ordering::Relaxed);
        self.shard_count.store(target, Ordering::Relaxed);
        #[cfg(feature = "lifecycle")]
        self.lifecycle.mark_pending();
        self.rebalance_tracker
            .begin_with_counts(current, target, self.len());
        current
    }

    /// Complete up to `max_shards` source slots, preserving the original shard-count contract.
    /// Use `advance_rebalance_with_options` for a bounded entry/time batch.
    pub fn advance_rebalance(&self, max_shards: usize) -> usize {
        self.advance_rebalance_inner(max_shards, usize::MAX, 0, None, None, BatchClock::new())
            .completed_shards
    }
    /// Move at most `batch_size.max(1)` entries, checking the pause budget at
    /// each safe commit boundary. A single user operation may exceed the budget.
    pub fn advance_rebalance_with_options(
        &self,
        options: &RebalanceOptions,
    ) -> RebalanceBatchReport {
        self.advance_rebalance_inner(
            usize::MAX,
            options.batch_size.max(1),
            options.max_pause_ns,
            None,
            None,
            BatchClock::new(),
        )
    }

    /// Assist one source slot under shared routing. Each move locks its
    /// destination before rechecking the source. Foreground changes win.
    /// Once a slot is empty a subsequent call retires empty slots under
    /// exclusive routing. Repeat until complete, or resume with ordinary
    /// advancement. The time budget includes waiting on individual shards.
    pub fn advance_rebalance_shared(&self, options: &RebalanceOptions) -> RebalanceBatchReport {
        self.advance_shared_inner(options.batch_size.max(1), options.max_pause_ns, None, None)
    }

    fn advance_shared_inner(
        &self,
        limit: usize,
        pause_ns: u64,
        expected: Option<u64>,
        control: Option<&WorkerControl>,
    ) -> RebalanceBatchReport {
        let mut clock = BatchClock::new();
        let mut batch = MigrationBatch::new();
        let routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "shared_migration"
        );
        clock.acquired(RebalanceMode::Shared);
        let progress = self.rebalance_tracker.telemetry();
        if expected.is_some_and(|generation| generation != progress.generation)
            || control.is_some_and(WorkerControl::cancelled)
        {
            return RebalanceBatchReport::default();
        }
        if self.previous_shard_count.load(Ordering::Relaxed) == 0 {
            return RebalanceBatchReport {
                complete: true,
                ..Default::default()
            };
        }
        if progress.paused {
            return RebalanceBatchReport::default();
        }
        let index = progress.completed_shards;
        let source = read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "shared_migration"
        )
        .as_ref()
        .and_then(|slots| slots[index].clone());

        if let Some(source) = source {
            let data = read_lock!(
                self,
                LockTarget::PreviousShard(index),
                &source,
                "shared_migration"
            );
            if !data.is_empty() {
                let mut report = RebalanceBatchReport::default();
                let mut timer = BatchTimer::new(
                    &self.rebalance_tracker,
                    progress.generation,
                    pause_ns,
                    &mut report,
                    clock,
                );
                if !batch.prepare(&data, limit, &timer, control) {
                    drop(timer);
                    return report;
                }
                drop(data);
                let reserve = progress.initial_entries.div_ceil(progress.to_shards).max(1);
                let routes = batch.group_targets(&self.hasher, progress.to_shards);
                // Untimed batches have no per-entry deadline check to break
                // up a long run on a hot destination. Release both guards
                // more frequently while retaining the pinned target handle.
                let run_limit = if pause_ns == 0 { 4 } else { 16 };
                'targets: for group in routes.chunk_by(|a, b| a.destination == b.destination).rev()
                {
                    if control.is_some_and(WorkerControl::cancelled) {
                        break;
                    }
                    let destination = group[0].destination;
                    let target = self.get_or_init_shard(destination);
                    for run in group.rchunks(run_limit) {
                        let mut active = write_lock!(
                            self,
                            LockTarget::Shard(destination),
                            &target,
                            "shared_migration"
                        );
                        let mut old = write_lock!(
                            self,
                            LockTarget::PreviousShard(index),
                            &source,
                            "shared_migration"
                        );
                        batch.move_run(&mut active, &mut old, reserve, run, &mut timer, control);
                        if timer.report.budget_exhausted
                            || control.is_some_and(WorkerControl::cancelled)
                        {
                            break 'targets;
                        }
                    }
                }
                timer.report.budget_exhausted |= timer.report.moved_entries >= limit;
                drop(timer);
                return report;
            }
        }
        clock.upgrade();
        drop(routing);
        // Revalidate generation after the lock upgrade. A racing batch may
        // have advanced the cursor to a nonempty slot. Never move it here.
        self.advance_rebalance_inner(
            limit,
            0,
            pause_ns,
            Some(progress.generation),
            control,
            clock,
        )
    }

    fn advance_rebalance_inner(
        &self,
        max_shards: usize,
        max_entries: usize,
        pause_ns: u64,
        expected: Option<u64>,
        control: Option<&WorkerControl>,
        mut clock: BatchClock,
    ) -> RebalanceBatchReport {
        let mut batch = MigrationBatch::new();
        let mut retired_sources = Vec::new();
        // Dropping the full source directory still walks every empty slot.
        // Retire its allocation outside the routing critical section.
        let _retired_directory;
        let _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_rebalance"
        );
        clock.acquired(RebalanceMode::Exclusive);
        let telemetry = self.rebalance_tracker.telemetry();
        if expected.is_some_and(|generation| generation != telemetry.generation)
            || telemetry.paused
            || control.is_some_and(WorkerControl::cancelled)
            || max_shards == 0
        {
            return RebalanceBatchReport::default();
        }
        if self.previous_shard_count.load(Ordering::Relaxed) == 0 {
            return RebalanceBatchReport {
                complete: true,
                ..Default::default()
            };
        }
        let mut report = RebalanceBatchReport::default();
        let timer = BatchTimer::new(
            &self.rebalance_tracker,
            telemetry.generation,
            pause_ns,
            &mut report,
            clock,
        );
        // Routing is exclusive for the batch. The directory and source
        // cursor cannot change except through the commits below.
        let mut active = write_lock!(
            self,
            LockTarget::Directory,
            &self.shards,
            "migration_targets"
        );
        let mut previous = write_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "migration_sources"
        );
        let reserve = telemetry
            .initial_entries
            .div_ceil(telemetry.to_shards)
            .max(1);
        let hint = self
            .capacity_hint
            .load(Ordering::Relaxed)
            .div_ceil(telemetry.to_shards);
        // Exclusive routing pins both directories. A uniquely owned shard
        // needs no per-key lock. Preserve profiled acquisitions and the
        // ordinary lock order when other handles still reference a shard.
        #[cfg(feature = "advanced")]
        let direct = !self.rebalance_tracker.profiling();
        #[cfg(not(feature = "advanced"))]
        let direct = true;
        while timer.report.completed_shards < max_shards
            && (max_entries == 0 || timer.report.moved_entries < max_entries)
        {
            if control.is_some_and(WorkerControl::cancelled) {
                break;
            }
            let index = telemetry.completed_shards + timer.report.completed_shards;
            let slot = &mut previous.as_mut().expect("migration has a source directory")[index];
            if batch.pending.is_empty()
                && let Some(source) = slot.as_ref()
            {
                let source = read_lock!(
                    self,
                    LockTarget::PreviousShard(index),
                    source,
                    "migration_keys"
                );
                if max_entries == 0 && !source.is_empty() {
                    break;
                }
                if !batch.prepare(
                    &source,
                    max_entries - timer.report.moved_entries,
                    &timer,
                    control,
                ) {
                    break;
                }
            }
            let empty = if let (Some(source), Some(key)) = (slot.as_mut(), batch.pending.last()) {
                let hash = self.hasher.hash_one(key);
                let destination = self.shard_index(hash);
                let target = active[destination].get_or_insert_with(|| {
                    Arc::new(ShardLock::new(ShardData::empty(
                        self.hasher.clone(),
                        self.snapshot_mode,
                        hint.max(reserve),
                    )))
                });
                let empty = if direct
                    && let (Some(target), Some(source)) = (
                        Arc::get_mut(target).and_then(ShardLock::get_mut),
                        Arc::get_mut(source).and_then(ShardLock::get_mut),
                    ) {
                    assert!(
                        batch.move_one(target, source, reserve, hash),
                        "exclusive routing pins the source key"
                    );
                    source.is_empty()
                } else {
                    let mut target = write_lock!(
                        self,
                        LockTarget::Shard(destination),
                        target,
                        "migration_target"
                    );
                    let mut source = write_lock!(
                        self,
                        LockTarget::PreviousShard(index),
                        source,
                        "migration_source"
                    );
                    assert!(
                        batch.move_one(&mut target, &mut source, reserve, hash),
                        "exclusive routing pins the source key"
                    );
                    source.is_empty()
                };
                timer.report.moved_entries += 1;
                empty
            } else {
                true
            };
            if empty {
                if let Some(source) = slot.take() {
                    retired_sources.push(source);
                }
                timer.report.completed_shards += 1;
                if index + 1 == telemetry.total_shards {
                    _retired_directory = previous.take();
                    #[cfg(target_os = "linux")]
                    self.rebind_direct(&mut active);
                    self.previous_shard_count.store(0, Ordering::Relaxed);
                    timer.report.complete = true;
                    break;
                }
            }
            if timer.expired() {
                timer.report.budget_exhausted = true;
                break;
            }
        }
        drop(previous);
        drop(active);
        timer.report.budget_exhausted |=
            !timer.report.complete && max_entries != 0 && timer.report.moved_entries >= max_entries;
        drop(timer);
        drop(_routing);
        tracing::debug!(
            generation = telemetry.generation,
            moved_entries = report.moved_entries,
            completed_shards = report.completed_shards,
            pause_ns = report.elapsed_ns,
            budget_exhausted = report.budget_exhausted,
            "rebalance batch committed"
        );
        drop(retired_sources);
        drop(batch);
        report
    }
    /// Spawn one supervised worker for the current/new migration. Dropping the
    /// handle cancels future batches; join observes termination and user panics.
    pub fn spawn_rebalance(
        &self,
        target: usize,
        options: RebalanceOptions,
    ) -> Result<RebalanceHandle, RebalanceError>
    where
        K: 'static,
        V: 'static,
        S: 'static,
    {
        self.spawn_rebalance_with_mode(target, options, RebalanceMode::Exclusive)
    }

    /// Spawn a supervised worker with an explicit routing strategy.
    pub fn spawn_rebalance_with_mode(
        &self,
        target: usize,
        options: RebalanceOptions,
        mode: RebalanceMode,
    ) -> Result<RebalanceHandle, RebalanceError>
    where
        K: 'static,
        V: 'static,
        S: 'static,
    {
        self.spawn_rebalance_if_idle(target, options, mode, None)
            .map(|worker| worker.expect("unconditional worker reservation cannot be skipped"))
    }

    // Policy recommendations may become stale while waiting for routing.
    // Only unconditional manual requests may attach to an existing migration.
    pub(crate) fn spawn_rebalance_if_idle(
        &self,
        target: usize,
        options: RebalanceOptions,
        mode: RebalanceMode,
        expected: Option<u64>,
    ) -> Result<Option<RebalanceHandle>, RebalanceError>
    where
        K: 'static,
        V: 'static,
        S: 'static,
    {
        let target = strict_shard_count(target, MAX_SHARDS)?;
        // Clone user-provided hasher state before reserving worker ownership.
        let map = self.clone_for_worker();
        // Starting and reserving a generation share routing exclusion. A
        // concurrent manual rebalance cannot change the target between them.
        let (telemetry, already_complete, from_shards) = {
            let mut _routing = write_lock!(
                self,
                LockTarget::Routing,
                &self.routing_lock,
                "spawn_rebalance"
            );
            if let Some(generation) = expected
                && (self.rebalance_tracker.telemetry().generation != generation
                    || self.rebalance_tracker.is_migrating()
                    || self.rebalance_tracker.has_worker())
            {
                return Ok(None);
            }
            if self.rebalance_tracker.has_worker() {
                return Err(RebalanceError::WorkerAlreadyRunning);
            }
            let migrating = self.rebalance_tracker.is_migrating();
            let current = self.shard_count();
            if migrating && current != target {
                return Err(RebalanceError::TargetMismatch {
                    active: current,
                    requested: target,
                });
            }
            let already_complete = !migrating && current == target;
            if !migrating && !already_complete {
                self.begin_online(target, &mut _routing);
            }
            let telemetry = self.rebalance_tracker.telemetry();
            if !self.rebalance_tracker.claim_worker(telemetry.generation) {
                return Err(RebalanceError::WorkerAlreadyRunning);
            }
            let from = if already_complete {
                current
            } else {
                telemetry.from_shards
            };
            (telemetry, already_complete, from)
        };
        let tracker = self.rebalance_tracker.clone();
        let control = Arc::new(WorkerControl::new());
        let worker_control = control.clone();
        let worker_tracker = tracker.clone();
        let generation = telemetry.generation;
        let lease = WorkerLease {
            tracker: tracker.clone(),
            generation,
        };
        let result = std::thread::Builder::new()
            .name("starshard-rebalance".into())
            .spawn(move || {
                let _lease = lease;
                let started = Instant::now();
                let mut moved = 0;
                let mut completed = already_complete;
                let mut effective = options.batch_size.max(1);
                while worker_tracker.wait_ready(generation, &worker_control) {
                    let batch = match mode {
                        RebalanceMode::Shared => map.advance_shared_inner(
                            effective,
                            options.max_pause_ns,
                            Some(generation),
                            Some(&worker_control),
                        ),
                        RebalanceMode::Exclusive => map.advance_rebalance_inner(
                            usize::MAX,
                            effective,
                            options.max_pause_ns,
                            Some(generation),
                            Some(&worker_control),
                            BatchClock::new(),
                        ),
                    };
                    moved += batch.moved_entries;
                    if batch.complete {
                        completed = true;
                        break;
                    }
                    if options.max_pause_ns != 0 && batch.elapsed_ns > options.max_pause_ns {
                        effective = (effective / 2).max(1);
                        std::thread::sleep(std::time::Duration::from_nanos(
                            (batch.elapsed_ns - options.max_pause_ns).min(1_000_000),
                        ));
                    } else {
                        effective = effective.saturating_add(1).min(options.batch_size.max(1));
                    }
                    std::thread::yield_now();
                }
                let final_state = worker_tracker.telemetry();
                RebalanceOutcome {
                    completed: completed
                        || (final_state.generation == generation && final_state.complete),
                    report: RebalanceReport {
                        from_shards,
                        to_shards: target,
                        moved_entries: moved,
                        elapsed_ms: started.elapsed().as_millis(),
                    },
                }
            });
        match result {
            Ok(worker) => Ok(Some(RebalanceHandle {
                control,
                tracker,
                worker: Some(worker),
            })),
            Err(error) => {
                tracker.release_worker(generation);
                Err(RebalanceError::Spawn(error))
            }
        }
    }

    /// Completes a rebalance before returning. With `background = false` the
    /// replacement generation is staged atomically under exclusive routing.
    /// With `background = true`, entry/time budgets apply to cooperative batches;
    /// this method still waits for completion. Use `spawn_rebalance` for a worker.
    pub fn rebalance_to(
        &self,
        new_shard_count: usize,
        options: RebalanceOptions,
    ) -> Result<RebalanceReport, ShardCountError> {
        self.rebalance_to_with_mode(new_shard_count, options, RebalanceMode::Exclusive)
    }

    /// Reach the requested size in this caller, without spawning a worker.
    /// Shared mode always uses bounded online batches. Exclusive mode
    /// preserves the staging or batching choice of `rebalance_to`.
    /// Batch mode resumes and completes any existing migration first. Its report
    /// counts only moves made by this call, excluding other assistants.
    pub fn rebalance_to_with_mode(
        &self,
        new_shard_count: usize,
        options: RebalanceOptions,
        mode: RebalanceMode,
    ) -> Result<RebalanceReport, ShardCountError> {
        let target = strict_shard_count(new_shard_count, MAX_SHARDS)?;
        if options.background || mode == RebalanceMode::Shared {
            let from = self.shard_count();
            let started = Instant::now();
            let mut moved = 0;
            loop {
                // Do not queue an exclusive topology change before every
                // shared batch. Recheck under the gate when a layout ends.
                if !self.rebalance_tracker.is_migrating() {
                    let mut _routing = write_lock!(
                        self,
                        LockTarget::Routing,
                        &self.routing_lock,
                        "cooperative_rebalance"
                    );
                    if !self.rebalance_tracker.is_migrating() {
                        if self.shard_count() == target {
                            break;
                        }
                        self.begin_online(target, &mut _routing);
                    }
                }
                self.resume_rebalance();
                let batch = match mode {
                    RebalanceMode::Shared => self.advance_rebalance_shared(&options),
                    RebalanceMode::Exclusive => self.advance_rebalance_with_options(&options),
                };
                moved += batch.moved_entries;
                std::thread::yield_now();
            }
            return Ok(RebalanceReport {
                from_shards: from,
                to_shards: target,
                moved_entries: moved,
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
        let mut _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_rebalance"
        );
        let current = self.shard_count();
        let started = Instant::now();
        if target == current && !self.rebalance_tracker.is_migrating() {
            return Ok(RebalanceReport {
                from_shards: current,
                to_shards: target,
                moved_entries: 0,
                elapsed_ms: 0,
            });
        }
        self.invalidate_points();
        let mut maps: Vec<Option<types::ShardTable<K, V, S>>> = (0..target).map(|_| None).collect();
        let mut moved = 0;
        for shard in self.all_shards() {
            for (key, value) in helpers::recover(shard.read(), "rebalance_source").iter() {
                let index = (self.hasher.hash_one(key) % target as u64) as usize;
                let map = maps[index].get_or_insert_with(|| {
                    HashMap::with_hasher(types::TableHasher(self.hasher.clone()))
                });
                if let hashbrown::hash_map::Entry::Vacant(entry) = map.entry(key.clone()) {
                    entry.insert(value.clone());
                    moved += 1;
                }
            }
        }
        let slots = maps
            .into_iter()
            .map(|map| map.map(|m| Arc::new(ShardLock::new(ShardData::new(m, self.snapshot_mode)))))
            .collect();
        let old_active = {
            let mut active = write_lock!(
                self,
                LockTarget::Directory,
                &self.shards,
                "rebalance_publish"
            );
            #[cfg(target_os = "linux")]
            self.detach_direct(&mut active);
            let old = std::mem::replace(&mut *active, slots);
            #[cfg(target_os = "linux")]
            self.rebind_direct(&mut active);
            old
        };
        let old_previous = write_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "rebalance_previous"
        )
        .take();
        *_routing = None;
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, false);
        self.previous_shard_count.store(0, Ordering::Relaxed);
        self.shard_count.store(target, Ordering::Relaxed);
        #[cfg(feature = "lifecycle")]
        self.lifecycle.mark_pending();
        self.rebalance_tracker
            .finish_staged(current, target, moved, started);
        drop(_routing);
        drop(old_active);
        drop(old_previous);
        Ok(RebalanceReport {
            from_shards: current,
            to_shards: target,
            moved_entries: moved,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }
}
