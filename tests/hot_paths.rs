use starshard::{ShardedHashMap, SnapshotMode};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn conditional_misses_keep_cold_slots_unallocated() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    for migrating in [false, true] {
        if migrating {
            map.insert(String::from("old"), 10);
            map.start_rebalance_online(7).unwrap();
        }
        let before = map.snapshot_view();
        let key = String::from("missing");
        assert_eq!(map.remove_borrowed("missing"), None);
        assert_eq!(map.batch_remove([key.clone(), key.clone()]), 0);
        assert_eq!(map.compute_if_present(&key, |_| panic!("missing")), None);
        #[cfg(feature = "advanced")]
        {
            assert_eq!(
                map.compare_and_swap(&key, &0, 42),
                starshard::CasResult::Failure(42)
            );
            assert!(!map.compare_and_remove(&key, &0));
        }
        assert_eq!(map.initialized_shards(), 0);
        assert_eq!(map.snapshot_view().version(), before.version());
        #[cfg(feature = "lifecycle")]
        {
            let metrics = map.metrics_snapshot();
            assert_eq!(
                metrics.misses,
                if cfg!(feature = "advanced") { 3 } else { 1 }
            );
            assert_eq!(metrics.total_removes, 0);
            map.reset_metrics();
        }
    }
    assert_eq!(
        map.compute_if_present(&"old".into(), |v| Some(v + 1)),
        Some(11)
    );
    assert_eq!(map.remove_borrowed("old"), Some(11));
    assert!(map.is_empty());
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_conditional_misses_keep_cold_slots_unallocated() {
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    for migrating in [false, true] {
        if migrating {
            map.insert(String::from("old"), 10).await;
            map.start_rebalance_online(7).await.unwrap();
        }
        let before = map.snapshot_view().await;
        let key = String::from("missing");
        assert_eq!(map.remove_borrowed("missing").await, None);
        assert_eq!(map.batch_remove([key.clone(), key.clone()]).await, 0);
        assert_eq!(
            map.compute_if_present(&key, |_| panic!("missing")).await,
            None
        );
        #[cfg(feature = "advanced")]
        {
            assert_eq!(
                map.compare_and_swap(&key, &0, 42).await,
                starshard::CasResult::Failure(42)
            );
            assert!(!map.compare_and_remove(&key, &0).await);
        }
        assert_eq!(map.initialized_shards().await, 0);
        assert_eq!(map.snapshot_view().await.version(), before.version());
        #[cfg(feature = "lifecycle")]
        {
            let metrics = map.metrics_snapshot();
            assert_eq!(
                metrics.misses,
                if cfg!(feature = "advanced") { 3 } else { 1 }
            );
            assert_eq!(metrics.total_removes, 0);
            map.reset_metrics();
        }
    }
    assert_eq!(
        map.compute_if_present(&"old".into(), |v| Some(v + 1)).await,
        Some(11)
    );
    assert_eq!(map.remove_borrowed("old").await, Some(11));
    assert!(map.is_empty().await);
}

struct Key(usize, Arc<AtomicUsize>);

impl Clone for Key {
    fn clone(&self) -> Self {
        self.1.fetch_add(1, Ordering::Relaxed);
        Self(self.0, self.1.clone())
    }
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Key {}

#[test]
fn migrating_overwrite_moves_the_stored_key_without_cloning_it() {
    let stored = Arc::new(AtomicUsize::new(0));
    let query = |i| Key(i, Arc::default());
    let map = ShardedHashMap::new(7);
    map.insert(Key(1, stored.clone()), 10);
    map.start_rebalance_online(1).unwrap();
    map.try_reserve(32).unwrap();
    let version = map.snapshot_view().version();
    stored.store(0, Ordering::Relaxed);
    assert_eq!(map.insert(query(1), 11), Some(10));
    assert_eq!(map.insert(query(1), 12), Some(11));
    assert_eq!(map.insert(query(2), 20), None);
    assert_eq!(stored.load(Ordering::Relaxed), 0);
    assert_eq!(map.len(), 2);
    assert_eq!(map.snapshot_view().version(), version + 3);
    map.advance_rebalance(7);
    assert_eq!(map.rebalance_telemetry().moved_entries, 0);
    let (key, value) = map.remove_if(&query(1), |_, _| true).unwrap();
    assert!(Arc::ptr_eq(&stored, &key.1));
    assert_eq!(value, 12);
    assert_eq!(map.get(&query(2)), Some(20));
}

#[test]
fn migrating_batch_preserves_cow_views_and_counts_only_new_keys() {
    let map = ShardedHashMap::with_snapshot_mode(2, SnapshotMode::Cow);
    map.batch_insert([(1, 10), (2, 20), (3, 30)]);
    let old = map.snapshot_view();
    map.start_rebalance_online(1).unwrap();
    map.try_reserve(32).unwrap();
    assert_eq!(map.batch_insert([(1, 11), (1, 12), (4, 40)]), 1);
    let mid = map.snapshot_view();
    assert_eq!(map.batch_insert([(2, 22), (3, 33), (5, 50)]), 1);
    map.advance_rebalance(2);
    let current = map.snapshot_view();
    assert_eq!(old.get(&1), Some(&10));
    assert_eq!(mid.get(&1), Some(&12));
    assert_eq!(mid.get(&2), Some(&20));
    assert_eq!(mid.get(&5), None);
    assert_eq!(current.len(), 5);
    assert_eq!(current.version(), old.version() + 6);
    for (key, value) in [(1, 12), (2, 22), (3, 33), (4, 40), (5, 50)] {
        assert_eq!(current.get(&key), Some(&value));
    }
}

#[test]
fn migration_reuses_each_prepared_key_once() {
    let clones = Arc::new(AtomicUsize::new(0));
    let map = ShardedHashMap::new(1);
    map.batch_insert((0..128).map(|k| (Key(k, clones.clone()), k)));
    map.start_rebalance_online(2).unwrap();
    assert_eq!(map.advance_rebalance(1), 1);
    assert_eq!(clones.load(Ordering::Relaxed), 128);
    for k in 0..128 {
        assert_eq!(map.get(&Key(k, clones.clone())), Some(k));
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_migration_reuses_each_prepared_key_once() {
    let clones = Arc::new(AtomicUsize::new(0));
    let map = starshard::AsyncShardedHashMap::new(1);
    map.batch_insert((0..128).map(|k| (Key(k, clones.clone()), k)))
        .await;
    map.start_rebalance_online(2).await.unwrap();
    assert_eq!(map.advance_rebalance(1).await, 1);
    assert_eq!(clones.load(Ordering::Relaxed), 128);
    for k in 0..128 {
        assert_eq!(map.get(&Key(k, clones.clone())).await, Some(k));
    }
}

#[cfg(feature = "advanced")]
#[test]
fn transaction_build_does_not_duplicate_user_keys() {
    let clones = Arc::new(AtomicUsize::new(0));
    let mut txn = starshard::Transaction::new();
    txn.read(Key(0, clones.clone()));
    txn.write(Key(1, clones.clone()), 10);
    txn.remove(Key(0, clones.clone()));
    assert_eq!(txn.len(), 3);
    assert_eq!(clones.load(Ordering::Relaxed), 0);
    let map = ShardedHashMap::new(3);
    assert!(matches!(
        map.execute_transaction(txn),
        starshard::TransactionResult::Committed(())
    ));
    assert_eq!(map.get(&Key(1, clones)), Some(10));
}

#[cfg(all(feature = "async", feature = "advanced"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opposite_transaction_orders_publish_complete_snapshots_during_migration() {
    use starshard::{AsyncShardedHashMap, Transaction, TransactionResult};
    use std::time::Duration;
    use tokio::sync::Barrier;

    tokio::time::timeout(Duration::from_secs(30), async {
        let map = AsyncShardedHashMap::with_snapshot_mode(17, SnapshotMode::Cow);
        map.batch_insert((0..64).map(|k| (k, 0))).await;
        map.start_rebalance_online(11).await.unwrap();
        // The previous lock list now has holes. A shard index cannot be
        // treated as a position in that list.
        assert_eq!(map.advance_rebalance(5).await, 5);
        let start = Arc::new(Barrier::new(3));
        let mut writers = Vec::new();
        for writer in 0..2 {
            let map = map.clone();
            let start = start.clone();
            writers.push(tokio::spawn(async move {
                start.wait().await;
                for round in 1..=32 {
                    let mut txn = Transaction::new();
                    for i in 0..64 {
                        let key = if writer == 0 { i } else { 63 - i };
                        txn.remove(key);
                        txn.write(key, round * 2 + writer);
                    }
                    assert!(matches!(
                        map.execute_transaction(txn).await,
                        TransactionResult::Committed(())
                    ));
                }
            }));
        }
        start.wait().await;
        for round in 0..64 {
            let view = map.snapshot_view().await;
            assert_eq!(view.len(), 64);
            let stamp = *view.iter().next().unwrap().1;
            assert!(view.iter().all(|(_, &value)| value == stamp));
            if round % 4 == 3 {
                map.advance_rebalance(1).await;
            }
            tokio::task::yield_now().await;
        }
        for writer in writers {
            writer.await.unwrap();
        }
        assert_eq!(map.rebalance_status().state, "idle");
        assert_eq!(map.len().await, 64);
        let last = map.get(&0).await.unwrap();
        assert!(matches!(last, 64 | 65));
        for key in 1..64 {
            assert_eq!(map.get(&key).await, Some(last));
        }
    })
    .await
    .expect("opposite transaction orders must make progress");
}

#[test]
fn stale_entry_handles_recheck_data_after_resize_and_removal() {
    use starshard::Entry;

    let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    let other = map.clone();
    let Entry::Vacant(vacant) = map.entry(7) else {
        panic!("new map")
    };
    assert_eq!(vacant.key(), &7);
    other.insert(7, 10);
    let old = other.snapshot_view();
    other.start_rebalance_online(5).unwrap();
    assert_eq!(vacant.insert(99), 10);
    let handle = map.entry(7);
    assert!(handle.is_occupied());
    assert_eq!(handle.key(), &7);
    let Entry::Occupied(occupied) = handle else {
        unreachable!()
    };
    assert_eq!(other.entry(7).insert(11), Some(10));
    assert_eq!(occupied.get(), Some(11));
    assert_eq!(occupied.insert(12), Some(11));
    let handle = map.entry(7);
    let Entry::Occupied(removed) = map.entry(7) else {
        panic!("key is present")
    };
    assert_eq!(other.entry(7).remove(), Some(12));
    other.clear();
    other.start_rebalance_online(9).unwrap();
    assert_eq!(removed.get(), None);
    assert_eq!(removed.remove(), None);
    let Entry::Vacant(empty) = handle.and_modify(|_| panic!("key was removed")) else {
        panic!("removed entry must be vacant");
    };
    assert_eq!(empty.into_key(), 7);
    assert_eq!(map.initialized_shards(), 0);
    assert_eq!(old.iter().next(), Some((&7, &10)));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_stale_entry_handles_recheck_data_after_resize_and_removal() {
    use starshard::{AsyncEntry, AsyncShardedHashMap};

    let map = AsyncShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    let other = map.clone();
    let AsyncEntry::Vacant(vacant) = map.entry(7).await else {
        panic!("new map")
    };
    assert_eq!(vacant.key(), &7);
    other.insert(7, 10).await;
    let old = other.snapshot_view().await;
    other.start_rebalance_online(5).await.unwrap();
    assert_eq!(vacant.insert(99).await, 10);
    let handle = map.entry(7).await;
    assert!(handle.is_occupied());
    assert_eq!(handle.key(), &7);
    let AsyncEntry::Occupied(occupied) = handle else {
        unreachable!()
    };
    assert_eq!(other.entry(7).await.insert(11).await, Some(10));
    assert_eq!(occupied.get().await, Some(11));
    assert_eq!(occupied.insert(12).await, Some(11));
    let handle = map.entry(7).await;
    let AsyncEntry::Occupied(removed) = map.entry(7).await else {
        panic!("key is present")
    };
    assert_eq!(other.entry(7).await.remove().await, Some(12));
    other.clear().await;
    other.start_rebalance_online(9).await.unwrap();
    assert_eq!(removed.get().await, None);
    assert_eq!(removed.remove().await, None);
    let AsyncEntry::Vacant(empty) = handle.and_modify(|_| panic!("key was removed")).await else {
        panic!("removed entry must be vacant");
    };
    assert_eq!(empty.into_key(), 7);
    assert_eq!(map.initialized_shards().await, 0);
    assert_eq!(old.iter().next(), Some((&7, &10)));
}

#[test]
fn deleting_previous_entries_needs_no_key_copies_or_active_slots() {
    let copies = Arc::new(AtomicUsize::new(0));
    let key = |id| Key(id, copies.clone());
    let map = ShardedHashMap::with_snapshot_mode(7, SnapshotMode::Cached);
    map.batch_insert((0..1024).map(|i| (key(i), i)));
    let before = map.shared_snapshot();
    map.start_rebalance_online(29).unwrap();
    copies.store(0, Ordering::Relaxed);
    assert_eq!(map.batch_remove((0..1024).map(key)), 1024);
    assert_eq!(copies.load(Ordering::Relaxed), 0);
    assert_eq!(map.initialized_shards(), 0);
    assert!(map.is_empty());
    assert!(map.shared_snapshot().is_empty());
    assert_eq!(before.len(), 1024);
    assert_eq!(map.advance_rebalance(7), 7);
    assert_eq!(map.rebalance_telemetry().moved_entries, 0);
    #[cfg(feature = "lifecycle")]
    assert_eq!(map.metrics_snapshot().total_removes, 1024);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_deleting_previous_entries_needs_no_key_copies_or_active_slots() {
    let copies = Arc::new(AtomicUsize::new(0));
    let key = |id| Key(id, copies.clone());
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(7, SnapshotMode::Cached);
    map.batch_insert((0..1024).map(|i| (key(i), i))).await;
    let before = map.shared_snapshot().await;
    map.start_rebalance_online(29).await.unwrap();
    copies.store(0, Ordering::Relaxed);
    assert_eq!(map.batch_remove((0..1024).map(key)).await, 1024);
    assert_eq!(copies.load(Ordering::Relaxed), 0);
    assert_eq!(map.initialized_shards().await, 0);
    assert!(map.is_empty().await);
    assert!(map.shared_snapshot().await.is_empty());
    assert_eq!(before.len(), 1024);
    assert_eq!(map.advance_rebalance(7).await, 7);
    assert_eq!(map.rebalance_telemetry().moved_entries, 0);
    #[cfg(feature = "lifecycle")]
    assert_eq!(map.metrics_snapshot().total_removes, 1024);
}

fn check_race(removed: Option<u32>, replaced: Option<u32>, current: Option<u32>) {
    // Either deletion wins and the writer inserts a fresh value, or the
    // writer promotes and replaces the old value before deletion.
    assert!(
        matches!(
            (removed, replaced, current),
            (Some(1), None, Some(2)) | (Some(2), Some(1), None)
        ),
        "removed={removed:?}, replaced={replaced:?}, current={current:?}"
    );
}

#[test]
fn deletion_and_promotion_linearize_during_resize() {
    let map = ShardedHashMap::with_snapshot_mode(13, SnapshotMode::Cow);
    map.batch_insert((0..1024).map(|key| (key, 1)));
    map.start_rebalance_online(7).unwrap();
    let view = map.snapshot_view();
    let start = std::sync::Barrier::new(2);
    let (removed, replaced) = std::thread::scope(|scope| {
        let deletes = scope.spawn(|| {
            start.wait();
            (0..1024).map(|key| map.remove(&key)).collect::<Vec<_>>()
        });
        start.wait();
        let writes = (0..1024).map(|key| map.insert(key, 2)).collect::<Vec<_>>();
        (deletes.join().unwrap(), writes)
    });
    map.advance_rebalance(13);
    for key in 0..1024 {
        check_race(removed[key], replaced[key], map.get(&key));
    }
    assert_eq!(
        map.len(),
        replaced.iter().filter(|item| item.is_none()).count()
    );
    assert_eq!(view.iter().filter(|(_, v)| **v == 1).count(), 1024);
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_deletion_and_promotion_linearize_during_resize() {
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(13, SnapshotMode::Cow);
    map.batch_insert((0..1024).map(|key| (key, 1))).await;
    map.start_rebalance_online(7).await.unwrap();
    let view = map.snapshot_view().await;
    let start = Arc::new(tokio::sync::Barrier::new(2));
    let worker = map.clone();
    let ready = start.clone();
    let deletes = tokio::spawn(async move {
        ready.wait().await;
        let mut removed = Vec::new();
        for key in 0..1024 {
            removed.push(worker.remove(&key).await);
        }
        removed
    });
    start.wait().await;
    let mut replaced = Vec::new();
    for key in 0..1024 {
        replaced.push(map.insert(key, 2).await);
    }
    let removed = deletes.await.unwrap();
    map.advance_rebalance(13).await;
    for key in 0..1024 {
        check_race(removed[key], replaced[key], map.get(&key).await);
    }
    assert_eq!(
        map.len().await,
        replaced.iter().filter(|item| item.is_none()).count()
    );
    assert_eq!(view.iter().filter(|(_, v)| **v == 1).count(), 1024);
}

#[test]
fn remove_entry_returns_the_stored_key_even_after_reinsertion() {
    for migrating in [false, true] {
        let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
        let lookup = Arc::<str>::from("job");
        map.insert(lookup.clone(), 1);
        let starshard::Entry::Occupied(handle) = map.entry(lookup.clone()) else {
            panic!("missing initial key");
        };
        assert_eq!(map.remove(&lookup), Some(1));
        let stored = Arc::<str>::from("job");
        map.insert(stored.clone(), 2);
        let view = map.snapshot_view();
        if migrating {
            map.start_rebalance_online(7).unwrap();
        }
        let (key, value) = handle.remove_entry().unwrap();
        assert!(Arc::ptr_eq(&key, &stored));
        assert_eq!(value, 2);
        assert!(map.is_empty());
        assert_eq!(view.len(), 1);
        assert!(map.snapshot_view().version() > view.version());
        #[cfg(feature = "lifecycle")]
        assert_eq!(map.metrics_snapshot().total_removes, 2);
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_remove_entry_returns_the_stored_key_even_after_reinsertion() {
    for migrating in [false, true] {
        let map = starshard::AsyncShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
        let lookup = Arc::<str>::from("job");
        map.insert(lookup.clone(), 1).await;
        let starshard::AsyncEntry::Occupied(handle) = map.entry(lookup.clone()).await else {
            panic!("missing initial key");
        };
        assert_eq!(map.remove(&lookup).await, Some(1));
        let stored = Arc::<str>::from("job");
        map.insert(stored.clone(), 2).await;
        let view = map.snapshot_view().await;
        if migrating {
            map.start_rebalance_online(7).await.unwrap();
        }
        let (key, value) = handle.remove_entry().await.unwrap();
        assert!(Arc::ptr_eq(&key, &stored));
        assert_eq!(value, 2);
        assert!(map.is_empty().await);
        assert_eq!(view.len(), 1);
        assert!(map.snapshot_view().await.version() > view.version());
        #[cfg(feature = "lifecycle")]
        assert_eq!(map.metrics_snapshot().total_removes, 2);
    }
}

#[test]
fn read_hits_reuse_routing_hash_and_custom_builders_can_use_another_seed() {
    use std::hash::{BuildHasher, DefaultHasher};
    #[derive(Clone)]
    struct Count(Arc<AtomicUsize>);
    impl PartialEq for Count {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }
    impl Eq for Count {}
    impl Hash for Count {
        fn hash<H: Hasher>(&self, h: &mut H) {
            self.0.fetch_add(1, Ordering::Relaxed);
            h.write_u64(1);
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let key = Count(calls.clone());
    let map = ShardedHashMap::with_snapshot_mode(7, SnapshotMode::Cow);
    map.insert(key.clone(), 17);
    for migrating in [false, true] {
        if migrating {
            map.start_rebalance_online(11).unwrap();
        }
        let view = map.snapshot_view();
        calls.store(0, Ordering::Relaxed);
        assert_eq!(map.get(&key), Some(17));
        assert_eq!(map.try_get(&key), Ok(Some(17)));
        assert_eq!(view.get(&key), Some(&17));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        if !migrating {
            calls.store(0, Ordering::Relaxed);
            assert_eq!(map.insert(key.clone(), 17), Some(17));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    drop(map);
    let map = ShardedHashMap::new(3);
    map.insert(key.clone(), 0);
    calls.store(0, Ordering::Relaxed);
    assert_eq!(map.update_with(&key, |v| *v += 1), Some(()));
    assert_eq!(calls.load(Ordering::Relaxed), 1, "rehash under write lock");
    #[cfg(feature = "lifecycle")]
    {
        assert_eq!(map.update_with(&Count(Arc::default()), |_| panic!()), None);
        let stats = map.metrics_snapshot();
        assert_eq!((stats.hits, stats.misses, stats.total_inserts), (1, 1, 2));
        assert_eq!((stats.total_gets, stats.hit_rate), (2, 0.5));
        map.reset_metrics();
        let reset = map.metrics_snapshot();
        assert_eq!(
            (reset.hits, reset.total_inserts, reset.total_gets),
            (0, 0, 0)
        );
    }

    calls.store(0, Ordering::Relaxed);
    assert_eq!(map.remove(&key), Some(1));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // The lookup hint can differ from a data shard's hash. A miss must
    // retry with the shard builder before declaring absence.
    struct Seed(u64);
    impl Clone for Seed {
        fn clone(&self) -> Self {
            Self(self.0 + 1)
        }
    }
    impl BuildHasher for Seed {
        type Hasher = DefaultHasher;
        fn build_hasher(&self) -> Self::Hasher {
            let mut h = DefaultHasher::new();
            h.write_u64(self.0);
            h
        }
    }
    let custom = ShardedHashMap::with_shards_and_hasher(5, Seed(19));
    custom.insert("cargo".to_owned(), 3);
    assert_eq!(custom.insert("cargo".to_owned(), 4), Some(3));
    assert_eq!(custom.len(), 1);
    assert_eq!(custom.get_borrowed("cargo"), Some(4));
    assert_eq!(custom.try_get("cargo"), Ok(Some(4)));
    assert_eq!(custom.try_get("absent"), Ok(None));
    assert_eq!(custom.update_with("cargo", |n| *n += 1), Some(()));
    assert_eq!(custom.get_borrowed("cargo"), Some(5));
    let keys = ["cargo", "missing", "cargo"];
    assert_eq!(
        custom.batch_read_borrowed(&keys, |n| *n),
        [Some(5), None, Some(5)]
    );
    assert_eq!(
        custom.batch_update_borrowed(&keys, |n| {
            *n += 1;
            *n
        }),
        [Some(6), None, Some(7)]
    );
    custom.start_rebalance_online(9).unwrap();
    while !custom
        .advance_rebalance_shared(&Default::default())
        .complete
    {}
    assert_eq!(custom.get_borrowed("cargo"), Some(7));
    custom.start_rebalance_online(2).unwrap();
    custom.advance_rebalance(9);
    custom.start_rebalance_online(1).unwrap();
    custom.try_reserve(16).unwrap();
    assert_eq!(custom.insert("cargo".to_owned(), 8), Some(7));
    assert_eq!(custom.insert("cargo".to_owned(), 9), Some(8));
    assert_eq!(custom.len(), 1);
    custom.advance_rebalance(2);
    assert_eq!(custom.try_remove("cargo"), Ok(Some(9)));
}

#[derive(Clone)]
struct WideKey(String, Arc<AtomicUsize>);
impl PartialEq for WideKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for WideKey {}
impl Hash for WideKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.hash(state);
    }
}

#[test]
fn wide_overwrites_reuse_the_hash_and_preserve_the_stored_key() {
    let calls = Arc::new(AtomicUsize::new(0));
    let key = WideKey("wide".repeat(64), calls.clone());
    let map = ShardedHashMap::new(4);
    map.insert(key.clone(), 1);
    calls.store(0, Ordering::Relaxed);
    assert_eq!(map.insert(key.clone(), 2), Some(1));
    assert_eq!(map.try_insert(key.clone(), 3).ok(), Some(Some(2)));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let other = WideKey(key.0.clone(), Arc::default());
    assert_eq!(map.insert(other, 3), Some(3));
    let (stored, v) = map.remove_if(&key, |_, _| true).unwrap();
    assert!(Arc::ptr_eq(&stored.1, &calls));
    assert_eq!(v, 3);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_wide_overwrites_reuse_the_hash() {
    let calls = Arc::new(AtomicUsize::new(0));
    let key = WideKey("wide".repeat(64), calls.clone());
    let map = starshard::AsyncShardedHashMap::new(4);
    map.insert(key.clone(), 1).await;
    calls.store(0, Ordering::Relaxed);
    assert_eq!(map.insert(key.clone(), 2).await, Some(1));
    assert_eq!(
        map.insert_timeout(key.clone(), 3, std::time::Duration::from_secs(1))
            .await
            .ok(),
        Some(Some(2))
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(map.len().await, 1);
}

#[test]
fn hot_readers_observe_ordered_writes_across_shared_batches() {
    let map = ShardedHashMap::with_snapshot_mode(17, SnapshotMode::Cow);
    map.batch_insert((0..1024usize).map(|key| (key, 0usize)));
    let old = map.snapshot_view();
    let gate = std::sync::Barrier::new(9);
    std::thread::scope(|scope| {
        for _ in 0..7 {
            scope.spawn(|| {
                assert_eq!(map.get(&0), Some(0));
                gate.wait();
                let mut seen = 0;
                for _ in 0..4096 {
                    let value = map.read_with(&0, |v| *v).unwrap();
                    assert!((seen..=4096).contains(&value));
                    seen = value;
                }
            });
        }
        scope.spawn(|| {
            gate.wait();
            for i in 1..=4096 {
                assert_eq!(map.insert(0, i), Some(i - 1));
            }
        });
        gate.wait();
        for count in [64, 3, 17] {
            map.rebalance_to_with_mode(
                count,
                starshard::RebalanceOptions {
                    batch_size: 16,
                    max_pause_ns: 50_000,
                    ..Default::default()
                },
                starshard::RebalanceMode::Shared,
            )
            .unwrap();
        }
    });
    let current = map.snapshot_view();
    assert_eq!(old.get(&0), Some(&0));
    assert_eq!(current.get(&0), Some(&4096));
    assert_eq!(current.len(), old.len());
    assert_eq!(current.version(), old.version() + 4096);
}

#[test]
fn point_writers_survive_repeated_layout_changes_and_drain() {
    let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    map.batch_insert((0..8).map(|key| (key, 0)));
    let old = map.snapshot_view();
    let start = std::sync::Barrier::new(9);
    std::thread::scope(|scope| {
        for key in 0..8 {
            let worker = map.clone();
            let start = &start;
            scope.spawn(move || {
                assert_eq!(worker.get(&key), Some(0));
                start.wait();
                for i in 1..=2000 {
                    assert_eq!(worker.insert(key, i), Some(i - 1));
                    assert_eq!(worker.read_with(&key, |v| *v), Some(i));
                }
            });
        }
        start.wait();
        for count in [127, 1, 3, 67, 2, 3] {
            map.rebalance_to(count, Default::default()).unwrap();
            map.start_rebalance_online(count + 1).unwrap();
            map.advance_rebalance(count);
            assert_eq!(map.snapshot_view().len(), 8);
        }
    });
    for key in 0..8 {
        assert_eq!(old.get(&key), Some(&0));
        assert_eq!(map.get(&key), Some(2000));
    }
    map.retain(|k, _| k % 2 == 0);
    assert_eq!(map.len(), 4);
    #[cfg(feature = "lifecycle")]
    assert_eq!(map.drain().count(), 4);
    #[cfg(not(feature = "lifecycle"))]
    map.clear();
    assert!(map.is_empty());
    for key in 0..8 {
        assert_eq!(map.get(&key), None);
        assert_eq!(map.insert(key, 1), None);
    }
    assert_eq!(map.len(), 8);
}

#[test]
fn point_epochs_match_captured_contents_across_workers_and_layouts() {
    // More writers than point stripes exercise sharing and lane reuse.
    let map = ShardedHashMap::new(7);
    map.batch_insert((0..24usize).map(|i| (i, 0u64)));
    let initial = map.snapshot_view();
    let check = || {
        let view = map.snapshot_view();
        assert_eq!(view.len(), 24);
        let increments = view.iter().map(|(_, v)| *v).sum::<u64>();
        assert_eq!(view.version(), initial.version() + increments);
    };
    let gate = std::sync::Barrier::new(25);
    std::thread::scope(|scope| {
        for i in 0..24 {
            let worker = map.clone();
            let gate = &gate;
            scope.spawn(move || {
                gate.wait();
                for value in 1..=512 {
                    assert_eq!(worker.insert(i, value), Some(value - 1));
                }
            });
        }
        gate.wait();
        for n in [13, 1, 37, 7] {
            check();
            map.start_rebalance_online(n).unwrap();
            check();
            while !map.advance_rebalance_shared(&Default::default()).complete {
                check();
            }
            check();
        }
    });
    check();
    let expected = initial.version() + 24 * 512;
    assert_eq!(map.snapshot_view().version(), expected);
    assert_eq!(initial.get(&0), Some(&0));
    #[cfg(feature = "advanced")]
    {
        assert!(map.snapshot_at_version(initial.version()).is_none());
        assert!(map.snapshot_at_version(expected).is_some());
    }
    map.clear();
    assert_eq!(map.snapshot_view().version(), expected + 1);
    assert_eq!(map.insert(0, 7), None);
    assert_eq!(map.insert(0, 8), Some(7));
    assert_eq!(map.snapshot_view().version(), expected + 3);
}

#[test]
fn warm_reads_survive_writer_panics_and_non_power_of_two_resizes() {
    let map = ShardedHashMap::new(64);
    map.batch_insert((0..257usize).map(|i| (i, i)));
    for count in [3, 128, 17, 1, 64] {
        let failed = std::panic::catch_unwind(|| {
            map.update_with(&0, |v| {
                *v += 1;
                panic!("exercise recovery")
            });
        });
        assert!(failed.is_err());
        let current = map.get(&0).unwrap();
        assert_eq!(map.read_with(&0, |v| *v), Some(current));
        let before = map.snapshot_view();
        map.rebalance_to_with_mode(count, Default::default(), starshard::RebalanceMode::Shared)
            .unwrap();
        assert_eq!(map.snapshot_view().diff(&before).count(), 0);
        for k in 1..257 {
            assert_eq!(map.get(&k), Some(k));
            assert_eq!(map.read_with(&k, |v| *v), Some(k));
        }
    }
    assert_eq!(map.get(&0), Some(5));
}
