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
    /// Successful loads returned to callers without admission.
    pub rejected: u64,
    /// Listener panics caught after commit.
    pub callback_panics: u64,
}

/// Structural storage at one physical cut. Tree sizes describe occupied
/// record layouts, excluding unused node space and allocator overhead.
/// These fields exclude the heap behind user keys and values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub struct TtlMetadata {
    /// Physical records, including expired entries awaiting reclamation.
    pub entries: usize,
    /// Actual table allocations including control bytes and unused buckets.
    pub table_bytes: usize,
    /// Inline deadline and shared key handle layouts.
    pub timer_record_bytes: usize,
    /// Inline time-index and eviction-order record layouts.
    pub policy_record_bytes: usize,
    /// Allocated frequency counters and rejection bitmap.
    pub sketch_bytes: usize,
}

pub(super) type Listener<K, V> = Arc<dyn Fn(&K, &V, RemovalCause) + Send + Sync>;

pub(super) enum Access {
    Lookup { hash: u64, sample: bool },
    Renew { ttl: Duration, read: bool },
}

pub(super) struct Write<K, V> {
    pub key: K,
    pub value: V,
    pub hash: u64,
    pub slot: usize,
    pub ttl: Duration,
    pub weight: usize,
    pub admission: bool,
}

impl<K: Eq + Hash, V> Write<K, V> {
    pub fn new<L>(
        state: &State<K, V, L>,
        key: K,
        value: V,
        hash: u64,
        ttl: Duration,
        admission: bool,
    ) -> Self {
        let slot = (hash % state.slots.len() as u64) as usize;
        let weight = state
            .options
            .as_ref()
            .and_then(|o| o.weigher.as_ref())
            .map_or(0, |weigh| weigh(&key, &value));
        Self {
            key,
            value,
            hash,
            slot,
            ttl,
            weight,
            admission,
        }
    }
}

// Declare before acquiring shards. Unwinding or cancelling between cleanup
// steps must still deliver every committed removal outside the data locks.
pub(crate) struct Removals<'a, K, V, L> {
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

    pub(super) fn metadata<'a>(
        &self,
        buckets: impl Iterator<Item = &'a Bucket<K, V>>,
    ) -> TtlMetadata
    where
        K: Eq + Hash + 'a,
        V: 'a,
    {
        let mut out = TtlMetadata::default();
        for bucket in buckets {
            out.entries += bucket.entries.len();
            out.table_bytes += bucket.entries.allocation_size();
            out.timer_record_bytes += bucket.deadlines.len() * size_of::<(Event, Arc<K>)>();
        }
        for index in &self.indexes {
            let (records, sketch) = index.lock().unwrap_or_else(|e| e.into_inner()).metadata();
            out.policy_record_bytes += records;
            out.sketch_bytes += sketch;
        }
        out
    }

    pub(super) fn stats<'a>(&self, buckets: impl Iterator<Item = &'a Bucket<K, V>>) -> TtlStats
    where
        K: 'a,
        V: 'a,
    {
        let mut stats = TtlStats {
            rejected: self.rejected.load(Ordering::Relaxed),
            expired: self.expired.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            removed: self.removed.load(Ordering::Relaxed),
            callback_panics: self.callback_panics.load(Ordering::Relaxed),
            ..Default::default()
        };
        for bucket in buckets {
            stats.entries += bucket.entries.len();
        }
        if self.indexes.len() == 1 {
            stats.estimated_weight = self.indexes[0]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .weight;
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

    // All buckets are exclusively pinned in slot order. Finish the clock
    // read and reservation before mutating anything. No key hashing, user
    // destructors or notifications are required to reset the indexes.
    pub(super) fn clear(&mut self, buckets: &mut [impl DerefMut<Target = Bucket<K, V>>]) -> usize {
        let count = buckets.iter().map(|b| b.entries.len()).sum::<usize>();
        self.entries.reserve(count);
        let mut expired = 0;
        if count > 0 {
            let now = (self.state.clock)();
            for bucket in buckets {
                for (key, record) in bucket.entries.drain() {
                    let cause = if record.event.0 <= now {
                        expired += 1;
                        RemovalCause::Expired
                    } else {
                        RemovalCause::Explicit
                    };
                    self.entries.push((key, record.value, cause));
                }
                bucket.deadlines.clear();
            }
            self.state
                .version
                .fetch_add(count as u64, Ordering::Relaxed);
            self.state.expired.fetch_add(expired, Ordering::Relaxed);
            self.state
                .removed
                .fetch_add(count as u64 - expired, Ordering::Relaxed);
        }
        for index in &self.state.indexes {
            index.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        count
    }

    fn retire(
        &mut self,
        bucket: &mut Bucket<K, V>,
        key: &K,
        cause: RemovalCause,
        policy: Option<&mut Index>,
    ) {
        let (key, record) = bucket.detach(key).expect("record pinned under shard lock");
        if let Some(index) = policy {
            index.remove(self.state.options.as_ref().unwrap(), record.event);
        }
        self.state.version.fetch_add(1, Ordering::Relaxed);
        let counter = match cause {
            RemovalCause::Expired => &self.state.expired,
            RemovalCause::Capacity => &self.state.evicted,
            RemovalCause::Explicit => &self.state.removed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.entries.push((key, record.value, cause));
    }

    pub(super) fn remove(&mut self, bucket: &mut Bucket<K, V>, key: &K) {
        if let Some(record) = bucket.entries.get(key) {
            let cause = if (self.state.clock)() >= record.event.0 {
                RemovalCause::Expired
            } else {
                RemovalCause::Explicit
            };
            self.retire(
                bucket,
                key,
                cause,
                self.state.index(bucket.slot).as_deref_mut(),
            );
        }
    }

    pub(super) fn explicit_value(&self) -> Option<&V> {
        self.entries
            .last()
            .and_then(|(_, v, c)| (*c == RemovalCause::Explicit).then_some(v))
    }

    pub(super) fn finish_remove(mut self) -> Option<V> {
        let (key, value, cause) = self.entries.pop()?;
        self.state.notify(&key, &value, cause);
        (cause == RemovalCause::Explicit).then_some(value)
    }

    pub(super) fn clean(&mut self, bucket: &mut Bucket<K, V>, budget: usize, now: Instant) {
        let mut index = self.state.index(bucket.slot);
        for _ in 0..budget {
            let Some((event, key)) = bucket.deadlines.first_key_value() else {
                break;
            };
            if now < event.0 {
                break;
            }
            let key = key.clone();
            self.retire(bucket, &key, RemovalCause::Expired, index.as_deref_mut());
        }
    }

    pub(super) fn read<R>(
        &mut self,
        bucket: &mut Bucket<K, V>,
        key: &K,
        op: Access,
        read: impl FnOnce(&V) -> R,
    ) -> Result<Option<R>, DeadlineOverflow> {
        let now = (self.state.clock)();
        let (record, ttl, access, sample) = match op {
            Access::Lookup { hash, sample } => {
                // Both routing and the Arc<K> table use FxBuildHasher.
                let record = match bucket
                    .entries
                    .raw_entry_mut()
                    .from_key_hashed_nocheck(table_hash(hash), key)
                {
                    hashbrown::hash_map::RawEntryMut::Occupied(e) => Some(e.into_mut()),
                    hashbrown::hash_map::RawEntryMut::Vacant(_) => None,
                };
                (record, None, true, sample.then_some(hash))
            }
            Access::Renew { ttl, read } => (bucket.entries.get_mut(key), Some(ttl), read, None),
        };
        let state = self.state;
        let policy = |slot| {
            let mut index = state.index(slot);
            if let Some(hash) = sample
                && let Some(sketch) = index.as_mut().and_then(|idx| idx.admission.as_mut())
            {
                sketch.record(hash);
            }
            index
        };
        let Some(record) = record else {
            // Cold slots have not yet stored their physical slot number.
            if let Some(hash) = sample {
                drop(policy((hash % state.slots.len() as u64) as usize));
            }
            return Ok(None);
        };
        if now >= record.event.0 {
            if state.options.is_some() {
                self.retire(
                    bucket,
                    key,
                    RemovalCause::Expired,
                    policy(bucket.slot).as_deref_mut(),
                );
            }
            return Ok(None);
        }
        let deadline = ttl
            .map(|ttl| now.checked_add(ttl).ok_or(DeadlineOverflow))
            .transpose()?;
        let result = read(&record.value);
        let old = record.event;
        if sample.is_none()
            && ttl.is_none()
            && state.idle.is_none()
            && state
                .options
                .as_ref()
                .is_some_and(|o| o.policy() == crate::CapacityPolicy::Fifo)
        {
            return Ok(Some(result));
        }
        let mut index = policy(bucket.slot);
        let renewed = if access
            && let Some(idle) = state.idle
            && let Some(idx) = &index
        {
            let hard = idx.by_time[&old].hard;
            Some(now.checked_add(idle).unwrap_or(hard).min(hard))
        } else {
            deadline
        };
        // Unbounded TTL maps version even a renewal to the same instant.
        let Some(deadline) = renewed.filter(|&d| index.is_none() || d != old.0) else {
            if access
                && let (Some(idx), Some(options)) = (index.as_mut(), state.options.as_ref())
                && options.policy() != crate::CapacityPolicy::Fifo
            {
                idx.touch(options, old, &state.sequence);
            }
            return Ok(Some(result));
        };
        let stored = bucket.deadlines.remove(&old).expect("one timer per record");
        let id = if index.is_some() {
            old.1
        } else {
            self.state.version.fetch_add(1, Ordering::Relaxed)
        };
        record.event = (deadline, id);
        bucket.deadlines.insert(record.event, stored);
        if let Some(index) = index.as_mut() {
            let options = self.state.options.as_ref().unwrap();
            index.renew(options, old, record.event, access, &self.state.sequence);
            if record.event.0 <= now {
                self.retire(bucket, key, RemovalCause::Expired, Some(index));
            }
        }
        Ok(Some(result))
    }

    // A plan is valid only under the index mutex. If another slot is needed,
    // leave the request untouched and reacquire the union in ascending order.
    // No guard, reservation or tentative edit crosses a retry.
    pub(super) fn attempt(
        &mut self,
        buckets: &mut [impl DerefMut<Target = Bucket<K, V>>],
        slots: &[usize],
        required: &mut std::collections::BTreeSet<usize>,
        input: &mut Option<Write<K, V>>,
    ) -> Result<Option<V>, DeadlineOverflow> {
        let req = input.as_ref().unwrap();
        let slot = req.slot;
        let target = slots.binary_search(&slot).unwrap();
        let mut policy = self.state.index(slot);
        let now = (self.state.clock)();
        let hard = now.checked_add(req.ttl).ok_or(DeadlineOverflow)?;
        let deadline = self
            .state
            .idle
            .and_then(|idle| now.checked_add(idle))
            .map_or(hard, |d| d.min(hard));
        let Some(index) = policy.as_mut() else {
            let req = input.take().unwrap();
            let (_, previous) =
                buckets[target].insert(req.key, req.value, req.hash, deadline, &self.state.version);
            let Some((stored, old)) = previous else {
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
        let options = self.state.options.as_ref().unwrap();
        let config = options.config();
        let previous = buckets[target]
            .record(&req.key, req.hash)
            .map(|r| r.event)
            .filter(|e| e.0 > now);
        let old = previous.map(|e| index.by_time[&e]);
        let mut count = index.by_time.len() + usize::from(old.is_none());
        let mut weight = index.weight + req.weight as u128 - old.map_or(0, |u| u.weight as u128);
        let mut local = buckets[target].entries.len() + usize::from(old.is_none());
        let mut require = |i| {
            if slots.binary_search(&i).is_err() {
                required.insert(i);
            }
        };
        for (event, u) in &index.by_time {
            if event.0 > now {
                break;
            }
            require(u.slot);
            count -= 1;
            weight -= u.weight as u128;
            local -= usize::from(u.slot == slot);
        }
        let limit = config.max_entries.unwrap_or(usize::MAX);
        let per_shard = config.max_items_per_shard.unwrap_or(usize::MAX);
        let budget = options.memory_budget().map_or(u128::MAX, |w| w as u128);
        let sketch = index
            .admission
            .as_ref()
            .filter(|_| req.admission && old.is_none());
        let mut blocked = false;
        let mut frequency = None;
        let impossible =
            sketch.is_some() && (req.weight as u128 > budget || limit == 0 || per_shard == 0);
        if !impossible && deadline > now && (count > limit || weight > budget || local > per_shard)
        {
            // Plan conservatively without the incoming entry. If it ranks
            // first at commit, fewer existing victims will be necessary.
            for event in index.victims() {
                if event.0 <= now || Some(event) == previous {
                    continue;
                }
                let u = index.by_time[&event];
                if count <= limit && weight <= budget && u.slot != slot {
                    continue;
                }
                if let Some(sketch) = sketch
                    && *frequency.get_or_insert_with(|| sketch.estimate(req.hash))
                        <= sketch.estimate(u.hash)
                {
                    blocked = true;
                    break;
                }
                require(u.slot);
                count -= 1;
                weight -= u.weight as u128;
                local -= usize::from(u.slot == slot);
                if count <= limit && weight <= budget && local <= per_shard {
                    break;
                }
            }
        }
        if !required.is_empty() {
            return Ok(None);
        }
        while let Some((&event, u)) = index.by_time.first_key_value() {
            if event.0 > now {
                break;
            }
            let bucket = &mut buckets[slots.binary_search(&u.slot).unwrap()];
            let key = bucket.deadlines[&event].clone();
            self.retire(bucket, &key, RemovalCause::Expired, Some(index));
        }
        let req = input.take().unwrap();
        if impossible || blocked {
            if blocked {
                index.admission.as_mut().unwrap().rejected(req.hash);
            }
            self.state.rejected.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let stamp = self.state.sequence.fetch_add(1, Ordering::Relaxed);
        let usage = Usage {
            slot,
            hash: req.hash,
            hard,
            weight: req.weight,
            inserted: old.map_or(stamp, |u| u.inserted),
            accessed: stamp,
            frequency: old.map_or(1, |u| u.frequency.saturating_add(1)),
        };
        let bucket = &mut buckets[target];
        bucket.slot = slot;
        let (event, displaced) =
            bucket.insert(req.key, req.value, req.hash, deadline, &self.state.version);
        if let Some(event) = previous {
            index.remove(options, event);
        }
        index.insert(options, event, usage);
        if deadline <= now {
            let key = bucket.deadlines[&event].clone();
            self.retire(bucket, &key, RemovalCause::Expired, Some(index));
        }
        while index.by_time.len() > limit
            || index.weight > budget
            || buckets[target].entries.len() > per_shard
        {
            let global = index.by_time.len() > limit || index.weight > budget;
            let victim = index
                .victims()
                .find(|e| global || index.by_time[e].slot == slot)
                .expect("over capacity");
            let i = slots.binary_search(&index.by_time[&victim].slot).unwrap();
            let key = buckets[i].deadlines[&victim].clone();
            self.retire(&mut buckets[i], &key, RemovalCause::Capacity, Some(index));
        }
        Ok(displaced.map(|(_, record)| record.value))
    }
}
