//! Immediate reads share the same two-generation protocol on both runtimes.
use super::*;
use std::borrow::Borrow;

#[cfg(feature = "async")]
pub(super) fn try_tokio_read<T>(
    lock: &TokioRwLock<T>,
) -> Result<tokio::sync::RwLockReadGuard<'_, T>, WouldBlock> {
    lock.try_read().map_err(|_| WouldBlock)
}

use helpers::try_std_read;

fn try_shard_read<T>(
    lock: &ShardLock<T>,
) -> Result<parking_lot::MappedRwLockReadGuard<'_, T>, WouldBlock> {
    helpers::probe(lock.try_read())
}

macro_rules! immediate_reads {
    ($map:ident, $acquire:ident, $data:ident) => {
        impl<K, V, S> $map<K, V, S>
        where
            K: Eq + Hash + Clone + Send + Sync,
            V: Clone + Send + Sync,
            S: BuildHasher + Clone + Send + Sync,
        {
            /// Try to read a cloned value without waiting for map locks.
            /// A miss is `Ok(None)`. Contention returns [`WouldBlock`].
            /// This method is synchronous even on the Tokio map.
            pub fn try_get<Q>(&self, key: &Q) -> Result<Option<V>, WouldBlock>
            where
                K: Borrow<Q>,
                Q: Eq + Hash + ?Sized,
            {
                self.try_read_with(key, Clone::clone)
            }

            /// Try to project a borrowed value under its shard read lock.
            ///
            /// Routing, directory, data and capacity-policy locks are all
            /// acquired without waiting. A busy attempt skips the callback
            /// and hit/miss counters. Attempts bypass lock timing. User Hash,
            /// Eq and the callback must be short and must not reenter the map.
            pub fn try_read_with<Q, R>(
                &self,
                key: &Q,
                read: impl FnOnce(&V) -> R,
            ) -> Result<Option<R>, WouldBlock>
            where
                K: Borrow<Q>,
                Q: Eq + Hash + ?Sized,
            {
                let _routing = $acquire(&self.routing_lock)?;
                let hash = self.hasher.hash_one(key);
                let index = (hash % self.shard_count.load(Ordering::Relaxed) as u64) as usize;
                let slots;
                let local;
                let shard =
                    if let Some(shard) = _routing.as_ref().and_then(|dir| dir[index].as_ref()) {
                        Some(shard)
                    } else {
                        slots = $acquire(&self.shards)?;
                        local = slots[index].clone();
                        if local.is_some() {
                            drop(slots);
                        }
                        local.as_ref()
                    };
                // Pin the active shard or its empty slot until fallback has
                // completed. Promotion cannot slip between two probes.
                let active;
                let mut value = None;
                if let Some(shard) = shard {
                    active = $data(shard)?;
                    value = helpers::lookup(&active, key, hash);
                }
                let previous;
                let source;
                if value.is_none() && self.previous_shard_count.load(Ordering::Relaxed) != 0 {
                    previous = $acquire(&self.previous_shards)?;
                    if let Some(slots) = previous.as_ref()
                        && let Some(shard) = &slots[(hash % slots.len() as u64) as usize]
                    {
                        source = $data(shard)?;
                        value = helpers::lookup(&source, key, hash);
                    }
                }
                #[cfg(feature = "lifecycle")]
                self.lifecycle.record_access(key, value.is_some(), true)?;
                Ok(value.map(read))
            }
        }
    };
}

immediate_reads!(ShardedHashMap, try_std_read, try_shard_read);
#[cfg(feature = "async")]
immediate_reads!(AsyncShardedHashMap, try_tokio_read, try_tokio_read);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_while_readers_are_active_does_not_retain_retired_shards() {
        let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
        map.insert(1, 10);
        let retained = map.snapshot_view();
        // A layout can reuse a lock handle, but never the retired table.
        // Track the Cow storage separately from the actual migration source.
        let storage = Arc::downgrade(
            &map.shards.read().unwrap()[0]
                .as_ref()
                .unwrap()
                .read()
                .unwrap()
                .snapshot(),
        );
        let start = std::sync::Barrier::new(5);
        let retired = std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_eq!(map.get(&1), Some(10));
                    start.wait();
                    for _ in 0..1000 {
                        assert_eq!(map.get(&1), Some(10));
                    }
                });
            }
            start.wait();
            for _ in 0..8 {
                assert_eq!(map.publish_read_directory(), 1);
                assert!(map.release_read_directory());
            }
            map.publish_read_directory();
            map.start_rebalance_online(7).unwrap();
            let retired = Arc::downgrade(
                map.previous_shards.read().unwrap().as_ref().unwrap()[0]
                    .as_ref()
                    .unwrap(),
            );
            map.advance_rebalance(1);
            assert!(!map.release_read_directory());
            retired
        });
        assert!(retired.upgrade().is_none());
        assert_eq!(map.insert(1, 11), Some(10));
        assert_eq!(retained.get(&1), Some(&10));
        assert_eq!(map.get(&1), Some(11));
        assert!(storage.upgrade().is_some());
        drop(retained);
        assert!(storage.upgrade().is_none());
    }

    #[test]
    fn published_slots_bypass_directory_only_until_the_generation_changes() {
        let map = ShardedHashMap::new(1);
        assert_eq!(map.publish_read_directory(), 0);
        map.insert(1, 10);
        let busy = map.shards.write().unwrap();
        assert_eq!(map.try_get(&1), Err(WouldBlock));
        drop(busy);
        assert_eq!(map.publish_read_directory(), 1);
        map.insert(1, 11);
        let busy = map.shards.write().unwrap();
        assert_eq!(map.try_get(&1), Ok(Some(11)));
        drop(busy);
        map.start_rebalance_online(7).unwrap();
        assert!(!map.release_read_directory());
        map.insert(1, 12);
        assert_eq!(map.get(&1), Some(12));
        map.publish_read_directory();
        map.rebalance_to(3, RebalanceOptions::default()).unwrap();
        assert!(!map.release_read_directory());
        assert_eq!(map.try_get(&1), Ok(Some(12)));
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn tokio_published_slots_observe_live_values_and_retire_on_resize() {
        let map = AsyncShardedHashMap::new(3);
        map.insert(1, 10).await;
        assert_eq!(map.publish_read_directory().await, 1);
        let busy = map.shards.write().await;
        assert_eq!(map.try_get(&1), Ok(Some(10)));
        drop(busy);
        map.insert(1, 11).await;
        assert_eq!(map.get(&1).await, Some(11));
        map.start_rebalance_online(1).await.unwrap();
        assert!(!map.release_read_directory().await);
        map.insert(1, 12).await;
        map.publish_read_directory().await;
        assert!(map.release_read_directory().await);
        assert_eq!(map.try_get(&1), Ok(Some(12)));
    }

    #[test]
    fn busy_is_not_a_miss_and_never_runs_the_projection() {
        let map = ShardedHashMap::new(1);
        assert_eq!(map.try_get("job"), Ok(None));
        assert_eq!(map.initialized_shards(), 0);
        map.insert("job".to_owned(), 7);
        let probe = || {
            assert_eq!(
                map.try_read_with("job", |_| panic!("blocked")),
                Err(WouldBlock)
            )
        };
        let routing = map.routing_lock.write().unwrap();
        probe();
        drop(routing);
        let directory = map.shards.write().unwrap();
        probe();
        drop(directory);
        let shard = map.shards.read().unwrap()[0].clone().unwrap();
        let write = shard.write().unwrap();
        probe();
        drop(write);
        map.start_rebalance_online(7).unwrap();
        let old = map.previous_shards.write().unwrap();
        probe();
        // Pin the actual source. Its table may have moved out of the
        // direct handle that was active before start_rebalance_online.
        let source = old.as_ref().unwrap()[0].clone().unwrap();
        drop(old);
        let write = source.write().unwrap();
        probe();
        drop(write);
        assert_eq!(map.try_get("job"), Ok(Some(7)));
        assert_eq!(map.initialized_shards(), 0);
        map.advance_rebalance(1);
        assert_eq!(map.try_read_with("job", |n| n + 1), Ok(Some(8)));
        #[cfg(feature = "lifecycle")]
        {
            let stats = map.metrics_snapshot();
            assert_eq!((stats.hits, stats.misses), (2, 1));
        }
    }

    #[test]
    fn foreground_source_read_borrows_the_handle_until_the_projection_returns() {
        let map = ShardedHashMap::new(1);
        map.insert(0u64, 7);
        map.start_rebalance_online(3).unwrap();
        let source = Arc::downgrade(
            map.previous_shards.read().unwrap().as_ref().unwrap()[0]
                .as_ref()
                .unwrap(),
        );
        let owners = source.strong_count();
        let project = |value: &i32| {
            assert_eq!(source.strong_count(), owners);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    assert!(map.routing_lock.try_write().is_err());
                    assert_eq!(map.try_insert(0, 8), Err((0, 8)));
                });
            });
            *value
        };
        assert_eq!(map.read_with(&0, project), Some(7));
        #[cfg(feature = "advanced")]
        {
            map.enable_profiling(true);
            assert_eq!(map.read_with(&0, project), Some(7));
        }
        map.advance_rebalance(1);
        assert!(source.upgrade().is_none());
        assert_eq!(map.get(&0), Some(7));
    }

    #[test]
    fn immediate_read_recovers_a_poisoned_shard() {
        let map = ShardedHashMap::new(1);
        map.insert(1, 2);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.compute_if_present(&1, |_| panic!("before replacement"));
        }));
        assert!(failed.is_err());
        assert_eq!(map.try_get(&1), Ok(Some(2)));
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn tokio_immediate_reads_never_queue_on_either_generation() {
        let map = AsyncShardedHashMap::new(1);
        map.insert(1, 10).await;
        let shard = map.shards.read().await[0].clone().unwrap();
        let busy = || assert_eq!(map.try_get(&1), Err(WouldBlock));
        let write = shard.write().await;
        busy();
        drop(write);
        map.start_rebalance_online(2).await.unwrap();
        let write = shard.write().await;
        busy();
        drop(write);
        assert_eq!(map.try_read_with(&1, |v| v + 1), Ok(Some(11)));
        let write = map.routing_lock.write().await;
        busy();
        drop(write);
        let write = map.shards.write().await;
        busy();
        drop(write);
        map.advance_rebalance(1).await;
        assert_eq!(map.try_get(&1), Ok(Some(10)));
        assert_eq!(map.try_get(&99), Ok(None));
        #[cfg(feature = "lifecycle")]
        assert_eq!(map.metrics_snapshot().total_gets, 3);
    }
}
