//! Bounded migration and supervised Tokio execution.
use super::*;
use crate::rebalance::{BatchTimer, MigrationBatch, WorkerControl, WorkerLease};
use std::time::Instant;

impl<K, V, S> AsyncShardedHashMap<K, V, S>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync,
{
    /// Compatibility status; a paused migration remains `migrating`.
    pub fn rebalance_status(&self) -> RebalanceStatus {
        self.rebalance_tracker.snapshot()
    }
    /// Current or last completed migration counters.
    pub fn rebalance_telemetry(&self) -> RebalanceTelemetry {
        self.rebalance_tracker.telemetry()
    }
    /// Pause after any currently publishing batch commits.
    pub async fn pause_rebalance(&self) -> bool {
        let _routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        self.rebalance_tracker.pause(true)
    }
    /// Resume a paused manual or supervised migration.
    pub async fn resume_rebalance(&self) -> bool {
        self.rebalance_tracker.pause(false)
    }
    /// Start online migration without moving entries. Existing migrations are retained.
    pub async fn start_rebalance_online(
        &self,
        new_shard_count: usize,
    ) -> Result<(), ShardCountError> {
        let target = strict_shard_count(new_shard_count, MAX_SHARDS)?;
        let _rebalance = self.rebalance_lock.lock().await;
        let mut _routing =
            async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        if self.rebalance_tracker.is_migrating() || target == self.shard_count() {
            return Ok(());
        }
        let current = self.begin_online(target, &mut _routing).await;
        drop(_routing);
        drop(_rebalance);
        tracing::info!(
            from_shards = current,
            to_shards = target,
            "async rebalance started"
        );
        Ok(())
    }

    // Caller owns routing exclusively and has ruled out an active migration.
    async fn begin_online(
        &self,
        target: usize,
        published: &mut Option<AsyncShardVec<K, V, S>>,
    ) -> usize {
        let mut active = async_guard!(self, LockTarget::Directory, Write, self.shards.write());
        let mut previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Write,
            self.previous_shards.write()
        );
        let current = active.len();
        *published = None;
        *previous = Some(std::mem::replace(&mut *active, vec![None; target]));
        self.previous_shard_count.store(current, Ordering::Relaxed);
        self.shard_count.store(target, Ordering::Relaxed);
        #[cfg(feature = "lifecycle")]
        self.lifecycle.mark_pending();
        self.rebalance_tracker.begin_with_counts(
            current,
            target,
            self.total_len.load(Ordering::Relaxed),
        );
        current
    }

    /// Complete up to `max_shards` source slots, preserving the original contract.
    pub async fn advance_rebalance(&self, max_shards: usize) -> usize {
        self.advance_rebalance_inner(max_shards, usize::MAX, 0, None, None)
            .await
            .completed_shards
    }
    /// Move a bounded number of entries and cooperatively check the pause budget
    /// at safe commit boundaries. Cancellation retains all committed data.
    pub async fn advance_rebalance_with_options(
        &self,
        options: &RebalanceOptions,
    ) -> RebalanceBatchReport {
        self.advance_rebalance_inner(
            usize::MAX,
            options.batch_size.max(1),
            options.max_pause_ns,
            None,
            None,
        )
        .await
    }

    /// Assist one source slot under shared routing. Each move locks its
    /// destination before rechecking the source. Foreground changes win.
    /// Once a slot is empty a subsequent call retires empty slots under
    /// exclusive routing. Repeat until complete, or resume with ordinary
    /// advancement. The time budget includes waiting on individual shards.
    pub async fn advance_rebalance_shared(
        &self,
        options: &RebalanceOptions,
    ) -> RebalanceBatchReport {
        let mut batch = MigrationBatch::new();
        let routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let progress = self.rebalance_tracker.telemetry();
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
        let source = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        )
        .as_ref()
        .and_then(|slots| slots[index].clone());
        let limit = options.batch_size.max(1);
        if let Some(source) = source {
            let data = async_guard!(self, LockTarget::PreviousShard(index), Read, source.read());
            if !data.is_empty() {
                let mut report = RebalanceBatchReport::default();
                let timer = BatchTimer::new(
                    &self.rebalance_tracker,
                    progress.generation,
                    options.max_pause_ns,
                    &mut report,
                );
                let _ = batch.prepare(&data, limit, &timer, None);
                drop(data);
                let reserve = progress.initial_entries.div_ceil(progress.to_shards).max(1);
                while let Some(key) = batch.pending.last() {
                    let hash = self.hasher.hash_one(key);
                    let destination = self.shard_index(hash);
                    let target = self.get_or_init_shard(destination).await;
                    let mut active =
                        async_guard!(self, LockTarget::Shard(destination), Write, target.write());
                    let mut old = async_guard!(
                        self,
                        LockTarget::PreviousShard(index),
                        Write,
                        source.write()
                    );
                    // Another helper, a deletion or a foreground promotion
                    // may have won since preparation. Never replay stale data.
                    if helpers::lookup(&old, key, hash).is_some() {
                        batch.move_one(&mut active, &mut old, reserve);
                        timer.report.moved_entries += 1;
                    } else {
                        batch.discard_one();
                    }
                    if timer.expired() {
                        timer.report.budget_exhausted = true;
                        break;
                    }
                }
                timer.report.budget_exhausted |= timer.report.moved_entries >= limit;
                drop(timer);
                return report;
            }
        }
        drop(routing);
        // Revalidate generation after the lock upgrade. A racing batch may
        // have advanced the cursor to a nonempty slot. Never move it here.
        self.advance_rebalance_inner(
            limit,
            0,
            options.max_pause_ns,
            Some(progress.generation),
            None,
        )
        .await
    }

    async fn advance_rebalance_inner(
        &self,
        max_shards: usize,
        max_entries: usize,
        pause_ns: u64,
        expected: Option<u64>,
        control: Option<&WorkerControl>,
    ) -> RebalanceBatchReport {
        let mut batch = MigrationBatch::new();
        let mut retired_sources = Vec::new();
        // Dropping the full source directory still walks every empty slot.
        // Retire its allocation outside the routing critical section.
        let _retired_directory;
        let _rebalance = self.rebalance_lock.lock().await;
        let _routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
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
        );
        // Routing is exclusive for the batch. The directory and source
        // cursor cannot change except through the commits below.
        let mut active = async_guard!(self, LockTarget::Directory, Write, self.shards.write());
        let mut previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Write,
            self.previous_shards.write()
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
        let direct = !self.profiling.enabled();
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
                let source =
                    async_guard!(self, LockTarget::PreviousShard(index), Read, source.read());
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
                let destination = self.shard_index(self.hasher.hash_one(key));
                let target = active[destination].get_or_insert_with(|| {
                    Arc::new(TokioRwLock::new(ShardData::empty(
                        self.hasher.clone(),
                        self.snapshot_mode,
                        hint.max(reserve),
                    )))
                });
                let empty = if direct
                    && let (Some(target), Some(source)) = (
                        Arc::get_mut(target).map(TokioRwLock::get_mut),
                        Arc::get_mut(source).map(TokioRwLock::get_mut),
                    ) {
                    tokio::task::coop::consume_budget().await;
                    batch.move_one(target, source, reserve);
                    source.is_empty()
                } else {
                    let mut target =
                        async_guard!(self, LockTarget::Shard(destination), Write, target.write());
                    let mut source = async_guard!(
                        self,
                        LockTarget::PreviousShard(index),
                        Write,
                        source.write()
                    );
                    batch.move_one(&mut target, &mut source, reserve);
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
        drop(_rebalance);
        tracing::debug!(
            generation = telemetry.generation,
            moved_entries = report.moved_entries,
            completed_shards = report.completed_shards,
            pause_ns = report.elapsed_ns,
            budget_exhausted = report.budget_exhausted,
            "async rebalance batch committed"
        );
        drop(retired_sources);
        drop(batch);
        report
    }
    /// Start a supervised Tokio task. A runtime must be entered; no implicit
    /// runtime is created. Dropping the handle stops pending work safely.
    pub async fn spawn_rebalance(
        &self,
        target: usize,
        options: RebalanceOptions,
    ) -> Result<AsyncRebalanceHandle, RebalanceError>
    where
        S: 'static,
    {
        self.spawn_rebalance_if_idle(target, options, None)
            .await
            .map(|worker| worker.expect("unconditional worker reservation cannot be skipped"))
    }

    // Policy recommendations may become stale while waiting for routing.
    // Only unconditional manual requests may attach to an existing migration.
    pub(crate) async fn spawn_rebalance_if_idle(
        &self,
        target: usize,
        options: RebalanceOptions,
        expected: Option<u64>,
    ) -> Result<Option<AsyncRebalanceHandle>, RebalanceError>
    where
        S: 'static,
    {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| RebalanceError::RuntimeUnavailable)?;
        let target = strict_shard_count(target, MAX_SHARDS)?;
        // Clone user-provided hasher state before reserving worker ownership.
        let map = self.clone_for_worker();
        // Starting and reserving a generation share routing exclusion. A
        // concurrent manual rebalance cannot change the target between them.
        let (telemetry, already_complete, from_shards) = {
            let _rebalance = self.rebalance_lock.lock().await;
            let mut _routing =
                async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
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
                self.begin_online(target, &mut _routing).await;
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
        let worker_tracker = tracker.clone();
        let worker_control = control.clone();
        let generation = telemetry.generation;
        // Construct lease before spawning: even cancellation before the first
        // task poll releases ownership when the captured future is destroyed.
        let lease = WorkerLease {
            tracker: worker_tracker.clone(),
            generation,
        };
        let worker = runtime.spawn(async move {
            let _lease = lease;
            let started = Instant::now();
            let mut moved = 0;
            let mut completed = already_complete;
            let mut effective = options.batch_size.max(1);
            while worker_tracker
                .wait_ready_async(generation, &worker_control)
                .await
            {
                let batch = map
                    .advance_rebalance_inner(
                        usize::MAX,
                        effective,
                        options.max_pause_ns,
                        Some(generation),
                        Some(&worker_control),
                    )
                    .await;
                moved += batch.moved_entries;
                if batch.complete {
                    completed = true;
                    break;
                }
                if options.max_pause_ns != 0 && batch.elapsed_ns > options.max_pause_ns {
                    effective = (effective / 2).max(1);
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                } else {
                    effective = effective.saturating_add(1).min(options.batch_size.max(1));
                }
                tokio::task::yield_now().await;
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
        Ok(Some(AsyncRebalanceHandle {
            control,
            tracker,
            worker: Some(worker),
        }))
    }

    /// Complete migration before returning. `background = false` stages a full
    /// replacement under exclusive routing. `background = true` applies entry/time
    /// budgets between cooperative batches; use `spawn_rebalance` for a worker.
    #[tracing::instrument(skip(self, options), level = "trace")]
    pub async fn rebalance_to(
        &self,
        new_shard_count: usize,
        options: RebalanceOptions,
    ) -> Result<RebalanceReport, ShardCountError> {
        let target = strict_shard_count(new_shard_count, MAX_SHARDS)?;
        if options.background {
            let from = self.shard_count();
            let started = Instant::now();
            let mut moved = 0;
            loop {
                let complete = {
                    let _rebalance = self.rebalance_lock.lock().await;
                    let mut _routing =
                        async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
                    let current = self.shard_count();
                    if self.rebalance_tracker.is_migrating() {
                        false
                    } else if current == target {
                        true
                    } else {
                        self.begin_online(target, &mut _routing).await;
                        false
                    }
                };
                if complete {
                    break;
                }
                self.resume_rebalance().await;
                moved += self
                    .advance_rebalance_with_options(&options)
                    .await
                    .moved_entries;
                tokio::task::yield_now().await;
            }
            return Ok(RebalanceReport {
                from_shards: from,
                to_shards: target,
                moved_entries: moved,
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
        let _rebalance = self.rebalance_lock.lock().await;
        let mut _routing =
            async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        let current = self.shard_count();
        if target == current && !self.rebalance_tracker.is_migrating() {
            return Ok(RebalanceReport {
                from_shards: current,
                to_shards: target,
                moved_entries: 0,
                elapsed_ms: 0,
            });
        }
        let started = Instant::now();
        let mut active = async_guard!(self, LockTarget::Directory, Write, self.shards.write());
        let mut previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Write,
            self.previous_shards.write()
        );
        let mut guards = Vec::new();
        if let Some(slots) = previous.as_ref() {
            for shard in slots.iter().flatten() {
                guards.push(shard.clone().read_owned().await);
            }
        }
        for shard in active.iter().flatten() {
            guards.push(shard.clone().read_owned().await);
        }
        let mut destinations: Vec<Option<HashMap<K, V, S>>> = (0..target).map(|_| None).collect();
        // Stage the entire new generation before replacing either directory.
        // Hash/Clone/Eq panics or cancellation leave both old generations intact.
        // Previous values are copied first so active values win any ties.
        for source in &guards {
            for (key, value) in source.iter() {
                let index = (self.hasher.hash_one(key) % target as u64) as usize;
                destinations[index]
                    .get_or_insert_with(|| HashMap::with_hasher(self.hasher.clone()))
                    .insert(key.clone(), value.clone());
            }
        }
        let moved_entries = destinations.iter().flatten().map(HashMap::len).sum();
        let replacements = destinations
            .into_iter()
            .map(|map| {
                map.map(|map| Arc::new(TokioRwLock::new(ShardData::new(map, self.snapshot_mode))))
            })
            .collect();
        let retired_active = std::mem::replace(&mut *active, replacements);
        let retired_previous = previous.take();
        *_routing = None;
        self.previous_shard_count.store(0, Ordering::Relaxed);
        self.shard_count.store(target, Ordering::Relaxed);
        #[cfg(feature = "lifecycle")]
        self.lifecycle.mark_pending();
        self.total_len.store(moved_entries, Ordering::Relaxed);
        self.rebalance_tracker
            .finish_staged(current, target, moved_entries, started);
        drop(guards);
        drop(previous);
        drop(active);
        drop(_routing);
        drop(_rebalance);
        drop(retired_previous);
        drop(retired_active);
        tracing::info!(
            from_shards = current,
            to_shards = target,
            moved_entries,
            background = options.background,
            batch_size = options.batch_size,
            max_pause_ns = options.max_pause_ns,
            "async stop-the-world rebalance completed"
        );
        Ok(RebalanceReport {
            from_shards: current,
            to_shards: target,
            moved_entries,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }
}
