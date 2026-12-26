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
use hashbrown::HashMap;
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
    /// Mutation counter. Inserts, renewals and physical removals advance it.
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
}

impl<K, V> Default for Bucket<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::with_hasher(FxBuildHasher),
            deadlines: BTreeMap::new(),
        }
    }
}

struct State<L> {
    slots: Box<[L]>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    version: AtomicU64,
    cursor: AtomicUsize,
}

impl<L> State<L> {
    fn new(shards: usize, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self
    where
        L: Default,
    {
        let count = capped_shard_count(shards, crate::MAX_SHARDS);
        Self {
            slots: std::iter::repeat_with(L::default).take(count).collect(),
            clock: Box::new(clock),
            version: AtomicU64::new(0),
            cursor: AtomicUsize::new(0),
        }
    }

    fn shard<K: Hash>(&self, key: &K) -> &L {
        &self.slots[(FxBuildHasher.hash_one(key) % self.slots.len() as u64) as usize]
    }

    fn next_slot(&self) -> &L {
        &self.slots[self.cursor.fetch_add(1, Ordering::Relaxed) % self.slots.len()]
    }

    fn snapshot<'a, K: Clone + 'a, V: Clone + 'a>(
        &self,
        buckets: impl Iterator<Item = &'a Bucket<K, V>>,
    ) -> TtlSnapshot<K, V> {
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
        ttl: Duration,
        now: Instant,
        version: &AtomicU64,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let deadline = now.checked_add(ttl).ok_or(DeadlineOverflow)?;
        let entry = self.entries.entry(Arc::new(key));
        let key = entry.key().clone();
        let event = (deadline, version.fetch_add(1, Ordering::Relaxed));
        let record = Record { event, value };
        let old = match entry {
            hashbrown::hash_map::Entry::Occupied(mut entry) => {
                let previous = entry.insert(record);
                self.deadlines.remove(&previous.event);
                Some(previous)
            }
            hashbrown::hash_map::Entry::Vacant(entry) => {
                entry.insert(record);
                None
            }
        };
        self.deadlines.insert(event, key);
        Ok(old.filter(|e| now < e.event.0).map(|e| e.value))
    }

    fn touch<R>(
        &mut self,
        key: &K,
        ttl: Duration,
        now: Instant,
        version: &AtomicU64,
        read: impl FnOnce(&V) -> R,
    ) -> Result<Option<R>, DeadlineOverflow> {
        let Some(entry) = self.entries.get_mut(key).filter(|e| now < e.event.0) else {
            return Ok(None);
        };
        let deadline = now.checked_add(ttl).ok_or(DeadlineOverflow)?;
        // A failing user clone must leave both the record and its timer intact.
        let value = read(&entry.value);
        let key = self
            .deadlines
            .remove(&entry.event)
            .expect("each live entry has one timer");
        entry.event = (deadline, version.fetch_add(1, Ordering::Relaxed));
        self.deadlines.insert(entry.event, key);
        Ok(Some(value))
    }

    fn remove(&mut self, key: &K, now: Instant, version: &AtomicU64) -> Option<V> {
        let (_key, entry) = self.entries.remove_entry(key)?;
        self.deadlines.remove(&entry.event);
        version.fetch_add(1, Ordering::Relaxed);
        (now < entry.event.0).then_some(entry.value)
    }

    fn clean(
        &mut self,
        budget: usize,
        clock: &dyn Fn() -> Instant,
        version: &AtomicU64,
        retired: &mut Vec<(Arc<K>, Record<V>)>,
    ) {
        if self.deadlines.is_empty() {
            return;
        }
        let now = clock();
        for _ in 0..budget {
            let Some(timer) = self.deadlines.first_entry() else {
                break;
            };
            if now < timer.key().0 {
                break;
            }
            // Complete fallible Hash/Eq before consuming the deadline.
            let pair = self
                .entries
                .remove_entry(timer.get().as_ref())
                .expect("timer has a record");
            timer.remove();
            version.fetch_add(1, Ordering::Relaxed);
            retired.push(pair);
        }
    }
}

/// A synchronous TTL map. Clones share data, the clock and cleanup progress.
#[derive(Clone)]
pub struct TtlMap<K, V> {
    inner: Arc<State<RwLock<Bucket<K, V>>>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlMap<K, V> {
    /// Create a map with the default shard count for zero and the standard cap.
    pub fn new(shards: usize) -> Self {
        Self::with_clock(shards, Instant::now)
    }

    /// Supply a monotonic clock shared across map clones.
    pub fn with_clock(shards: usize, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(State::new(shards, clock)),
        }
    }

    /// Insert with a relative TTL, returning only a live previous value.
    /// Zero expires immediately. Overflow leaves the old entry unchanged.
    pub fn insert(&self, key: K, value: V, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let mut shard = std_write_guard(self.inner.shard(&key), "ttl_insert");
        shard.insert(key, value, ttl, (self.inner.clock)(), &self.inner.version)
    }

    /// Read a live value without changing its deadline.
    pub fn get(&self, key: &K) -> Option<V> {
        std_read_guard(self.inner.shard(key), "ttl_get")
            .get(key, (self.inner.clock)())
            .cloned()
    }

    /// Renew a live entry from now without cloning its value.
    pub fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut shard = std_write_guard(self.inner.shard(key), "ttl_refresh");
        Ok(shard
            .touch(key, ttl, (self.inner.clock)(), &self.inner.version, |_| ())?
            .is_some())
    }

    /// Atomically read and renew a live entry for sliding expiration.
    pub fn get_and_refresh(&self, key: &K, ttl: Duration) -> Result<Option<V>, DeadlineOverflow> {
        let mut shard = std_write_guard(self.inner.shard(key), "ttl_get_refresh");
        shard.touch(
            key,
            ttl,
            (self.inner.clock)(),
            &self.inner.version,
            V::clone,
        )
    }

    /// Remove the record, returning its value only if still live.
    pub fn remove(&self, key: &K) -> Option<V> {
        std_write_guard(self.inner.shard(key), "ttl_remove").remove(
            key,
            (self.inner.clock)(),
            &self.inner.version,
        )
    }

    /// Reclaim expired records, charging one unit per removal or idle shard.
    /// The shared cursor moves forward even when a call returns zero.
    pub fn clean_expired(&self, budget: usize) -> usize {
        let mut retired = Vec::new();
        let mut remaining = budget;
        for _ in 0..budget.min(self.inner.slots.len()) {
            let before = retired.len();
            let mut shard = std_write_guard(self.inner.next_slot(), "ttl_clean");
            shard.clean(
                remaining,
                &*self.inner.clock,
                &self.inner.version,
                &mut retired,
            );
            remaining -= (retired.len() - before).max(1);
            if remaining == 0 {
                break;
            }
        }
        retired.len()
    }

    /// Capture the live entries at one instant in shard lock order.
    pub fn snapshot(&self) -> TtlSnapshot<K, V> {
        let guards: Vec<_> = self
            .inner
            .slots
            .iter()
            .map(|slot| std_read_guard(slot, "ttl_snapshot"))
            .collect();
        self.inner.snapshot(guards.iter().map(|g| &**g))
    }
}

/// Tokio TTL map with the same expiry, cleanup and snapshot semantics as
/// [`TtlMap`]. No await separates an entry update from its deadline update.
#[cfg(feature = "async")]
#[derive(Clone)]
pub struct AsyncTtlMap<K, V> {
    inner: Arc<State<tokio::sync::RwLock<Bucket<K, V>>>>,
}

#[cfg(feature = "async")]
impl<K: Eq + Hash + Clone, V: Clone> AsyncTtlMap<K, V> {
    /// Create a map using the system monotonic clock.
    pub fn new(shards: usize) -> Self {
        Self::with_clock(shards, Instant::now)
    }

    /// Supply a monotonic clock shared across map clones.
    pub fn with_clock(shards: usize, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(State::new(shards, clock)),
        }
    }

    /// Insert with a relative TTL. Overflow leaves the old entry unchanged.
    pub async fn insert(
        &self,
        key: K,
        value: V,
        ttl: Duration,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let mut shard = self.inner.shard(&key).write().await;
        shard.insert(key, value, ttl, (self.inner.clock)(), &self.inner.version)
    }

    /// Read a live value without changing its deadline.
    pub async fn get(&self, key: &K) -> Option<V> {
        self.inner
            .shard(key)
            .read()
            .await
            .get(key, (self.inner.clock)())
            .cloned()
    }

    /// Renew a live entry from now without cloning its value.
    pub async fn refresh(&self, key: &K, ttl: Duration) -> Result<bool, DeadlineOverflow> {
        let mut shard = self.inner.shard(key).write().await;
        Ok(shard
            .touch(key, ttl, (self.inner.clock)(), &self.inner.version, |_| ())?
            .is_some())
    }

    /// Atomically read and renew a live entry for sliding expiration.
    pub async fn get_and_refresh(
        &self,
        key: &K,
        ttl: Duration,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let mut shard = self.inner.shard(key).write().await;
        shard.touch(
            key,
            ttl,
            (self.inner.clock)(),
            &self.inner.version,
            V::clone,
        )
    }

    /// Remove the record, returning its value only if still live.
    pub async fn remove(&self, key: &K) -> Option<V> {
        self.inner
            .shard(key)
            .write()
            .await
            .remove(key, (self.inner.clock)(), &self.inner.version)
    }

    /// Reclaim expired records with the same budget as [`TtlMap::clean_expired`].
    /// Cancellation preserves work committed in earlier shards.
    pub async fn clean_expired(&self, budget: usize) -> usize {
        let mut retired = Vec::new();
        let mut remaining = budget;
        for _ in 0..budget.min(self.inner.slots.len()) {
            let before = retired.len();
            let mut shard = self.inner.next_slot().write().await;
            shard.clean(
                remaining,
                &*self.inner.clock,
                &self.inner.version,
                &mut retired,
            );
            remaining -= (retired.len() - before).max(1);
            if remaining == 0 {
                break;
            }
        }
        retired.len()
    }

    /// Capture the live entries at one instant in shard lock order.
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
