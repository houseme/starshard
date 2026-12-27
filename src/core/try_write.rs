//! Lock order matches point operations. A failed probe never takes ownership
//! of the payload, promotes a key, or starts a policy mutation.
use super::*;
use helpers::{try_std_read, try_std_write};
use std::borrow::Borrow;
use types::ShardData;

fn try_shard_write<T>(lock: &ShardLock<T>) -> Result<shard_lock::Writer<'_, T>, WouldBlock> {
    helpers::probe(lock.try_write())
}

#[cfg(feature = "async")]
fn try_tokio_write<T>(
    lock: &TokioRwLock<T>,
) -> Result<tokio::sync::RwLockWriteGuard<'_, T>, WouldBlock> {
    lock.try_write().map_err(|_| WouldBlock)
}

macro_rules! immediate_writes {
    ($map:ident, $lock:ident, $read:ident, $write:ident, $data:ident) => {
        impl<K, V, S> $map<K, V, S>
        where
            K: Eq + Hash + Clone + Send + Sync,
            V: Clone + Send + Sync,
            S: BuildHasher + Clone + Send + Sync,
        {
            /// Attempt an insertion without waiting for locks. On contention
            /// returns the original pair, ready to retry. A successful change
            /// updates policy metadata but leaves capacity enforcement to a
            /// worker, a regular mutation or explicit maintenance.
            pub fn try_insert(&self, key: K, value: V) -> Result<Option<V>, (K, V)> {
                self.try_change(key, value, false, |v, _| (EntryAction::Set(v), ()))
                    .map(|(_, previous)| previous)
            }

            /// Inspect and optionally change one logical entry without queueing.
            /// The callback runs exactly once on success, under the necessary
            /// write locks. Keep it short and do not reenter the map. On
            /// contention both key and uncalled callback are returned for retry.
            /// A keep or absent removal does not initialize a shard or refresh
            /// eviction history. Capacity sweeps are deferred as for try_insert.
            ///
            /// ```
            /// use starshard::{EntryAction, ShardedHashMap};
            /// let map = ShardedHashMap::new(4);
            /// let result = map.try_entry("jobs", |old| {
            ///     let next = old.copied().unwrap_or(0) + 1;
            ///     (EntryAction::Set(next), next)
            /// });
            /// assert_eq!(result.ok(), Some(1));
            /// ```
            pub fn try_entry<R, F>(&self, key: K, decide: F) -> Result<R, (K, F)>
            where
                F: FnOnce(Option<&V>) -> (EntryAction<V>, R),
            {
                self.try_change(key, decide, true, |decide, old| decide(old))
                    .map(|(result, _)| result)
            }

            // A blind insertion shares the probe sequence without paying for
            // a preliminary lookup. Nothing may return WouldBlock after decide.
            #[inline]
            fn try_change<I, R>(
                &self,
                key: K,
                input: I,
                inspect: bool,
                decide: impl FnOnce(I, Option<&V>) -> (EntryAction<V>, R),
            ) -> Result<(R, Option<V>), (K, I)> {
                let mut key_slot = Some(key);
                let mut input = Some(input);
                let mut output = None;
                let mut incoming = None;
                let mut _removed = None;
                #[cfg(feature = "lifecycle")]
                let mut _retired = None;
                let mut displaced = None;
                // A failing user Hash/Eq may leave a prepared key unconsumed.
                // Retire that copy after every map and policy guard has dropped.
                #[cfg(feature = "lifecycle")]
                let mut prepared = None;
                let attempt = (|| -> Result<(), WouldBlock> {
                    let _routing = $read(&self.routing_lock)?;
                    let key = key_slot.as_ref().unwrap();
                    let hash = self.hasher.hash_one(key);
                    let slots = $read(&self.shards)?;
                    let index = (hash % slots.len() as u64) as usize;
                    let mut cold;
                    let mut vacant = None;
                    let mut active = if let Some(shard) = &slots[index] {
                        Some($data(shard)?)
                    } else {
                        drop(slots);
                        cold = $write(&self.shards)?;
                        // Recheck after upgrading the directory. If still
                        // vacant, keep the slot pinned until all probes pass.
                        match &mut cold[index] {
                            Some(shard) => Some($data(shard)?),
                            slot @ None => {
                                vacant = Some(slot);
                                None
                            }
                        }
                    };
                    let previous;
                    let mut source = None;
                    let migrating = self.previous_shard_count.load(Ordering::Relaxed) != 0;
                    let current = if migrating || inspect {
                        active
                            .as_deref()
                            .and_then(|data| helpers::lookup(data, key, hash))
                    } else {
                        None
                    };
                    if migrating && current.is_none() {
                        previous = $read(&self.previous_shards)?;
                        if let Some(slots) = previous.as_ref()
                            && let Some(shard) = &slots[(hash % slots.len() as u64) as usize]
                        {
                            source = Some($data(shard)?);
                        }
                    }
                    #[cfg(feature = "lifecycle")]
                    let policy = self.lifecycle.try_write(key)?;
                    let in_source = current.is_none();
                    let old = current.or_else(|| {
                        if inspect {
                            source
                                .as_deref()
                                .and_then(|data| helpers::lookup(data, key, hash))
                        } else {
                            None
                        }
                    });
                    let present = old.is_some();
                    let (action, result) = decide(input.take().unwrap(), old);
                    output = Some(result);
                    match action {
                        EntryAction::Keep => return Ok(()),
                        EntryAction::Remove if !present => return Ok(()),
                        EntryAction::Remove => {
                            let data = if in_source {
                                source.as_deref_mut()
                            } else {
                                active.as_deref_mut()
                            }
                            .unwrap();
                            #[cfg(feature = "lifecycle")]
                            let ticket = self.lifecycle.mutation();
                            _removed = ShardMutation::new(data, &self.total_len, &self.write_epoch)
                                .remove_hashed(key, hash);
                            #[cfg(feature = "lifecycle")]
                            {
                                _retired = _removed.as_ref().and_then(|_| policy.remove(key));
                                ticket.finish();
                            }
                            return Ok(());
                        }
                        EntryAction::Set(value) => incoming = Some(value),
                    };
                    let mut initialized;
                    let active = match active.as_deref_mut() {
                        Some(data) => data,
                        None => {
                            let hint = self
                                .capacity_hint
                                .load(Ordering::Relaxed)
                                .div_ceil(self.shard_count.load(Ordering::Relaxed));
                            let shard = vacant.unwrap().insert(Arc::new($lock::new(
                                ShardData::empty(self.hasher.clone(), self.snapshot_mode, hint),
                            )));
                            initialized =
                                $data(shard).expect("new shard under exclusive directory lock");
                            &mut *initialized
                        }
                    };
                    #[cfg(feature = "lifecycle")]
                    {
                        prepared = policy.prepare(key, incoming.as_ref().unwrap());
                    }
                    if let Some(source) = source.as_deref_mut() {
                        promote_entry(active, source, key);
                    }
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    let key = key_slot.take().unwrap();
                    displaced = ShardMutation::new(active, &self.total_len, &self.write_epoch)
                        .insert_routed(key, incoming.take().unwrap(), hash);
                    #[cfg(feature = "lifecycle")]
                    {
                        policy.insert(prepared.as_ref(), displaced.is_some());
                        ticket.finish();
                    }
                    Ok(())
                })();
                match attempt {
                    Ok(()) => Ok((output.unwrap(), displaced)),
                    Err(WouldBlock) => Err((key_slot.unwrap(), input.unwrap())),
                }
            }

            /// Remove by borrowed key without waiting for locks. A miss is
            /// Ok(None). Like try_insert, this never runs a capacity sweep.
            pub fn try_remove<Q>(&self, key: &Q) -> Result<Option<V>, WouldBlock>
            where
                K: Borrow<Q>,
                Q: Eq + Hash + ?Sized,
            {
                let removed;
                #[cfg(feature = "lifecycle")]
                let _retired;
                {
                    let _routing = $read(&self.routing_lock)?;
                    let hash = self.hasher.hash_one(key);
                    let slots = $read(&self.shards)?;
                    let mut active = slots[(hash % slots.len() as u64) as usize]
                        .as_ref()
                        .map(|shard| $data(shard))
                        .transpose()?;
                    let previous;
                    let mut fallback;
                    let data = match active.as_deref_mut() {
                        Some(data)
                            if self.previous_shard_count.load(Ordering::Relaxed) == 0
                                || helpers::lookup(data, key, hash).is_some() =>
                        {
                            data
                        }
                        _ => {
                            if self.previous_shard_count.load(Ordering::Relaxed) == 0 {
                                return Ok(None);
                            }
                            previous = $read(&self.previous_shards)?;
                            let Some(slots) = previous.as_ref() else {
                                return Ok(None);
                            };
                            let Some(shard) = &slots[(hash % slots.len() as u64) as usize] else {
                                return Ok(None);
                            };
                            fallback = $data(shard)?;
                            &mut *fallback
                        }
                    };
                    if data.is_retained() && helpers::lookup(data, key, hash).is_none() {
                        return Ok(None);
                    }
                    #[cfg(feature = "lifecycle")]
                    let policy = self.lifecycle.try_write(key)?;
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    removed = ShardMutation::new(data, &self.total_len, &self.write_epoch)
                        .remove_hashed(key, hash);
                    #[cfg(feature = "lifecycle")]
                    {
                        _retired = removed.as_ref().and_then(|_| policy.remove(key));
                        ticket.finish();
                    }
                }
                Ok(removed.map(|(_, value)| value))
            }
        }
    };
}

immediate_writes!(
    ShardedHashMap,
    ShardLock,
    try_std_read,
    try_std_write,
    try_shard_write
);
#[cfg(feature = "async")]
use super::try_read::try_tokio_read;
#[cfg(feature = "async")]
immediate_writes!(
    AsyncShardedHashMap,
    TokioRwLock,
    try_tokio_read,
    try_tokio_write,
    try_tokio_write
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_hits_do_not_depend_on_a_busy_source() {
        let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
        map.batch_insert([(1, 10), (2, 20)]);
        let before = map.snapshot_view();
        map.start_rebalance_online(7).unwrap();
        assert_eq!(map.insert(1, 11), Some(10));
        let source = map.previous_shards.read().unwrap().as_ref().unwrap()[0]
            .clone()
            .unwrap();
        let held = source.write().unwrap();
        assert_eq!(map.try_insert(1, 12), Ok(Some(11)));
        assert_eq!(
            map.try_entry(1, |v| (EntryAction::Set(v.unwrap() + 1), v.copied()))
                .ok(),
            Some(Some(12))
        );
        assert_eq!(map.try_insert(2, 21), Err((2, 21)));
        assert!(
            map.try_entry::<(), _>(2, |_| panic!("busy source"))
                .is_err()
        );
        assert_eq!(map.try_get(&1), Ok(Some(13)));
        drop(held);
        map.advance_rebalance(1);
        assert_eq!(map.get(&1), Some(13));
        assert_eq!(map.get(&2), Some(20));
        assert_eq!(before.get(&1), Some(&10));
        assert_eq!(map.len(), 2);
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn timed_overwrite_uses_only_the_active_shard_on_a_hit() {
        let map = AsyncShardedHashMap::new(1);
        map.batch_insert([(1, 10), (2, 20)]).await;
        map.start_rebalance_online(3).await.unwrap();
        assert_eq!(map.insert(1, 11).await, Some(10));
        let source = map.previous_shards.read().await.as_ref().unwrap()[0]
            .clone()
            .unwrap();
        let held = source.write().await;
        assert_eq!(map.try_insert(1, 12), Ok(Some(11)));
        assert_eq!(
            map.insert_timeout(1, 13, std::time::Duration::from_secs(1))
                .await,
            Ok(Some(12))
        );
        assert_eq!(map.try_insert(2, 21), Err((2, 21)));
        drop(held);
        map.advance_rebalance(1).await;
        assert_eq!(map.get(&1).await, Some(13));
        assert_eq!(map.get(&2).await, Some(20));
    }
}
