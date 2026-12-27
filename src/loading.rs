//! Share a single load of a missing key across threads and Tokio tasks.
//!
//! Only one initializer runs for each reservation. Hits bypass coordination.
//! Data access and admission use short synchronous critical sections, including
//! for async callers. Loading, waiting and waking never hold a data lock.
//! An explicit insert or removal supersedes a pending reservation, even
//! if the key was absent. The
//! old initializer cannot overwrite a newer value. It owns its admission slot
//! until it returns or is dropped. The limit bounds running initializers, not
//! the number of resident values or callers waiting for the same key.
//!
//! Share a map using [`Arc`]. Use trusted keys with short, non-reentrant Hash,
//! Eq, Clone and Drop implementations. A loader must not wait for its own key.
//! Use the async method in Tokio tasks so waiting never blocks an executor thread.
//!
//! ```
//! use starshard::loading::LoadingMap;
//!
//! let users = LoadingMap::<u64, String, ()>::new(16, 8);
//! let first = users.try_get_with(42, || Ok("Ada".into())).unwrap();
//! let second = users.try_get_with(42, || unreachable!()).unwrap();
//! assert!(std::sync::Arc::ptr_eq(&first, &second));
//! ```

use crate::ShardedHashMap;
use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;
use std::hash::{BuildHasher, Hash};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
#[cfg(feature = "lifecycle")]
use {
    crate::ttl::{PendingRemovals, RemovalCause, TtlMap, TtlStats},
    std::time::{Duration, Instant},
};

/// A single residency policy for explicit edits and coalesced load results.
#[cfg(feature = "lifecycle")]
pub struct CacheConfig<K, V> {
    /// Manual capacity policy. The weigher sees the shared value.
    pub capacity: crate::EvictionOptions<K, Arc<V>>,
    /// Hard lifetime from insertion or successful load completion.
    pub ttl: Duration,
    /// Optional sliding lifetime, always capped by the hard deadline.
    pub time_to_idle: Option<Duration>,
    /// Optional frequency sketch width across capacity domains. On pressure
    /// a load must beat every required victim. Explicit writes bypass admission.
    /// Weighted domains with at least 256 columns also track repeated
    /// rejections to age stale frequencies after a working-set change.
    pub admission_width: Option<usize>,
}

#[cfg(feature = "lifecycle")]
type Expiry<K, V> = Box<dyn Fn(&K, &V) -> Duration + Send + Sync>;

enum Residents<K: Eq + Hash + Clone + Send + Sync, V: Send + Sync> {
    Plain(ShardedHashMap<K, Arc<V>>),
    #[cfg(feature = "lifecycle")]
    Cache {
        map: TtlMap<K, Arc<V>>,
        ttl: Duration,
        expiry: Option<Expiry<K, V>>,
        sketch: bool,
    },
}

/// Outcome of a failed load. No error is cached for future calls.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadError<E> {
    /// Initializer error, shared by callers that joined this load.
    Loader(Arc<E>),
    /// No slot for a new load. Hits and joins never require another slot.
    Busy,
    /// An explicit write or removal superseded this call.
    Invalidated,
    /// The caller running the initializer panicked or dropped its future.
    Cancelled,
}

impl<E> Clone for LoadError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Loader(error) => Self::Loader(error.clone()),
            Self::Busy => Self::Busy,
            Self::Invalidated => Self::Invalidated,
            Self::Cancelled => Self::Cancelled,
        }
    }
}

impl<E: std::fmt::Display> std::fmt::Display for LoadError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loader(error) => write!(f, "load failed: {error}"),
            Self::Busy => f.write_str("concurrent load limit reached"),
            Self::Invalidated => f.write_str("load superseded by an explicit edit"),
            Self::Cancelled => f.write_str("load cancelled"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for LoadError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Loader(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Where this caller obtained its value. A loaded or shared value need
/// not have been admitted to the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub enum LoadSource {
    /// Found in the resident map, including the recheck before registration.
    Hit,
    /// This caller ran the initializer.
    Loaded,
    /// Another caller supplied the result of the same reservation.
    Shared,
}

type Outcome<V, E> = Result<Arc<V>, LoadError<E>>;

struct Flight<K, V, E> {
    key: K,
    hash: u64,
    result: OnceLock<Outcome<V, E>>,
    #[cfg(feature = "async")]
    ready: tokio::sync::Notify,
}

impl<K, V, E> Flight<K, V, E> {
    fn publish(&self, result: Outcome<V, E>) {
        // Only the caller detaching this flight from the registry can publish.
        assert!(self.result.set(result).is_ok());
        #[cfg(feature = "async")]
        self.ready.notify_waiters();
    }
}

struct Registry<K, V, E> {
    pending: HashTable<Arc<Flight<K, V, E>>>,
}

/// A sharded map for fallible, coalesced loads. Values and errors are shared
/// by reference counting and need not implement Clone. The error type is fixed
/// per map, so every waiter can observe the same failure.
pub struct LoadingMap<K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Send + Sync,
{
    values: Residents<K, V>,
    registries: Box<[Mutex<Registry<K, V, E>>]>,
    running: AtomicUsize,
    limit: usize,
}

enum Start<'a, K: Eq + Hash + Clone + Send + Sync, V: Send + Sync, E> {
    Hit(Arc<V>),
    Wait(Arc<Flight<K, V, E>>),
    Load(Leader<'a, K, V, E>),
}

struct Leader<'a, K: Eq + Hash + Clone + Send + Sync, V: Send + Sync, E> {
    map: &'a LoadingMap<K, V, E>,
    flight: Arc<Flight<K, V, E>>,
    done: bool,
}

impl<K, V, E> Leader<'_, K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Send + Sync,
{
    fn finish(&mut self, result: Outcome<V, E>) -> Outcome<V, E> {
        #[cfg(feature = "lifecycle")]
        let lifetime = self
            .map
            .expiry_for(&self.flight.key, result.as_deref().ok());
        #[cfg(feature = "lifecycle")]
        let mut events = self.map.events();
        let mut registry = self.map.registry(self.flight.hash);
        // The stored hash and pointer identify this exact reservation, even
        // during unwind. Never call user Hash/Eq from cancellation cleanup.
        let current = registry
            .pending
            .find_entry(self.flight.hash, |f| Arc::ptr_eq(f, &self.flight))
            .map(|entry| {
                if let Ok(value) = &result {
                    match &self.map.values {
                        Residents::Plain(map) => {
                            map.insert(self.flight.key.clone(), value.clone());
                        }
                        #[cfg(feature = "lifecycle")]
                        Residents::Cache { map, .. } => {
                            // If the supplied clock can no longer represent the
                            // deadline, callers still share this uncached result.
                            let _ = map.insert_deferred(
                                self.flight.key.clone(),
                                value.clone(),
                                self.flight.hash,
                                lifetime.expect("cache insertion has a lifetime"),
                                true,
                                events.as_mut().unwrap(),
                            );
                        }
                    }
                }
                entry.remove();
            })
            .is_ok();
        self.map.running.fetch_sub(1, Ordering::Release);
        self.done = true;
        drop(registry);
        if !current {
            return Err(LoadError::Invalidated);
        }
        self.flight.publish(result.clone());
        result
    }
}

impl<K, V, E> Drop for Leader<'_, K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Send + Sync,
{
    fn drop(&mut self) {
        if !self.done {
            let _ = self.finish(Err(LoadError::Cancelled));
        }
    }
}

impl<K, V, E> LoadingMap<K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Send + Sync,
{
    /// Create a map with an admission limit shared across keys. Zero disables
    /// loading while still allowing explicit inserts and reads.
    pub fn new(shards: usize, max_in_flight: usize) -> Self {
        Self::build(
            shards,
            max_in_flight,
            Residents::Plain(ShardedHashMap::new(shards)),
        )
    }

    fn build(shards: usize, limit: usize, values: Residents<K, V>) -> Self {
        let count = crate::core::capped_shard_count(shards, 64);
        Self {
            values,
            limit,
            running: AtomicUsize::new(0),
            registries: std::iter::repeat_with(|| {
                Mutex::new(Registry {
                    pending: HashTable::new(),
                })
            })
            .take(count)
            .collect(),
        }
    }

    fn registry(&self, hash: u64) -> std::sync::MutexGuard<'_, Registry<K, V, E>> {
        self.registries[(hash % self.registries.len() as u64) as usize]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Build a bounded cache shared by blocking and Tokio callers.
    #[cfg(feature = "lifecycle")]
    pub fn try_with_cache(
        shards: usize,
        max_in_flight: usize,
        config: CacheConfig<K, V>,
    ) -> std::io::Result<Self> {
        Self::try_with_cache_and_clock(shards, max_in_flight, config, Instant::now)
    }

    /// Use a caller-supplied monotonic clock. Invalid limits or an
    /// unrepresentable initial deadline return InvalidInput.
    #[cfg(feature = "lifecycle")]
    pub fn try_with_cache_and_clock(
        shards: usize,
        max_in_flight: usize,
        config: CacheConfig<K, V>,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let now = clock();
        now.checked_add(config.ttl).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                crate::ttl::DeadlineOverflow,
            )
        })?;
        let mut map = TtlMap::try_with_clock_and_eviction(shards, clock, config.capacity)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        map.configure_loading(config.time_to_idle, config.admission_width);
        Ok(Self::build(
            shards,
            max_in_flight,
            Residents::Cache {
                map,
                ttl: config.ttl,
                expiry: None,
                sketch: config.admission_width.is_some(),
            },
        ))
    }

    /// Override the hard TTL for subsequent writes and successful loads.
    /// Configure before sharing. Existing deadlines are unchanged. A zero
    /// lifetime still shares the result with waiters but leaves no resident.
    /// The callback runs outside locks and can race with invalidation.
    /// Keep it short and do not wait for the same load. Idle renewal never
    /// extends the chosen lifetime. Unbounded maps return NotConfigured.
    #[cfg(feature = "lifecycle")]
    pub fn set_expiry(
        &mut self,
        expiry: impl Fn(&K, &V) -> Duration + Send + Sync + 'static,
    ) -> Result<(), crate::EvictionError> {
        let Residents::Cache { expiry: slot, .. } = &mut self.values else {
            return Err(crate::EvictionError::NotConfigured);
        };
        *slot = Some(Box::new(expiry));
        Ok(())
    }

    #[cfg(feature = "lifecycle")]
    fn expiry_for(&self, key: &K, value: Option<&V>) -> Option<Duration> {
        let Residents::Cache { ttl, expiry, .. } = &self.values else {
            return None;
        };
        let value = value?;
        Some(expiry.as_ref().map_or(*ttl, |f| f(key, value)))
    }

    /// Read a live resident without joining a load, renewing idle expiry,
    /// recording demand, or changing the order of eviction.
    #[cfg(feature = "lifecycle")]
    pub fn peek(&self, key: &K) -> Option<Arc<V>> {
        match &self.values {
            Residents::Cache { map, .. } => map.peek(key),
            Residents::Plain(map) => map.get(key),
        }
    }

    // Declare before locking a flight stripe. Listeners and retired payloads
    // run after publishing results and releasing both kinds of locks.
    #[cfg(feature = "lifecycle")]
    fn events(&self) -> Option<PendingRemovals<'_, K, Arc<V>>> {
        match &self.values {
            Residents::Cache { map, .. } => Some(map.pending()),
            _ => None,
        }
    }

    /// Snapshot physical cache counters, or None for an unbounded map.
    #[cfg(feature = "lifecycle")]
    pub fn cache_stats(&self) -> Option<TtlStats> {
        match &self.values {
            Residents::Cache { map, .. } => Some(map.ttl_stats()),
            _ => None,
        }
    }

    /// Physical storage of the resident cache, excluding flight registries.
    #[cfg(feature = "lifecycle")]
    pub fn cache_metadata(&self) -> Option<crate::ttl::TtlMetadata> {
        match &self.values {
            Residents::Cache { map, .. } => Some(map.metadata()),
            Residents::Plain(_) => None,
        }
    }

    /// Invalidate all residents and detach all current loads. Returns the
    /// physical resident count, including expired records. Waiters receive
    /// Invalidated. Superseded initializers keep their permits until exit.
    /// Notifications and user destructors run after unlocking. New loads
    /// may start before this call finishes delivering notifications.
    pub fn invalidate_all(&self) -> usize {
        #[cfg(feature = "lifecycle")]
        let mut events = self.events();
        // All mutators take at most one registry before acquiring data locks.
        // Pin the registries in order and keep detached payloads until unlock.
        let mut registries: Vec<_> = self
            .registries
            .iter()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let mut flights = Vec::with_capacity(registries.iter().map(|r| r.pending.len()).sum());
        let retired;
        let count = match &self.values {
            Residents::Plain(map) => {
                retired = map.take_all();
                retired.len()
            }
            #[cfg(feature = "lifecycle")]
            Residents::Cache { map, .. } => map.clear_deferred(events.as_mut().unwrap()),
        };
        for registry in &mut registries {
            flights.extend(registry.pending.drain());
        }
        drop(registries);
        for flight in flights {
            flight.publish(Err(LoadError::Invalidated));
        }
        count
    }

    /// Reclaim expired records up to the TTL cleanup budget.
    #[cfg(feature = "lifecycle")]
    pub fn clean_expired(&self, budget: usize) -> usize {
        match &self.values {
            Residents::Cache { map, .. } => map.clean_expired(budget),
            _ => 0,
        }
    }

    /// Install an after-unlock listener on a cache configured with try_with_cache.
    #[cfg(feature = "lifecycle")]
    pub fn set_removal_callback(
        &self,
        listener: impl Fn(&K, &V, RemovalCause) + Send + Sync + 'static,
    ) -> Result<(), crate::EvictionError> {
        let Residents::Cache { map, .. } = &self.values else {
            return Err(crate::EvictionError::NotConfigured);
        };
        map.set_removal_callback(move |k, v, c| listener(k, v.as_ref(), c));
        Ok(())
    }

    /// Number of admitted initializers, including superseded ones still running.
    pub fn in_flight(&self) -> usize {
        self.running.load(Ordering::Acquire)
    }

    /// Read a resident value and refresh any configured idle deadline.
    pub fn get(&self, key: &K) -> Option<Arc<V>> {
        match &self.values {
            Residents::Plain(map) => map.get(key),
            #[cfg(feature = "lifecycle")]
            Residents::Cache { map, sketch, .. } => map.get_deferred(
                key,
                FxBuildHasher.hash_one(key),
                *sketch,
                &mut map.pending(),
            ),
        }
    }

    /// Publish a value, invalidating any pending load. Return the old value.
    pub fn insert(&self, key: K, value: V) -> Option<Arc<V>> {
        self.replace(&key, Some(Arc::new(value)))
            .expect("TTL deadline exceeds clock range")
    }

    /// Remove a value and invalidate any pending load, including on a miss.
    pub fn remove(&self, key: &K) -> Option<Arc<V>> {
        self.replace(key, None).expect("removal has no deadline")
    }

    /// Publish a value or reject an unrepresentable expiry before invalidation.
    #[cfg(feature = "lifecycle")]
    pub fn try_insert(&self, key: K, value: V) -> std::io::Result<Option<Arc<V>>> {
        self.replace(&key, Some(Arc::new(value)))
    }

    fn replace(&self, key: &K, value: Option<Arc<V>>) -> std::io::Result<Option<Arc<V>>> {
        let hash = FxBuildHasher.hash_one(key);
        #[cfg(feature = "lifecycle")]
        let lifetime = self.expiry_for(key, value.as_deref());
        #[cfg(feature = "lifecycle")]
        let mut events = self.events();
        let mut registry = self.registry(hash);
        let pending = registry.pending.find_entry(hash, |f| f.key == *key).ok();
        let old = match (&self.values, value) {
            (Residents::Plain(map), Some(value)) => map.insert(key.clone(), value),
            (Residents::Plain(map), None) => map.remove(key),
            #[cfg(feature = "lifecycle")]
            (Residents::Cache { map, .. }, Some(value)) => map
                .insert_deferred(
                    key.clone(),
                    value,
                    hash,
                    lifetime.expect("cache insertion has a lifetime"),
                    false,
                    events.as_mut().unwrap(),
                )
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
            #[cfg(feature = "lifecycle")]
            (Residents::Cache { map, .. }, None) => {
                map.remove_deferred(key, events.as_mut().unwrap())
            }
        };
        let pending = pending.map(|entry| entry.remove().0);
        drop(registry);
        if let Some(flight) = pending {
            flight.publish(Err(LoadError::Invalidated));
        }
        Ok(old)
    }

    fn begin(&self, key: K) -> Result<Start<'_, K, V, E>, LoadError<E>> {
        // Cache lookups, flight registration and TTL writes use the same
        // Fx routing hash. Do not hash the key again on a cache miss.
        let hash = match &self.values {
            Residents::Plain(map) => {
                if let Some(value) = map.get(&key) {
                    return Ok(Start::Hit(value));
                }
                FxBuildHasher.hash_one(&key)
            }
            #[cfg(feature = "lifecycle")]
            Residents::Cache { map, sketch, .. } => {
                let hash = FxBuildHasher.hash_one(&key);
                if let Some(value) = map.get_deferred(&key, hash, *sketch, &mut map.pending()) {
                    return Ok(Start::Hit(value));
                }
                hash
            }
        };
        #[cfg(feature = "lifecycle")]
        let mut events = self.events();
        let mut registry = self.registry(hash);
        if let Some(flight) = registry.pending.find(hash, |f| f.key == key) {
            return Ok(Start::Wait(flight.clone()));
        }
        // A previous load or explicit insert can have won the race to the lock.
        let resident = match &self.values {
            Residents::Plain(map) => map.get(&key),
            #[cfg(feature = "lifecycle")]
            Residents::Cache { map, .. } => {
                map.get_deferred(&key, hash, false, events.as_mut().unwrap())
            }
        };
        if let Some(value) = resident {
            return Ok(Start::Hit(value));
        }
        if self
            .running
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.limit).then(|| n + 1)
            })
            .is_err()
        {
            return Err(LoadError::Busy);
        }
        let flight = Arc::new(Flight {
            key,
            hash,
            result: OnceLock::new(),
            #[cfg(feature = "async")]
            ready: tokio::sync::Notify::new(),
        });
        registry
            .pending
            .insert_unique(hash, flight.clone(), |f| f.hash);

        Ok(Start::Load(Leader {
            map: self,
            flight,
            done: false,
        }))
    }

    /// Load a missing key or block this thread for its current load. Errors
    /// and cancellations are retryable by a new call. A panic propagates to
    /// its originating caller and wakes waiters with [`LoadError::Cancelled`].
    pub fn try_get_with(&self, key: K, load: impl FnOnce() -> Result<V, E>) -> Outcome<V, E> {
        self.try_get_with_source(key, load).map(|(value, _)| value)
    }

    /// Like try_get_with, with exact per-caller attribution on success.
    pub fn try_get_with_source(
        &self,
        key: K,
        load: impl FnOnce() -> Result<V, E>,
    ) -> Result<(Arc<V>, LoadSource), LoadError<E>> {
        match self.begin(key)? {
            Start::Hit(value) => Ok((value, LoadSource::Hit)),
            Start::Wait(flight) => flight
                .result
                .wait()
                .clone()
                .map(|v| (v, LoadSource::Shared)),
            Start::Load(mut leader) => leader
                .finish(
                    load()
                        .map(Arc::new)
                        .map_err(|e| LoadError::Loader(Arc::new(e))),
                )
                .map(|v| (v, LoadSource::Loaded)),
        }
    }

    /// Await the initializer only when this call owns the reservation.
    /// Cancelling a waiter leaves the initializer running. Dropping the
    /// leader (including via a caller's timeout) cancels that round and wakes
    /// its waiters. No work is spawned and no runtime timer is required.
    #[cfg(feature = "async")]
    pub async fn try_get_with_async(
        &self,
        key: K,
        load: impl Future<Output = Result<V, E>>,
    ) -> Outcome<V, E> {
        self.try_get_with_source_async(key, load)
            .await
            .map(|(value, _)| value)
    }

    /// Like try_get_with_async, distinguishing hits, initializers and waiters.
    #[cfg(feature = "async")]
    pub async fn try_get_with_source_async(
        &self,
        key: K,
        load: impl Future<Output = Result<V, E>>,
    ) -> Result<(Arc<V>, LoadSource), LoadError<E>> {
        match self.begin(key)? {
            Start::Hit(value) => Ok((value, LoadSource::Hit)),
            Start::Wait(flight) => {
                // notify_waiters covers a Notified created before publication,
                // including publication before the first poll of that future.
                let ready = flight.ready.notified();
                if flight.result.get().is_none() {
                    ready.await;
                }
                flight
                    .result
                    .get()
                    .expect("notified after publication")
                    .clone()
                    .map(|v| (v, LoadSource::Shared))
            }
            Start::Load(mut leader) => leader
                .finish(
                    load.await
                        .map(Arc::new)
                        .map_err(|e| LoadError::Loader(Arc::new(e))),
                )
                .map(|v| (v, LoadSource::Loaded)),
        }
    }
}
