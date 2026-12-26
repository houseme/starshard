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

use crate::core::{capped_shard_count, std_read_guard, std_write_guard};
use crate::{EvictionError, EvictionOptions};
use hashbrown::HashMap;
mod capacity;
use capacity::{History, Listener, Removals};
pub use capacity::{RemovalCause, TtlStats};
use rustc_hash::FxBuildHasher;
use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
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

struct Record<V> {
    event: Event,
    value: V,
}

struct Bucket<K, V> {
    entries: HashMap<Arc<K>, Record<V>, FxBuildHasher>,
    deadlines: BTreeMap<Event, Arc<K>>,
    history: Option<Box<History>>,
}

impl<K, V> Default for Bucket<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::with_hasher(FxBuildHasher),
            deadlines: BTreeMap::new(),
            history: None,
        }
    }
}

type SharedState<K, V, L> = Arc<State<K, V, L>>;

struct State<K, V, L> {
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

    fn global_limits(&self) -> bool {
        self.options
            .as_ref()
            .is_some_and(|o| o.config().max_entries.is_some() || o.memory_budget().is_some())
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
    fn get(&self, key: &K, now: Instant) -> Option<&V> {
        self.entries
            .get(key)
            .filter(|e| now < e.event.0)
            .map(|e| &e.value)
    }

    fn insert(
        &mut self,
        key: K,
        value: V,
        deadline: Instant,
        version: &AtomicU64,
        usage: Option<(u64, usize)>,
    ) -> Option<(Arc<K>, Record<V>)> {
        let entry = self.entries.entry(Arc::new(key));
        let key = entry.key().clone();
        let event = (deadline, version.fetch_add(1, Ordering::Relaxed));
        let record = Record { event, value };
        let old = match entry {
            hashbrown::hash_map::Entry::Occupied(mut entry) => {
                let previous = entry.insert(record);
                let old_key = self
                    .deadlines
                    .remove(&previous.event)
                    .expect("one timer per record");
                Some((old_key, previous))
            }
            hashbrown::hash_map::Entry::Vacant(entry) => {
                entry.insert(record);
                None
            }
        };
        if let Some((stamp, weight)) = usage {
            self.history.get_or_insert_with(Default::default).write(
                old.as_ref().map(|(_, r)| r.event.1),
                event.1,
                stamp,
                weight,
            );
        }
        self.deadlines.insert(event, key);
        old
    }

    fn detach(&mut self, key: &K) -> Option<(Arc<K>, V)> {
        let (key, record) = self.entries.remove_entry(key)?;
        self.deadlines.remove(&record.event);
        if let Some(history) = &mut self.history {
            history.remove(record.event.1);
        }
        Some((key, record.value))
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
        /// background_enabled to false. Global limits require locking all shards in order.
        /// A per-shard limit alone requires only the target shard.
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

/// Synchronous TTL map. Clones share data, capacity, notifications and cleanup progress.
#[derive(Clone)]
pub struct TtlMap<K, V> {
    inner: SharedState<K, V, RwLock<Bucket<K, V>>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlMap<K, V> {
    ttl_configuration!();

    /// Insert with a relative TTL. Overflow leaves the old entry unchanged.
    pub fn insert(&self, key: K, value: V, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        if !self.inner.global_limits() {
            let mut shard = std_write_guard(self.inner.shard(&key), "ttl_write");
            return retired.insert(std::slice::from_mut(&mut shard), key, value, ttl);
        }
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(std_write_guard(slot, "ttl_write"));
        }
        retired.insert(&mut guards, key, value, ttl)
    }

    /// Read a live value without changing its deadline.
    pub fn get(&self, key: &K) -> Option<V> {
        if self.inner.options.is_none() {
            return std_read_guard(self.inner.shard(key), "ttl_read")
                .get(key, (self.inner.clock)())
                .cloned();
        }
        let mut retired = Removals::new(&self.inner);
        let mut bucket = std_write_guard(self.inner.shard(key), "ttl_write");
        retired
            .read(&mut bucket, key, None, true, V::clone)
            .expect("no deadline change")
    }

    /// Renew a live entry without reading its value or affecting rank.
    pub fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = std_write_guard(self.inner.shard(key), "ttl_write");
        Ok(retired
            .read(&mut bucket, key, Some(ttl), false, |_| ())?
            .is_some())
    }

    /// Atomically read and renew a live entry for sliding expiration.
    pub fn get_and_refresh(&self, key: &K, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = std_write_guard(self.inner.shard(key), "ttl_write");
        retired.read(&mut bucket, key, Some(ttl), true, V::clone)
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
        if !self.inner.global_limits() {
            let mut shard = self.inner.shard(&key).write().await;
            return retired.insert(std::slice::from_mut(&mut shard), key, value, ttl);
        }
        let mut guards = Vec::with_capacity(self.inner.slots.len());
        for slot in &self.inner.slots {
            guards.push(slot.write().await);
        }
        retired.insert(&mut guards, key, value, ttl)
    }

    /// Read a live value without changing its deadline.
    pub async fn get(&self, key: &K) -> Option<V> {
        if self.inner.options.is_none() {
            return self
                .inner
                .shard(key)
                .read()
                .await
                .get(key, (self.inner.clock)())
                .cloned();
        }
        let mut retired = Removals::new(&self.inner);
        let mut bucket = self.inner.shard(key).write().await;
        retired
            .read(&mut bucket, key, None, true, V::clone)
            .expect("no deadline change")
    }

    /// Renew a live entry without reading its value or affecting rank.
    pub async fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut retired = Removals::new(&self.inner);
        let mut bucket = self.inner.shard(key).write().await;
        Ok(retired
            .read(&mut bucket, key, Some(ttl), false, |_| ())?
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
        retired.read(&mut bucket, key, Some(ttl), true, V::clone)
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
