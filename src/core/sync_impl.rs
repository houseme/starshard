//! Synchronous sharded map implementation.
//!
//! Routing read guards pin directories; topology changes hold routing exclusively.
//! Snapshot builders serialize separately and retain ordered shard read locks.
//! Shard locks are ordered active first, then previous; transactions and snapshot
//! builders sort indices within each generation.
//! Snapshot caches are immutable and rebuilt lazily by committed write epoch.

use super::types::ShardData;
use super::*;

// Keep the non-advanced path identical to the ordinary lock acquisition.
// Enabled profiling reuses a successful probe, avoiding an unlock/relock race.
macro_rules! sync_guard {
    ($map:expr, $target:expr, $lock:expr, $ctx:literal, $mode:ident, $probe:ident, $acquire:ident) => {{
        #[cfg(not(feature = "advanced"))]
        {
            helpers::recover(($lock).$acquire(), $ctx)
        }
        #[cfg(feature = "advanced")]
        {
            let lock = $lock;
            let profiler = &$map.profiling;
            if $map.rebalance_tracker.profiling() {
                let mut sample =
                    profiler.start(&$map.rebalance_tracker, $target, LockAccess::$mode);
                let guard = match lock.$probe() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::Poisoned(error)) => {
                        sample.recovered = true;
                        tracing::error!(context = $ctx, "rwlock poisoned");
                        error.into_inner()
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        sample.contended = true;
                        let acquired = lock.$acquire();
                        sample.recovered = acquired.is_err();
                        helpers::recover(acquired, $ctx)
                    }
                };
                crate::profiling::Guard::new(guard, Some(sample))
            } else {
                crate::profiling::Guard::new(helpers::recover(lock.$acquire(), $ctx), None)
            }
        }
    }};
}

macro_rules! read_lock {
    ($map:expr, $target:expr, $lock:expr, $ctx:literal) => {
        sync_guard!($map, $target, $lock, $ctx, Read, try_read, read)
    };
}
macro_rules! write_lock {
    ($map:expr, $target:expr, $lock:expr, $ctx:literal) => {
        sync_guard!($map, $target, $lock, $ctx, Write, try_write, write)
    };
}

#[cfg(feature = "lifecycle")]
mod eviction_impl;
mod rebalance_impl;
use std::borrow::Borrow;

const POINT_STRIPES: usize = 16;
thread_local! {
    static POINT_WORKER: usize = {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed) % POINT_STRIPES
    };
}

impl<K, V> ShardedHashMap<K, V, FxBuildHasher>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    /// Create with default hasher (`FxBuildHasher`).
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

impl<K, V, S> ShardedHashMap<K, V, S>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
    S: BuildHasher + Clone + Send + Sync,
{
    /// Core constructor: allocates all shard vectors, atomics, and locks.
    ///
    /// All shard slots start as `None`; routing changes require exclusive access.
    #[inline]
    fn build_with_count(count: usize, hasher: S, snapshot_mode: SnapshotMode) -> Self {
        let shards = vec![None; count];
        Self {
            snapshot_mode,
            shards: Arc::new(StdRwLock::new(shards)),
            points: Arc::default(),
            routing_lock: Arc::new(StdRwLock::new(None)),
            snapshot_build_lock: Arc::new(StdMutex::new(())),
            previous_shards: Arc::new(StdRwLock::new(None)),
            hasher,
            shard_count: Arc::new(AtomicUsize::new(count)),
            capacity_hint: Arc::default(),
            previous_shard_count: Arc::new(AtomicUsize::new(0)),
            total_len: Arc::new(AtomicUsize::new(0)),
            write_epoch: Arc::new(AtomicU64::new(0)),
            snapshot_cache: Arc::new(StdRwLock::new(None)),
            rebalance_tracker: Arc::new(RebalanceTracker::new()),
            #[cfg(feature = "lifecycle")]
            lifecycle: Arc::new(crate::eviction::LifecycleState::new()),
            #[cfg(feature = "lifecycle")]
            lifecycle_owner: None,
            #[cfg(feature = "advanced")]
            profiling: Arc::default(),
        }
    }

    /// Internal workers share data without retaining automatic scheduler ownership.
    fn clone_for_worker(&self) -> Self {
        #[cfg(feature = "lifecycle")]
        {
            Self {
                lifecycle_owner: None,
                ..self.clone()
            }
        }
        #[cfg(not(feature = "lifecycle"))]
        self.clone()
    }

    /// Create with explicit hasher.
    ///
    /// This preserves backward compatibility while enforcing the default
    /// safety cap (`MAX_SHARDS`) to avoid oversized allocations.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher(shard_count: usize, hasher: S) -> Self {
        Self::with_shards_and_hasher_and_snapshot_mode(shard_count, hasher, SnapshotMode::Clone)
    }

    /// Create with explicit hasher and snapshot mode.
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

    /// Create with explicit hasher and a custom cap.
    ///
    /// This is useful when callers need to tune the shard upper bound for
    /// workload-specific memory/performance trade-offs.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn with_shards_and_hasher_capped(shard_count: usize, hasher: S, max_shards: usize) -> Self {
        Self::with_shards_and_hasher_capped_and_snapshot_mode(
            shard_count,
            hasher,
            max_shards,
            SnapshotMode::Clone,
        )
    }

    /// Create with explicit hasher, custom cap and snapshot mode.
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

    /// Strict constructor with explicit hasher.
    ///
    /// Returns an error when the requested shard count exceeds `MAX_SHARDS`.
    #[tracing::instrument(skip(hasher), level = "trace")]
    pub fn try_with_shards_and_hasher(
        shard_count: usize,
        hasher: S,
    ) -> Result<Self, ShardCountError> {
        Self::try_with_shards_and_hasher_capped(shard_count, hasher, MAX_SHARDS)
    }

    /// Strict constructor with explicit hasher and a caller-provided cap.
    ///
    /// Returns an error instead of clamping when the effective shard count is
    /// out of range.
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

    /// Current configured shard slots.
    pub fn shard_count(&self) -> usize {
        self.shard_count.load(Ordering::Relaxed)
    }

    /// Try to reserve `ceil(additional / shard_count)` extra entries per active
    /// shard. Cold slots remain lazy and remember their share as a hint.
    /// Previous-generation shards only lose entries, so they never grow here.
    ///
    /// Tables that need to grow copy their entries before publication. An
    /// error or a user panic may leave earlier shards enlarged. Logical
    /// contents, snapshot versions and eviction metrics are unchanged.
    ///
    /// # Errors
    /// Returns [`TryReserveError`] on arithmetic overflow or a failed table
    /// allocation. Cloning user data can itself allocate or panic.
    pub fn try_reserve(&self, additional: usize) -> Result<(), TryReserveError> {
        if additional == 0 {
            return Ok(());
        }
        // Drop replaced tables after every lock, including on unwind.
        let mut retired = Vec::new();
        let _routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_reserve"
        );
        let total = self
            .total_len
            .load(Ordering::Relaxed)
            .checked_add(additional)
            .ok_or(TryReserveError::CapacityOverflow)?;
        ShardData::<K, V, S>::check_capacity(total)?;
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        let share = additional.div_ceil(slots.len());
        for (_index, shard) in initialized_slots(&slots) {
            write_lock!(self, LockTarget::Shard(_index), shard, "reserve")
                .reserve_extra(share, &mut retired)?;
        }
        self.capacity_hint.fetch_max(additional, Ordering::Relaxed);
        Ok(())
    }

    /// Clear lazy sizing hints and shrink unshared tables in both generations.
    /// Shards held by a Cow view are skipped to avoid copying live entries.
    /// Call again after releasing the view to reclaim their spare capacity.
    /// Empty initialized slots stay initialized.
    pub fn shrink_to_fit(&self) {
        let _routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_shrink"
        );
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        let previous = read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "previous_shards"
        );
        self.capacity_hint.store(0, Ordering::Relaxed);
        for shard in slots
            .iter()
            .flatten()
            .chain(previous.iter().flatten().flatten())
        {
            let mut data = helpers::recover(shard.write(), "shrink");
            if !data.is_retained() {
                data.shrink_to_fit();
            }
        }
    }

    /// Number of allocated active shard slots.
    pub fn initialized_shards(&self) -> usize {
        self.initialized_shard_counts().0
    }

    /// Publish an immutable directory of initialized active shards for point
    /// reads. The routing guard pins this generation. Values remain live and
    /// lazy slots fall back to the normal directory until the next publication.
    /// Returns the number of initialized slots. A resize discards the copy.
    pub fn publish_read_directory(&self) -> usize {
        let mut routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_publish"
        );
        let slots = read_lock!(
            self,
            LockTarget::Directory,
            &self.shards,
            "publish_directory"
        )
        .clone();
        let initialized = slots.iter().flatten().count();
        let retired = routing.replace(slots);
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, true);
        drop(routing);
        drop(retired);
        initialized
    }

    /// Release the optional read directory, returning whether one was present.
    pub fn release_read_directory(&self) -> bool {
        let mut routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_publish"
        );
        let retired = routing.take();
        self.rebalance_tracker
            .set_flag(RebalanceTracker::PUBLISHED, false);
        drop(routing);
        retired.is_some()
    }

    fn initialized_shard_counts(&self) -> (usize, usize) {
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        (slots.iter().flatten().count(), slots.len())
    }

    // Every caller must pin routing before calculating an index or using a shard.
    fn shard_index(&self, hash: u64) -> usize {
        (hash % self.shard_count() as u64) as usize
    }

    fn get_or_init_shard(&self, index: usize) -> StdShard<K, V, S> {
        if let Some(shard) =
            read_lock!(self, LockTarget::Directory, &self.shards, "shards")[index].as_ref()
        {
            return shard.clone();
        }
        let mut slots = write_lock!(self, LockTarget::Directory, &self.shards, "shards_init");
        slots[index]
            .get_or_insert_with(|| {
                Arc::new(ShardLock::new(ShardData::empty(
                    self.hasher.clone(),
                    self.snapshot_mode,
                    self.capacity_hint
                        .load(Ordering::Relaxed)
                        .div_ceil(self.shard_count()),
                )))
            })
            .clone()
    }

    // Only a previous-generation hit can justify creating a cold destination
    // for a conditional update. Pin the empty slot through the probe, then
    // recheck under the normal active-before-previous write locks on a hit.
    fn shard_for_update<Q>(&self, key: &Q, hash: u64) -> Option<StdShard<K, V, S>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let index = self.shard_index(hash);
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        if let Some(shard) = &slots[index] {
            return Some(shard.clone());
        }
        let (_slot, previous) = self.previous_shard(hash)?;
        if !read_lock!(
            self,
            LockTarget::PreviousShard(_slot),
            &previous,
            "previous_probe"
        )
        .contains_key(key)
        {
            return None;
        }
        drop(slots);
        Some(self.get_or_init_shard(index))
    }

    fn previous_shard(&self, hash: u64) -> Option<(usize, StdShard<K, V, S>)> {
        let count = self.previous_shard_count.load(Ordering::Relaxed);
        if count == 0 {
            return None;
        }
        let index = (hash % count as u64) as usize;
        read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "previous_shards"
        )
        .as_ref()
        .and_then(|slots| slots[index].clone().map(|shard| (index, shard)))
    }

    // Active shard is locked first. Promotion is a physical move, not a new key.
    fn promote_previous<Q>(&self, key: &Q, hash: u64, active: &mut ShardData<K, V, S>)
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        // The active write lock pins both the key and any promotion.
        // An active hit has no source entry and need not queue on its old shard.
        if self.previous_shard_count.load(Ordering::Relaxed) != 0
            && helpers::lookup(active, key, hash).is_none()
            && let Some((_slot, shard)) = self.previous_shard(hash)
        {
            // Foreground promotion can reach an empty target before the mover.
            // Apply the migration sizing hint under the target lock, outside
            // the directory and before taking the source lock.
            if active.capacity() == 0 {
                let _ = active.try_reserve(self.len().div_ceil(self.shard_count()));
            }
            let mut previous = write_lock!(
                self,
                LockTarget::PreviousShard(_slot),
                &shard,
                "previous_shard"
            );
            promote_entry(active, &mut previous, key);
        }
    }

    // Exact under the ordered snapshot guards. A version probe without
    // those guards is only a hint and must revalidate the captured epoch.
    // Cached/Cow maps keep single-load cache validation.
    fn current_epoch(&self) -> u64 {
        let base = self.write_epoch.load(Ordering::Acquire);
        if self.snapshot_mode == SnapshotMode::Clone
            && let Some(points) = self.points.get()
        {
            return points.stripes.iter().fold(base, |sum, stripe| {
                sum.wrapping_add(stripe.writes.load(Ordering::Acquire))
            });
        }
        base
    }

    fn record_write(&self, inserted: usize, removed: usize) {
        if inserted != 0 {
            self.total_len.fetch_add(inserted, Ordering::Relaxed);
        }
        if removed != 0 {
            self.total_len.fetch_sub(removed, Ordering::Relaxed);
        }
        self.write_epoch.fetch_add(1, Ordering::Release);
    }

    #[inline]
    fn retire_value(
        &self,
        value: Option<V>,
        #[cfg(feature = "lifecycle")] retired: &mut Vec<V>,
    ) -> bool {
        #[cfg(feature = "lifecycle")]
        if self.lifecycle.enabled() {
            if let Some(value) = value {
                retired.push(value);
                return true;
            }
            return false;
        }
        value.is_some()
    }

    // The caller owns the displaced value before policy hooks run. A panic
    // therefore unlocks the map before invoking a user destructor.
    #[inline]
    fn tracked_insert(
        &self,
        mutation: &mut ShardMutation<'_, K, V, S>,
        key: K,
        value: V,
        hash: Option<u64>,
        previous: &mut Option<V>,
    ) {
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        #[cfg(feature = "lifecycle")]
        let prepared = self.lifecycle.prepare_insert(&key, &value);
        *previous = match hash {
            Some(hash) => mutation.insert_routed(key, value, hash),
            None => mutation.insert(key, value),
        };
        #[cfg(feature = "lifecycle")]
        {
            self.lifecycle.record_insert(prepared, previous.is_some());
            ticket.finish();
        }
    }

    #[inline]
    fn tracked_remove(
        &self,
        mutation: &mut ShardMutation<'_, K, V, S>,
        key: &K,
        previous: &mut Option<V>,
    ) {
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        *previous = mutation.remove(key);
        #[cfg(feature = "lifecycle")]
        {
            if previous.is_some() {
                self.lifecycle.record_remove(key);
            }
            ticket.finish();
        }
    }

    #[inline]
    fn tracked_read<Q, R>(
        &self,
        key: &Q,
        value: Option<&V>,
        read: impl FnOnce(&V) -> R,
    ) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        #[cfg(feature = "lifecycle")]
        self.lifecycle.record_read(key, value.is_some());
        #[cfg(not(feature = "lifecycle"))]
        let _ = key;
        value.map(read)
    }

    fn all_shards(&self) -> Vec<StdShard<K, V, S>> {
        let mut shards: Vec<_> = read_lock!(self, LockTarget::Directory, &self.shards, "shards")
            .iter()
            .flatten()
            .cloned()
            .collect();
        if let Some(previous) = read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "previous_shards"
        )
        .as_ref()
        {
            shards.extend(previous.iter().flatten().cloned());
        }
        shards
    }

    /// Creates an entry handle. Each mutating method is atomic independently;
    /// chaining methods does not hold a lock across the whole chain.
    pub fn entry(&self, key: K) -> crate::Entry<'_, K, V, S> {
        if self.contains(&key) {
            crate::Entry::occupied(self, key)
        } else {
            crate::Entry::vacant(self, key)
        }
    }

    // Only stable, unconfigured maps may populate the point directory.
    fn plain_points(&self) -> bool {
        #[cfg(feature = "lifecycle")]
        if self.lifecycle.enabled() {
            return false;
        }
        self.rebalance_tracker.plain() && self.previous_shard_count.load(Ordering::Relaxed) == 0
    }

    // The stripe pins the layout until the operation finishes. Migration
    // invalidates all slots before publication, so a hit needs no count check.
    // A queued invalidation owns exclusive routing. Join ordinary routing
    // on a failed probe and never acquire routing while holding a stripe.
    #[inline(always)]
    fn point_directory(&self) -> Option<types::PointGuard<'_, K, V, S>> {
        if !self.rebalance_tracker.plain() {
            return None;
        }
        let stripes = &self.points.get()?.stripes;
        let stripe = &stripes[POINT_WORKER.with(|&i| i)];
        Some((stripe.directory.try_read()?, &stripe.writes))
    }

    // Only routed operations can populate a slot. Stripe zero owns the
    // generation's directory, the other stripes link to it on first use.
    fn remember_point(&self, index: usize, shard: &StdShard<K, V, S>) {
        if !self.plain_points() {
            return;
        }
        let points = self.points.get_or_init(|| types::PointIndex {
            stripes: (0..POINT_STRIPES)
                .map(|_| types::PointStripe {
                    directory: Default::default(),
                    writes: AtomicU64::new(0),
                })
                .collect(),
            #[cfg(target_os = "linux")]
            direct: (0..self.shard_count().min(DEFAULT_SHARDS))
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        });
        #[cfg(target_os = "linux")]
        if let Some(slot) = points.direct.get(index)
            && Arc::ptr_eq(slot.get_or_init(|| shard.clone()), shard)
        {
            self.rebalance_tracker.remember_layout(self.shard_count());
            return;
        }
        let stripes = &points.stripes;
        let first = stripes[0].directory.read();
        let slots = first.get_or_init(|| {
            (0..self.shard_count())
                .map(|_| std::sync::OnceLock::new())
                .collect()
        });
        slots[index].get_or_init(|| shard.clone());
        let worker = POINT_WORKER.with(|&i| i);
        if worker != 0 {
            stripes[worker]
                .directory
                .read()
                .get_or_init(|| slots.clone());
        }
    }

    // Exclusive routing prevents refills. Drain each stripe before changing
    // the topology or reading any data for a staged replacement.
    fn invalidate_points(&self) {
        if let Some(points) = self.points.get() {
            #[cfg(target_os = "linux")]
            if self.rebalance_tracker.retire_layout() {
                for shard in points.direct.iter().filter_map(|slot| slot.get()) {
                    drop(helpers::recover(shard.write(), "point_drain"));
                }
            }
            for stripe in &points.stripes {
                stripe.directory.write().take();
            }
        }
    }

    // Under exclusive routing, transfer table ownership out of the fixed
    // handles. A delayed reader will find an empty handle or a newer layout.
    #[cfg(target_os = "linux")]
    fn detach_direct(&self, slots: &mut [Option<StdShard<K, V, S>>]) {
        let Some(points) = self.points.get() else {
            return;
        };
        for (cell, slot) in points.direct.iter().zip(slots) {
            if let Some(shard) = cell.get()
                && slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, shard))
            {
                let mut retired = ShardLock::new(ShardData::Detached);
                shard.swap_private(&mut retired);
                *slot = Some(Arc::new(retired));
            }
        }
    }

    // Reuse the handle only when no other owner (for example, a published
    // directory) can observe the transfer. Otherwise keep the striped path.
    #[cfg(target_os = "linux")]
    fn rebind_direct(&self, slots: &mut [Option<StdShard<K, V, S>>]) {
        let Some(points) = self.points.get() else {
            return;
        };
        for (cell, slot) in points.direct.iter().zip(slots) {
            if let Some(shard) = cell.get()
                && let Some(private) = slot.as_mut().and_then(Arc::get_mut)
            {
                shard.swap_private(private);
                *slot = Some(shard.clone());
            }
        }
    }

    // Validate the shard count again *under the shard lock*. A resize can
    // reuse a count: the same hash then names the same physical slot, whose
    // current data is authoritative unless the handle is detached.
    #[cfg(target_os = "linux")]
    #[inline(always)]
    fn direct_point(&self, hash: u64) -> Option<types::DirectPoint<'_, K, V, S>> {
        let count = self.rebalance_tracker.point_layout();
        let points = self.points.get()?;
        if count == 0 {
            return None;
        }
        let shard = points.direct.get(helpers::slot(hash, count))?.get()?;
        Some((points, count, shard))
    }

    fn insert_inner(&self, key: K, value: V, hash: u64, previous: &mut Option<V>) {
        let index = self.shard_index(hash);
        let shard = self.get_or_init_shard(index);
        self.remember_point(index, &shard);
        let mut guard = write_lock!(self, LockTarget::Shard(index), &shard, "insert");
        // With spare space, one destination probe suffices for both an
        // overwrite and a promotion. Keep retained or full targets on the
        // staged path so cloning and growth can unwind before detachment.
        if self.previous_shard_count.load(Ordering::Relaxed) != 0
            && !guard.is_retained()
            && guard.len() < guard.capacity()
        {
            use hashbrown::hash_map::RawEntryMut;
            #[cfg(feature = "lifecycle")]
            let ticket = self.lifecycle.mutation();
            #[cfg(feature = "lifecycle")]
            let prepared = self.lifecycle.prepare_insert(&key, &value);
            let target = &mut **guard;
            // Cloned shard hashers may use different seeds.
            let local = target.hasher().hash_one(&key);
            *previous = match target.raw_entry_mut().from_key_hashed_nocheck(local, &key) {
                RawEntryMut::Occupied(mut entry) => Some(entry.insert(value)),
                RawEntryMut::Vacant(entry) => {
                    let source = self.previous_shard(hash);
                    let mut old = source.as_ref().map(|(_slot, shard)| {
                        write_lock!(
                            self,
                            LockTarget::PreviousShard(*_slot),
                            shard,
                            "previous_shard"
                        )
                    });
                    let pair = old.as_mut().and_then(|old| {
                        if old.is_retained() && !old.contains_key(&key) {
                            return None;
                        }
                        old.remove_entry(&key)
                    });
                    // The active write lock excludes observers of this key.
                    // No hashing, comparison or growth after source removal.
                    if let Some((stored, old)) = pair {
                        entry.insert_hashed_nocheck(local, stored, value);
                        Some(old)
                    } else {
                        entry.insert_hashed_nocheck(local, key, value);
                        None
                    }
                }
            };
            self.record_write(usize::from(previous.is_none()), 0);
            #[cfg(feature = "lifecycle")]
            {
                self.lifecycle.record_insert(prepared, previous.is_some());
                ticket.finish();
            }
            return;
        }
        self.promote_previous(&key, hash, &mut guard);
        let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
        self.tracked_insert(&mut mutation, key, value, Some(hash), previous);
    }

    #[inline]
    fn insert_pinned(
        &self,
        data: &mut ShardData<K, V, S>,
        writes: &AtomicU64,
        key: K,
        value: V,
        hash: u64,
        previous: &mut Option<V>,
    ) {
        let epoch = if self.snapshot_mode == SnapshotMode::Clone {
            writes
        } else {
            &self.write_epoch
        };
        let mut mutation = ShardMutation::new(data, &self.total_len, epoch);
        self.tracked_insert(&mut mutation, key, value, Some(hash), previous);
    }

    /// Inserts a key/value, returning its previous value. Expected O(1).
    #[inline]
    pub fn insert(&self, key: K, value: V) -> Option<V> {
        let hash = self.hasher.hash_one(&key);
        #[cfg(target_os = "linux")]
        if let Some((points, count, shard)) = self.direct_point(hash) {
            let mut previous = None;
            let mut data = helpers::recover(shard.write(), "point_insert");
            if self.rebalance_tracker.matches_point_layout(count)
                && !matches!(*data, ShardData::Detached)
            {
                let writes = &points.stripes[POINT_WORKER.with(|&i| i)].writes;
                self.insert_pinned(&mut data, writes, key, value, hash, &mut previous);
                return previous;
            }
        }
        // Online migration invalidates every stripe before publishing the
        // new count. A stale hint only takes us through normal routing.
        #[cfg(target_os = "linux")]
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            return self.insert_routed(key, value, hash);
        }
        self.insert_striped(key, value, hash)
    }

    // Keep the second lock and its cleanup off the direct path.
    #[cfg_attr(target_os = "linux", inline(never))]
    #[cfg_attr(not(target_os = "linux"), inline)]
    fn insert_striped(&self, key: K, value: V, hash: u64) -> Option<V> {
        let mut previous = None;
        if let Some((pin, writes)) = self.point_directory()
            && let Some(slots) = pin.get()
            && let Some(shard) = slots[(hash % slots.len() as u64) as usize].get()
        {
            let mut data = helpers::recover(shard.write(), "point_insert");
            self.insert_pinned(&mut data, writes, key, value, hash, &mut previous);
            return previous;
        }
        self.insert_routed(key, value, hash)
    }

    #[inline(never)]
    fn insert_routed(&self, key: K, value: V, hash: u64) -> Option<V> {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut previous = None;
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        self.insert_inner(key, value, hash, &mut previous);
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        previous
    }

    #[inline(always)]
    fn read_inner<Q, R>(&self, key: &Q, read: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let hash = self.hasher.hash_one(key);
        #[cfg(target_os = "linux")]
        if let Some((_, count, shard)) = self.direct_point(hash) {
            let data = helpers::recover(shard.read(), "point_read");
            if self.rebalance_tracker.matches_point_layout(count)
                && !matches!(*data, ShardData::Detached)
            {
                return self.tracked_read(key, helpers::lookup(&data, key, hash), read);
            }
        }
        #[cfg(target_os = "linux")]
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            return self.read_routed(key, hash, read);
        }
        self.read_striped(key, hash, read)
    }

    #[cfg_attr(target_os = "linux", inline(never))]
    #[cfg_attr(not(target_os = "linux"), inline)]
    fn read_striped<Q, R>(&self, key: &Q, hash: u64, read: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some((pin, _)) = self.point_directory()
            && let Some(slots) = pin.get()
            && let Some(shard) = slots[helpers::slot(hash, slots.len())].get()
        {
            let data = helpers::recover(shard.point_read(), "point_read");
            return self.tracked_read(key, helpers::lookup(&data, key, hash), read);
        }
        self.read_routed(key, hash, read)
    }

    // Keep profiled guards out of the uncontended lookup's stack frame.
    #[inline(never)]
    fn read_routed<Q, R>(&self, key: &Q, hash: u64, read: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        // Pick the guard representation once per lookup. The common path
        // keeps only native guards live.
        macro_rules! native_read {
            ($_map:expr, $_target:expr, $lock:expr, $ctx:literal) => {
                helpers::recover(($lock).read(), $ctx)
            };
        }
        macro_rules! lookup {
            ($guard:ident) => {{
                let _routing = $guard!(self, LockTarget::Routing, &self.routing_lock, "routing");
                let index = self.shard_index(hash);
                let slots;
                let local;
                let shard =
                    if let Some(shard) = _routing.as_ref().and_then(|dir| dir[index].as_ref()) {
                        Some(shard)
                    } else {
                        slots = $guard!(self, LockTarget::Directory, &self.shards, "shards");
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
                    self.remember_point(index, shard);
                    active = $guard!(self, LockTarget::Shard(index), shard, "read");
                    if let Some(value) = helpers::lookup(&active, key, hash) {
                        return self.tracked_read(key, Some(value), read);
                    }
                }
                // Retiring a source slot requires exclusive routing. Borrow
                // its handle for the lookup instead of updating an Arc count.
                let count = self.previous_shard_count.load(Ordering::Relaxed);
                if count != 0 {
                    let index = helpers::slot(hash, count);
                    let previous = $guard!(
                        self,
                        LockTarget::PreviousDirectory,
                        &self.previous_shards,
                        "previous_shards"
                    );
                    if let Some(shard) = previous.as_ref().and_then(|slots| slots[index].as_ref()) {
                        let guard = $guard!(
                            self,
                            LockTarget::PreviousShard(index),
                            shard,
                            "previous_read"
                        );
                        return self.tracked_read(key, helpers::lookup(&guard, key, hash), read);
                    }
                }
                self.tracked_read(key, None, read)
            }};
        }
        #[cfg(feature = "advanced")]
        if self.rebalance_tracker.profiling() {
            return lookup!(read_lock);
        }
        lookup!(native_read)
    }

    /// Fetches a cloned value. Borrowed keys such as `&str` are supported.
    pub fn get(&self, key: &K) -> Option<V> {
        self.get_borrowed(key)
    }

    /// Fetches a value using a borrowed key without constructing an owned key.
    pub fn get_borrowed<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.read_inner(key, Clone::clone)
    }

    /// Reads a value without cloning it. The callback runs under a shard lock
    /// and must not call back into this map.
    #[inline]
    pub fn read_with<Q, R>(&self, key: &Q, read: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.read_inner(key, read)
    }

    /// Tests key presence without cloning values or allocating missing shards.
    pub fn contains(&self, key: &K) -> bool {
        self.contains_borrowed(key)
    }

    /// Tests key presence using a borrowed key.
    pub fn contains_borrowed<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.read_inner(key, |_| ()).is_some()
    }

    fn with_existing_shard<Q>(&self, key: &Q, edit: impl FnOnce(&mut ShardData<K, V, S>, u64))
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let hash = self.hasher.hash_one(key);
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        let shard = slots[self.shard_index(hash)].clone();
        // Pin the active entry (or its empty slot) until fallback commits.
        // Avoid promotion and detaching an unrelated retained Cow table.
        let mut active = if let Some(shard) = &shard {
            drop(slots);
            Some(write_lock!(
                self,
                LockTarget::Shard(self.shard_index(hash)),
                shard,
                "write_existing"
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
                let Some((_slot, shard)) = self.previous_shard(hash) else {
                    return;
                };
                previous = shard;
                fallback = write_lock!(
                    self,
                    LockTarget::PreviousShard(_slot),
                    &previous,
                    "previous_write_existing"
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
        K: Borrow<Q>,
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

    /// Removes a key, returning its previous value.
    pub fn remove(&self, key: &K) -> Option<V> {
        self.remove_borrowed(key)
    }

    /// Removes an entry using a borrowed key.
    pub fn remove_borrowed<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.remove_pair(key).map(|(_, value)| value)
    }

    fn change_existing<Q, R>(
        &self,
        key: &Q,
        edit: impl FnOnce(&mut ShardData<K, V, S>, u64, &mut Option<R>),
    ) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut result = None;
        {
            let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
            self.with_existing_shard(key, |guard, hash| edit(guard, hash, &mut result));
        }
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        result
    }

    pub(crate) fn remove_pair<Q>(&self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.change_existing(key, |guard, hash, removed| {
            self.detach_pair(guard, key, hash, removed)
        })
    }

    /// Returns the atomic length. In-flight operations may not yet be reflected.
    pub fn len(&self) -> usize {
        self.total_len.load(Ordering::Relaxed)
    }

    /// Returns whether the length is zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Inserts only when absent, evaluating `f` once under the key's shard lock.
    /// The callback must not call back into this map.
    pub fn get_or_insert_with<F: FnOnce() -> V>(&self, key: K, f: F) -> V {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut displaced = None;
        let value;
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let hash = self.hasher.hash_one(&key);
        let shard = self.get_or_init_shard(self.shard_index(hash));
        let mut guard = write_lock!(
            self,
            LockTarget::Shard(self.shard_index(hash)),
            &shard,
            "get_or_insert"
        );
        self.promote_previous(&key, hash, &mut guard);
        if let Some(value) = self.tracked_read(&key, guard.get(&key), Clone::clone) {
            return value;
        }
        value = f();
        let stored = value.clone();
        let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
        self.tracked_insert(&mut mutation, key, stored, None, &mut displaced);
        drop(mutation);
        drop(guard);
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        value
    }

    /// Alias of [`Self::get_or_insert_with`].
    pub fn compute_if_absent<F: FnOnce() -> V>(&self, key: K, f: F) -> V {
        self.get_or_insert_with(key, f)
    }

    /// Update present values under shard write locks without cloning the inputs.
    /// Duplicate keys run in input order. Different shards can be visited out
    /// of order. Committed edits survive cancellation or panic. Callbacks must
    /// not reenter this map. Capacity enforcement runs once after the batch.
    pub fn batch_update_with<R>(&self, keys: &[K], update: impl Fn(&mut V) -> R) -> Vec<Option<R>> {
        self.batch_update_impl::<K, K, R>(keys, update)
    }

    /// Like batch_update_with, accepting borrowed queries such as a slice of
    /// string slices for a map keyed by String. The callback runs under lock.
    pub fn batch_update_borrowed<Q, R>(
        &self,
        keys: &[&Q],
        update: impl Fn(&mut V) -> R,
    ) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.batch_update_impl::<&Q, Q, R>(keys, update)
    }

    fn batch_update_impl<T, Q, R>(&self, keys: &[T], update: impl Fn(&mut V) -> R) -> Vec<Option<R>>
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
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        {
            let _routing = read_lock!(
                self,
                LockTarget::Routing,
                &self.routing_lock,
                "batch_update"
            );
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
                    });
                }
            } else {
                for_batch_shards!(
                    self,
                    keys,
                    read_lock!(self, LockTarget::Directory, &self.shards, "batch_slots"),
                    |index, slot, positions| {
                        let Some(shard) = slot else {
                            continue;
                        };
                        let mut data =
                            write_lock!(self, LockTarget::Shard(index), shard, "batch_update");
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
            self.enforce_eviction_limits();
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
    pub fn update_with<Q, R>(&self, key: &Q, update: impl FnOnce(&mut V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let result = self.change_existing(key, |guard, hash, result| {
            ShardMutation::new(guard, &self.total_len, &self.write_epoch).update(
                key,
                hash,
                update,
                result,
                #[cfg(feature = "lifecycle")]
                &self.lifecycle,
            );
        });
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
    pub fn remove_if<Q>(&self, key: &Q, predicate: impl FnOnce(&K, &V) -> bool) -> Option<(K, V)>
    where
        K: Borrow<Q>,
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
    }

    /// Atomically updates a present value, or removes it when `f` returns None.
    /// The callback must not call back into this map.
    pub fn compute_if_present<F: FnOnce(&V) -> Option<V>>(&self, key: &K, f: F) -> Option<V> {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut displaced = None;
        let result;
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let hash = self.hasher.hash_one(key);
        let Some(shard) = self.shard_for_update(key, hash) else {
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, false);
            return None;
        };
        let mut guard = write_lock!(
            self,
            LockTarget::Shard(self.shard_index(hash)),
            &shard,
            "compute"
        );
        self.promote_previous(key, hash, &mut guard);
        result = self.tracked_read(key, guard.get(key), f)?;
        if let Some(value) = result.as_ref() {
            let stored_key = key.clone();
            let stored_value = value.clone();
            let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
            self.tracked_insert(
                &mut mutation,
                stored_key,
                stored_value,
                None,
                &mut displaced,
            );
        } else {
            let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
            self.tracked_remove(&mut mutation, key, &mut displaced);
        }
        drop(guard);
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        result
    }

    /// Inserts a batch, returning the number of new logical keys.
    pub fn batch_insert<I: IntoIterator<Item = (K, V)>>(&self, entries: I) -> usize {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let mut displaced = None;
        // Run caller iterator code before locking, preserving reentrant producers.
        let mut entries: Vec<_> = entries.into_iter().collect();
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            let mut inserted = 0;
            for (key, value) in entries {
                let hash = self.hasher.hash_one(&key);
                self.insert_inner(key, value, hash, &mut displaced);
                inserted += usize::from(!self.retire_value(
                    displaced.take(),
                    #[cfg(feature = "lifecycle")]
                    &mut retired,
                ));
            }
            drop(_routing);
            #[cfg(feature = "lifecycle")]
            self.enforce_eviction_limits();
            return inserted;
        }
        let buckets = helpers::group_by_shard(&mut entries, self.shard_count(), |(key, _)| {
            self.hasher.hash_one(key)
        });
        let mut inserted = 0;
        for (index, mut group) in buckets {
            let entries = group.drain(&mut entries);
            let shard = self.get_or_init_shard(index);
            self.remember_point(index, &shard);
            let mut guard = write_lock!(self, LockTarget::Shard(index), &shard, "batch_insert");
            let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
            for (key, value) in entries {
                self.tracked_insert(&mut mutation, key, value, None, &mut displaced);
                inserted += usize::from(!self.retire_value(
                    displaced.take(),
                    #[cfg(feature = "lifecycle")]
                    &mut retired,
                ));
            }
        }
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        inserted
    }

    /// Removes a batch, returning the number of removed keys.
    pub fn batch_remove<I: IntoIterator<Item = K>>(&self, keys: I) -> usize {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let mut displaced = None;
        let mut pair = None;
        let mut keys: Vec<_> = keys.into_iter().collect();
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            let mut removed = 0;
            for key in keys {
                self.with_existing_shard(&key, |guard, hash| {
                    self.detach_pair(guard, &key, hash, &mut pair)
                });
                if let Some((_, value)) = pair.take() {
                    removed += 1;
                    self.retire_value(
                        Some(value),
                        #[cfg(feature = "lifecycle")]
                        &mut retired,
                    );
                }
            }
            drop(_routing);
            #[cfg(feature = "lifecycle")]
            self.enforce_eviction_limits();
            return removed;
        }
        let buckets = helpers::group_by_shard(&mut keys, self.shard_count(), |key| {
            self.hasher.hash_one(key)
        });
        let mut removed = 0;
        for (index, mut group) in buckets {
            let keys = group.drain(&mut keys);
            let shard =
                read_lock!(self, LockTarget::Directory, &self.shards, "shards")[index].clone();
            let Some(shard) = shard else {
                continue;
            };
            let mut guard = write_lock!(self, LockTarget::Shard(index), &shard, "batch_remove");
            if guard.is_retained() && !keys.as_slice().iter().any(|key| guard.contains_key(key)) {
                continue;
            }
            let mut mutation = ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
            for key in keys {
                self.tracked_remove(&mut mutation, &key, &mut displaced);
                removed += usize::from(self.retire_value(
                    displaced.take(),
                    #[cfg(feature = "lifecycle")]
                    &mut retired,
                ));
            }
        }
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        removed
    }

    /// Gets keys in input order. Stable layouts take one read lock per touched shard.
    pub fn batch_get(&self, keys: &[K]) -> Vec<Option<V>> {
        self.batch_read_with(keys, Clone::clone)
    }

    /// Project values by reference, returning one result per input position.
    /// Stable layouts group by shard. Callbacks must not reenter this map.
    /// Results preserve duplicates and misses. Use a snapshot for a coherent cut.
    pub fn batch_read_with<R>(&self, keys: &[K], read: impl Fn(&V) -> R) -> Vec<Option<R>> {
        self.batch_read_impl::<K, K, R>(keys, read)
    }

    /// Like batch_read_with, accepting borrowed queries such as a slice of
    /// string slices for a map keyed by String. The callback runs under lock.
    pub fn batch_read_borrowed<Q, R>(&self, keys: &[&Q], read: impl Fn(&V) -> R) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.batch_read_impl::<&Q, Q, R>(keys, read)
    }

    fn batch_read_impl<T, Q, R>(&self, keys: &[T], read: impl Fn(&V) -> R) -> Vec<Option<R>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
        T: std::borrow::Borrow<Q> + Hash,
    {
        match keys {
            [] => return Vec::new(),
            [key] => return vec![self.read_with(key.borrow(), &read)],
            _ => {}
        }
        let mut result = std::iter::repeat_with(|| None)
            .take(keys.len())
            .collect::<Vec<_>>();
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
            // Pin empty slots as well as initialized shards. Keep the active
            // read guard until fallback finishes so promotion cannot hide a key.
            for (chunk, output) in keys
                .chunks(helpers::MIGRATION_READ_CHUNK)
                .zip(result.chunks_mut(helpers::MIGRATION_READ_CHUNK))
            {
                let slots = read_lock!(self, LockTarget::Directory, &self.shards, "batch_slots");
                let previous = read_lock!(
                    self,
                    LockTarget::PreviousDirectory,
                    &self.previous_shards,
                    "batch_previous"
                );
                let previous = previous
                    .as_ref()
                    .expect("routing pins the previous directory");
                for (key, out) in chunk.iter().zip(output) {
                    let key: &Q = key.borrow();
                    let hash = self.hasher.hash_one(key);
                    let active;
                    if let Some(shard) = &slots[(hash % slots.len() as u64) as usize] {
                        active = read_lock!(
                            self,
                            LockTarget::Shard((hash % slots.len() as u64) as usize),
                            shard,
                            "batch_get"
                        );
                        if let Some(value) = helpers::lookup(&active, key, hash) {
                            *out = self.tracked_read(key, Some(value), &read);
                            continue;
                        }
                    }
                    let fallback;
                    let value =
                        if let Some(shard) = &previous[(hash % previous.len() as u64) as usize] {
                            fallback = read_lock!(
                                self,
                                LockTarget::PreviousShard((hash % previous.len() as u64) as usize),
                                shard,
                                "batch_get"
                            );
                            helpers::lookup(&fallback, key, hash)
                        } else {
                            None
                        };
                    *out = self.tracked_read(key, value, &read);
                }
            }
            return result;
        }
        // With a single stable shard no routing hashes or position lists
        // are needed. Keep the result buffer outside the shard guard on unwind.
        let count = self.shard_count();
        if count == 1 {
            let shard = read_lock!(self, LockTarget::Directory, &self.shards, "shards")[0].clone();
            let guard = shard
                .as_ref()
                .map(|shard| read_lock!(self, LockTarget::Shard(0), shard, "batch_get"));
            for (key, out) in keys.iter().zip(&mut result) {
                let key: &Q = key.borrow();
                let value = guard.as_ref().and_then(|data| data.get(key));
                *out = self.tracked_read(key, value, &read);
            }
            return result;
        }
        for_batch_shards!(
            self,
            keys,
            read_lock!(self, LockTarget::Directory, &self.shards, "batch_slots"),
            |index, slot, positions| {
                if let Some(shard) = slot {
                    let guard = read_lock!(self, LockTarget::Shard(index), shard, "batch_get");
                    for (position, hash) in positions {
                        let key: &Q = keys[position].borrow();
                        let value = match hash {
                            Some(h) => helpers::lookup(&guard, key, h),
                            None => guard.get(key),
                        };
                        result[position] = self.tracked_read(key, value, &read);
                    }
                } else {
                    #[cfg(feature = "lifecycle")]
                    for (position, _) in positions {
                        self.lifecycle.record_read(keys[position].borrow(), false);
                    }
                }
            }
        );
        result
    }

    /// Retains matching entries in both generations. The predicate must not
    /// call back into this map. Changes are committed per shard.
    pub fn retain<F: Fn(&K, &V) -> bool + Sync + Send>(&self, predicate: F) {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        // Exclusive routing prevents promotion between the two shard sets.
        let _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_retain"
        );
        self.invalidate_points();
        for shard in self.all_shards() {
            let mut guard = helpers::recover(shard.write(), "retain");
            #[cfg(feature = "lifecycle")]
            let ticket = self.lifecycle.mutation();
            let removed = guard.extract_if(|key, value| !predicate(key, value));
            for (key, value) in removed {
                self.record_write(0, 1);
                #[cfg(feature = "lifecycle")]
                {
                    if self.lifecycle.enabled() {
                        retired.push((key, value));
                        self.lifecycle
                            .record_remove(&retired.last().expect("removed pair is retained").0);
                    } else {
                        self.lifecycle.record_remove(&key);
                        drop((key, value));
                    }
                }
                #[cfg(not(feature = "lifecycle"))]
                drop((key, value));
            }
            #[cfg(feature = "lifecycle")]
            ticket.finish();
        }
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        drop(retired);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
    }

    /// Clears both generations, retaining allocated active shards.
    pub fn clear(&self) {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        drop(self.take_all());
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
    }

    pub(crate) fn take_all(&self) -> Vec<(K, V)> {
        // Declare the output first so user destructors run outside the locks
        // even if recording lifecycle metadata panics.
        let mut items = Vec::new();
        let _routing = write_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_drain"
        );
        self.invalidate_points();
        // Point readers have drained. Keep the directory pinned through commit.
        let slots = write_lock!(self, LockTarget::Directory, &self.shards, "drain_directory");
        let mut shards: Vec<_> = slots.iter().flatten().cloned().collect();
        if let Some(previous) = std_read_guard(&self.previous_shards, "drain_sources").as_ref() {
            shards.extend(previous.iter().flatten().cloned());
        }
        items.reserve(self.len());
        // Exclusive routing keeps the prepared allocations unique until drain.
        // A later user Clone panic must not leave a partially emptied map.
        if self.snapshot_mode == SnapshotMode::Cow {
            for shard in &shards {
                let mut guard = helpers::recover(shard.write(), "prepare_drain");
                let _: &mut HashMap<_, _, _> = &mut guard;
            }
        }
        #[cfg(feature = "lifecycle")]
        let ticket = self.lifecycle.mutation();
        for shard in &shards {
            items.extend(helpers::recover(shard.write(), "drain").drain());
        }
        if !items.is_empty() {
            self.record_write(0, items.len());
        }
        *write_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "drain_previous"
        ) = None;
        self.previous_shard_count.store(0, Ordering::Relaxed);
        self.rebalance_tracker.finish();
        #[cfg(feature = "lifecycle")]
        {
            for (key, _) in &items {
                self.lifecycle.record_remove(key);
            }
            ticket.finish();
        }
        items
    }

    fn capture_view_data(
        &self,
        shards: &mut crate::snapshot::ViewShards<K, V, S>,
    ) -> (u64, [usize; 2], usize) {
        let _routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "snapshot_routing"
        );
        let active = read_lock!(
            self,
            LockTarget::Directory,
            &self.shards,
            "snapshot_directory"
        );
        let previous = read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "snapshot_previous_directory"
        );
        let initialized = active.iter().flatten().count()
            + previous
                .as_ref()
                .map_or(0, |slots| slots.iter().flatten().count());
        let mut guards = Vec::with_capacity(initialized);
        for (index, shard) in initialized_slots(&active) {
            let guard = read_lock!(self, LockTarget::Shard(index), shard, "snapshot_shard");
            guards.push((index, guard));
        }
        if let Some(previous) = previous.as_ref() {
            for (index, shard) in initialized_slots(previous) {
                let guard = read_lock!(
                    self,
                    LockTarget::PreviousShard(index),
                    shard,
                    "snapshot_previous_shard"
                );
                guards.push((active.len() + index, guard));
            }
        }
        let epoch = self.current_epoch();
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
    pub fn snapshot_view(&self) -> SnapshotView<K, V, S> {
        let mut shards = crate::snapshot::ViewShards::default();
        let builder = self
            .snapshot_build_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (epoch, counts, len) = self.capture_view_data(&mut shards);
        drop(builder);
        SnapshotView::new(shards, self.hasher.clone(), epoch, counts, len)
    }

    // Callers serialize builders before entering this method. Holding the
    // directory reads freezes lazy slots as well as topology. Once the final
    // ordered shard read is acquired, all maps describe one coherent instant.
    fn collect_into<T, F>(&self, items: &mut Vec<T>, project: F) -> u64
    where
        T: Send,
        F: Fn(&K, &V) -> T + Send + Sync,
    {
        debug_assert!(items.is_empty());
        let _routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "snapshot_routing"
        );
        let active = read_lock!(
            self,
            LockTarget::Directory,
            &self.shards,
            "snapshot_directory"
        );
        let previous = read_lock!(
            self,
            LockTarget::PreviousDirectory,
            &self.previous_shards,
            "snapshot_previous_directory"
        );
        let initialized = active.iter().flatten().count()
            + previous
                .as_ref()
                .map_or(0, |slots| slots.iter().flatten().count());
        let mut guards = Vec::with_capacity(initialized);
        guards.extend(initialized_slots(&active).map(|(_index, shard)| {
            read_lock!(self, LockTarget::Shard(_index), shard, "snapshot_shard")
        }));
        if let Some(previous) = previous.as_ref() {
            guards.extend(initialized_slots(previous).map(|(_index, shard)| {
                read_lock!(
                    self,
                    LockTarget::PreviousShard(_index),
                    shard,
                    "snapshot_previous_shard"
                )
            }));
        }
        let epoch = self.current_epoch();
        let count = guards.iter().map(|guard| guard.len()).sum();
        items.reserve_exact(count);
        #[cfg(feature = "rayon")]
        if count >= 4096 && guards.len() > 1 {
            // The guards outlive all Rayon work, so flatten their borrowed
            // iterators directly without allocating a Vec for each shard.
            items.par_extend(
                guards
                    .par_iter()
                    .flat_map_iter(|guard| guard.iter().map(|(key, value)| project(key, value))),
            );
            return epoch;
        }
        for guard in &guards {
            items.extend(guard.iter().map(|(key, value)| project(key, value)));
        }
        epoch
    }

    fn collect_with<T, F>(&self, project: F) -> Vec<T>
    where
        T: Send,
        F: Fn(&K, &V) -> T + Send + Sync,
    {
        if self.snapshot_mode == SnapshotMode::Cow {
            let view = self.snapshot_view();
            let mut items = Vec::with_capacity(view.len());
            items.extend(view.iter().map(|(key, value)| project(key, value)));
            return items;
        }
        // Declare user-owned output before the gate so serial collection unwind
        // drops its partial values only after releasing the builder.
        let mut items = Vec::new();
        let _builder = self
            .snapshot_build_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.collect_into(&mut items, project);
        items
    }

    // Immutable cached data does not reference either shard directory. A
    // matching epoch is a read linearization point even while a topology-only
    // migration holds routing exclusively. Writers publish before shard unlock.
    fn cached_snapshot(&self) -> Option<CapturedSnapshot<K, V>> {
        if self.snapshot_mode == SnapshotMode::Clone {
            return None;
        }
        // Capturing only an epoch and Arc is a tiny critical section. Serialize
        // that capture instead of contending on both a shared-reader count and
        // the snapshot Arc count across cores; no routing lock is involved.
        let cache = std_write_guard(&self.snapshot_cache, "snapshot_cache_capture");
        let (epoch, data) = cache.as_ref()?;
        (*epoch == self.current_epoch()).then(|| (*epoch, data.clone()))
    }

    fn capture_snapshot(&self) -> CapturedSnapshot<K, V> {
        if let Some(snapshot) = self.cached_snapshot() {
            return snapshot;
        }
        let mut items = Vec::new();
        let mut source_shards = crate::snapshot::ViewShards::default();
        // Coalesce expensive cache misses independently of routing. Acquiring
        // this before routing also prevents queued builders from pinning it.
        let builder = self
            .snapshot_build_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(snapshot) = self.cached_snapshot() {
            return snapshot;
        }
        let epoch = if self.snapshot_mode == SnapshotMode::Cow {
            let (epoch, _, len) = self.capture_view_data(&mut source_shards);
            items.reserve_exact(len);
            // Source Arcs preserve the cut while user Clone runs without map locks.
            items.extend(
                source_shards
                    .values()
                    .flat_map(|shard| shard.iter())
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            epoch
        } else {
            self.collect_into(&mut items, |key, value| (key.clone(), value.clone()))
        };
        let items = Arc::new(items);
        let retired = if self.snapshot_mode != SnapshotMode::Clone {
            std_write_guard(&self.snapshot_cache, "snapshot_cache").replace((epoch, items.clone()))
        } else {
            None
        };
        // A concurrent writer after collection can make this pair obsolete,
        // but its captured epoch ensures no future hit mislabels it as current.
        drop(builder);
        drop(retired);
        (epoch, items)
    }

    /// Returns a stable shared snapshot. Cached/Cow hits validate an immutable
    /// cache without routing access; only missing or stale data needs rebuilding.
    pub fn shared_snapshot(&self) -> Arc<Vec<(K, V)>> {
        self.capture_snapshot().1
    }

    /// Discard an obsolete materialized snapshot without building a replacement.
    /// Returns true if the map released its cached reference. Live views and
    /// caller-owned snapshots remain valid. The last owner runs destructors
    /// synchronously, after releasing the cache lock.
    pub fn release_stale_snapshot(&self) -> bool {
        let retired = std_write_guard(&self.snapshot_cache, "release_stale_snapshot")
            .take_if(|(cached, _)| *cached != self.current_epoch());
        retired.is_some()
    }

    /// Iterates owned key/value copies from a stable snapshot. Cached entries
    /// are cloned after releasing routing; Clone mode moves its newly built Vec.
    pub fn iter(&self) -> impl Iterator<Item = (K, V)> {
        let items = if self.snapshot_mode == SnapshotMode::Clone {
            self.collect_with(|key, value| (key.clone(), value.clone()))
        } else {
            Arc::unwrap_or_clone(self.capture_snapshot().1)
        };
        items.into_iter()
    }

    /// Returns key copies without cloning values.
    pub fn keys(&self) -> impl Iterator<Item = K> {
        self.collect_with(|key, _| key.clone()).into_iter()
    }

    /// Returns value copies without cloning keys.
    pub fn values(&self) -> impl Iterator<Item = V> {
        self.collect_with(|_, value| value.clone()).into_iter()
    }

    /// Executes a pessimistic transaction by locking affected active shards,
    /// then previous shards, in ascending index order. Reads return no values.
    /// User Hash/Eq/Drop implementations must not reenter this map.
    #[cfg(feature = "advanced")]
    pub fn execute_transaction(&self, txn: Transaction<K, V>) -> TransactionResult<()> {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        #[cfg(feature = "lifecycle")]
        let mut retired = Vec::new();
        let mut displaced = None;
        let _routing = read_lock!(
            self,
            LockTarget::Routing,
            &self.routing_lock,
            "routing_transaction"
        );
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
        // Resolve directory handles before holding any shard locks.
        let active: Vec<_> = active_indices
            .iter()
            .map(|&i| self.get_or_init_shard(i))
            .collect();
        let previous: Vec<_> = if previous_count == 0 {
            Vec::new()
        } else {
            let previous_indices = helpers::transaction_indices(&hashes, previous_count);
            let directory = read_lock!(
                self,
                LockTarget::PreviousDirectory,
                &self.previous_shards,
                "previous_shards"
            );
            previous_indices
                .iter()
                .filter_map(|&i| {
                    directory
                        .as_ref()
                        .and_then(|slots| slots[i].clone())
                        .map(|s| (i, s))
                })
                .collect()
        };
        let mut guards: Vec<_> = active
            .iter()
            .zip(&active_indices)
            .map(|(s, &index)| write_lock!(self, LockTarget::Shard(index), s, "transaction"))
            .collect();
        let mut previous_guards: Vec<_> = previous
            .iter()
            .map(|(i, s)| {
                (
                    *i,
                    write_lock!(
                        self,
                        LockTarget::PreviousShard(*i),
                        s,
                        "transaction_previous"
                    ),
                )
            })
            .collect();
        for (op, hash) in txn.ops.into_iter().zip(hashes) {
            let index = (hash % count as u64) as usize;
            let position = active_indices
                .binary_search(&index)
                .expect("locked every routed shard");
            let active = &mut guards[position];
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
                    let mut mutation =
                        ShardMutation::new(active, &self.total_len, &self.write_epoch);
                    self.tracked_insert(&mut mutation, key, value, None, &mut displaced);
                    self.retire_value(
                        displaced.take(),
                        #[cfg(feature = "lifecycle")]
                        &mut retired,
                    );
                }
                TxnOp::Remove(key) => {
                    if active.is_retained() && !active.contains_key(&key) {
                        continue;
                    }
                    let mut mutation =
                        ShardMutation::new(active, &self.total_len, &self.write_epoch);
                    self.tracked_remove(&mut mutation, &key, &mut displaced);
                    self.retire_value(
                        displaced.take(),
                        #[cfg(feature = "lifecycle")]
                        &mut retired,
                    );
                }
            }
        }
        drop(previous_guards);
        drop(guards);
        drop(_routing);
        #[cfg(feature = "lifecycle")]
        self.enforce_eviction_limits();
        TransactionResult::Committed(())
    }

    /// Atomically replaces a matching value. For an absent key, Failure carries
    /// `new` for backward compatibility; it does not indicate a stored value.
    #[cfg(feature = "advanced")]
    pub fn compare_and_swap(&self, key: &K, expected: &V, new: V) -> CasResult<V>
    where
        V: PartialEq,
    {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut displaced = None;
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let hash = self.hasher.hash_one(key);
        let result = if let Some(shard) = self.shard_for_update(key, hash) {
            let mut guard = write_lock!(
                self,
                LockTarget::Shard(self.shard_index(hash)),
                &shard,
                "cas"
            );
            self.promote_previous(key, hash, &mut guard);
            let current = guard.get(key);
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, current.is_some());
            match current {
                Some(current) if current == expected => {
                    let stored_key = key.clone();
                    let stored_value = new.clone();
                    let mut mutation =
                        ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                    self.tracked_insert(
                        &mut mutation,
                        stored_key,
                        stored_value,
                        None,
                        &mut displaced,
                    );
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
        self.enforce_eviction_limits();
        result
    }

    /// Atomically removes a matching value.
    #[cfg(feature = "advanced")]
    pub fn compare_and_remove(&self, key: &K, expected: &V) -> bool
    where
        V: PartialEq,
    {
        #[cfg(feature = "lifecycle")]
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let mut displaced = None;
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let hash = self.hasher.hash_one(key);
        let removed = if let Some(shard) = self.shard_for_update(key, hash) {
            let mut guard = write_lock!(
                self,
                LockTarget::Shard(self.shard_index(hash)),
                &shard,
                "cas_remove"
            );
            self.promote_previous(key, hash, &mut guard);
            let current = guard.get(key);
            #[cfg(feature = "lifecycle")]
            self.lifecycle.record_read(key, current.is_some());
            if current == Some(expected) {
                let mut mutation =
                    ShardMutation::new(&mut guard, &self.total_len, &self.write_epoch);
                self.tracked_remove(&mut mutation, key, &mut displaced);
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
        self.enforce_eviction_limits();
        removed
    }

    /// Returns an immutable shared snapshot tagged with its committed write epoch.
    #[cfg(feature = "advanced")]
    pub fn cow_snapshot(&self) -> CowSnapshot<K, V> {
        let (version, data) = self.capture_snapshot();
        CowSnapshot::from_arc(data, version)
    }

    /// Captures the current data version. Repeated snapshots without writes have
    /// the same version. Historical versions are not retained by the map.
    #[cfg(feature = "advanced")]
    pub fn versioned_snapshot(&self) -> IsolatedSnapshot<K, V> {
        let (version, data) = self.capture_snapshot();
        IsolatedSnapshot::from_arc(version, data)
    }

    /// Returns the current snapshot only when `version` equals its write epoch.
    #[cfg(feature = "advanced")]
    pub fn snapshot_at_version(&self, version: u64) -> Option<IsolatedSnapshot<K, V>> {
        if version != self.current_epoch() {
            return None;
        }
        let (captured, data) = self.capture_snapshot();
        (version == captured).then(|| IsolatedSnapshot::from_arc(captured, data))
    }

    /// Return active shard totals for the current generation, ordered by slot.
    /// Use [`Self::lock_profile_details`] for routing, directories and hold times.
    #[cfg(feature = "advanced")]
    pub fn lock_profiles(&self) -> Vec<LockProfile> {
        self.profiling
            .summary(self.rebalance_tracker.generation.load(Ordering::Relaxed))
    }

    /// Return a best-effort snapshot of released locks in the latest two layouts.
    /// Captures foreground key, batch, snapshot and transaction operations and
    /// online migration. Cache, policy metadata and worker coordination locks
    /// are excluded. See [`LockProfileDetail`] for timing and cancellation rules.
    #[cfg(feature = "advanced")]
    pub fn lock_profile_details(&self) -> Vec<LockProfileDetail> {
        self.profiling
            .details(self.rebalance_tracker.generation.load(Ordering::Relaxed))
    }

    /// Aggregate waits and recording costs across shards, with at most
    /// twenty rows for two generations, five lock classes and two modes.
    #[cfg(feature = "advanced")]
    pub fn lock_wait_breakdown(&self) -> Vec<LockWaitBreakdown> {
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

    /// Returns active shard distribution statistics. During migration, entries
    /// still in the previous generation are excluded from active utilization.
    pub fn shard_stats(&self) -> ShardStats {
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let slots = read_lock!(self, LockTarget::Directory, &self.shards, "shards");
        let mut initialized = 0;
        let mut empty = 0;
        let mut max_load = 0;
        let mut entries = 0;
        for shard in slots.iter().flatten() {
            let load = helpers::recover(shard.read(), "stats").len();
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

    /// Returns active shard allocation percentage.
    pub fn shard_utilization(&self) -> f64 {
        let (initialized, total) = self.initialized_shard_counts();
        (initialized as f64 / total as f64) * 100.0
    }

    /// Returns active shard lengths and capacities.
    #[cfg(feature = "lifecycle")]
    pub fn per_shard_load(&self) -> Vec<PerShardLoad> {
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        read_lock!(self, LockTarget::Directory, &self.shards, "shards")
            .iter()
            .enumerate()
            .filter_map(|(index, s)| {
                s.as_ref().map(|s| {
                    let guard = helpers::recover(s.read(), "stats");
                    PerShardLoad {
                        shard_idx: index,
                        entry_count: guard.len(),
                        capacity: guard.capacity(),
                    }
                })
            })
            .collect()
    }

    /// Returns allocation statistics including previous-generation shards.
    #[cfg(feature = "lifecycle")]
    pub fn memory_stats(&self) -> MemoryStats {
        let _routing = read_lock!(self, LockTarget::Routing, &self.routing_lock, "routing");
        let shards = self.all_shards();
        let mut total_capacity = 0;
        let mut total_entries = 0;
        for shard in &shards {
            let guard = helpers::recover(shard.read(), "stats");
            total_capacity += guard.capacity();
            total_entries += guard.len();
        }
        MemoryStats {
            shards_allocated: shards.len(),
            total_capacity,
            load_factor: if total_capacity == 0 {
                0.0
            } else {
                total_entries as f64 / total_capacity as f64
            },
        }
    }

    /// Drains both generations while excluding concurrent map operations.
    #[cfg(feature = "lifecycle")]
    pub fn drain(&self) -> DrainIterator<K, V> {
        let _unwind = eviction_impl::OperationUnwind::new(&self.lifecycle);
        let items = self.take_all();
        self.enforce_eviction_limits();
        DrainIterator { items, index: 0 }
    }
}
