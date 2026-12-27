//! Immutable views of a coherent map version.

use crate::core::types::ShardTable;
use hashbrown::HashMap;
use rustc_hash::FxBuildHasher;
use std::borrow::Borrow;
use std::hash::{BuildHasher, Hash};
use std::sync::Arc;

// Only nonempty shards occupy index entries. Previous slots start at the
// active shard count, so both generations fit in the same sparse directory.
pub(crate) type ViewShards<K, V, S> = HashMap<usize, Arc<ShardTable<K, V, S>>, FxBuildHasher>;

/// Unique tables retained by a collection of views beyond a reference cut.
/// Measurements describe physical copies, so the same logical key can occur
/// in multiple table versions. They do not measure allocator overhead or RSS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct RetainedStats {
    /// Distinct extra tables.
    pub tables: usize,
    /// Sum of occupied slots in those tables.
    pub entries: usize,
    /// Sum of their entry capacities.
    pub capacity: usize,
    /// Caller-estimated weight summed once per physical entry.
    pub estimated_weight: u128,
}

/// A logical difference between two snapshots. No keys or values are cloned.
#[derive(Debug, PartialEq, Eq)]
pub enum SnapshotChange<'a, K, V> {
    /// Entry present only in the newer view.
    Added {
        /// New key.
        key: &'a K,
        /// New value.
        value: &'a V,
    },
    /// Entry present only in the older view.
    Removed {
        /// Original key.
        key: &'a K,
        /// Original value.
        value: &'a V,
    },
    /// Equal keys with different values.
    Updated {
        /// Key from the newer view.
        key: &'a K,
        /// Original value.
        before: &'a V,
        /// Replacement value.
        after: &'a V,
    },
}

/// An immutable view whose entries can be borrowed without cloning keys or values.
///
/// In [`crate::SnapshotMode::Cow`], capturing this view shares shard allocations.
/// A subsequent write copies only a shard still retained by a view. In other
/// modes, capture clones nonempty shards. Holding a view can therefore retain
/// old shard allocations after writes, migration, or destruction of the map.
///
/// The view preserves the mutation version and active shard count from the same
/// coherent capture. Its iteration order is unspecified.
///
/// ```
/// use starshard::{ShardedHashMap, SnapshotMode};
///
/// let map = ShardedHashMap::with_snapshot_mode(16, SnapshotMode::Cow);
/// map.insert("a".to_owned(), 10);
/// let before = map.snapshot_view();
/// map.insert("a".to_owned(), 20);
/// assert_eq!(before.get("a"), Some(&10));
/// assert_eq!(before.batch_get(["b", "a", "b"]), [None, Some(&10), None]);
/// assert_eq!(before.diff(&map.snapshot_view()).count(), 1);
/// ```
pub struct SnapshotView<K, V, S = FxBuildHasher>(Arc<ViewData<K, V, S>>);

struct ViewData<K, V, S> {
    shards: ViewShards<K, V, S>,
    hasher: S,
    len: usize,
    version: u64,
    counts: [usize; 2],
}

impl<K, V, S> SnapshotView<K, V, S> {
    pub(crate) fn new(
        shards: ViewShards<K, V, S>,
        hasher: S,
        version: u64,
        counts: [usize; 2],
        len: usize,
    ) -> Self {
        debug_assert_eq!(len, shards.values().map(|shard| shard.len()).sum::<usize>());
        Self(Arc::new(ViewData {
            shards,
            hasher,
            len,
            version,
            counts,
        }))
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn tables(&self) -> &ViewShards<K, V, S> {
        &self.0.shards
    }

    /// Borrow all captured keys and values without acquiring map locks.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.0.shards.values().flat_map(|shard| shard.iter())
    }

    /// Borrow keys in the same order as [`Self::iter`].
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    /// Borrow values in the same order as [`Self::iter`].
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    /// Number of entries in this view.
    pub fn len(&self) -> usize {
        self.0.len
    }

    /// Whether the captured map is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Mutation version captured with these entries.
    pub fn version(&self) -> u64 {
        self.0.version
    }

    /// Active shard count captured with these entries.
    pub fn shard_count(&self) -> usize {
        self.0.counts[0]
    }

    /// Sum of entry capacities of tables held by this view, excluding directory
    /// storage and any allocations owned by individual keys and values.
    pub fn capacity(&self) -> usize {
        self.0.shards.values().map(|table| table.capacity()).sum()
    }

    /// Capacity retained by this view beyond the tables also held by `other`.
    /// Useful for comparing two Cow cuts. Other live views may also own them.
    pub fn additional_capacity(&self, other: &Self) -> usize {
        self.unshared_tables(other)
            .map(|table| table.capacity())
            .sum()
    }

    /// Estimate the additional storage held by multiple older views relative
    /// to this one. Shared Cow tables are visited at most once, even when a
    /// directory becomes the previous generation. The estimator runs without
    /// map locks and should account for any payload sharing as appropriate.
    pub fn retained_stats<'a>(
        &'a self,
        views: impl IntoIterator<Item = &'a Self>,
        mut weigh: impl FnMut(&K, &V) -> usize,
    ) -> RetainedStats {
        let mut seen = hashbrown::HashSet::with_hasher(FxBuildHasher);
        let mut stats = RetainedStats::default();
        for view in views {
            for table in view.unshared_tables(self) {
                if seen.insert(std::ptr::from_ref(table)) {
                    stats.tables += 1;
                    stats.entries += table.len();
                    stats.capacity = stats.capacity.saturating_add(table.capacity());
                    stats.estimated_weight +=
                        table.iter().map(|(k, v)| weigh(k, v) as u128).sum::<u128>();
                }
            }
        }
        stats
    }

    fn unshared_tables<'a>(
        &'a self,
        other: &'a Self,
    ) -> impl Iterator<Item = &'a ShardTable<K, V, S>> {
        let [active, previous] = other.0.counts;
        self.0.shards.iter().filter_map(move |(&slot, shard)| {
            // Online resize moves the old directory intact. An unchanged
            // allocation can be in either generation at the same physical index.
            let index = slot.checked_sub(self.shard_count()).unwrap_or(slot);
            let shared = |id| {
                other
                    .0
                    .shards
                    .get(&id)
                    .is_some_and(|peer| Arc::ptr_eq(shard, peer))
            };
            if (index < active && shared(index)) || (index < previous && shared(active + index)) {
                None
            } else {
                Some(shard.as_ref())
            }
        })
    }
}

impl<K: Eq + Hash, V, S: BuildHasher> SnapshotView<K, V, S> {
    /// Borrow a captured value using a key or a borrowed form such as `str`.
    /// Probes at most one shard per generation. As for map clones, a cloned
    /// hash builder must preserve its routing behavior.
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let [active, previous] = self.0.counts;
        let hash = self.0.hasher.hash_one(key);
        let lookup =
            |slot: usize| crate::core::helpers::lookup(self.0.shards.get(&slot)?, key, hash);
        lookup((hash % active as u64) as usize).or_else(|| {
            if previous == 0 {
                return None;
            }
            lookup(active + (hash % previous as u64) as usize)
        })
    }

    /// Check for a key without touching the live map or its eviction policy.
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.get(key).is_some()
    }

    /// Read from one version in request order, preserving duplicates and misses.
    pub fn batch_get<'q, Q>(&self, keys: impl IntoIterator<Item = &'q Q>) -> Vec<Option<&V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized + 'q,
    {
        keys.into_iter().map(|key| self.get(key)).collect()
    }

    fn unshared_entries<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = (&'a K, &'a V)> {
        self.unshared_tables(other).flat_map(|table| table.iter())
    }

    /// Iterate changes from this view to `newer` in unspecified order.
    ///
    /// Shared Cow shards, even in a previous directory, are skipped. Other entries are
    /// compared by logical key, including across different shard counts or
    /// hash seeds. A resize alone produces no changes for equal values.
    pub fn diff<'a>(&'a self, newer: &'a Self) -> impl Iterator<Item = SnapshotChange<'a, K, V>>
    where
        V: PartialEq,
    {
        let changes = newer
            .unshared_entries(self)
            .filter_map(move |(key, after)| match self.get(key) {
                Some(before) if before == after => None,
                Some(before) => Some(SnapshotChange::Updated { key, before, after }),
                None => Some(SnapshotChange::Added { key, value: after }),
            });
        let removed = self
            .unshared_entries(newer)
            .filter(|(key, _)| !newer.contains(*key))
            .map(|(key, value)| SnapshotChange::Removed { key, value });
        changes.chain(removed)
    }
}

impl<K, V, S> Clone for SnapshotView<K, V, S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
