//! Asynchronous `AsyncShardedHashMap` implementation.
//!
//! Mirrors the synchronous [`super::sync_impl`] module but uses Tokio
//! `RwLock`/`Mutex` for non-blocking concurrency. Operations pin shard routing
//! while looking up and locking data, so directory changes cannot invalidate indices.
//! Snapshot builders retain ordered shard read locks under shared routing,
//! allowing other readers to proceed while source data remains stable.
//!
//! # Additional async-only features
//!
//! - Replication support (`with_replication`, `insert_replicated`,
//!   `remove_replicated`) behind the `advanced` feature flag.

use super::types::ShardData;
use super::*;

// Avoid moving the large routed future through the tracing wrapper when
// trace spans are off. Enabled spans still enter on every poll.
macro_rules! trace_point {
    ($name:literal, $future:expr) => {{
        if tracing::level_enabled!(tracing::Level::TRACE) {
            tracing::Instrument::instrument($future, tracing::trace_span!($name)).await
        } else {
            $future.await
        }
    }};
}

#[cfg(feature = "advanced")]
type KeyGuard<'a, K, V, S> =
    crate::profiling::Guard<'a, tokio::sync::RwLockWriteGuard<'a, ShardData<K, V, S>>>;
#[cfg(not(feature = "advanced"))]
type KeyGuard<'a, K, V, S> = tokio::sync::RwLockWriteGuard<'a, ShardData<K, V, S>>;

// Routing already consumes cooperative budget. A point operation on a warm
// slot should not yield again with routing pinned just to take a free lock.
// On contention, immediately join Tokio's normal queue. No spin or retry
// loop can delay a queued writer or consume time on a single-thread runtime.
#[inline]
async fn routed_read<T>(lock: &TokioRwLock<T>) -> tokio::sync::RwLockReadGuard<'_, T> {
    match lock.try_read() {
        Ok(guard) => guard,
        Err(_) => lock.read().await,
    }
}

#[inline]
async fn routed_write<T>(lock: &TokioRwLock<T>) -> tokio::sync::RwLockWriteGuard<'_, T> {
    match lock.try_write() {
        Ok(guard) => guard,
        Err(_) => lock.write().await,
    }
}

// Observe the original lock future so Tokio's queue and cooperative budget
// are preserved. A pending sample is retired by Drop even on cancellation.
macro_rules! async_guard {
    ($map:expr, $target:expr, $mode:ident, $future:expr) => {{
        #[cfg(not(feature = "advanced"))]
        {
            $future.await
        }
        #[cfg(feature = "advanced")]
        {
            let profiler = &$map.profiling;
            let mut sample = $map
                .rebalance_tracker
                .profiling()
                .then(|| profiler.start(&$map.rebalance_tracker, $target, LockAccess::$mode));
            let mut future = std::pin::pin!($future);
            let guard = std::future::poll_fn(|cx| {
                let result = std::future::Future::poll(future.as_mut(), cx);
                if result.is_pending()
                    && let Some(sample) = &mut sample
                {
                    if tokio::task::coop::has_budget_remaining() {
                        sample.contended = true;
                    } else {
                        sample.budget_exhausted = true;
                    }
                }
                result
            })
            .await;
            crate::profiling::Guard::new(guard, sample)
        }
    }};
}

#[cfg(feature = "lifecycle")]
mod eviction_impl;
#[cfg(feature = "lifecycle")]
fn defer_retired_value<V>(retired: &mut Vec<V>, old: Option<V>, tracking: bool) -> bool {
    if let Some(value) = old {
        if tracking {
            retired.push(value);
        } else {
            // Metrics-only hooks cannot call user Hash/Eq/Clone. Preserve the
            // original payload-drop point and avoid allocating retirement storage.
            drop(value);
        }
        true
    } else {
        false
    }
}

mod rebalance_impl;

#[cfg(feature = "async")]
impl<K, V> AsyncShardedHashMap<K, V, FxBuildHasher>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Create with default hasher.
    #[tracing::instrument(level = "trace")]
    pub fn new(shard_count: usize) -> Self {
        Self::with_shards_and_hasher(shard_count, FxBuildHasher)
    }

    /// Create a lazy map sized for `capacity` total entries across `shard_count` slots.
    ///
    /// As in [`Self::new`], zero slots selects the default. A newly touched
    /// slot attempts to reserve its rounded-up share. Allocation failure for
    /// this hint falls back to ordinary growth. Skewed keys may grow sooner.
    ///
    /// # Panics
    /// Panics if the total entry count overflows the supported layout.
    pub fn with_capacity(capacity: usize, shard_count: usize) -> Self {
        ShardData::<K, V, FxBuildHasher>::check_capacity(capacity).expect("map capacity overflow");
        let map = Self::new(shard_count);
        map.capacity_hint.store(capacity, Ordering::Relaxed);
        map
    }

    /// Create with default hasher and explicit snapshot mode.
    #[tracing::instrument(level = "trace")]
    pub fn with_snapshot_mode(shard_count: usize, mode: SnapshotMode) -> Self {
        Self::with_shards_and_hasher_and_snapshot_mode(shard_count, FxBuildHasher, mode)
    }
}

#[cfg(feature = "async")]
impl<K, V, S> AsyncShardedHashMap<K, V, S>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync,
{
    /// Core constructor: allocates all shard vectors, atomics, and locks.
    ///
    /// All shard slots start as `None` (lazy initialization).
    #[inline]
    fn build_with_count(count: usize, hasher: S, snapshot_mode: SnapshotMode) -> Self {
        Self {
            snapshot_mode,
            shards: Arc::new(TokioRwLock::new(vec![None; count])),
            previous_shards: Arc::new(TokioRwLock::new(None)),
            hasher,
            shard_count: Arc::new(AtomicUsize::new(count)),
            capacity_hint: Arc::default(),
            previous_shard_count: Arc::new(AtomicUsize::new(0)),
            total_len: Arc::new(AtomicUsize::new(0)),
            write_epoch: Arc::new(AtomicU64::new(0)),
            snapshot_cache: Arc::new(StdRwLock::new(None)),
            snapshot_build_lock: Arc::new(TokioMutex::new(())),
            routing_lock: Arc::new(TokioRwLock::new(None)),
            rebalance_lock: Arc::new(TokioMutex::new(())),
            rebalance_tracker: Arc::new(RebalanceTracker::new()),
            #[cfg(feature = "lifecycle")]
            lifecycle: Arc::new(crate::eviction::LifecycleState::new()),
            #[cfg(feature = "lifecycle")]
            lifecycle_owner: None,
            #[cfg(feature = "advanced")]
            profiling: Arc::default(),
            #[cfg(feature = "advanced")]
            replicas: Arc::new(StdRwLock::new(Vec::new())),
            #[cfg(feature = "advanced")]
            quorum_config: Arc::new(StdRwLock::new(None)),
            #[cfg(feature = "advanced")]
            replication_state: Arc::new(crate::core::replication::ReplicationState::default()),
        }
    }

    /// Internal workers retain map storage without retaining the external-owner
    /// token that supervises automatic eviction scheduling.
    pub(crate) fn clone_for_worker(&self) -> Self {
        Self {
            snapshot_mode: self.snapshot_mode,
            shards: self.shards.clone(),
            previous_shards: self.previous_shards.clone(),
            hasher: self.hasher.clone(),
            shard_count: self.shard_count.clone(),
            capacity_hint: self.capacity_hint.clone(),
            previous_shard_count: self.previous_shard_count.clone(),
            total_len: self.total_len.clone(),
            write_epoch: self.write_epoch.clone(),
            snapshot_cache: self.snapshot_cache.clone(),
            snapshot_build_lock: self.snapshot_build_lock.clone(),
            routing_lock: self.routing_lock.clone(),
            rebalance_lock: self.rebalance_lock.clone(),
            rebalance_tracker: self.rebalance_tracker.clone(),
            #[cfg(feature = "lifecycle")]
            lifecycle: self.lifecycle.clone(),
            #[cfg(feature = "lifecycle")]
            lifecycle_owner: None,
            #[cfg(feature = "advanced")]
            profiling: self.profiling.clone(),
            #[cfg(feature = "advanced")]
            replicas: self.replicas.clone(),
            #[cfg(feature = "advanced")]
            quorum_config: self.quorum_config.clone(),
            #[cfg(feature = "advanced")]
            replication_state: self.replication_state.clone(),
        }
    }

    /// Create with custom hasher.
    ///
    /// This preserves backward compatibility while enforcing the default
    /// safety cap (`MAX_SHARDS`) to avoid oversized allocations.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher(shard_count: usize, hasher: S) -> Self {
        Self::with_shards_and_hasher_and_snapshot_mode(shard_count, hasher, SnapshotMode::Clone)
    }

    /// Create with custom hasher and snapshot mode.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher_and_snapshot_mode(
        shard_count: usize,
        hasher: S,
        mode: SnapshotMode,
    ) -> Self {
        let requested = normalized_shard_count(shard_count);
        let count = capped_shard_count(requested, MAX_SHARDS);
        if requested != count {
            tracing::warn!(
                requested_shards = requested,
                capped_shards = count,
                max_shards = MAX_SHARDS,
                "requested shard_count exceeded default cap and was clamped"
            );
        }
        Self::build_with_count(count, hasher, mode)
    }

    /// Create with custom hasher and a custom cap.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher_capped(shard_count: usize, hasher: S, max_shards: usize) -> Self {
        Self::with_shards_and_hasher_capped_and_snapshot_mode(
            shard_count,
            hasher,
            max_shards,
            SnapshotMode::Clone,
        )
    }

    /// Create with custom hasher, cap and snapshot mode.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher_capped_and_snapshot_mode(
        shard_count: usize,
        hasher: S,
        max_shards: usize,
        mode: SnapshotMode,
    ) -> Self {
        let effective_max = max_shards.max(1);
        let requested = normalized_shard_count(shard_count);
        let count = capped_shard_count(requested, effective_max);
        if requested != count {
            tracing::warn!(
                requested_shards = requested,
                capped_shards = count,
                max_shards = effective_max,
                "requested shard_count exceeded configured cap and was clamped"
            );
        }
        Self::build_with_count(count, hasher, mode)
    }

    /// Strict constructor with custom hasher.
    ///
    /// Returns an error when the requested shard count exceeds `MAX_SHARDS`.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn try_with_shards_and_hasher(
        shard_count: usize,
        hasher: S,
    ) -> Result<Self, ShardCountError> {
        Self::try_with_shards_and_hasher_capped(shard_count, hasher, MAX_SHARDS)
    }

    /// Strict constructor with custom hasher and caller-provided cap.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn try_with_shards_and_hasher_capped(
        shard_count: usize,
        hasher: S,
        max_shards: usize,
    ) -> Result<Self, ShardCountError> {
        let effective_max = max_shards.max(1);
        let count = strict_shard_count(shard_count, effective_max)?;
        Ok(Self::build_with_count(count, hasher, SnapshotMode::Clone))
    }

    /// Configured shard capacity.
    #[tracing::instrument(skip(self), level = "trace")]
    pub fn shard_count(&self) -> usize {
        self.shard_count.load(Ordering::Relaxed)
    }

    /// Try to reserve `ceil(additional / shard_count)` extra entries per active
    /// shard. Cold slots remain lazy and remember their share as a hint.
    /// Previous-generation shards only lose entries, so they never grow here.
    ///
    /// Tables that need to grow copy their entries before publication. An
    /// error, cancellation, or a user panic may leave earlier shards enlarged. Logical
    /// contents, snapshot versions and eviction metrics are unchanged.
    ///
    /// # Errors
    /// Returns [`TryReserveError`] on arithmetic overflow or a failed table
    /// allocation. Cloning user data can itself allocate or panic.
    pub async fn try_reserve(&self, additional: usize) -> Result<(), TryReserveError> {
        if additional == 0 {
            return Ok(());
        }
        // Drop replaced tables after every lock, including on unwind.
        let mut retired = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let total = self
            .total_len
            .load(Ordering::Relaxed)
            .checked_add(additional)
            .ok_or(TryReserveError::CapacityOverflow)?;
        ShardData::<K, V, S>::check_capacity(total)?;
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let share = additional.div_ceil(slots.len());
        for (_index, shard) in initialized_slots(&slots) {
            async_guard!(self, LockTarget::Shard(_index), Write, shard.write())
                .reserve_extra(share, &mut retired)?;
        }
        self.capacity_hint.fetch_max(additional, Ordering::Relaxed);
        Ok(())
    }

    /// Clear lazy sizing hints and shrink unshared tables in both generations.
    /// Shards held by a Cow view are skipped to avoid copying live entries.
    /// Call again after releasing the view to reclaim their spare capacity.
    /// Empty initialized slots stay initialized. Cancellation can leave partial compaction.
    pub async fn shrink_to_fit(&self) {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        );
        self.capacity_hint.store(0, Ordering::Relaxed);
        for shard in slots
            .iter()
            .flatten()
            .chain(previous.iter().flatten().flatten())
        {
            let mut data = shard.write().await;
            if !data.is_retained() {
                data.shrink_to_fit();
            }
        }
    }

    /// Number of initialized shards.
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn initialized_shards(&self) -> usize {
        self.initialized_shard_counts().await.0
    }

    /// Publish an immutable directory of initialized active shards for point
    /// reads. The routing guard pins this generation. Values remain live and
    /// lazy slots fall back to the normal directory until the next publication.
    /// Returns the number of initialized slots. A resize discards the copy.
    pub async fn publish_read_directory(&self) -> usize {
        let mut routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read()).clone();
        let initialized = slots.iter().flatten().count();
        let retired = routing.replace(slots);
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, true);
        drop(routing);
        drop(retired);
        initialized
    }

    /// Release the optional read directory, returning whether one was present.
    pub async fn release_read_directory(&self) -> bool {
        let mut routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        let retired = routing.take();
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, false);
        drop(routing);
        retired.is_some()
    }

    async fn initialized_shard_counts(&self) -> (usize, usize) {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        (slots.iter().flatten().count(), slots.len())
    }

    // Only a previous-generation hit can justify creating a cold destination
    // for a conditional update. Pin the empty slot through the probe, then
    // recheck under the normal active-before-previous write locks on a hit.
    async fn shard_for_update<Q>(&self, key: &Q, hash: u64) -> Option<AsyncShard<K, V, S>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let index = self.shard_index(hash);
        let slots = async_guard!(self, LockTarget::Directory, Read, routed_read(&self.shards));
        if let Some(shard) = &slots[index] {
            return Some(shard.clone());
        }
        let (_slot, previous) = self.previous_shard(hash).await?;
        if !async_guard!(
            self,
            LockTarget::PreviousShard(_slot),
            Read,
            routed_read(&previous)
        )
        .contains_key(key)
        {
            return None;
        }
        drop(slots);
        Some(self.get_or_init_shard(index).await)
    }

    /// Resolve a previous-generation shard while the caller pins routing.
    async fn previous_shard(&self, hash: u64) -> Option<(usize, AsyncShard<K, V, S>)> {
        let count = self.previous_shard_count.load(Ordering::Relaxed);
        if count == 0 {
            return None;
        }
        let index = (hash % count as u64) as usize;
        let previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            routed_read(&self.previous_shards)
        );
        Some((index, previous.as_ref()?.get(index)?.clone()?))
    }

    #[inline]
    fn cache_enabled(&self) -> bool {
        !matches!(self.snapshot_mode, SnapshotMode::Clone)
    }

    /// Publish mutation metadata before releasing its shard lock or awaiting again.
    /// Cached snapshots are rebuilt lazily, avoiding copies on the write path.
    fn on_structural_write(&self) {
        self.write_epoch.fetch_add(1, Ordering::Release);
    }

    /// Lock active before previous, then promote the key without an await point.
    /// The caller holds routing and must finish its mutation before awaiting again.
    async fn lock_key<'a, Q>(
        &'a self,
        shard: &'a AsyncShard<K, V, S>,
        key: &Q,
        hash: u64,
    ) -> KeyGuard<'a, K, V, S>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut active = async_guard!(
            self,
            LockTarget::Shard(self.shard_index(hash)),
            Write,
            routed_write(shard)
        );
        // Never await a source lock after finding the key in the pinned target.
        if self.previous_shard_count.load(Ordering::Relaxed) != 0
            && helpers::lookup(&active, key, hash).is_none()
            && let Some((_slot, previous)) = self.previous_shard(hash).await
        {
            let mut previous = async_guard!(
                self,
                LockTarget::PreviousShard(_slot),
                Write,
                routed_write(&previous)
            );
            promote_entry(&mut active, &mut previous, key);
        }
        active
    }

    /// Read both generations under the active shard lock. An absent active slot
    /// stays protected by its directory read lock until the fallback finishes,
    /// preventing promotion from slipping between the two lookups.
    #[inline(always)]
    async fn read_key<Q, R>(&self, key: &Q, f: impl FnOnce(Option<&V>) -> R) -> R
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let observe = |value: Option<&V>| {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, value.is_some());
            f(value)
        };
        // On a stable plain map the directory itself pins the layout.
        // Never queue for a shard with this guard held. Contention, promotion
        // and global policy maintenance use the normal routing protocol.
        let plain = self.rebalance_tracker.plain();
        #[cfg(feature = "lifecycle")]
        let plain = plain && !self.lifecycle.enabled();
        let mut cached_hash = None;
        if plain {
            tokio::task::coop::consume_budget().await;
            if let Ok(slots) = self.shards.try_read()
                && self.previous_shard_count.load(Ordering::Relaxed) == 0
            {
                let hash = self.hasher.hash_one(key);
                let Some(shard) = &slots[(hash % slots.len() as u64) as usize] else {
                    return observe(None);
                };
                if let Ok(data) = shard.try_read() {
                    let value = helpers::lookup(&data, key, hash);
                    return observe(value);
                }
                // Reuse only the hash. The slot and generation can change while queued.
                cached_hash = Some(hash);
            }
        }

        self.read_routed(key, cached_hash, observe).await
    }

    // Keep profiled guards out of the uncontended lookup's stack frame.
    #[inline(never)]
    async fn read_routed<Q, R>(
        &self,
        key: &Q,
        cached_hash: Option<u64>,
        observe: impl FnOnce(Option<&V>) -> R,
    ) -> R
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        // Pick the guard representation once per lookup. The common path
        // keeps only native guards live, including across Tokio suspensions.
        macro_rules! native_read {
            ($_map:expr, $_target:expr, Read, $future:expr) => {
                $future.await
            };
        }
        macro_rules! lookup {
            ($guard:ident) => {{
                let _routing = $guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
                let hash = cached_hash.unwrap_or_else(|| self.hasher.hash_one(key));
                let index = self.shard_index(hash);
                let slots;
                let local;
                let shard = if let Some(shard) =
                    _routing.as_ref().and_then(|dir| dir[index].as_ref())
                {
                    Some(shard)
                } else {
                    slots = $guard!(self, LockTarget::Directory, Read, routed_read(&self.shards));
                    local = slots[index].clone();
                    if local.is_some() {
                        drop(slots);
                    }
                    local.as_ref()
                };
                // Keep either the active guard or the empty slot pinned
                // through fallback. A concurrent promotion cannot hide a key.
                let active;
                if let Some(shard) = shard {
                    active = $guard!(self, LockTarget::Shard(index), Read, routed_read(shard));
                    if let Some(value) = helpers::lookup(&active, key, hash) {
                        return observe(Some(value));
                    }
                }
                if let Some((_slot, previous)) = self.previous_shard(hash).await {
                    let guard = $guard!(
                        self,
                        LockTarget::PreviousShard(_slot),
                        Read,
                        routed_read(&previous)
                    );
                    return observe(helpers::lookup(&guard, key, hash));
                }
                observe(None)
            }};
        }
        #[cfg(feature = "advanced")]
        if self.rebalance_tracker.profiling() {
            return lookup!(async_guard);
        }
        lookup!(native_read)
    }

    async fn capture_view_data(
        &self,
        shards: &mut crate::snapshot::ViewShards<K, V, S>,
    ) -> (u64, [usize; 2], usize) {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        // Keep empty slots stable too: a cold-shard insertion must wait until
        // this snapshot has captured both its data and mutation version.
        let active = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        );
        let initialized = active.iter().flatten().count()
            + previous
                .as_ref()
                .map_or(0, |slots| slots.iter().flatten().count());
        let mut guards = Vec::with_capacity(initialized);
        for (index, shard) in initialized_slots(&active) {
            let guard = async_guard!(self, LockTarget::Shard(index), Read, shard.read());
            guards.push((index, guard));
        }
        if let Some(previous) = previous.as_ref() {
            for (index, shard) in initialized_slots(previous) {
                let guard =
                    async_guard!(self, LockTarget::PreviousShard(index), Read, shard.read());
                guards.push((active.len() + index, guard));
            }
        }
        let epoch = self.write_epoch.load(Ordering::Acquire);
        let counts = [active.len(), previous.as_ref().map_or(0, Vec::len)];
        // All initialized shards are pinned. Empty tables contribute no data
        // and a retained Cow table would force a detach on its next insert.
        let len = self.total_len.load(Ordering::Relaxed);
        shards.reserve(guards.len().min(len));
        for (slot, guard) in &guards {
            if !guard.is_empty() {
                shards.insert(*slot, guard.snapshot());
            }
        }
        (epoch, counts, len)
    }

    /// Capture an immutable view with a coherent mutation version and shard count.
    ///
    /// Cow mode shares shard storage without cloning keys or values. Other modes
    /// clone each initialized shard. Iteration borrows data without map locks;
    /// retaining a Cow view makes subsequent writes copy its touched shards.
    pub async fn snapshot_view(&self) -> SnapshotView<K, V, S> {
        let mut shards = crate::snapshot::ViewShards::default();
        let builder = self.snapshot_build_lock.lock().await;
        let (epoch, counts, len) = self.capture_view_data(&mut shards).await;
        drop(builder);
        SnapshotView::new(shards, self.hasher.clone(), epoch, counts, len)
    }

    /// Freeze all existing shards while allowing concurrent reads. The caller
    /// holds the builder gate and owns output before acquiring that gate, so
    /// unwinding drops successfully collected output entries after the map locks.
    /// Temporaries inside user Clone implementations still obey those implementations.
    async fn collect_into<T>(
        &self,
        output: &mut Vec<T>,
        mut project: impl FnMut(&K, &V) -> T,
    ) -> u64 {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        // Keep empty slots stable too: a cold-shard insertion must wait until
        // this snapshot has captured both its data and mutation version.
        let active = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        );
        let initialized = active.iter().flatten().count()
            + previous
                .as_ref()
                .map_or(0, |slots| slots.iter().flatten().count());
        let mut guards = Vec::with_capacity(initialized);
        // Transactions and promotion acquire active shards before previous
        // shards. Matching that order prevents cycles with their write locks.
        for (_index, shard) in initialized_slots(&active) {
            guards.push(async_guard!(
                self,
                LockTarget::Shard(_index),
                Read,
                shard.read()
            ));
        }
        if let Some(previous) = previous.as_ref() {
            for (_index, shard) in initialized_slots(previous) {
                guards.push(async_guard!(
                    self,
                    LockTarget::PreviousShard(_index),
                    Read,
                    shard.read()
                ));
            }
        }
        let epoch = self.write_epoch.load(Ordering::Acquire);
        output.reserve_exact(guards.iter().map(|guard| guard.len()).sum());
        // Promotion removes the old entry while holding both shard locks;
        // freezing both generations makes each logical key appear exactly once.
        for guard in &guards {
            for (key, value) in guard.iter() {
                output.push(project(key, value));
            }
        }
        epoch
    }

    async fn collect_with<T>(&self, mut project: impl FnMut(&K, &V) -> T) -> Vec<T> {
        if self.snapshot_mode == SnapshotMode::Cow {
            let view = self.snapshot_view().await;
            let mut output = Vec::with_capacity(view.len());
            output.extend(view.iter().map(|(key, value)| project(key, value)));
            return output;
        }
        let mut output = Vec::new();
        let _builder = self.snapshot_build_lock.lock().await;
        self.collect_into(&mut output, project).await;
        output
    }

    /// Validate immutable cached data without consulting or locking routing.
    /// A concurrent write may linearize after this epoch check; a completed write
    /// publishes its new epoch before releasing its shard lock. Misses acquire
    /// all shard read locks and capture data together with its mutation version.
    async fn capture_snapshot(&self) -> CapturedSnapshot<K, V> {
        if self.cache_enabled() {
            // Cache hits do not otherwise touch Tokio resources. Preserve
            // cooperative scheduling without holding a lock across this await.
            tokio::task::coop::consume_budget().await;
            let cached = std_read_guard(&self.snapshot_cache, "async_snapshot_cache");
            let epoch = self.write_epoch.load(Ordering::Acquire);
            if let Some((cached_epoch, entries)) = cached.as_ref()
                && *cached_epoch == epoch
            {
                return (epoch, entries.clone());
            }
        }
        // Declare owned data before the gate so Clone panics release the gate
        // before destroying any successfully collected entries.
        let mut output = Vec::new();
        let mut source_shards = crate::snapshot::ViewShards::default();
        let _builder = self.snapshot_build_lock.lock().await;
        // Recheck after locking: another snapshot may already have rebuilt
        // the cache, or a writer may have advanced the epoch while we waited.
        let epoch = self.write_epoch.load(Ordering::Acquire);
        if self.cache_enabled() {
            let cached = std_read_guard(&self.snapshot_cache, "async_snapshot_cache");
            if let Some((cached_epoch, entries)) = cached.as_ref()
                && *cached_epoch == epoch
            {
                return (epoch, entries.clone());
            }
        }
        let epoch = if self.snapshot_mode == SnapshotMode::Cow {
            let (epoch, _, len) = self.capture_view_data(&mut source_shards).await;
            output.reserve_exact(len);
            // Source Arcs preserve the cut while user Clone runs without map locks.
            output.extend(
                source_shards
                    .values()
                    .flat_map(|shard| shard.iter())
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            epoch
        } else {
            self.collect_into(&mut output, |key, value| (key.clone(), value.clone()))
                .await
        };
        let entries = Arc::new(output);
        let retired = if self.cache_enabled() {
            std_write_guard(&self.snapshot_cache, "async_snapshot_cache")
                .replace((epoch, entries.clone()))
        } else {
            None
        };
        // Retired entries may run user destructors, so release the builder gate
        // as well as the already released routing and shard guards first.
        drop(_builder);
        drop(retired);
        (epoch, entries)
    }

    /// Routes a previously computed key hash under the pinned shard count.
    #[inline]
    #[tracing::instrument(skip(self, hash), level = "trace")]
    fn shard_index(&self, hash: u64) -> usize {
        (hash % self.shard_count() as u64) as usize
    }

    /// Returns the shard at `index`, lazily initializing it if the slot is `None`.
    ///
    /// This is the core lazy-materialization primitive: cold shards cost only
    /// a `None` slot until the first key routes to them.
    #[inline]
    #[tracing::instrument(skip(self), level = "trace")]
    async fn get_or_init_shard(&self, index: usize) -> AsyncShard<K, V, S> {
        if let Some(shard) =
            async_guard!(self, LockTarget::Directory, Read, routed_read(&self.shards))[index]
                .clone()
        {
            return shard;
        }
        let mut slots = async_guard!(self, LockTarget::Directory, Write, self.shards.write());
        slots[index]
            .get_or_insert_with(|| {
                Arc::new(TokioRwLock::new(ShardData::empty(
                    self.hasher.clone(),
                    self.snapshot_mode,
                    self.capacity_hint
                        .load(Ordering::Relaxed)
                        .div_ceil(self.shard_count()),
                )))
            })
            .clone()
    }

    /// Returns an entry handle for in-place style operations on a key.
    ///
    /// The returned variant reflects the state observed at call time. Methods
    /// such as [`AsyncEntry::or_insert_with`](crate::AsyncEntry::or_insert_with)
    /// perform their own shard write operation and preserve length/snapshot
    /// metadata.
    #[tracing::instrument(skip(self, key), level = "trace")]
    pub async fn entry(&self, key: K) -> crate::AsyncEntry<'_, K, V, S> {
        if self.contains(&key).await {
            crate::AsyncEntry::occupied(self, key)
        } else {
            crate::AsyncEntry::vacant(self, key)
        }
    }

    /// Insert key/value asynchronously.
    ///
    /// # Arguments
    /// - `key`: key to insert.
    /// - `value`: value to associate with the key.
    ///
    /// # Returns
    /// - `Option<V>`: previous value if the key was already present.
    ///
    #[inline(always)]
    pub async fn insert(&self, key: K, value: V) -> Option<V> {
        trace_point!("insert", self.insert_key(key, value))
    }

    #[inline(always)]
    async fn insert_key(&self, key: K, value: V) -> Option<V> {
        // The immediate protocol already pins routing and commits the
        // entire mutation. On contention join the ordinary lock queues.
        let unprofiled = self.rebalance_tracker.plain();
        #[cfg(feature = "lifecycle")]
        let unprofiled = unprofiled && !self.lifecycle.enabled();
        let (key, value) = if unprofiled {
            tokio::task::coop::consume_budget().await;
            match self.try_insert(key, value) {
                Ok(previous) => return previous,
                Err(pair) => pair,
            }
        } else {
            (key, value)
        };
        self.insert_slow(key, value).await
    }

    #[inline(never)]
    async fn insert_slow(&self, key: K, value: V) -> Option<V> {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let mut previous = None;
        {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            self.insert_inner(&mut Some((key, value)), &mut previous)
                .await;
        }
        #[cfg(feature = "lifecycle")]
        {
            self.enforce_eviction_limits().await;
            operation.finish();
        }
        previous
    }

    /// Wait up to the given duration for Tokio locks, returning the original
    /// pair on timeout. Requires a Tokio time driver. Synchronous user code
    /// and policy bookkeeping cannot be preempted. Capacity maintenance is
    /// deferred as for try_insert. Dropping the future drops its inputs.
    pub async fn insert_timeout(
        &self,
        key: K,
        value: V,
        timeout: std::time::Duration,
    ) -> Result<Option<V>, (K, V)> {
        let mut input = Some((key, value));
        let mut previous = None;
        let result = tokio::time::timeout(timeout, async {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            self.insert_inner(&mut input, &mut previous).await;
        })
        .await;
        match result {
            Ok(()) => Ok(previous),
            Err(_) => Err(input.unwrap()),
        }
    }

    /// Read by borrowed key with a Tokio lock wait budget. Requires a time
    /// driver. Synchronous policy hooks and user code are not preemptible.
    pub async fn get_timeout<Q>(
        &self,
        key: &Q,
        timeout: std::time::Duration,
    ) -> Result<Option<V>, WouldBlock>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        tokio::time::timeout(timeout, self.get_borrowed(key))
            .await
            .map_err(|_| WouldBlock)
    }

    /// Remove by borrowed key with a Tokio lock wait budget. A timeout
    /// never removes the key. Same timer and maintenance rules as insert_timeout.
    pub async fn remove_timeout<Q>(
        &self,
        key: &Q,
        timeout: std::time::Duration,
    ) -> Result<Option<V>, WouldBlock>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut removed = None;
        tokio::time::timeout(timeout, async {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            self.with_existing_shard(key, |guard, hash| {
                self.detach_pair(guard, key, hash, &mut removed)
            })
            .await;
        })
        .await
        .map_err(|_| WouldBlock)?;
        #[cfg(feature = "lifecycle")]
        drop(self.lifecycle.drain_retired());
        Ok(removed.map(|(_, value)| value))
    }

    async fn insert_inner(&self, input: &mut Option<(K, V)>, previous: &mut Option<V>) {
        let key = &input.as_ref().unwrap().0;
        let hash = self.hasher.hash_one(key);
        let shard = self.get_or_init_shard(self.shard_index(hash)).await;
        let mut guard = self.lock_key(&shard, key, hash).await;
        // No suspension after taking ownership, including on timed calls.
        let (key, value) = input.take().unwrap();
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let prepared = self.lifecycle.prepare_insert(&key, &value);
        *previous = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch)
            .insert_routed(key, value, hash);
        #[cfg(feature = "lifecycle")]
        {
            self.lifecycle.record_insert(prepared, previous.is_some());
            ticket.finish();
        }
    }

    /// Get a cloned value for an owned-key reference.
    #[inline(always)]
    pub async fn get(&self, key: &K) -> Option<V> {
        trace_point!("get", self.read_key(key, |value| value.cloned()))
    }

    /// Get a cloned value using a borrowed key, without initializing empty shards.
    ///
    /// # Arguments
    /// - `key`: key to look up.
    ///
    /// # Returns
    /// - `Option<V>`: cloned value if the key exists.
    ///
    #[inline]
    pub async fn get_borrowed<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        trace_point!("get_borrowed", self.read_key(key, |value| value.cloned()))
    }

    /// Project a value under its read lock without cloning the full value.
    ///
    /// The callback must not reenter this map or wait for another operation on
    /// it: the shard and routing locks remain held while the callback runs.
    #[inline]
    pub async fn read_with<Q, R>(&self, key: &Q, f: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        trace_point!("read_with", self.read_key(key, |value| value.map(f)))
    }

    /// Check whether an owned-key reference exists.
    #[inline]
    pub async fn contains(&self, key: &K) -> bool {
        trace_point!("contains", self.read_key(key, |value| value.is_some()))
    }

    /// Check whether a borrowed key exists without cloning its value.
    ///
    /// # Arguments
    /// - `key`: key to check.
    ///
    /// # Returns
    /// - `bool`: true if the key exists in the map, false otherwise.
    ///
    #[inline]
    pub async fn contains_borrowed<Q>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        trace_point!(
            "contains_borrowed",
            self.read_key(key, |value| value.is_some())
        )
    }

    /// Remove an entry using an owned-key reference.
    #[tracing::instrument(skip(self, key), level = "trace")]
    pub async fn remove(&self, key: &K) -> Option<V> {
        self.remove_borrowed(key).await
    }

    /// Remove key.
    ///
    /// # Arguments
    /// - `key`: key to remove.
    ///
    /// # Returns
    /// - `Option<V>`: previous value if the key existed.
    ///
    #[tracing::instrument(skip(self, key), level = "trace")]
    pub async fn remove_borrowed<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.remove_pair(key).await.map(|(_, value)| value)
    }

    async fn change_existing<Q, R>(
        &self,
        key: &Q,
        edit: impl FnOnce(&mut ShardData<K, V, S>, u64, &mut Option<R>),
    ) -> Option<R>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let mut result = None;
        {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            self.with_existing_shard(key, |guard, hash| edit(guard, hash, &mut result))
                .await;
        }
        #[cfg(feature = "lifecycle")]
        {
            self.enforce_eviction_limits().await;
            operation.finish();
        }
        result
    }

    pub(crate) async fn remove_pair<Q>(&self, key: &Q) -> Option<(K, V)>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.change_existing(key, |guard, hash, removed| {
            self.detach_pair(guard, key, hash, removed)
        })
        .await
    }

    async fn with_existing_shard<Q>(&self, key: &Q, edit: impl FnOnce(&mut ShardData<K, V, S>, u64))
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let hash = self.hasher.hash_one(key);
        let slots = async_guard!(self, LockTarget::Directory, Read, routed_read(&self.shards));
        let shard = slots[self.shard_index(hash)].clone();
        // Pin the active entry (or its empty slot) until fallback commits.
        // Avoid promotion and detaching an unrelated retained Cow table.
        let mut active = if let Some(shard) = &shard {
            drop(slots);
            Some(async_guard!(
                self,
                LockTarget::Shard(self.shard_index(hash)),
                Write,
                routed_write(shard)
            ))
        } else {
            None
        };
        let previous;
        let mut fallback;
        let guard = match active.as_deref_mut() {
            Some(data)
                if self.previous_shard_count.load(Ordering::Relaxed) == 0
                    || data.contains_key(key) =>
            {
                data
            }
            _ => {
                let Some((_slot, shard)) = self.previous_shard(hash).await else {
                    return;
                };
                previous = shard;
                fallback = async_guard!(
                    self,
                    LockTarget::PreviousShard(_slot),
                    Write,
                    routed_write(&previous)
                );
                &mut *fallback
            }
        };
        if guard.is_retained() && !guard.contains_key(key) {
            return;
        }
        edit(guard, hash);
    }

    fn detach_pair<Q>(
        &self,
        guard: &mut ShardData<K, V, S>,
        key: &Q,
        hash: u64,
        removed: &mut Option<(K, V)>,
    ) where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        // The caller owns the detached pair before any policy hook can panic.
        *removed =
            ShardMutation::new(guard, &self.total_len, &self.write_epoch).remove_hashed(key, hash);
        #[cfg(feature = "lifecycle")]
        {
            if removed.is_some() {
                self.lifecycle.record_remove(key);
            }
            ticket.finish();
        }
    }

    /// Length (atomic).
    ///
    /// # Returns
    /// - `usize`: total number of key/value pairs in the map.
    ///
    #[inline]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn len(&self) -> usize {
        self.total_len.load(Ordering::Relaxed)
    }

    /// Check if map is empty.
    ///
    /// # Returns
    /// - `bool`: true if the map is empty, false otherwise.
    ///
    #[inline]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Clear (retains allocated shards).
    ///
    /// # Notes
    /// - Resets length counter to zero.
    ///
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn clear(&self) {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let removed = self.take_all().await;
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        drop(removed);
        #[cfg(feature = "lifecycle")]
        operation.finish();
    }

    async fn take_all(&self) -> Vec<(K, V)> {
        let mut items = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let mut previous = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Write,
            self.previous_shards.write()
        );
        let mut guards = Vec::new();
        for shard in slots
            .iter()
            .flatten()
            .chain(previous.iter().flatten().flatten())
        {
            guards.push(shard.clone().write_owned().await);
        }
        items.reserve(self.total_len.load(Ordering::Relaxed));
        // Finish every await and every fallible detach before the first removal.
        if self.snapshot_mode == SnapshotMode::Cow {
            for guard in &mut guards {
                let _: &mut HashMap<_, _, _> = guard;
            }
        }
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        for guard in &mut guards {
            items.extend(guard.drain());
        }
        *previous = None;
        self.previous_shard_count.store(0, Ordering::Relaxed);
        self.rebalance_tracker.finish();
        self.total_len.store(0, Ordering::Relaxed);
        if !items.is_empty() {
            self.on_structural_write();
        }
        #[cfg(feature = "lifecycle")]
        {
            for (key, _) in &items {
                self.lifecycle.record_remove(key);
            }
            ticket.finish();
        }
        items
    }

    /// Materialize a consistent snapshot across active and previous shards.
    ///
    /// Snapshot construction holds all shard read locks. `Cached` and `Cow` reuse
    /// an immutable versioned snapshot until the next write; cache hits use only
    /// the snapshot cache lock. Returning an owned Vec clones cached entries after
    /// routing is released. Use `shared_snapshot()` to share them without cloning.
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn iter(&self) -> Vec<(K, V)> {
        if self.cache_enabled() {
            Arc::unwrap_or_clone(self.capture_snapshot().await.1)
        } else {
            self.collect_with(|key, value| (key.clone(), value.clone()))
                .await
        }
    }

    /// Share an immutable, consistent snapshot without cloning cached entries.
    ///
    /// `Cached` and `Cow` reuse the same allocation until a write changes the
    /// mutation version. `Clone` builds a fresh snapshot for each call.
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn shared_snapshot(&self) -> Arc<Vec<(K, V)>> {
        self.capture_snapshot().await.1
    }

    /// Discard an obsolete materialized snapshot without building a replacement.
    /// Returns true if the map released its cached reference. Live views and
    /// caller-owned snapshots remain valid. The last owner runs destructors
    /// synchronously, after releasing the cache lock.
    pub fn release_stale_snapshot(&self) -> bool {
        let retired = std_write_guard(&self.snapshot_cache, "release_stale_snapshot")
            .take_if(|(cached, _)| *cached != self.write_epoch.load(Ordering::Acquire));
        retired.is_some()
    }

    /* ==================== v0.8.0 Async Methods ==================== */

    /// Batch insert multiple key-value pairs asynchronously.
    ///
    /// # Arguments
    /// - `entries`: iterator of (K, V) pairs
    ///
    /// # Returns
    /// - `usize`: number of new entries inserted
    ///
    #[tracing::instrument(skip(self, entries), level = "trace")]
    pub async fn batch_insert<I>(&self, entries: I) -> usize
    where
        I: IntoIterator<Item = (K, V)>,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let mut previous = None;
        let mut entries: Vec<_> = entries.into_iter().collect();
        let inserted = {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            let mut count = 0;
            if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
                for (key, value) in entries {
                    self.insert_inner(&mut Some((key, value)), &mut previous)
                        .await;
                    let old = previous.take();
                    count += usize::from(old.is_none());
                    #[cfg(feature = "lifecycle")]
                    defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                }
            } else {
                for (index, mut group) in
                    helpers::group_by_shard(&mut entries, self.shard_count(), |(key, _)| {
                        self.hasher.hash_one(key)
                    })
                {
                    let pairs = group.drain(&mut entries);
                    let shard = self.get_or_init_shard(index).await;
                    let mut guard =
                        async_guard!(self, LockTarget::Shard(index), Write, shard.write());
                    let mut mutation =
                        ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                    for (key, value) in pairs {
                        #[cfg(feature = "lifecycle")]
                        let ticket = self.lifecycle.mutation();
                        #[cfg(feature = "lifecycle")]
                        let prepared = self.lifecycle.prepare_insert(&key, &value);
                        let old = mutation.insert(key, value);
                        let replaced = old.is_some();
                        #[cfg(feature = "lifecycle")]
                        defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                        count += usize::from(!replaced);
                        #[cfg(feature = "lifecycle")]
                        {
                            self.lifecycle.record_insert(prepared, replaced);
                            ticket.finish();
                        }
                        #[cfg(not(feature = "lifecycle"))]
                        drop(old);
                    }
                }
            }
            count
        };
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        inserted
    }

    /// Batch remove multiple keys asynchronously.
    ///
    /// # Arguments
    /// - `keys`: iterator of keys to remove
    ///
    /// # Returns
    /// - `usize`: number of entries actually removed
    ///
    #[tracing::instrument(skip(self, keys), level = "trace")]
    pub async fn batch_remove<I>(&self, keys: I) -> usize
    where
        I: IntoIterator<Item = K>,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let mut pair = None;
        let mut keys: Vec<_> = keys.into_iter().collect();
        let removed = {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            let mut count = 0;
            if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
                for key in keys {
                    self.with_existing_shard(&key, |guard, hash| {
                        self.detach_pair(guard, &key, hash, &mut pair)
                    })
                    .await;
                    if let Some((_, value)) = pair.take() {
                        count += 1;
                        #[cfg(feature = "lifecycle")]
                        defer_retired_value(&mut retired, Some(value), self.lifecycle.enabled());
                        #[cfg(not(feature = "lifecycle"))]
                        drop(value);
                    }
                }
            } else {
                for (index, mut group) in
                    helpers::group_by_shard(&mut keys, self.shard_count(), |key| {
                        self.hasher.hash_one(key)
                    })
                {
                    let keys = group.drain(&mut keys);
                    let shard = async_guard!(self, LockTarget::Directory, Read, self.shards.read())
                        [index]
                        .clone();
                    let Some(shard) = shard else {
                        continue;
                    };
                    let mut guard =
                        async_guard!(self, LockTarget::Shard(index), Write, shard.write());
                    if guard.is_retained()
                        && !keys.as_slice().iter().any(|key| guard.contains_key(key))
                    {
                        continue;
                    }
                    let mut mutation =
                        ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                    for key in keys {
                        #[cfg(feature = "lifecycle")]
                        let ticket = self.lifecycle.mutation();
                        let old = mutation.remove(&key);
                        let removed = old.is_some();
                        #[cfg(feature = "lifecycle")]
                        defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                        if removed {
                            count += 1;
                            #[cfg(feature = "lifecycle")]
                            self.lifecycle.record_remove(&key);
                        }
                        #[cfg(feature = "lifecycle")]
                        ticket.finish();
                    }
                }
            }
            count
        };
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        removed
    }

    /// Batch get multiple keys asynchronously.
    ///
    /// # Arguments
    /// - `keys`: slice of keys to fetch
    ///
    /// # Returns
    /// - `Vec<Option<V>>`: results in same order as keys
    ///
    #[tracing::instrument(skip(self, keys), level = "trace")]
    pub async fn batch_get(&self, keys: &[K]) -> Vec<Option<V>> {
        self.batch_read_with(keys, Clone::clone).await
    }

    /// Project values by reference, returning one result per input position.
    /// Stable layouts group by shard. Callbacks must not reenter this map.
    /// Results preserve duplicates and misses. Use a snapshot for a coherent cut.
    pub async fn batch_read_with<R>(&self, keys: &[K], read: impl Fn(&V) -> R) -> Vec<Option<R>> {
        self.batch_read_impl::<K, K, R>(keys, read).await
    }

    /// Like batch_read_with, accepting borrowed queries such as a slice of
    /// string slices for a map keyed by String. The callback runs under lock.
    pub async fn batch_read_borrowed<Q, R>(
        &self,
        keys: &[&Q],
        read: impl Fn(&V) -> R,
    ) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.batch_read_impl::<&Q, Q, R>(keys, read).await
    }

    async fn batch_read_impl<T, Q, R>(&self, keys: &[T], read: impl Fn(&V) -> R) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
        T: std::borrow::Borrow<Q> + Hash,
    {
        match keys {
            [] => {
                tokio::task::coop::consume_budget().await;
                return Vec::new();
            }
            [key] => return vec![self.read_with(key.borrow(), &read).await],
            _ => {}
        }
        let mut results = std::iter::repeat_with(|| None)
            .take(keys.len())
            .collect::<Vec<_>>();
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            // Pin empty slots as well as initialized shards. Keep the active
            // read guard until fallback finishes so promotion cannot hide a key.
            for (chunk, output) in keys
                .chunks(helpers::MIGRATION_READ_CHUNK)
                .zip(results.chunks_mut(helpers::MIGRATION_READ_CHUNK))
            {
                let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
                let previous = async_guard!(
                    self,
                    LockTarget::PreviousDirectory,
                    Read,
                    self.previous_shards.read()
                );
                let previous = previous
                    .as_ref()
                    .expect("routing pins the previous directory");
                for (key, out) in chunk.iter().zip(output) {
                    let key: &Q = key.borrow();
                    let hash = self.hasher.hash_one(key);
                    let active;
                    if let Some(shard) = &slots[(hash % slots.len() as u64) as usize] {
                        active = async_guard!(
                            self,
                            LockTarget::Shard((hash % slots.len() as u64) as usize),
                            Read,
                            shard.read()
                        );
                        if let Some(value) = helpers::lookup(&active, key, hash) {
                            #[cfg(feature = "lifecycle")]
                            self.lifecycle.record_read(key, true);
                            *out = Some(read(value));
                            continue;
                        }
                    }
                    let fallback;
                    let value =
                        if let Some(shard) = &previous[(hash % previous.len() as u64) as usize] {
                            fallback = async_guard!(
                                self,
                                LockTarget::PreviousShard((hash % previous.len() as u64) as usize),
                                Read,
                                shard.read()
                            );
                            helpers::lookup(&fallback, key, hash)
                        } else {
                            None
                        };
                    #[cfg(feature = "lifecycle")]
                    self.lifecycle.record_read(key, value.is_some());
                    *out = value.map(&read);
                }
            }
            return results;
        }
        // With a single stable shard no routing hashes or position lists
        // are needed. Keep the result buffer outside the shard guard on unwind.
        let count = self.shard_count();
        if count == 1 {
            let shard =
                async_guard!(self, LockTarget::Directory, Read, self.shards.read())[0].clone();
            let guard = match &shard {
                Some(shard) => Some(async_guard!(self, LockTarget::Shard(0), Read, shard.read())),
                None => None,
            };
            for (key, out) in keys.iter().zip(&mut results) {
                let key: &Q = key.borrow();
                let value = guard.as_ref().and_then(|data| data.get(key));
                #[cfg(feature = "lifecycle")]
                self.lifecycle.record_read(key, value.is_some());
                *out = value.map(&read);
            }
            return results;
        }
        for_batch_shards!(
            self,
            keys,
            async_guard!(self, LockTarget::Directory, Read, self.shards.read()),
            |index, slot, positions| {
                let Some(shard) = slot else {
                    #[cfg(feature = "lifecycle")]
                    for (position, _) in positions {
                        self.lifecycle.record_read(keys[position].borrow(), false);
                    }
                    continue;
                };
                let guard = async_guard!(self, LockTarget::Shard(index), Read, shard.read());
                for (position, hash) in positions {
                    let key: &Q = keys[position].borrow();
                    let value = match hash {
                        Some(h) => helpers::lookup(&guard, key, h),
                        None => guard.get(key),
                    };
                    #[cfg(feature = "lifecycle")]
                    self.lifecycle.record_read(key, value.is_some());
                    results[position] = value.map(&read);
                }
            }
        );
        results
    }

    /// Update present values under shard write locks without cloning the inputs.
    /// Duplicate keys run in input order. Different shards can be visited out
    /// of order. Committed edits survive cancellation or panic. Callbacks must
    /// not reenter this map. Capacity enforcement runs once after the batch.
    pub async fn batch_update_with<R>(
        &self,
        keys: &[K],
        update: impl Fn(&mut V) -> R,
    ) -> Vec<Option<R>> {
        self.batch_update_impl::<K, K, R>(keys, update).await
    }

    /// Like batch_update_with, accepting borrowed queries such as a slice of
    /// string slices for a map keyed by String. The callback runs under lock.
    pub async fn batch_update_borrowed<Q, R>(
        &self,
        keys: &[&Q],
        update: impl Fn(&mut V) -> R,
    ) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.batch_update_impl::<&Q, Q, R>(keys, update).await
    }

    async fn batch_update_impl<T, Q, R>(
        &self,
        keys: &[T],
        update: impl Fn(&mut V) -> R,
    ) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
        T: std::borrow::Borrow<Q> + Hash,
    {
        let mut results = std::iter::repeat_with(|| None)
            .take(keys.len())
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return results;
        }
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        {
            let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
            let mut edit = |mutation: &mut ShardMutation<'_, K, V, S>, hash: u64, i: usize| {
                let key: &Q = keys[i].borrow();
                mutation.update(
                    key,
                    hash,
                    &update,
                    &mut results[i],
                    #[cfg(feature = "lifecycle")]
                    &self.lifecycle,
                );
            };
            if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
                for (i, key) in keys.iter().enumerate() {
                    self.with_existing_shard(key.borrow(), |data, hash| {
                        edit(
                            &mut ShardMutation::new(data, &self.total_len, &self.write_epoch),
                            hash,
                            i,
                        )
                    })
                    .await;
                }
            } else {
                for_batch_shards!(
                    self,
                    keys,
                    async_guard!(self, LockTarget::Directory, Read, self.shards.read()),
                    |index, slot, positions| {
                        let Some(shard) = slot else {
                            continue;
                        };
                        let mut data =
                            async_guard!(self, LockTarget::Shard(index), Write, shard.write());
                        if data.is_retained()
                            && !positions.clone().any(|(i, hash)| {
                                let key: &Q = keys[i].borrow();
                                match hash {
                                    Some(h) => helpers::lookup(&data, key, h).is_some(),
                                    None => data.contains_key(key),
                                }
                            })
                        {
                            continue;
                        }
                        let mut mutation =
                            ShardMutation::new(&mut data, &self.total_len, &self.write_epoch);
                        for (i, hash) in positions {
                            edit(
                                &mut mutation,
                                hash.unwrap_or_else(|| self.hasher.hash_one(&keys[i])),
                                i,
                            );
                        }
                    }
                );
            }
        }
        #[cfg(feature = "lifecycle")]
        {
            for (key, result) in keys.iter().zip(&results) {
                if result.is_none() {
                    self.lifecycle.record_read(key.borrow(), false);
                }
            }
            self.enforce_eviction_limits().await;
            operation.finish();
        }
        results
    }

    /// Update an existing value in place once and return the callback's result.
    ///
    /// A miss returns `None` without creating a shard. The callback runs under
    /// the write lock and must not reenter the map. A retained Cow view forces
    /// a copy of the touched shard. Otherwise the update needs no value clone.
    /// Every callback invocation invalidates cached snapshots, even on panic.
    /// A panic preserves changes already made; it does not roll them back.
    /// With lifecycle tracking a completed hit counts as a read and replacement.
    /// Cancellation before the callback leaves the value untouched. Once the
    /// callback starts, no await precedes publication; maintenance may follow.
    #[tracing::instrument(skip(self, key, update), level = "trace")]
    pub async fn update_with<Q, R>(&self, key: &Q, update: impl FnOnce(&mut V) -> R) -> Option<R>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let result = self
            .change_existing(key, |guard, hash, result| {
                ShardMutation::new(guard, &self.total_len, &self.write_epoch).update(
                    key,
                    hash,
                    update,
                    result,
                    #[cfg(feature = "lifecycle")]
                    &self.lifecycle,
                );
            })
            .await;
        #[cfg(feature = "lifecycle")]
        if result.is_none() {
            self.lifecycle.record_read(key, false);
        }
        result
    }

    /// Remove and return the stored pair if the predicate accepts it.
    ///
    /// The predicate runs once on a hit under the write lock and must not
    /// reenter the map. Rejection itself does not detach a Cow shard or change
    /// its version. As with `remove`, only successful removals affect metrics.
    /// No await separates the predicate from removal. Cancelling subsequent
    /// capacity maintenance does not undo a committed removal.
    #[tracing::instrument(skip(self, key, predicate), level = "trace")]
    pub async fn remove_if<Q>(
        &self,
        key: &Q,
        predicate: impl FnOnce(&K, &V) -> bool,
    ) -> Option<(K, V)>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.change_existing(key, |guard, hash, removed| {
            if guard
                .get_key_value(key)
                .is_some_and(|(k, v)| predicate(k, v))
            {
                self.detach_pair(guard, key, hash, removed);
            }
        })
        .await
    }

    /// Update value only if key is present; remove if closure returns None (async).
    ///
    /// The callback must not reenter this map or wait for another operation on it.
    ///
    /// # Arguments
    /// - `key`: key to check
    /// - `f`: function that receives current value and returns new value (or None to remove)
    ///
    /// # Returns
    /// - `Option<V>`: the new value if present, None if removed or key absent
    ///
    #[tracing::instrument(skip(self, key, f), level = "trace")]
    pub async fn compute_if_present<F>(&self, key: &K, f: F) -> Option<V>
    where
        F: FnOnce(V) -> Option<V>,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let result = self.compute_if_present_inner(key, f).await;
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        result
    }

    async fn compute_if_present_inner<F>(&self, key: &K, f: F) -> Option<V>
    where
        F: FnOnce(V) -> Option<V>,
    {
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let result;
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let hash = self.hasher.hash_one(key);
        let Some(shard) = self.shard_for_update(key, hash).await else {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, false);
            return None;
        };
        let mut guard = self.lock_key(&shard, key, hash).await;
        let old = guard.get(key);
        #[cfg(feature = "lifecycle")]
        self.lifecycle.record_read(key, old.is_some());
        result = f(old.cloned()?);
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        if let Some(value) = result.as_ref() {
            let stored_key = key.clone();
            let stored_value = value.clone();
            #[cfg(feature = "lifecycle")]
            let prepared = self.lifecycle.prepare_insert(&stored_key, &stored_value);
            let _replaced = {
                let mut mutation =
                    ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                {
                    let old = mutation.insert(stored_key, stored_value);
                    #[cfg(feature = "lifecycle")]
                    {
                        defer_retired_value(&mut retired, old, self.lifecycle.enabled())
                    }
                    #[cfg(not(feature = "lifecycle"))]
                    {
                        old.is_some()
                    }
                }
            };
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_insert(prepared, _replaced);
        } else {
            {
                let mut mutation =
                    ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                let old = mutation.remove(key);
                #[cfg(feature = "lifecycle")]
                defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                #[cfg(not(feature = "lifecycle"))]
                drop(old);
            }
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_remove(key);
        }
        #[cfg(feature = "lifecycle")]
        ticket.finish();
        result
    }

    /// Insert value only if key is absent; returns final value (async).
    ///
    /// The callback must not reenter this map or wait for another operation on it.
    ///
    /// # Arguments
    /// - `key`: key to check/insert
    /// - `f`: function to generate value if key absent
    ///
    /// # Returns
    /// - `V`: either the existing value or newly inserted value
    ///
    #[tracing::instrument(skip(self, key, f), level = "trace")]
    pub async fn compute_if_absent<F>(&self, key: K, f: F) -> V
    where
        F: FnOnce() -> V,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let value = self.get_or_insert_with_inner(key, f).await;
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        value
    }

    #[inline]
    async fn get_or_insert_with_inner<F>(&self, key: K, f: F) -> V
    where
        F: FnOnce() -> V,
    {
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let value;
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let hash = self.hasher.hash_one(&key);
        let shard = self.get_or_init_shard(self.shard_index(hash)).await;
        let mut guard = self.lock_key(&shard, &key, hash).await;
        if let Some(value) = guard.get(&key) {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(&key, true);
            return value.clone();
        }
        #[cfg(feature = "lifecycle")]
        self.lifecycle.record_read(&key, false);
        value = f();
        let stored_value = value.clone();
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let prepared = self.lifecycle.prepare_insert(&key, &stored_value);
        let _replaced = {
            let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
            {
                let old = mutation.insert(key, stored_value);
                #[cfg(feature = "lifecycle")]
                {
                    defer_retired_value(&mut retired, old, self.lifecycle.enabled())
                }
                #[cfg(not(feature = "lifecycle"))]
                {
                    old.is_some()
                }
            }
        };
        #[cfg(feature = "lifecycle")]
        {
            self.lifecycle.record_insert(prepared, _replaced);
            ticket.finish();
        }
        value
    }

    /// Gets the value for the given key, inserting with `f` if the key does not exist.
    ///
    /// The callback must not reenter this map or wait for another operation on it.
    ///
    /// This shares the same hot-path implementation as [`Self::compute_if_absent`],
    /// preserving online-rebalance fallback semantics, length accounting, and
    /// snapshot publication.
    #[tracing::instrument(skip(self, key, f), level = "trace")]
    pub async fn get_or_insert_with<F>(&self, key: K, f: F) -> V
    where
        F: FnOnce() -> V,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        let value = self.get_or_insert_with_inner(key, f).await;
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        value
    }

    /// Remove entries where predicate returns false (async).
    ///
    /// The callback must not reenter this map or wait for another operation on it.
    ///
    /// Pins routing exclusively so promotion cannot skip the predicate. If
    /// cancelled between shards, completed changes retain correct metadata.
    ///
    /// # Arguments
    /// - `predicate`: function that returns true to keep, false to remove
    ///
    #[tracing::instrument(skip(self, predicate), level = "trace")]
    pub async fn retain<F>(&self, predicate: F)
    where
        F: Fn(&K, &V) -> bool,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Write, self.routing_lock.write());
        let mut shards: Vec<_> =
            async_guard!(self, LockTarget::Directory, Read, self.shards.read())
                .iter()
                .flatten()
                .cloned()
                .collect();
        if let Some(previous) = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        )
        .as_ref()
        {
            shards.extend(previous.iter().flatten().cloned());
        }
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        for shard in shards {
            let mut guard = shard.write().await;
            for removed in guard.extract_if(|key, value| !predicate(key, value)) {
                // Commit each removal before another user callback or destructor
                // can panic; cancellation between shards also preserves metadata.
                self.total_len.fetch_sub(1, Ordering::Relaxed);
                self.on_structural_write();
                #[cfg(feature = "lifecycle")]
                {
                    if self.lifecycle.enabled() {
                        retired.push(removed);
                        self.lifecycle
                            .record_remove(&retired.last().expect("removed pair was retained").0);
                    } else {
                        self.lifecycle.record_remove(&removed.0);
                        drop(removed);
                    }
                }
                #[cfg(not(feature = "lifecycle"))]
                drop(removed);
            }
        }
        #[cfg(feature = "lifecycle")]
        ticket.finish();
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
    }

    /// Execute a transaction (basic implementation, async).
    ///
    /// This method executes a transaction by acquiring locks on all involved shards
    /// in a deterministic order to avoid deadlocks.
    ///
    /// # Arguments
    /// - `txn`: The transaction to execute.
    ///
    /// # Returns
    /// - `TransactionResult<()>`: The result of the transaction.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self, txn), level = "trace")]
    pub async fn execute_transaction(&self, txn: Transaction<K, V>) -> TransactionResult<()> {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let count = self.shard_count();
        let previous_count = self.previous_shard_count.load(Ordering::Relaxed);
        // Routing stays pinned. Reuse these hashes across generations and
        // during commit instead of calling user Hash again under shard locks.
        let hashes: Vec<_> = txn
            .ops
            .iter()
            .map(|op| self.hasher.hash_one(op.key()))
            .collect();
        let active_indices = helpers::transaction_indices(&hashes, count);
        // Resolve directories before acquiring any shard locks. All writes use
        // ascending active indices followed by ascending previous indices.
        let mut active_shards = Vec::with_capacity(active_indices.len());
        for &index in &active_indices {
            active_shards.push(self.get_or_init_shard(index).await);
        }
        let previous_shards: Vec<_> = if previous_count == 0 {
            Vec::new()
        } else {
            let previous_indices = helpers::transaction_indices(&hashes, previous_count);
            let previous = async_guard!(
                self,
                LockTarget::PreviousDirectory,
                Read,
                self.previous_shards.read()
            );
            previous
                .as_ref()
                .map(|slots| {
                    previous_indices
                        .iter()
                        .filter_map(|&index| {
                            slots[index].as_ref().map(|shard| (index, shard.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut active_guards = Vec::with_capacity(active_shards.len());
        for (&index, shard) in active_indices.iter().zip(active_shards) {
            active_guards.push(async_guard!(
                self,
                LockTarget::Shard(index),
                Write,
                shard.write_owned()
            ));
        }
        let mut previous_guards = Vec::with_capacity(previous_shards.len());
        for (index, shard) in previous_shards {
            previous_guards.push((
                index,
                async_guard!(
                    self,
                    LockTarget::PreviousShard(index),
                    Write,
                    shard.write_owned()
                ),
            ));
        }
        for (op, hash) in txn.ops.into_iter().zip(hashes) {
            let index = (hash % count as u64) as usize;
            let position = active_indices
                .binary_search(&index)
                .expect("locked every routed shard");
            let active = &mut active_guards[position];
            if previous_count != 0 {
                let previous_index = (hash % previous_count as u64) as usize;
                if let Ok(i) =
                    previous_guards.binary_search_by_key(&previous_index, |(index, _)| *index)
                {
                    let previous = &mut previous_guards[i].1;
                    promote_entry(active, previous, op.key());
                }
            }
            match op {
                TxnOp::Read(key) => {
                    #[cfg(feature = "lifecycle")]
                    self.lifecycle.record_read(&key, active.contains_key(&key));
                    #[cfg(not(feature = "lifecycle"))]
                    let _ = key;
                }
                TxnOp::Write(key, value) => {
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    #[cfg(feature = "lifecycle")]
                    let prepared = self.lifecycle.prepare_insert(&key, &value);
                    let mut mutation =
                        ShardMutation::new(active, &self.total_len, &self.write_epoch);
                    let old = mutation.insert(key, value);
                    #[cfg(feature = "lifecycle")]
                    {
                        let replaced =
                            defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                        self.lifecycle.record_insert(prepared, replaced);
                        ticket.finish();
                    }
                    #[cfg(not(feature = "lifecycle"))]
                    drop(old);
                }
                TxnOp::Remove(key) => {
                    if active.is_retained() && !active.contains_key(&key) {
                        continue;
                    }
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    let mut mutation =
                        ShardMutation::new(active, &self.total_len, &self.write_epoch);
                    let old = mutation.remove(&key);
                    #[cfg(feature = "lifecycle")]
                    {
                        if defer_retired_value(&mut retired, old, self.lifecycle.enabled()) {
                            self.lifecycle.record_remove(&key);
                        }
                        ticket.finish();
                    }
                    #[cfg(not(feature = "lifecycle"))]
                    drop(old);
                }
            }
        }
        drop(previous_guards);
        drop(active_guards);
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        TransactionResult::Committed(())
    }

    /// Compare and swap: atomically replace value if it matches expected (async).
    ///
    /// # Arguments
    /// - `key`: The key to update.
    /// - `expected`: The expected current value.
    /// - `new`: The new value to swap in.
    ///
    /// # Returns
    /// - `CasResult<V>`: Success with new value, or Failure with current value.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self, key, expected, new), level = "trace")]
    pub async fn compare_and_swap(&self, key: &K, expected: &V, new: V) -> CasResult<V>
    where
        V: PartialEq,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let hash = self.hasher.hash_one(key);
        let result = if let Some(shard) = self.shard_for_update(key, hash).await {
            let mut guard = self.lock_key(&shard, key, hash).await;
            let current = guard.get(key);
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, current.is_some());
            match current {
                Some(current) if current == expected => {
                    let stored_key = key.clone();
                    let stored_value = new.clone();
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    #[cfg(feature = "lifecycle")]
                    let prepared = self.lifecycle.prepare_insert(&stored_key, &stored_value);
                    let _replaced = {
                        let mut mutation =
                            ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                        {
                            let old = mutation.insert(stored_key, stored_value);
                            #[cfg(feature = "lifecycle")]
                            {
                                defer_retired_value(&mut retired, old, self.lifecycle.enabled())
                            }
                            #[cfg(not(feature = "lifecycle"))]
                            {
                                old.is_some()
                            }
                        }
                    };
                    #[cfg(feature = "lifecycle")]
                    {
                        self.lifecycle.record_insert(prepared, _replaced);
                        ticket.finish();
                    }
                    CasResult::Success(new)
                }
                Some(current) => CasResult::Failure(current.clone()),
                None => CasResult::Failure(new),
            }
        } else {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, false);
            CasResult::Failure(new)
        };
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        result
    }

    /// Compare and remove: atomically remove entry if value matches expected (async).
    ///
    /// # Arguments
    /// - `key`: The key to remove.
    /// - `expected`: The expected current value.
    ///
    /// # Returns
    /// - `bool`: true if removed, false if value didn't match or key not found.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self, key, expected), level = "trace")]
    pub async fn compare_and_remove(&self, key: &K, expected: &V) -> bool
    where
        V: PartialEq,
    {
        #[cfg(feature = "lifecycle")]
        let operation = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let hash = self.hasher.hash_one(key);
        let removed = if let Some(shard) = self.shard_for_update(key, hash).await {
            let mut guard = self.lock_key(&shard, key, hash).await;
            let current = guard.get(key);
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, current.is_some());
            if current == Some(expected) {
                #[cfg(feature = "lifecycle")]
                let ticket = self.lifecycle.mutation();
                {
                    let mut mutation =
                        ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                    let old = mutation.remove(key);
                    #[cfg(feature = "lifecycle")]
                    defer_retired_value(&mut retired, old, self.lifecycle.enabled());
                    #[cfg(not(feature = "lifecycle"))]
                    drop(old);
                }
                #[cfg(feature = "lifecycle")]
                {
                    self.lifecycle.record_remove(key);
                    ticket.finish();
                }
                true
            } else {
                false
            }
        } else {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, false);
            false
        };
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits().await;
        #[cfg(feature = "lifecycle")]
        operation.finish();
        removed
    }

    /// Create a copy-on-write snapshot for minimal-locking reads (async).
    ///
    /// # Returns
    /// - `CowSnapshot<K, V>`: Immutable snapshot of current state.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn cow_snapshot(&self) -> CowSnapshot<K, V> {
        let (epoch, entries) = self.capture_snapshot().await;
        CowSnapshot::from_arc(entries, epoch)
    }

    /// Snapshot the current mutation version. Historical versions are not retained.
    ///
    /// # Returns
    /// - `IsolatedSnapshot<K, V>`: Snapshot with version information.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn versioned_snapshot(&self) -> IsolatedSnapshot<K, V> {
        let (version, entries) = self.capture_snapshot().await;
        IsolatedSnapshot::from_arc(version, entries)
    }

    /// Create a snapshot at a specific version (if available, async).
    ///
    /// # Arguments
    /// - `version`: The version number to snapshot at.
    ///
    /// # Returns
    /// - `Option<IsolatedSnapshot<K, V>>`: Snapshot if version is current, None otherwise.
    #[cfg(feature = "advanced")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn snapshot_at_version(&self, version: u64) -> Option<IsolatedSnapshot<K, V>> {
        if self.write_epoch.load(Ordering::Acquire) != version {
            tokio::task::coop::consume_budget().await;
            return None;
        }
        let (epoch, entries) = self.capture_snapshot().await;
        (epoch == version).then(|| IsolatedSnapshot::from_arc(epoch, entries))
    }

    /// Return active shard totals for the current generation, ordered by slot.
    /// Use [`Self::lock_profile_details`] for routing, directories and hold times.
    #[cfg(feature = "advanced")]
    pub async fn lock_profiles(&self) -> Vec<LockProfile> {
        self.profiling
            .summary(self.rebalance_tracker.generation.load(Ordering::Relaxed))
    }

    /// Return a best-effort snapshot of released locks in the latest two layouts.
    /// Captures foreground key, batch, snapshot and transaction operations and
    /// online migration. Cache, policy metadata and worker coordination locks
    /// are excluded. See [`LockProfileDetail`] for timing and cancellation rules.
    #[cfg(feature = "advanced")]
    pub async fn lock_profile_details(&self) -> Vec<LockProfileDetail> {
        self.profiling
            .details(self.rebalance_tracker.generation.load(Ordering::Relaxed))
    }

    /// Aggregate waits and recording costs across shards, with at most
    /// twenty rows for two generations, five lock classes and two modes.
    #[cfg(feature = "advanced")]
    pub async fn lock_wait_breakdown(&self) -> Vec<LockWaitBreakdown> {
        self.profiling
            .breakdown(self.rebalance_tracker.generation.load(Ordering::Relaxed))
    }

    /// Start or stop recording every instrumented acquisition across map clones.
    /// Disabling preserves existing samples and lets admitted guards finish.
    #[cfg(feature = "advanced")]
    pub fn enable_profiling(&self, enabled: bool) {
        if enabled {
            self.profiling.prepare();
        }
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PROFILING, enabled);
    }

    /// Forget completed samples and ignore in-flight samples admitted before reset.
    #[cfg(feature = "advanced")]
    pub fn reset_lock_profiles(&self) {
        self.profiling.reset();
    }

    /// Iterate over all keys (snapshot-based, async).
    ///
    /// # Returns
    /// - `Vec<K>`: vector of cloned keys
    ///
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn keys(&self) -> Vec<K> {
        self.collect_with(|key, _| key.clone()).await
    }

    /// Iterate over all values (snapshot-based, async).
    ///
    /// # Returns
    /// - `Vec<V>`: vector of cloned values
    ///
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn values(&self) -> Vec<V> {
        self.collect_with(|_, value| value.clone()).await
    }

    /// Returns active shard distribution statistics. During migration, entries
    /// still in the previous generation are excluded from active utilization.
    ///
    /// # Returns
    /// - `ShardStats`: structure containing shard metrics
    ///
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn shard_stats(&self) -> ShardStats {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let mut initialized = 0;
        let mut empty = 0;
        let mut max_load = 0;
        let mut entries = 0;
        for shard in slots.iter().flatten() {
            let load = shard.read().await.len();
            initialized += 1;
            empty += usize::from(load == 0);
            max_load = max_load.max(load);
            entries += load;
        }
        ShardStats {
            initialized,
            total: slots.len(),
            empty,
            avg_load: entries as f64 / initialized.max(1) as f64,
            max_load,
        }
    }

    /// Returns shard utilization as a percentage (0-100, async).
    ///
    /// # Returns
    /// - `f64`: percentage of shards that have been initialized
    ///
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn shard_utilization(&self) -> f64 {
        let (initialized, total) = self.initialized_shard_counts().await;
        (initialized as f64 / total as f64) * 100.0
    }

    /// Returns active shard lengths and capacities.
    #[cfg(feature = "lifecycle")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn per_shard_load(&self) -> Vec<PerShardLoad> {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let slots = async_guard!(self, LockTarget::Directory, Read, self.shards.read());
        let mut stats = Vec::new();

        for (i, shard_opt) in slots.iter().enumerate() {
            if let Some(shard) = shard_opt {
                let guard = shard.read().await;
                stats.push(PerShardLoad {
                    shard_idx: i,
                    entry_count: guard.len(),
                    capacity: guard.capacity(),
                });
            }
        }

        stats
    }

    /// Returns allocation statistics including previous-generation shards.
    #[cfg(feature = "lifecycle")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn memory_stats(&self) -> MemoryStats {
        let _routing = async_guard!(self, LockTarget::Routing, Read, self.routing_lock.read());
        let mut shards: Vec<_> =
            async_guard!(self, LockTarget::Directory, Read, self.shards.read())
                .iter()
                .flatten()
                .cloned()
                .collect();
        if let Some(previous) = async_guard!(
            self,
            LockTarget::PreviousDirectory,
            Read,
            self.previous_shards.read()
        )
        .as_ref()
        {
            shards.extend(previous.iter().flatten().cloned());
        }
        let mut total_capacity = 0usize;
        let mut total_entries = 0usize;

        for shard in &shards {
            let guard = shard.read().await;
            total_capacity += guard.capacity();
            total_entries += guard.len();
        }

        let load_factor = if total_capacity > 0 {
            total_entries as f64 / total_capacity as f64
        } else {
            0.0
        };

        MemoryStats {
            shards_allocated: shards.len(),
            total_capacity,
            load_factor,
        }
    }

    /// Drains all entries from the map and returns them as an iterator (async).
    ///
    /// Shard allocations are retained.
    #[cfg(feature = "lifecycle")]
    #[tracing::instrument(skip(self), level = "trace")]
    pub async fn drain(&self) -> DrainIterator<K, V> {
        let operation = self.lifecycle.mutation();
        let entries = self.take_all().await;
        self.enforce_eviction_limits().await;
        operation.finish();
        DrainIterator {
            items: entries,
            index: 0,
        }
    }
}
