//! Lock order matches point operations. A failed probe never takes ownership
//! of the payload, promotes a key, or starts a policy mutation.
use super::*;
use helpers::{try_std_read, try_std_write};
use std::borrow::Borrow;
use types::ShardData;

#[cfg(feature = "async")]
fn try_tokio_write<T>(
    lock: &TokioRwLock<T>,
) -> Result<tokio::sync::RwLockWriteGuard<'_, T>, WouldBlock> {
    lock.try_write().map_err(|_| WouldBlock)
}

macro_rules! immediate_writes {
    ($map:ident, $lock:ident, $read:ident, $write:ident) => {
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
                let mut input = Some((key, value));
                let mut displaced = None;
                // A failing user Hash/Eq may leave a prepared key unconsumed.
                // Retire that copy after every map and policy guard has dropped.
                #[cfg(feature = "lifecycle")]
                let mut prepared = None;
                let attempt = (|| -> Result<(), WouldBlock> {
                    let _routing = $read(&self.routing_lock)?;
                    let (key, value) = input.as_ref().unwrap();
                    let hash = self.hasher.hash_one(key);
                    let slots = $read(&self.shards)?;
                    let index = (hash % slots.len() as u64) as usize;
                    let mut cold;
                    let mut vacant = None;
                    let mut active = if let Some(shard) = &slots[index] {
                        Some($write(shard)?)
                    } else {
                        drop(slots);
                        cold = $write(&self.shards)?;
                        // Recheck after upgrading the directory. If still
                        // vacant, keep the slot pinned until all probes pass.
                        match &mut cold[index] {
                            Some(shard) => Some($write(shard)?),
                            slot @ None => {
                                vacant = Some(slot);
                                None
                            }
                        }
                    };
                    let previous;
                    let mut source = None;
                    if self.previous_shard_count.load(Ordering::Relaxed) != 0 {
                        previous = $read(&self.previous_shards)?;
                        if let Some(slots) = previous.as_ref()
                            && let Some(shard) = &slots[(hash % slots.len() as u64) as usize]
                        {
                            source = Some($write(shard)?);
                        }
                    }
                    #[cfg(feature = "lifecycle")]
                    let policy = self.lifecycle.try_write(key)?;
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
                            initialized = $write(shard)?;
                            &mut *initialized
                        }
                    };
                    #[cfg(feature = "lifecycle")]
                    {
                        prepared = policy.prepare(key, value);
                    }
                    #[cfg(not(feature = "lifecycle"))]
                    let _ = value;
                    if let Some(source) = source.as_deref_mut() {
                        promote_entry(active, source, key);
                    }
                    #[cfg(feature = "lifecycle")]
                    let ticket = self.lifecycle.mutation();
                    let (key, value) = input.take().unwrap();
                    displaced = ShardMutation::new(active, &self.total_len, &self.write_epoch)
                        .insert(key, value);
                    #[cfg(feature = "lifecycle")]
                    {
                        policy.insert(prepared.as_ref(), displaced.is_some());
                        ticket.finish();
                    }
                    Ok(())
                })();
                match attempt {
                    Ok(()) => Ok(displaced),
                    Err(WouldBlock) => Err(input.unwrap()),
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
                        .map(|shard| $write(shard))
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
                            fallback = $write(shard)?;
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

immediate_writes!(ShardedHashMap, StdRwLock, try_std_read, try_std_write);
#[cfg(feature = "async")]
use super::try_read::try_tokio_read;
#[cfg(feature = "async")]
immediate_writes!(
    AsyncShardedHashMap,
    TokioRwLock,
    try_tokio_read,
    try_tokio_write
);
