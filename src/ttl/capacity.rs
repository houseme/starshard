//! Capacity is opt-in. Each shard owns its deadline and ranking indexes.
//! The event sequence is unique across shards, even for equal deadlines.
use super::*;
use std::ops::DerefMut;

/// Why a TTL record physically left the map. Live replacements are writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemovalCause {
    /// The deadline was reached, including a zero TTL.
    Expired,
    /// A count or weight limit required eviction.
    Capacity,
    /// The caller removed a live value.
    Explicit,
}

/// Physical TTL occupancy and monotonic removal counters shared by clones.
/// Expired records still awaiting reclamation count towards occupancy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct TtlStats {
    /// Records with a timer, including pending expirations.
    pub entries: usize,
    /// Sum of estimator weights, or zero without an estimator.
    pub estimated_weight: u128,
    /// Reclaimed expired records.
    pub expired: u64,
    /// Capacity victims.
    pub evicted: u64,
    /// Explicit live removals.
    pub removed: u64,
    /// Listener panics caught after commit.
    pub callback_panics: u64,
}

pub(super) type Listener<K, V> = Arc<dyn Fn(&K, &V, RemovalCause) + Send + Sync>;

pub(super) struct Usage {
    inserted: u64,
    accessed: u64,
    frequency: u64,
    weight: usize,
}

#[derive(Default)]
pub(super) struct History {
    by_id: HashMap<u64, Usage, FxBuildHasher>,
    weight: u128,
}

impl History {
    pub(super) fn remove(&mut self, id: u64) -> Usage {
        let usage = self.by_id.remove(&id).expect("one rank per timer");
        self.weight -= usage.weight as u128;
        usage
    }

    pub(super) fn write(&mut self, old: Option<u64>, id: u64, stamp: u64, weight: usize) {
        let previous = old.map(|id| self.remove(id));
        self.weight += weight as u128;
        self.by_id.insert(
            id,
            Usage {
                inserted: previous.as_ref().map_or(stamp, |u| u.inserted),
                accessed: stamp,
                frequency: previous.map_or(1, |u| u.frequency.saturating_add(1)),
                weight,
            },
        );
    }
}

// Declare before acquiring shards. Unwinding or cancelling between cleanup
// steps must still deliver every committed removal outside the data locks.
pub(super) struct Removals<'a, K, V, L> {
    state: &'a State<K, V, L>,
    entries: Vec<(Arc<K>, V, RemovalCause)>,
}

impl<K, V, L> Drop for Removals<'_, K, V, L> {
    fn drop(&mut self) {
        for (key, value, cause) in &self.entries {
            self.state.notify(key, value, *cause);
        }
    }
}

impl<K, V, L> State<K, V, L> {
    fn notify(&self, key: &K, value: &V, cause: RemovalCause) {
        let listener = std_read_guard(&self.listener, "ttl_listener").clone();
        if let Some(listener) = listener
            && let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(key, value, cause)
            }))
        {
            self.callback_panics.fetch_add(1, Ordering::Relaxed);
            if let Err(second) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
            {
                std::mem::forget(second);
            }
        }
    }

    pub(super) fn stats<'a>(&self, buckets: impl Iterator<Item = &'a Bucket<K, V>>) -> TtlStats
    where
        K: 'a,
        V: 'a,
    {
        let mut stats = TtlStats {
            expired: self.expired.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            removed: self.removed.load(Ordering::Relaxed),
            callback_panics: self.callback_panics.load(Ordering::Relaxed),
            ..Default::default()
        };
        for bucket in buckets {
            stats.entries += bucket.entries.len();
            stats.estimated_weight += bucket.history.as_ref().map_or(0, |h| h.weight);
        }
        stats
    }
}

impl<'a, K: Eq + Hash, V, L> Removals<'a, K, V, L> {
    pub(super) fn new(state: &'a State<K, V, L>) -> Self {
        Self {
            state,
            entries: Vec::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    fn retire(&mut self, bucket: &mut Bucket<K, V>, key: &K, cause: RemovalCause) {
        let (key, value) = bucket.detach(key).expect("record pinned under shard lock");
        self.state.version.fetch_add(1, Ordering::Relaxed);
        let counter = match cause {
            RemovalCause::Expired => &self.state.expired,
            RemovalCause::Capacity => &self.state.evicted,
            RemovalCause::Explicit => &self.state.removed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.entries.push((key, value, cause));
    }

    pub(super) fn remove(&mut self, bucket: &mut Bucket<K, V>, key: &K) {
        if let Some(record) = bucket.entries.get(key) {
            let cause = if (self.state.clock)() >= record.event.0 {
                RemovalCause::Expired
            } else {
                RemovalCause::Explicit
            };
            self.retire(bucket, key, cause);
        }
    }

    pub(super) fn finish_remove(mut self) -> Option<V> {
        let (key, value, cause) = self.entries.pop()?;
        self.state.notify(&key, &value, cause);
        (cause == RemovalCause::Explicit).then_some(value)
    }

    pub(super) fn clean(&mut self, bucket: &mut Bucket<K, V>, budget: usize, now: Instant) {
        for _ in 0..budget {
            let Some((event, key)) = bucket.deadlines.first_key_value() else {
                break;
            };
            if now < event.0 {
                break;
            }
            let key = key.clone();
            self.retire(bucket, &key, RemovalCause::Expired);
        }
    }

    pub(super) fn read<R>(
        &mut self,
        bucket: &mut Bucket<K, V>,
        key: &K,
        ttl: Option<Duration>,
        access: bool,
        read: impl FnOnce(&V) -> R,
    ) -> Result<Option<R>, DeadlineOverflow> {
        let now = (self.state.clock)();
        let Some(record) = bucket.entries.get_mut(key) else {
            return Ok(None);
        };
        let id = record.event.1;
        if now >= record.event.0 {
            if self.state.options.is_some() {
                self.retire(bucket, key, RemovalCause::Expired);
            }
            return Ok(None);
        }
        let deadline = ttl
            .map(|ttl| now.checked_add(ttl).ok_or(DeadlineOverflow))
            .transpose()?;
        // A failing clone must leave the record, timer and policy untouched.
        let result = read(&record.value);
        if let Some(deadline) = deadline {
            let stored = bucket
                .deadlines
                .remove(&record.event)
                .expect("one timer per record");
            // Keep a stable identity for ranking on bounded maps. Standalone
            // TTL maps retain their original renewal-version semantics.
            let sequence = if bucket.history.is_some() {
                id
            } else {
                self.state.version.fetch_add(1, Ordering::Relaxed)
            };
            record.event = (deadline, sequence);
            bucket.deadlines.insert(record.event, stored);
        }
        if let Some(history) = bucket.history.as_mut() {
            if ttl == Some(Duration::ZERO) {
                self.retire(bucket, key, RemovalCause::Expired);
            } else if access {
                let usage = history.by_id.get_mut(&id).expect("live rank");
                usage.accessed = self.state.sequence.fetch_add(1, Ordering::Relaxed);
                usage.frequency = usage.frequency.saturating_add(1);
            }
        }
        Ok(Some(result))
    }

    pub(super) fn insert(
        &mut self,
        buckets: &mut [impl DerefMut<Target = Bucket<K, V>>],
        key: K,
        value: V,
        ttl: Duration,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let now = (self.state.clock)();
        let deadline = now.checked_add(ttl).ok_or(DeadlineOverflow)?;
        let Some(options) = self.state.options.as_ref() else {
            let Some((stored, old)) =
                buckets[0].insert(key, value, deadline, &self.state.version, None)
            else {
                return Ok(None);
            };
            if old.event.0 > now {
                return Ok(Some(old.value));
            }
            self.state.expired.fetch_add(1, Ordering::Relaxed);
            self.entries
                .push((stored, old.value, RemovalCause::Expired));
            return Ok(None);
        };
        let index = if buckets.len() == 1 {
            0
        } else {
            (FxBuildHasher.hash_one(&key) % buckets.len() as u64) as usize
        };
        let weight = options
            .weigher
            .as_ref()
            .map_or(0, |weigh| weigh(&key, &value));
        for bucket in buckets.iter_mut() {
            self.clean(bucket, usize::MAX, now);
        }
        let stamp = self.state.sequence.fetch_add(1, Ordering::Relaxed);
        let old = buckets[index]
            .insert(
                key,
                value,
                deadline,
                &self.state.version,
                Some((stamp, weight)),
            )
            .map(|(_, record)| record.value);
        if ttl.is_zero() {
            self.clean(&mut buckets[index], 1, now);
        }
        let config = options.config();
        let stats = self.state.stats(buckets.iter().map(|b| &**b));
        let mut count = stats
            .entries
            .saturating_sub(config.max_entries.unwrap_or(usize::MAX));
        let mut excess = options.memory_budget().map_or(0, |budget| {
            stats.estimated_weight.saturating_sub(budget as u128)
        });
        let mut local = buckets[index]
            .entries
            .len()
            .saturating_sub(config.max_items_per_shard.unwrap_or(usize::MAX));
        if count == 0 && excess == 0 && local == 0 {
            return Ok(old);
        }

        // A count-only insertion normally needs one victim. Keep just the
        // minimum in that case instead of copying and sorting every rank.
        let single = excess == 0 && count.max(local) == 1;
        let mut candidates: Vec<(_, _, _, _)> = Vec::new();
        for (i, bucket) in buckets.iter().enumerate() {
            if excess == 0 && count == 0 && i != index {
                continue;
            }
            let Some(history) = &bucket.history else {
                continue;
            };
            for (event, key) in &bucket.deadlines {
                let u = &history.by_id[&event.1];
                let rank = crate::eviction::policy_rank(
                    options.policy(),
                    options.reuse_window,
                    u.inserted,
                    u.accessed,
                    u.frequency,
                    event.1,
                );
                if single && let Some((best, ..)) = candidates.first() {
                    if *best <= rank {
                        continue;
                    }
                    candidates.clear();
                }
                candidates.push((rank, i, key.clone(), u.weight));
            }
        }
        candidates.sort_unstable_by_key(|item| item.0);
        for (_, i, key, weight) in candidates {
            if count == 0 && excess == 0 {
                if local == 0 {
                    break;
                }
                if i != index {
                    continue;
                }
            }
            self.retire(&mut buckets[i], &key, RemovalCause::Capacity);
            count = count.saturating_sub(1);
            excess = excess.saturating_sub(weight as u128);
            if i == index {
                local = local.saturating_sub(1);
            }
        }
        Ok(old)
    }
}
