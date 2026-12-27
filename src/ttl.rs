//! Fixed-layout expiring maps. Each shard owns its data and deadline index
//! under one lock. Ordinary Starshard maps carry no TTL metadata.
//!
//! An entry is visible strictly before its deadline. Reads and snapshots hide
//! expired values even if cleanup never runs. For sliding expiration use
//! `get_and_refresh`. Renewals replace one index entry, so a stale deadline
//! cannot remove a later incarnation. Drive `clean_expired` periodically for
//! physical reclamation. There are no implicit worker threads or timers.
//!
//! Keys use the same fast, predictable hasher as the default map. Use trusted
//! keys. Clocks and user trait implementations run under shard locks and must
//! be short and non-reentrant.
//!
//! ```
//! use starshard::ttl::TtlMap;
//! use std::time::Duration;
//!
//! let sessions = TtlMap::new(16);
//! sessions.insert(42, "active", Duration::from_secs(60))?;
//! assert_eq!(sessions.get(&42), Some("active"));
//! # Ok::<(), starshard::ttl::DeadlineOverflow>(())
//! ```

use crate::core::types::{ShardTable, TableHasher, table_hash};
use crate::core::{capped_shard_count, std_read_guard, std_write_guard};
use crate::{EvictionError, EvictionOptions};
use hashbrown::{HashMap, hash_map::RawEntryMut};
mod capacity;
mod index;
use capacity::{Access, Listener, Removals, Write};
pub use capacity::{RemovalCause, TtlMetadata, TtlStats};
use index::{Index, Sketch, Usage};
use rustc_hash::FxBuildHasher;
use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Adding a TTL to the current time would exceed the platform's Instant range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeadlineOverflow;

impl std::fmt::Display for DeadlineOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TTL deadline exceeds the representable time range")
    }
}

impl std::error::Error for DeadlineOverflow {}

/// A stable cut of the live entries. Compare both time and version when
/// determining whether another cut can have different contents.
#[derive(Clone, Debug)]
pub struct TtlSnapshot<K, V> {
    /// Inserts and physical removals advance this counter. Renewal also
    /// advances it on maps without capacity tracking.
    /// Time passing alone does not change it.
    pub version: u64,
    /// One clock reading taken while every shard is read-locked.
    pub captured_at: Instant,
    /// Live key/value pairs in unspecified order.
    pub entries: Vec<(K, V)>,
}

// The mutation sequence breaks ties when many entries have identical deadlines.
type Event = (Instant, u64);

type RetiredRecord<K, V> = (Arc<K>, Record<V>);

struct Record<V> {
    event: Event,
    value: V,
}

pub(crate) struct Bucket<K, V> {
    entries: ShardTable<Arc<K>, Record<V>, FxBuildHasher>,
    deadlines: BTreeMap<Event, Arc<K>>,
    slot: usize,
}

impl<K, V> Default for Bucket<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::with_hasher(TableHasher(FxBuildHasher)),
            deadlines: BTreeMap::new(),
            slot: 0,
        }
    }
}

type SharedState<K, V, L> = Arc<State<K, V, L>>;

pub(crate) struct State<K, V, L> {
    indexes: Box<[Mutex<Index>]>,
    idle: Option<Duration>,
    rejected: AtomicU64,
    options: Option<EvictionOptions<K, V>>,
    sequence: AtomicU64,
    listener: RwLock<Option<Listener<K, V>>>,
    callback_panics: AtomicU64,
    expired: AtomicU64,
    evicted: AtomicU64,
    removed: AtomicU64,
    slots: Box<[L]>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    version: AtomicU64,
    cursor: AtomicUsize,
}

impl<K: Hash + Eq, V, L> State<K, V, L> {
    fn new(shards: usize, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self
    where
        L: Default,
    {
        let count = capped_shard_count(shards, crate::MAX_SHARDS);
        Self {
            options: None,
            indexes: Box::default(),
            idle: None,
            rejected: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            listener: RwLock::new(None),
            callback_panics: AtomicU64::new(0),
            expired: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            removed: AtomicU64::new(0),
            slots: std::iter::repeat_with(L::default).take(count).collect(),
            clock: Box::new(clock),
            version: AtomicU64::new(0),
            cursor: AtomicUsize::new(0),
        }
    }

    fn shard(&self, key: &K) -> &L {
        &self.slots[(FxBuildHasher.hash_one(key) % self.slots.len() as u64) as usize]
    }

    fn index(&self, slot: usize) -> Option<MutexGuard<'_, Index>> {
        if self.indexes.is_empty() {
            return None;
        }
        Some(
            self.indexes[slot % self.indexes.len()]
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn next_slot(&self) -> &L {
        &self.slots[self.cursor.fetch_add(1, Ordering::Relaxed) % self.slots.len()]
    }

    fn snapshot<'a>(&self, buckets: impl Iterator<Item = &'a Bucket<K, V>>) -> TtlSnapshot<K, V>
    where
        K: Clone + 'a,
        V: Clone + 'a,
    {
        let captured_at = (self.clock)();
        let version = self.version.load(Ordering::Relaxed);
        let entries = buckets
            .flat_map(|bucket| bucket.entries.iter())
            .filter(|(_, entry)| captured_at < entry.event.0)
            .map(|(key, entry)| (key.as_ref().clone(), entry.value.clone()))
            .collect();
        TtlSnapshot {
            version,
            captured_at,
            entries,
        }
    }
}

impl<K: Eq + Hash, V> Bucket<K, V> {
    fn record(&self, key: &K, hash: u64) -> Option<&Record<V>> {
        self.entries
            .raw_entry()
            .from_key_hashed_nocheck(table_hash(hash), key)
            .map(|(_, record)| record)
    }

    fn get(&self, key: &K, hash: u64, now: Instant) -> Option<&V> {
        self.record(key, hash)
            .filter(|e| now < e.event.0)
            .map(|e| &e.value)
    }

    fn insert(
        &mut self,
        key: K,
        value: V,
        hash: u64,
        deadline: Instant,
        version: &AtomicU64,
    ) -> (Event, Option<RetiredRecord<K, V>>) {
        // Every TTL bucket uses FxBuildHasher. Reuse the route hash even
        // on insertion and allocate a shared key only for a vacant slot.
        let hash = table_hash(hash);
        let entry = self
            .entries
            .raw_entry_mut()
            .from_key_hashed_nocheck(hash, &key);
        let stored = match &entry {
            RawEntryMut::Occupied(entry) => {
                drop(key);
                entry.key().clone()
            }
            RawEntryMut::Vacant(_) => Arc::new(key),
        };
        let event = (deadline, version.fetch_add(1, Ordering::Relaxed));
        let record = Record { event, value };
        let old = match entry {
            RawEntryMut::Occupied(mut entry) => {
                let previous = entry.insert(record);
                let old_key = self
                    .deadlines
                    .remove(&previous.event)
                    .expect("one timer per record");
                Some((old_key, previous))
            }
            RawEntryMut::Vacant(entry) => {
                entry.insert_hashed_nocheck(hash, stored.clone(), record);
                None
            }
        };
        self.deadlines.insert(event, stored);
        (event, old)
    }

    fn detach(&mut self, key: &K) -> Option<RetiredRecord<K, V>> {
        let (key, record) = self.entries.remove_entry(key)?;
        self.deadlines.remove(&record.event);
        Some((key, record))
    }
}

// Both lock backends share construction and callback ownership.
macro_rules! ttl_configuration {
    () => {
        /// Create a map using the system monotonic clock.
        pub fn new(shards: usize) -> Self {
            Self::with_clock(shards, Instant::now)
        }

        /// Supply a monotonic clock shared across map clones.
        pub fn with_clock(
            shards: usize,
            clock: impl Fn() -> Instant + Send + Sync + 'static,
        ) -> Self {
            Self {
                inner: Arc::new(State::new(shards, clock)),
            }
        }

        /// Combine per-entry deadlines with manual capacity options. Set
        /// background_enabled to false. Global writes lock the target, expired slots
        /// and potential victim slots in ascending order.
        pub fn try_with_eviction(
            shards: usize,
            options: EvictionOptions<K, V>,
        ) -> Result<Self, EvictionError> {
            Self::try_with_clock_and_eviction(shards, Instant::now, options)
        }

        /// Configure capacity and a shared monotonic clock. Bounded maps retire
        /// expired keys on point access. Refresh changes only the deadline, except
        /// for zero TTL which immediately retires the record. A read also updates
        /// LRU/LFU history. No background task is started.
        pub fn try_with_clock_and_eviction(
            shards: usize,
            clock: impl Fn() -> Instant + Send + Sync + 'static,
            options: EvictionOptions<K, V>,
        ) -> Result<Self, EvictionError> {
            options.validate()?;
            if options.config().background_enabled {
                return Err(EvictionError::BackgroundNotAllowed);
            }
            let mut state = State::new(shards, clock);
            let domains =
                if options.config().max_entries.is_some() || options.memory_budget().is_some() {
                    1
                } else {
                    state.slots.len()
                };
            state.indexes = std::iter::repeat_with(Mutex::default)
                .take(domains)
                .collect();
            state.options = Some(options);
            Ok(Self {
                inner: Arc::new(state),
            })
        }

        /// Install a shared post-unlock listener. Panics are isolated. Concurrent
        /// calls may interleave. Avoid recursive removals and strong reference cycles.
        pub fn set_removal_callback(
            &self,
            callback: impl Fn(&K, &V, RemovalCause) + Send + Sync + 'static,
        ) {
            let retired =
                std_write_guard(&self.inner.listener, "ttl_listener").replace(Arc::new(callback));
            drop(retired);
        }

        /// Uninstall the listener. In-flight callbacks can still complete.
        pub fn clear_removal_callback(&self) {
            let retired = std_write_guard(&self.inner.listener, "ttl_listener").take();
            drop(retired);
        }
    };
}

pub(crate) type PendingRemovals<'a, K, V> = Removals<'a, K, V, RwLock<Bucket<K, V>>>;

/// Synchronous TTL map. Clones share data, capacity, notifications and cleanup progress.
#[derive(Clone)]
pub struct TtlMap<K, V> {
    inner: SharedState<K, V, RwLock<Bucket<K, V>>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlMap<K, V> {
    ttl_configuration!();

    /// Insert with a relative TTL. Overflow leaves the old entry unchanged.
    pub fn insert(&self, key: K, value: V, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let hash = FxBuildHasher.hash_one(&key);
        self.insert_deferred(key, value, hash, ttl, false, &mut self.pending())
    }

    pub(crate) fn configure_loading(&mut self, idle: Option<Duration>, width: Option<usize>) {
        let state = Arc::get_mut(&mut self.inner).expect("private new map");
        state.idle = idle;
        if let Some(width) = width {
            let per_domain = width.div_ceil(state.indexes.len());
            let options = state.options.as_ref().unwrap();
            let config = options.config();
            let capacity = config
                .max_entries
                .or(config.max_items_per_shard)
                .unwrap_or(per_domain);
            for index in &mut state.indexes {
                index.get_mut().unwrap().admission = Some(Sketch::new(
                    per_domain,
                    capacity,
                    options.memory_budget().is_some(),
                ));
            }
        }
    }

    pub(crate) fn remove_deferred(
        &self,
        key: &K,
        retired: &mut PendingRemovals<'_, K, V>,
    ) -> Option<V> {
        retired.remove(
            &mut *std_write_guard(self.inner.shard(key), "ttl_remove"),
            key,
        );
        retired.explicit_value().cloned()
    }

    pub(crate) fn pending(&self) -> PendingRemovals<'_, K, V> {
        Removals::new(&self.inner)
    }

    pub(crate) fn insert_deferred(
        &self,
        key: K,
        value: V,
        hash: u64,
        ttl: Duration,
        admission: bool,
        retired: &mut PendingRemovals<'_, K, V>,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let request = Write::new(&self.inner, key, value, hash, ttl, admission);
        let slot = request.slot;
        let mut input = Some(request);
        let mut required = std::collections::BTreeSet::new();
        // Avoid heap buffers on an ordinary single-shard commit.
        {
            let mut guard = std_write_guard(&self.inner.slots[slot], "ttl_write");
            let result = retired.attempt(
                std::slice::from_mut(&mut guard),
                &[slot],
                &mut required,
                &mut input,
            )?;
            if input.is_none() {
                return Ok(result);
            }
        }
        let mut slots = vec![slot];
        loop {
            slots.extend(std::mem::take(&mut required));
            slots.sort_unstable();
            let mut guards = Vec::with_capacity(slots.len());
            for &slot in &slots {
                guards.push(std_write_guard(&self.inner.slots[slot], "ttl_write"));
            }
            let result = retired.attempt(&mut guards, &slots, &mut required, &mut input)?;
            if input.is_none() {
                return Ok(result);
            }
        }
    }

    /// Inspect a live value under a shared lock. Does not renew, record
    /// demand, or physically retire an expired entry.
    pub fn peek(&self, key: &K) -> Option<V> {
        let hash = FxBuildHasher.hash_one(key);
        let slot = (hash % self.inner.slots.len() as u64) as usize;
        std_read_guard(&self.inner.slots[slot], "ttl_peek")
            .get(key, hash, (self.inner.clock)())
            .cloned()
    }

    /// Read a live value without changing its deadline.
    pub fn get(&self, key: &K) -> Option<V> {
        if self.inner.options.is_none() {
            return self.peek(key);
        }
        self.get_deferred(key, FxBuildHasher.hash_one(key), false, &mut self.pending())
    }

    pub(crate) fn get_deferred(
        &self,
        key: &K,
        hash: u64,
        sample: bool,
        retired: &mut PendingRemovals<'_, K, V>,
    ) -> Option<V> {
        let slot = (hash % self.inner.slots.len() as u64) as usize;
        let mut bucket = std_write_guard(&self.inner.slots[slot], "ttl_write");
        retired
            .read(&mut bucket, key, Access::Lookup { hash, sample }, V::clone)
            .expect("no deadline change")
    }

    /// Renew a live entry without reading its value or affecting rank.
    pub fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = std_write_guard(self.inner.shard(key), "ttl_write");
        Ok(retired
            .read(&mut bucket, key, Access::Renew { ttl, read: false }, |_| ())?
            .is_some())
    }

    /// Atomically read and renew a live entry for sliding expiration.
    pub fn get_and_refresh(&self, key: &K, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = std_write_guard(self.inner.shard(key), "ttl_write");
        retired.read(
            &mut bucket,
            key,
            Access::Renew { ttl, read: true },
            V::clone,
        )
    }

    /// Remove the record, returning its value only if still live.
    pub fn remove(&self, key: &K) -> Option<V> {
        let mut retired = Removals::new(&self.inner);
        retired.remove(
            &mut *std_write_guard(self.inner.shard(key), "ttl_write"),
            key,
        );
        retired.finish_remove()
    }

    /// Reclaim expired records, charging one unit per removal or idle shard.
    /// The shared cursor moves forward even when a call returns zero.
    pub fn clean_expired(&self, budget: usize) -> usize {
        let mut retired = Removals::new(&self.inner);
        let mut remaining = budget;
        for _ in 0..budget.min(self.inner.slots.len()) {
            let before = retired.len();
            let mut shard = std_write_guard(self.inner.next_slot(), "ttl_write");
            if !shard.deadlines.is_empty() {
                retired.clean(&mut shard, remaining, (self.inner.clock)());
            }
            remaining -= (retired.len() - before).max(1);
            if remaining == 0 {
                break;
            }
        }
        retired.len()
    }

    /// Remove every physical entry and reset admission history. The return
    /// count includes expired records. Listeners run after unlocking.
    pub fn clear(&self) -> usize {
        self.clear_deferred(&mut self.pending())
    }

    pub(crate) fn clear_deferred(&self, events: &mut PendingRemovals<'_, K, V>) -> usize {
        let mut slots: Vec<_> = self
            .inner
            .slots
            .iter()
            .map(|slot| std_write_guard(slot, "ttl_clear"))
            .collect();
        events.clear(&mut slots)
    }

    /// Inspect structural storage under shared bucket locks.
    pub fn metadata(&self) -> TtlMetadata {
        let guards: Vec<_> = self
            .inner
            .slots
            .iter()
            .map(|slot| std_read_guard(slot, "ttl_metadata"))
            .collect();
        self.inner.metadata(guards.iter().map(|g| &**g))
    }

    /// Capture physical occupancy and counters in shard order.
    pub fn ttl_stats(&self) -> TtlStats {
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(std_read_guard(slot, "ttl_read"));
        }
        self.inner.stats(guards.iter().map(|g| &**g))
    }

    /// Capture live entries at one instant without changing ranking or expiry.
    pub fn snapshot(&self) -> TtlSnapshot<K, V> {
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(std_read_guard(slot, "ttl_read"));
        }
        self.inner.snapshot(guards.iter().map(|g| &**g))
    }
}

#[cfg(feature = "async")]
/// Tokio TTL map. Clones share data, capacity, notifications and cleanup progress.
#[derive(Clone)]
pub struct AsyncTtlMap<K, V> {
    inner: SharedState<K, V, tokio::sync::RwLock<Bucket<K, V>>>,
}

#[cfg(feature = "async")]
impl<K: Eq + Hash + Clone, V: Clone> AsyncTtlMap<K, V> {
    ttl_configuration!();

    /// Insert with a relative TTL. Overflow leaves the old entry unchanged.
    pub async fn insert(
        &self,
        key: K,
        value: V,
        ttl: Duration,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let admission = false;
        let hash = FxBuildHasher.hash_one(&key);
        let request = Write::new(&self.inner, key, value, hash, ttl, admission);
        let slot = request.slot;
        let mut input = Some(request);
        let mut required = std::collections::BTreeSet::new();
        // Avoid heap buffers on an ordinary single-shard commit.
        {
            let mut guard = self.inner.slots[slot].write().await;
            let result = retired.attempt(
                std::slice::from_mut(&mut guard),
                &[slot],
                &mut required,
                &mut input,
            )?;
            if input.is_none() {
                return Ok(result);
            }
        }
        let mut slots = vec![slot];
        loop {
            slots.extend(std::mem::take(&mut required));
            slots.sort_unstable();
            let mut guards = Vec::with_capacity(slots.len());
            for &slot in &slots {
                guards.push(self.inner.slots[slot].write().await);
            }
            let result = retired.attempt(&mut guards, &slots, &mut required, &mut input)?;
            if input.is_none() {
                return Ok(result);
            }
        }
    }

    /// Inspect a live value under a shared lock without changing
    /// expiration, recording demand, or retiring a record.
    pub async fn peek(&self, key: &K) -> Option<V> {
        let hash = FxBuildHasher.hash_one(key);
        let slot = (hash % self.inner.slots.len() as u64) as usize;
        self.inner.slots[slot]
            .read()
            .await
            .get(key, hash, (self.inner.clock)())
            .cloned()
    }

    /// Read a live value without changing its deadline.
    pub async fn get(&self, key: &K) -> Option<V> {
        if self.inner.options.is_none() {
            return self.peek(key).await;
        }
        let hash = FxBuildHasher.hash_one(key);
        let slot = (hash % self.inner.slots.len() as u64) as usize;
        let mut retired = Removals::new(&self.inner);
        let mut bucket = self.inner.slots[slot].write().await;
        retired
            .read(
                &mut bucket,
                key,
                Access::Lookup {
                    hash,
                    sample: false,
                },
                V::clone,
            )
            .expect("no deadline change")
    }

    /// Renew a live entry without reading its value or affecting rank.
    pub async fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = self.inner.shard(key).write().await;
        Ok(retired
            .read(&mut bucket, key, Access::Renew { ttl, read: false }, |_| ())?
            .is_some())
    }

    /// Atomically read and renew a live entry for sliding expiration.
    pub async fn get_and_refresh(
        &self,
        key: &K,
        ttl: Duration,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = self.inner.shard(key).write().await;
        retired.read(
            &mut bucket,
            key,
            Access::Renew { ttl, read: true },
            V::clone,
        )
    }

    /// Remove the record, returning its value only if still live.
    pub async fn remove(&self, key: &K) -> Option<V> {
        let mut retired = Removals::new(&self.inner);
        retired.remove(&mut *self.inner.shard(key).write().await, key);
        retired.finish_remove()
    }

    /// Reclaim expired records, charging one unit per removal or idle shard.
    /// The shared cursor moves forward even when a call returns zero.
    pub async fn clean_expired(&self, budget: usize) -> usize {
        let mut retired = Removals::new(&self.inner);
        let mut remaining = budget;
        for _ in 0..budget.min(self.inner.slots.len()) {
            let before = retired.len();
            let mut shard = self.inner.next_slot().write().await;
            if !shard.deadlines.is_empty() {
                retired.clean(&mut shard, remaining, (self.inner.clock)());
            }
            remaining -= (retired.len() - before).max(1);
            if remaining == 0 {
                break;
            }
        }
        retired.len()
    }

    /// Remove every physical entry, including expired records. Cancellation
    /// while waiting for locks leaves data and policy history intact.
    pub async fn clear(&self) -> usize {
        let mut events = Removals::new(&self.inner);
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(slot.write().await);
        }
        events.clear(&mut guards)
    }

    /// Inspect structural storage under shared bucket locks.
    pub async fn metadata(&self) -> TtlMetadata {
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(slot.read().await);
        }
        self.inner.metadata(guards.iter().map(|g| &**g))
    }

    /// Capture physical occupancy and counters in shard order.
    pub async fn ttl_stats(&self) -> TtlStats {
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(slot.read().await);
        }
        self.inner.stats(guards.iter().map(|g| &**g))
    }

    /// Capture live entries at one instant without changing ranking or expiry.
    pub async fn snapshot(&self) -> TtlSnapshot<K, V> {
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(slot.read().await);
        }
        self.inner.snapshot(guards.iter().map(|g| &**g))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cancelling_bulk_clear_before_last_slot_preserves_all_records() {
        use std::task::{Context, Waker};
        let map = AsyncTtlMap::new(4);
        for key in 0..32 {
            map.insert(key, key, Duration::from_secs(60)).await.unwrap();
        }
        let before = map.snapshot().await.version;
        {
            let _held = map.inner.slots[3].write().await;
            let mut clear = std::pin::pin!(map.clear());
            assert!(
                clear
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(map.metadata().await.entries, 32);
        assert_eq!(map.snapshot().await.version, before);
        assert_eq!(map.clear().await, 32);
        assert_eq!(map.snapshot().await.version, before + 32);
        assert_eq!(map.metadata().await.entries, 0);
    }

    #[test]
    fn refresh_and_replacement_never_accumulate_stale_timers() {
        let now = Instant::now();
        let map = TtlMap::with_clock(1, move || now);
        for i in 1..=4096 {
            map.insert("k", i, Duration::from_secs(i)).unwrap();
            assert!(map.refresh(&"k", Duration::from_secs(i + 1)).unwrap());
        }
        {
            let guard = map.inner.slots[0].read().unwrap();
            assert_eq!(guard.deadlines.len(), 1);
            let (event, key) = guard.deadlines.first_key_value().unwrap();
            assert_eq!(event.0, now + Duration::from_secs(4097));
            assert_eq!(guard.entries[key].event, *event);
        }
        assert_eq!(map.remove(&"k"), Some(4096));
        assert!(map.inner.slots[0].read().unwrap().deadlines.is_empty());
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn global_insert_needs_only_target_and_actual_victims() {
        let options = EvictionOptions::new(crate::EvictionConfig {
            background_enabled: false,
            max_entries: Some(2),
            ..Default::default()
        });
        let map = AsyncTtlMap::try_with_eviction(4, options).unwrap();
        let key = |idx| {
            (0u64..128)
                .find(|key| std::ptr::eq(map.inner.shard(key), &map.inner.slots[idx]))
                .unwrap()
        };
        let held = map.inner.slots[3].write().await;
        for i in 0..3 {
            let mut write = std::pin::pin!(map.insert(key(i), i, Duration::from_secs(60)));
            assert_eq!(
                write
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
                std::task::Poll::Ready(Ok(None))
            );
        }
        drop(held);
        assert_eq!(map.get(&key(0)).await, None);
        assert_eq!(map.ttl_stats().await.evicted, 1);
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cancelled_bounded_insert_has_no_partial_expiry_or_weight_updates() {
        let options = EvictionOptions::new(crate::EvictionConfig {
            background_enabled: false,
            max_entries: Some(1),
            ..Default::default()
        })
        .with_memory_budget(3, |_: &u64, v: &usize| *v);
        let map = AsyncTtlMap::try_with_eviction(2, options).unwrap();
        map.insert(1, 3, Duration::from_secs(60)).await.unwrap();
        let blocked = map.inner.slots[1].read().await;
        let mut write = Box::pin(map.insert(2, 2, Duration::from_secs(60)));
        assert!(
            write
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        drop(write);
        drop(blocked);
        let stats = map.ttl_stats().await;
        assert_eq!(
            (stats.entries, stats.estimated_weight, stats.evicted),
            (1, 3, 0)
        );
        assert_eq!(map.snapshot().await.version, 1);
        assert_eq!(map.get(&1).await, Some(3));
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cancelling_between_shards_commits_only_complete_removals() {
        let map = AsyncTtlMap::new(2);
        for index in 0..2 {
            let key = (0..100)
                .find(|key| std::ptr::eq(map.inner.shard(key), &map.inner.slots[index]))
                .unwrap();
            map.insert(key, key, Duration::ZERO).await.unwrap();
        }
        let blocked = map.inner.slots[1].read().await;
        let mut cleanup = Box::pin(map.clean_expired(2));
        assert!(
            cleanup
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        drop(cleanup);
        drop(blocked);
        let first = map.inner.slots[0].try_read().unwrap();
        assert!(first.entries.is_empty() && first.deadlines.is_empty());
        drop(first);
        assert_eq!(map.snapshot().await.version, 3);
        assert_eq!(map.clean_expired(2).await, 1);
        assert_eq!(map.snapshot().await.version, 4);
    }
}
