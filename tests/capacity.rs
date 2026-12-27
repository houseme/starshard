//! Capacity management must never publish a logical mutation.
use starshard::{ShardedHashMap, SnapshotMode, TryReserveError};
use std::sync::Arc;

#[test]
fn sizing_is_lazy_and_rejects_impossible_requests_before_mutating() {
    let map = ShardedHashMap::<u64, u64>::with_capacity(900, 3);
    assert_eq!(map.shard_count(), 3);
    assert_eq!(map.initialized_shards(), 0);
    map.try_reserve(90).unwrap();
    assert_eq!(map.initialized_shards(), 0);
    map.insert(1, 1);
    assert_eq!(map.initialized_shards(), 1);
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().total_capacity >= 300);
    let version = map.snapshot_view().version();
    assert!(matches!(
        map.try_reserve(usize::MAX),
        Err(TryReserveError::CapacityOverflow)
    ));
    assert_eq!(map.snapshot_view().version(), version);
    assert_eq!(map.insert(1, 2), Some(1));
    map.clear();
    map.shrink_to_fit();
    #[cfg(feature = "lifecycle")]
    assert_eq!(map.memory_stats().total_capacity, 0);
    let empty = ShardedHashMap::<(), ()>::with_capacity(0, 0);
    assert_eq!(empty.shard_count(), starshard::DEFAULT_SHARDS);
    assert!(empty.try_reserve(usize::MAX).is_err());
}

#[test]
#[should_panic(expected = "map capacity overflow")]
fn invalid_hint_panics_at_construction() {
    let _ = ShardedHashMap::<u64, u64>::with_capacity(usize::MAX, 7);
}

#[test]
fn retained_tables_and_old_generations_keep_their_contents_and_epoch() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.clone().try_reserve(512).unwrap();
    map.insert(1, 2);
    let cached = map.shared_snapshot();
    let old = map.snapshot_view();
    map.shrink_to_fit();
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().total_capacity >= 512);
    map.try_reserve(1024).unwrap();
    map.start_rebalance_online(7).unwrap();
    map.try_reserve(2048).unwrap();
    assert_eq!(map.initialized_shards(), 0);
    assert_eq!(map.advance_rebalance(1), 1);
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().total_capacity >= 2048usize.div_ceil(7));
    map.shrink_to_fit();
    assert_eq!(map.len(), 1);
    assert!(Arc::ptr_eq(&cached, &map.shared_snapshot()));
    assert_eq!(old.version(), map.snapshot_view().version());
    assert_eq!(old.iter().next(), Some((&1, &2)));
    #[cfg(feature = "lifecycle")]
    {
        assert!(map.memory_stats().total_capacity < 512);
        let metrics = map.metrics_snapshot();
        assert_eq!(
            (
                metrics.total_inserts,
                metrics.total_removes,
                metrics.total_gets
            ),
            (1, 0, 0)
        );
    }
}

#[test]
fn reserve_hash_panic_leaves_the_live_table_intact() {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Clone)]
    struct Key(u64, Arc<AtomicBool>);
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Key {}
    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            assert!(
                !self.1.swap(false, Ordering::Relaxed),
                "injected hash fault"
            );
            self.0.hash(state);
        }
    }
    let armed = Arc::new(AtomicBool::new(false));
    let key = |k| Key(k, armed.clone());
    let map = ShardedHashMap::new(1);
    map.batch_insert((0..128).map(|k| (key(k), k)));
    let epoch = map.snapshot_view().version();
    armed.store(true, Ordering::Relaxed);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| map.try_reserve(1024))).is_err()
    );
    assert_eq!(map.len(), 128);
    assert_eq!(map.snapshot_view().version(), epoch);
    for k in 0..128 {
        assert_eq!(map.get(&key(k)), Some(k));
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_reserve_and_shrink_preserve_views_during_resize() {
    use starshard::AsyncShardedHashMap;
    let map = AsyncShardedHashMap::with_capacity(1024, 2);
    assert!(map.try_reserve(usize::MAX).await.is_err());
    assert_eq!(map.initialized_shards().await, 0);
    map.insert(1, 2).await;
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().await.total_capacity >= 512);
    let old = map.snapshot_view().await;
    map.start_rebalance_online(3).await.unwrap();
    map.shrink_to_fit().await;
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().await.total_capacity < 512);
    map.try_reserve(1200).await.unwrap();
    assert_eq!(map.initialized_shards().await, 0);
    assert_eq!(map.advance_rebalance(2).await, 2);
    #[cfg(feature = "lifecycle")]
    assert!(map.memory_stats().await.total_capacity >= 400);
    assert_eq!(map.snapshot_view().await.version(), old.version());
    assert_eq!(map.get(&1).await, Some(2));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelling_bulk_reservation_releases_locks_and_preserves_data() {
    use std::task::{Context, Waker};
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(512, SnapshotMode::Cow);
    map.batch_insert((0..4096).map(|k| (k, k))).await;
    let old = map.snapshot_view().await;
    tokio::task::yield_now().await;
    {
        let mut pending = std::pin::pin!(map.try_reserve(8192));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    map.shrink_to_fit().await;
    assert_eq!(map.snapshot_view().await.version(), old.version());
    assert_eq!(map.len().await, 4096);
    for (&k, &v) in old.iter() {
        assert_eq!(map.get(&k).await, Some(v));
    }
}
