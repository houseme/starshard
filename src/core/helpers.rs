//! Shared routing, batch grouping, validation and poison recovery.

use super::*;

/// Power-of-two layouts need only the low bits. Other layouts keep the
/// full 64-bit remainder, including on targets with 32-bit pointers.
#[inline]
pub(super) fn slot(hash: u64, count: usize) -> usize {
    if count.is_power_of_two() {
        hash as usize & (count - 1)
    } else {
        (hash % count as u64) as usize
    }
}

/// Reuse the routing hash on hits. A custom builder cloned for a shard may
/// have a different seed, so a failed probe is only definitive if hashes agree.
#[inline]
pub(crate) fn lookup<'a, K, V, S: BuildHasher, Q: Hash + Eq + ?Sized>(
    map: &'a types::ShardTable<K, V, S>,
    key: &Q,
    hash: u64,
) -> Option<&'a V>
where
    K: std::borrow::Borrow<Q>,
{
    let probe = |h| {
        map.raw_entry()
            .from_key_hashed_nocheck(h, key)
            .map(|(_, value)| value)
    };
    let hash = types::table_hash(hash);
    probe(hash).or_else(|| {
        let local = map.hasher().hash_one(key);
        if local == hash { None } else { probe(local) }
    })
}

#[inline]
pub(super) fn recover<T>(result: std::sync::LockResult<T>, context: &'static str) -> T {
    #[cold]
    fn poisoned<T>(error: std::sync::PoisonError<T>, context: &'static str) -> T {
        tracing::error!(context, "rwlock poisoned");
        error.into_inner()
    }
    result.unwrap_or_else(|error| poisoned(error, context))
}

#[inline]
pub(super) fn probe<T>(result: std::sync::TryLockResult<T>) -> Result<T, WouldBlock> {
    match result {
        Ok(guard) => Ok(guard),
        Err(std::sync::TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Err(WouldBlock),
    }
}

/// Match the ordinary reader's poison recovery without queueing for a lock.
pub(crate) fn try_std_read<T>(lock: &StdRwLock<T>) -> Result<StdReadGuard<'_, T>, WouldBlock> {
    probe(lock.try_read())
}

pub(crate) fn try_std_write<T>(lock: &StdRwLock<T>) -> Result<StdWriteGuard<'_, T>, WouldBlock> {
    probe(lock.try_write())
}

/// Acquires a read lock on `lock`, recovering from poison with a `tracing::error` log.
///
/// This avoids panicking if a writer panicked while holding the lock.  The
/// poisoned guard is returned via `into_inner()` so the map remains usable.
#[inline]
pub(crate) fn std_read_guard<'a, T>(
    lock: &'a StdRwLock<T>,
    context: &'static str,
) -> StdReadGuard<'a, T> {
    recover(lock.read(), context)
}

/// Acquires a write lock on `lock`, recovering from poison with a `tracing::error` log.
///
/// Identical semantics to [`std_read_guard`] but for exclusive write access.
#[inline]
pub(crate) fn std_write_guard<'a, T>(
    lock: &'a StdRwLock<T>,
    context: &'static str,
) -> StdWriteGuard<'a, T> {
    recover(lock.write(), context)
}

/// Release directory guards periodically so a long migration read batch
/// does not keep a queued cold-shard initializer waiting for every key.
pub(crate) const MIGRATION_READ_CHUNK: usize = 64;

/// Small or sparse batches share the input allocation. For dense batches
/// sequential bucket writes avoid a permutation of the entire payload.
pub(crate) enum WriteGroup<T> {
    Tail(usize),
    Bucket(Vec<T>),
}

impl<T> WriteGroup<T> {
    pub(crate) fn drain<'a>(&'a mut self, input: &'a mut Vec<T>) -> std::vec::Drain<'a, T> {
        match self {
            Self::Tail(size) => input.drain(input.len() - *size..),
            Self::Bucket(items) => items.drain(..),
        }
    }
}

#[inline]
pub(crate) fn group_by_shard<T, F: Fn(&T) -> u64>(
    items: &mut Vec<T>,
    count: usize,
    hash: F,
) -> impl Iterator<Item = (usize, WriteGroup<T>)> + use<T, F> {
    let route = |item: &T| slot(hash(item), count);
    let len = items.len();
    // A hot batch may use only one slot in a large directory. Probe until
    // the first different slot, then reuse that prefix without hashing twice.
    let mut routes = items.iter().map(&route);
    let first = routes.next();
    let split = routes.find(|&slot| Some(slot) != first);
    let mut prefix = std::iter::repeat_n(first, len - routes.len() - usize::from(split.is_some()))
        .flatten()
        .chain(split);
    let mut index = |item: &T| prefix.next().unwrap_or_else(|| route(item));
    let mut groups = Vec::new();
    let mut direct = None;
    let mut buckets = Vec::new();
    if split.is_none() {
        direct = first.map(|slot| (slot, WriteGroup::Tail(len)));
    } else if len / count >= 8 {
        // Amortize the bucket allocation when the input averages at least
        // eight items per slot. Skewed inputs only allocate for touched slots.
        buckets.resize_with(count, Vec::new);
        for item in std::mem::take(items) {
            let bucket = &mut buckets[index(&item)];
            if bucket.is_empty() {
                bucket.reserve_exact(len / count);
            }
            bucket.push(item);
        }
    } else {
        // Each tuple holds the shard, group length and next output position.
        let mut destinations = Vec::with_capacity(len);
        if len >= count {
            groups.extend((0..count).map(|shard| (shard, 0, 0)));
            for item in items.iter() {
                let shard = index(item);
                groups[shard].1 += 1;
                destinations.push(shard);
            }
        } else {
            groups.reserve(len);
            let mut sparse = HashMap::with_capacity_and_hasher(len, FxBuildHasher);
            for item in items.iter() {
                let shard = index(item);
                let group = *sparse.entry(shard).or_insert_with(|| {
                    groups.push((shard, 0, 0));
                    groups.len() - 1
                });
                groups[group].1 += 1;
                destinations.push(group);
            }
        }
        let mut end = len;
        for (_, size, start) in &mut groups {
            end -= *size;
            *start = end;
        }
        // Assign unique destinations in input order so duplicate keys retain
        // last-write-wins semantics. Each swap fixes one destination.
        for group in &mut destinations {
            let start = &mut groups[*group].2;
            *group = *start;
            *start += 1;
        }
        for i in 0..len {
            while destinations[i] != i {
                let j = destinations[i];
                items.swap(i, j);
                destinations.swap(i, j);
            }
        }
    }
    direct
        .into_iter()
        .chain(
            groups.into_iter().filter_map(|(index, size, _)| {
                (size != 0).then_some((index, WriteGroup::Tail(size)))
            }),
        )
        .chain(
            buckets.into_iter().enumerate().filter_map(|(i, items)| {
                (!items.is_empty()).then_some((i, WriteGroup::Bucket(items)))
            }),
        )
}

// Dense heads and successor links share one allocation. Only wide
// queries allocate a second array for their routing hashes.
#[derive(Default)]
pub(crate) struct ReadLinks {
    positions: Vec<usize>,
    hashes: Vec<u64>,
}

/// Link input positions in reverse so duplicates are visited in request
/// order within a shard. Save hashes for wide queries such as str slices.
/// With compact keys rehashing is cheaper than doubling the working set.
#[inline]
pub(crate) fn read_groups<K: Hash, S: BuildHasher>(
    keys: &[K],
    count: usize,
    hasher: &S,
    links: &mut ReadLinks,
) -> impl Iterator<Item = (usize, impl Iterator<Item = (usize, Option<u64>)> + Clone)> {
    let end = keys.len();
    let wide = const { size_of::<K>() > size_of::<usize>() };
    let dense_len = if end >= count { count } else { 0 };
    links.positions.resize(dense_len + end, end);
    let (dense, next) = links.positions.split_at_mut(dense_len);
    if wide {
        links.hashes.resize(end, 0);
    }
    let mut sparse = HashMap::with_hasher(FxBuildHasher);
    if dense.is_empty() {
        sparse.reserve(end);
    }
    for (position, key) in keys.iter().enumerate().rev() {
        let hash = hasher.hash_one(key);
        let index = slot(hash, count);
        let head = if dense.is_empty() {
            sparse.entry(index).or_insert(end)
        } else {
            &mut dense[index]
        };
        next[position] = std::mem::replace(head, position);
        if wide {
            links.hashes[position] = hash;
        }
    }
    let hashes = &links.hashes;
    let next = &*next;
    dense
        .iter()
        .copied()
        .enumerate()
        .filter(move |&(_, head)| head != end)
        .chain(sparse)
        .map(move |(index, head)| {
            let positions =
                std::iter::successors(Some(head), move |&i| (next[i] != end).then_some(next[i]))
                    .map(move |i| (i, wide.then(|| hashes[i])));
            (index, positions)
        })
}

/// Lock each touched shard exactly once, in directory order.
#[cfg(feature = "advanced")]
pub(crate) fn transaction_indices(hashes: &[u64], count: usize) -> Vec<usize> {
    let mut indices: Vec<_> = hashes
        .iter()
        .map(|hash| (hash % count as u64) as usize)
        .collect();
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// Normalizes a shard count: returns [`DEFAULT_SHARDS`] when `shard_count` is zero.
///
/// This allows callers to pass `0` as a sentinel for "use the default".
#[inline]
pub(crate) fn normalized_shard_count(shard_count: usize) -> usize {
    if shard_count == 0 {
        DEFAULT_SHARDS
    } else {
        shard_count
    }
}

/// Validates that the (normalized) shard count does not exceed `max_shards`.
///
/// Returns `Err(ShardCountError)` if the count is too large, making it
/// suitable for `try_*` constructors that must not silently clamp.
#[inline]
pub(crate) fn strict_shard_count(
    shard_count: usize,
    max_shards: usize,
) -> Result<usize, ShardCountError> {
    let requested = normalized_shard_count(shard_count);
    if requested > max_shards {
        Err(ShardCountError {
            requested,
            max_allowed: max_shards,
        })
    } else {
        Ok(requested)
    }
}

/// Returns the shard count clamped to `max_shards` (infallible).
///
/// Used by `with_shards_and_hasher_capped` constructors that silently cap
/// rather than returning an error.
#[inline]
pub(crate) fn capped_shard_count(shard_count: usize, max_shards: usize) -> usize {
    let requested = normalized_shard_count(shard_count);
    requested.min(max_shards)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_writes_route_once_and_reuse_the_buffer_for_single_slot_runs() {
        for count in [1, 3, 64, 4096] {
            for split in [1, 2, 63, 127, 128] {
                let mut input: Vec<_> = (0..128).map(|i| (usize::from(i == split), i)).collect();
                let source = input.as_ptr();
                let calls = std::cell::Cell::new(0);
                let groups = group_by_shard(&mut input, count, |&(slot, i)| {
                    assert_eq!(i, calls.get());
                    calls.set(i + 1);
                    slot as u64
                });
                assert_eq!(calls.get(), 128);
                if split == 128 || count == 1 {
                    assert_eq!(input.as_ptr(), source);
                    assert_eq!(input.len(), 128);
                }
                let mut seen = Vec::new();
                for (shard, mut group) in groups {
                    let mut previous = None;
                    for (slot, i) in group.drain(&mut input) {
                        assert_eq!(shard, slot % count);
                        assert!(previous.is_none_or(|last| i > last));
                        previous = Some(i);
                        seen.push(i);
                    }
                }
                seen.sort_unstable();
                assert!(seen.into_iter().eq(0..128));
            }
        }
    }
}
