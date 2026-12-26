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
use std::sync::{Arc, Mutex, OnceLock};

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
    running: usize,
    limit: usize,
}

/// A sharded map for fallible, coalesced loads. Values and errors are shared
/// by reference counting and need not implement Clone. The error type is fixed
/// per map, so every waiter can observe the same failure.
pub struct LoadingMap<K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Send + Sync,
{
    values: ShardedHashMap<K, Arc<V>>,
    registry: Mutex<Registry<K, V, E>>,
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
        let mut registry = self.map.registry.lock().unwrap_or_else(|e| e.into_inner());
        // The stored hash and pointer identify this exact reservation, even
        // during unwind. Never call user Hash/Eq from cancellation cleanup.
        let current = registry
            .pending
            .find_entry(self.flight.hash, |f| Arc::ptr_eq(f, &self.flight))
            .map(|entry| {
                if let Ok(value) = &result {
                    self.map
                        .values
                        .insert(self.flight.key.clone(), value.clone());
                }
                entry.remove();
            })
            .is_ok();
        registry.running -= 1;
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
        Self {
            values: ShardedHashMap::new(shards),
            registry: Mutex::new(Registry {
                pending: HashTable::new(),
                running: 0,
                limit: max_in_flight,
            }),
        }
    }

    /// Number of admitted initializers, including superseded ones still running.
    pub fn in_flight(&self) -> usize {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running
    }

    /// Return a resident value without waiting for an initializer.
    pub fn get(&self, key: &K) -> Option<Arc<V>> {
        self.values.get(key)
    }

    /// Publish a value, invalidating any pending load. Return the old value.
    pub fn insert(&self, key: K, value: V) -> Option<Arc<V>> {
        self.replace(&key, Some(Arc::new(value)))
    }

    /// Remove a value and invalidate any pending load, including on a miss.
    pub fn remove(&self, key: &K) -> Option<Arc<V>> {
        self.replace(key, None)
    }

    fn replace(&self, key: &K, value: Option<Arc<V>>) -> Option<Arc<V>> {
        let hash = FxBuildHasher.hash_one(key);
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let pending = registry.pending.find_entry(hash, |f| f.key == *key).ok();
        let old = match value {
            Some(value) => self.values.insert(key.clone(), value),
            None => self.values.remove(key),
        };
        let pending = pending.map(|entry| entry.remove().0);
        drop(registry);
        if let Some(flight) = pending {
            flight.publish(Err(LoadError::Invalidated));
        }
        old
    }

    fn begin(&self, key: K) -> Result<Start<'_, K, V, E>, LoadError<E>> {
        if let Some(value) = self.get(&key) {
            return Ok(Start::Hit(value));
        }
        let hash = FxBuildHasher.hash_one(&key);
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = registry.pending.find(hash, |f| f.key == key) {
            return Ok(Start::Wait(flight.clone()));
        }
        // A previous load or explicit insert can have won the race to the lock.
        if let Some(value) = self.get(&key) {
            return Ok(Start::Hit(value));
        }
        if registry.running == registry.limit {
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
        registry.running += 1;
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
        match self.begin(key)? {
            Start::Hit(value) => Ok(value),
            Start::Wait(flight) => flight.result.wait().clone(),
            Start::Load(mut leader) => leader.finish(
                load()
                    .map(Arc::new)
                    .map_err(|e| LoadError::Loader(Arc::new(e))),
            ),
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
        match self.begin(key)? {
            Start::Hit(value) => Ok(value),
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
            }
            Start::Load(mut leader) => leader.finish(
                load.await
                    .map(Arc::new)
                    .map_err(|e| LoadError::Loader(Arc::new(e))),
            ),
        }
    }
}
