//! Internal type aliases for shard storage.
//!
//! Defines the concrete container types used by both sync and async maps:
//! `StdShard`, `StdShardVec`, `StdShardVecArc` (and their `Async*` mirrors),
//! plus the `ReplicaList` alias used by the advanced replication feature.

use super::*;
use std::hash::Hasher;
use std::ops::{Deref, DerefMut};

// Routing by remainder fixes the bottom n bits within each of 2^n shards.
// Fold independent bits into the table index without changing the shard,
// the high control tag, or the user's hash/equality contract.
#[inline]
pub(crate) fn table_hash(hash: u64) -> u64 {
    hash ^ (hash >> (usize::BITS / 2))
}

pub(crate) type ShardTable<K, V, S> = HashMap<K, V, TableHasher<S>>;

#[derive(Clone)]
pub(crate) struct TableHasher<H>(pub(crate) H);

impl<S: BuildHasher> BuildHasher for TableHasher<S> {
    type Hasher = TableHasher<S::Hasher>;

    fn build_hasher(&self) -> Self::Hasher {
        TableHasher(self.0.build_hasher())
    }

    #[inline]
    fn hash_one<T: Hash>(&self, value: T) -> u64 {
        table_hash(self.0.hash_one(value))
    }
}

// Preserve hashers that specialize integer writes (including FxHasher).
macro_rules! forward_writes {
    ($($name:ident: $ty:ty),*) => { $(
        #[inline]
        fn $name(&mut self, value: $ty) { self.0.$name(value); }
    )* };
}

impl<H: Hasher> Hasher for TableHasher<H> {
    forward_writes!(write: &[u8], write_u8:u8, write_u16:u16, write_u32:u32,
        write_u64:u64, write_u128:u128, write_usize:usize, write_i8:i8,
        write_i16:i16, write_i32:i32, write_i64:i64, write_i128:i128, write_isize:isize);

    #[inline]
    fn finish(&self) -> u64 {
        table_hash(self.0.finish())
    }
}

/// Mutable shard storage. Only Cow mode pays for a shared map allocation.
pub(crate) enum ShardData<K, V, S> {
    Owned(ShardTable<K, V, S>),
    Shared(Arc<ShardTable<K, V, S>>),
    // Only an unpublished direct slot may be empty. Neither directory
    // exposes this state to ordinary operations.
    #[cfg(target_os = "linux")]
    Detached,
}

impl<K, V, S> ShardData<K, V, S> {
    // Include at least one byte of control storage, even for zero-sized pairs.
    pub(crate) fn check_capacity(entries: usize) -> Result<(), TryReserveError> {
        std::alloc::Layout::array::<(K, V, u8)>(entries)
            .map(|_| ())
            .map_err(|_| TryReserveError::CapacityOverflow)
    }

    pub(crate) fn new(map: ShardTable<K, V, S>, mode: SnapshotMode) -> Self {
        if mode == SnapshotMode::Cow {
            Self::Shared(Arc::new(map))
        } else {
            Self::Owned(map)
        }
    }

    // While holding the shard write lock no new snapshot can acquire its
    // first reference. A concurrent view drop can only make a probe redundant.
    pub(crate) fn is_retained(&self) -> bool {
        matches!(self, Self::Shared(map) if Arc::strong_count(map) > 1)
    }

    pub(crate) fn as_map(&self) -> &ShardTable<K, V, S> {
        match self {
            Self::Owned(map) => map,
            Self::Shared(map) => map,
            #[cfg(target_os = "linux")]
            Self::Detached => unreachable!("detached shard"),
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone, S: BuildHasher + Clone> ShardData<K, V, S> {
    pub(crate) fn empty(hasher: S, mode: SnapshotMode, capacity: usize) -> Self {
        let mut map = HashMap::with_hasher(TableHasher(hasher));
        // An unfulfilled sizing hint must not prevent ordinary lazy insertion.
        let _ = map.try_reserve(capacity);
        Self::new(map, mode)
    }

    pub(crate) fn reserve_extra(
        &mut self,
        additional: usize,
        retired: &mut Vec<Self>,
    ) -> Result<(), TryReserveError> {
        if additional <= self.capacity() - self.len() {
            return Ok(());
        }
        if self.is_empty() {
            return self.try_reserve(additional);
        }
        // hashbrown can rehash tombstones in place, losing entries if Hash
        // unwinds. Build a replacement only for tables that need to grow.
        let mut next = HashMap::with_hasher(self.hasher().clone());
        next.try_reserve(
            self.len()
                .checked_add(additional)
                .ok_or(TryReserveError::CapacityOverflow)?,
        )?;
        next.extend(self.iter().map(|(k, v)| (k.clone(), v.clone())));
        let replacement = match self {
            Self::Owned(_) => Self::Owned(next),
            Self::Shared(_) => Self::Shared(Arc::new(next)),
            #[cfg(target_os = "linux")]
            Self::Detached => unreachable!("detached shard"),
        };
        retired.push(std::mem::replace(self, replacement));
        Ok(())
    }
}

impl<K: Clone, V: Clone, S: Clone> ShardData<K, V, S> {
    /// Share Cow storage; materialize an independent map for other modes.
    pub(crate) fn snapshot(&self) -> Arc<ShardTable<K, V, S>> {
        match self {
            Self::Owned(map) => Arc::new(map.clone()),
            #[cfg(target_os = "linux")]
            Self::Detached => unreachable!("detached shard"),
            Self::Shared(map) => map.clone(),
        }
    }
}

impl<K, V, S> Deref for ShardData<K, V, S> {
    type Target = ShardTable<K, V, S>;

    fn deref(&self) -> &Self::Target {
        self.as_map()
    }
}

impl<K: Clone, V: Clone, S: Clone> DerefMut for ShardData<K, V, S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Owned(map) => map,
            Self::Shared(map) => Arc::make_mut(map),
            #[cfg(target_os = "linux")]
            Self::Detached => unreachable!("detached shard"),
        }
    }
}

pub(crate) type StdShardMap<K, V, S> = ShardData<K, V, S>;
pub(crate) type StdShard<K, V, S> = Arc<ShardLock<StdShardMap<K, V, S>>>;
pub(crate) type StdShardVec<K, V, S> = Vec<Option<StdShard<K, V, S>>>;
// Each worker pins the same directory through a separate reader counter.
// The directory shares the canonical shards, including lazy initialization.
type PointDirectory<K, V, S> = Arc<[std::sync::OnceLock<StdShard<K, V, S>>]>;
#[repr(align(128))]
pub(crate) struct PointStripe<K, V, S> {
    pub directory: parking_lot::RwLock<std::sync::OnceLock<PointDirectory<K, V, S>>>,
    // Only Clone-mode point writes use this counter. Directory invalidation
    // never resets it, even when a generation is empty or retired.
    pub writes: AtomicU64,
}
// Publication and retirement only install or detach Arc handles.
impl<K, V, S> std::panic::RefUnwindSafe for PointStripe<K, V, S> {}
pub(super) type PointGuard<'a, K, V, S> = (
    parking_lot::RwLockReadGuard<'a, std::sync::OnceLock<PointDirectory<K, V, S>>>,
    &'a AtomicU64,
);
pub(crate) struct PointIndex<K, V, S> {
    pub(super) stripes: Box<[PointStripe<K, V, S>]>,
    // Bounded, address-stable handles. The table inside a handle can
    // change only while routing is exclusive and layout is zero.
    #[cfg(target_os = "linux")]
    pub(super) direct: Box<[std::sync::OnceLock<StdShard<K, V, S>>]>,
    #[cfg(target_os = "linux")]
    pub(super) layout: AtomicUsize,
}
#[cfg(target_os = "linux")]
pub(super) type DirectPoint<'a, K, V, S> = (&'a PointIndex<K, V, S>, usize, &'a StdShard<K, V, S>);
pub(crate) type PointRoutes<K, V, S> = Arc<std::sync::OnceLock<PointIndex<K, V, S>>>;

pub(crate) type StdShardVecArc<K, V, S> = Arc<StdRwLock<StdShardVec<K, V, S>>>;

#[cfg(feature = "async")]
pub(crate) type AsyncShardMap<K, V, S> = ShardData<K, V, S>;
#[cfg(feature = "async")]
pub(crate) type AsyncShard<K, V, S> = Arc<TokioRwLock<AsyncShardMap<K, V, S>>>;
#[cfg(feature = "async")]
pub(crate) type AsyncShardVec<K, V, S> = Vec<Option<AsyncShard<K, V, S>>>;
#[cfg(feature = "async")]
pub(crate) type AsyncShardVecArc<K, V, S> = Arc<TokioRwLock<AsyncShardVec<K, V, S>>>;

/// Type alias for replica list to reduce type complexity
#[cfg(all(feature = "async", feature = "advanced"))]
pub(crate) type ReplicaList<K, V> = Arc<StdRwLock<Vec<Arc<dyn advanced::Replica<K, V>>>>>;

pub(crate) type StdRouting<K, V, S> = Arc<StdRwLock<Option<StdShardVec<K, V, S>>>>;

#[cfg(feature = "async")]
pub(crate) type AsyncRouting<K, V, S> = Arc<TokioRwLock<Option<AsyncShardVec<K, V, S>>>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_shard_can_use_every_initial_bucket() {
        let mut seen = [false; 64];
        for i in 0..64u64 {
            let hash = (i << (usize::BITS / 2)) | 7;
            assert_eq!(hash % 64, 7);
            seen[table_hash(hash) as usize % 64] = true;
        }
        assert!(seen.into_iter().all(|v| v));
    }

    #[test]
    #[expect(
        clippy::manual_hash_one,
        reason = "compare the streaming and one-shot implementations"
    )]
    fn table_hasher_matches_prehashed_lookups_during_growth() {
        let builder = TableHasher(FxBuildHasher);
        let mut table = HashMap::with_hasher(builder.clone());
        for i in 0..4096u64 {
            let key = (i as i32, !i, format!("key-{i}"));
            let mut state = builder.build_hasher();
            key.hash(&mut state);
            let hash = table_hash(FxBuildHasher.hash_one(&key));
            assert_eq!(state.finish(), hash);
            assert_eq!(builder.hash_one(&key), hash);
            table.insert(key, i);
        }
        for (key, value) in &table {
            let hash = table_hash(FxBuildHasher.hash_one(key));
            assert_eq!(
                table.raw_entry().from_key_hashed_nocheck(hash, key),
                Some((key, value))
            );
        }
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn contended_tokio_read_reuses_hash_after_queueing() {
        use std::task::{Context, Waker};
        #[derive(Clone)]
        struct Key(Arc<AtomicUsize>);
        impl PartialEq for Key {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.0, &other.0)
            }
        }
        impl Eq for Key {}
        impl Hash for Key {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.0.fetch_add(1, Ordering::Relaxed);
                state.write_u64(123);
            }
        }
        let key = Key(Arc::default());
        let map = AsyncShardedHashMap::new(1);
        map.insert(key.clone(), 7).await;
        let shard = map.shards.read().await[0].clone().unwrap();
        let guard = shard.write().await;
        key.0.store(0, Ordering::Relaxed);
        let mut read = std::pin::pin!(map.get(&key));
        assert!(
            read.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(guard);
        assert_eq!(read.await, Some(7));
        assert_eq!(key.0.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod point_stripe_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_handles_release_retired_tables_and_rebind_to_the_current_layout() {
        let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
        let value = Arc::new(7);
        let old = Arc::downgrade(&value);
        map.insert(0u64, value);
        let points = map.points.get().unwrap();
        let handle = points.direct[0].get().unwrap();
        let view = map.snapshot_view();
        map.start_rebalance_online(5).unwrap();
        assert_eq!(points.layout.load(Ordering::Acquire), 0);
        assert!(matches!(*handle.read().unwrap(), ShardData::Detached));
        assert_eq!(*map.get(&0).unwrap(), 7);
        map.advance_rebalance(3);
        assert_eq!(*map.insert(0, Arc::new(8)).unwrap(), 7);
        assert_eq!(points.layout.load(Ordering::Acquire), 5);
        assert_eq!(**handle.read().unwrap().get(&0).unwrap(), 8);
        assert_eq!(**view.get(&0).unwrap(), 7);
        drop(view);
        assert!(old.upgrade().is_none());

        // A reader delayed across a resize back to the same count must
        // only find the current table behind the original handle.
        map.rebalance_to(3, Default::default()).unwrap();
        assert_eq!(*map.insert(0, Arc::new(9)).unwrap(), 8);
        assert_eq!(points.layout.load(Ordering::Acquire), 3);
        assert_eq!(**handle.read().unwrap().get(&0).unwrap(), 9);
        let last = Arc::downgrade(&map.get(&0).unwrap());
        map.clear();
        assert!(last.upgrade().is_none());
        assert!(map.get(&0).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn published_target_keeps_its_identity_when_migration_finishes() {
        let map = ShardedHashMap::new(3);
        map.insert(0u64, 1u64);
        map.start_rebalance_online(7).unwrap();
        assert_eq!(map.insert(0, 2), Some(1));
        assert_eq!(map.publish_read_directory(), 1);
        map.advance_rebalance(3);
        assert_eq!(map.get(&0), Some(2));
        assert_eq!(map.insert(0, 3), Some(2));
        assert!(map.release_read_directory());
        assert_eq!(map.get(&0), Some(3));
        assert_eq!(map.insert(0, 4), Some(3));
        map.start_rebalance_online(1).unwrap();
        map.advance_rebalance(7);
        assert_eq!(map.get(&0), Some(4));
        assert_eq!(map.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sparse_layouts_mix_direct_and_striped_writes_without_losing_versions() {
        let map = ShardedHashMap::new(DEFAULT_SHARDS * 4);
        let outside = (1u64..)
            .find(|key| {
                helpers::slot(FxBuildHasher.hash_one(key), map.shard_count()) >= DEFAULT_SHARDS
            })
            .unwrap();
        map.insert(0, 1);
        map.insert(outside, 2);
        assert_eq!(map.initialized_shards(), 2);
        assert_eq!(map.points.get().unwrap().direct.len(), DEFAULT_SHARDS);
        let before = map.snapshot_view();
        for i in 1..=256 {
            assert_eq!(map.insert(0, i + 1), Some(i));
            assert_eq!(map.insert(outside, i + 2), Some(i + 1));
        }
        map.start_rebalance_online(3).unwrap();
        map.advance_rebalance(1);
        map.rebalance_to(7, Default::default()).unwrap();
        let after = map.snapshot_view();
        assert_eq!(after.version(), before.version() + 512);
        assert_eq!(after.get(&0), Some(&257));
        assert_eq!(after.get(&outside), Some(&258));
        assert_eq!(after.len(), 2);
    }

    #[test]
    fn directory_and_epoch_do_not_overlap_another_workers_cache_line() {
        type Stripe = PointStripe<u64, u64, FxBuildHasher>;
        assert_eq!(align_of::<Stripe>(), 128);
        let map = ShardedHashMap::new(7);
        map.insert(1u64, 1u64);
        let stripes = &map.points.get().unwrap().stripes;
        for pair in stripes.windows(2) {
            let left = std::ptr::from_ref(&pair[0].writes).addr() / 128;
            let right = std::ptr::from_ref(&pair[1].directory).addr() / 128;
            assert_ne!(left, right);
        }
    }
}
