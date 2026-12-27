use starshard::{ShardedHashMap, SnapshotMode, WouldBlock};

#[test]
fn busy_write_returns_the_original_pair_and_does_not_change_the_cut() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.try_insert(String::from("a"), vec![1]).unwrap();
    let before = map.snapshot_view();
    std::thread::scope(|scope| {
        let (ready, wait) = std::sync::mpsc::sync_channel(0);
        let (release, locked) = std::sync::mpsc::channel();
        let reader = map.clone();
        scope.spawn(move || {
            reader.read_with("a", |_| {
                ready.send(()).unwrap();
                locked.recv().unwrap();
            })
        });
        wait.recv().unwrap();
        let value = vec![2];
        let ptr = value.as_ptr();
        let (key, rejected) = map.try_insert("a".to_owned(), value).unwrap_err();
        assert_eq!(key, "a");
        assert_eq!(rejected.as_ptr(), ptr);
        assert_eq!(map.try_remove("a"), Err(WouldBlock));
        release.send(()).unwrap();
    });
    assert_eq!(map.snapshot_view().version(), before.version());
    map.start_rebalance_online(7).unwrap();
    assert_eq!(map.try_remove("absent"), Ok(None));
    assert_eq!(map.initialized_shards(), 0);
    assert_eq!(map.try_insert("a".into(), vec![2]), Ok(Some(vec![1])));
    assert_eq!(map.len(), 1);
    assert_eq!(map.try_remove("a"), Ok(Some(vec![2])));
    map.advance_rebalance(1);
    assert!(map.is_empty());
    assert_eq!(before.get("a"), Some(&vec![1]));
}

#[cfg(feature = "lifecycle")]
#[test]
fn immediate_mutations_track_weight_and_defer_the_global_sweep() {
    use starshard::{EvictionConfig, EvictionOptions};
    let opts = EvictionOptions::new(EvictionConfig {
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(5, |_: &String, weight: &usize| *weight);
    let map = ShardedHashMap::try_with_manual_eviction(
        3,
        rustc_hash::FxBuildHasher,
        SnapshotMode::Cow,
        opts,
    )
    .unwrap();
    map.try_insert("a".to_owned(), 2).unwrap();
    map.try_insert("b".to_owned(), 4).unwrap();
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 6);
    assert!(map.eviction_runtime_stats().pending);
    assert_eq!(map.enforce_eviction_limits(), 1);
    map.start_rebalance_online(5).unwrap();
    assert_eq!(map.try_remove("b"), Ok(Some(4)));
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 0);
    assert_eq!(map.metrics_snapshot().total_removes, 1);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_timed_out_writes_leave_the_old_generation_intact() {
    use std::time::Duration;
    let map = starshard::AsyncShardedHashMap::new(1);
    map.try_insert("k".to_owned(), 1).unwrap();
    map.start_rebalance_online(3).await.unwrap();
    let (ready, wait) = tokio::sync::oneshot::channel();
    let (unlock, release) = std::sync::mpsc::channel();
    let reader = map.clone();
    let held = tokio::task::spawn_blocking(move || {
        reader.try_read_with("k", |_| {
            ready.send(()).unwrap();
            release.recv().unwrap();
        })
    });
    wait.await.unwrap();
    assert_eq!(map.try_insert("k".to_owned(), 2), Err(("k".to_owned(), 2)));
    assert_eq!(map.try_remove("k"), Err(WouldBlock));
    let short = Duration::from_millis(1);
    assert_eq!(
        map.insert_timeout("k".into(), 2, short).await,
        Err(("k".into(), 2))
    );
    assert_eq!(map.remove_timeout("k", short).await, Err(WouldBlock));
    unlock.send(()).unwrap();
    held.await.unwrap().unwrap();
    let budget = Duration::from_secs(1);
    assert_eq!(map.get_timeout("k", budget).await, Ok(Some(1)));
    assert_eq!(map.insert_timeout("k".into(), 2, budget).await, Ok(Some(1)));
    assert_eq!(map.remove_timeout("k", budget).await, Ok(Some(2)));
    assert_eq!(map.try_remove("k"), Ok(None));
    assert!(map.is_empty().await);
}

#[test]
fn entry_decision_is_atomic_and_busy_preserves_the_closure() {
    use starshard::EntryAction::*;
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    assert_eq!(map.try_entry(1, |_| (Keep, 9)).ok(), Some(9));
    assert_eq!(map.try_entry(1, |_| (Remove, ())).ok(), Some(()));
    assert_eq!(map.initialized_shards(), 0);
    map.insert(1, 5);
    let before = map.snapshot_view();
    map.start_rebalance_online(7).unwrap();
    let mut called = 0;
    let (key, retry) = map
        .read_with(&1, |_| {
            map.try_entry(1, |old| {
                called += 1;
                (Set(old.unwrap() + 1), old.copied())
            })
            .unwrap_err()
        })
        .unwrap();
    assert_eq!(map.try_entry(key, retry).ok(), Some(Some(5)));
    assert_eq!(called, 1);
    assert_eq!(before.get(&1), Some(&5));
    let version = map.snapshot_view().version();
    assert_eq!(
        map.try_entry(1, |old| (Keep, old.copied())).ok(),
        Some(Some(6))
    );
    assert_eq!(map.snapshot_view().version(), version);
    map.advance_rebalance(1);
    assert_eq!(map.get(&1), Some(6));
    map.start_rebalance_online(3).unwrap();
    assert_eq!(
        map.try_entry(1, |old| (Remove, old.copied())).ok(),
        Some(Some(6))
    );
    assert!(map.is_empty());
    assert_eq!(map.initialized_shards(), 0);
    map.advance_rebalance(7);
    assert!(map.is_empty());
}

#[test]
fn contending_entry_decisions_do_not_lose_increments() {
    use starshard::EntryAction::Set;
    let map = ShardedHashMap::<usize, usize>::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..500 {
                    while map
                        .try_entry(0, |old| (Set(old.copied().unwrap_or(0) + 1), ()))
                        .is_err()
                    {
                        std::thread::yield_now();
                    }
                }
            });
        }
    });
    assert_eq!(map.get(&0), Some(2000));
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = map.try_entry::<(), _>(0, |_| panic!("decision failed"));
    }));
    assert!(failure.is_err());
    assert_eq!(map.try_get(&0), Ok(Some(2000)));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_entry_probes_both_generations_without_waiting() {
    use starshard::EntryAction::*;
    let map = starshard::AsyncShardedHashMap::new(1);
    assert!(
        map.try_entry(1, |old| (Set(42), old.is_none()))
            .ok()
            .unwrap()
    );
    map.start_rebalance_online(5).await.unwrap();
    let blocked = map.try_read_with(&1, |_| {
        map.try_entry::<(), _>(1, |_| panic!("blocked callback"))
            .is_err()
    });
    assert_eq!(blocked, Ok(Some(true)));
    assert_eq!(
        map.try_entry(1, |old| (Set(old.unwrap() + 1), ())).ok(),
        Some(())
    );
    assert_eq!(map.get(&1).await, Some(43));
    assert!(map.try_entry(1, |_| (Remove, ())).is_ok());
    map.advance_rebalance(1).await;
    assert!(map.is_empty().await);
}

#[cfg(feature = "lifecycle")]
#[test]
fn entry_decision_publishes_weight_and_removal() {
    use starshard::{EntryAction::*, EvictionConfig, EvictionOptions};
    let map = ShardedHashMap::try_with_manual_eviction(
        1,
        rustc_hash::FxBuildHasher,
        SnapshotMode::Cow,
        EvictionOptions::new(EvictionConfig {
            background_enabled: false,
            ..Default::default()
        })
        .with_memory_budget(6, |_: &u64, v: &usize| *v),
    )
    .unwrap();
    assert!(map.try_entry(1, |_| (Set(4), ())).is_ok());
    assert!(map.try_entry(1, |_| (Set(5), ())).is_ok());
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 5);
    map.start_rebalance_online(7).unwrap();
    assert!(map.try_entry(1, |_| (Remove, ())).is_ok());
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 0);
    assert_eq!(map.metrics_snapshot().total_removes, 1);
}
