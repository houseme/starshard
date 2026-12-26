#![cfg(feature = "advanced")]

use starshard::{LockAccess, LockTarget, ShardedHashMap};
use std::time::Duration;

#[test]
fn disabled_freezes_shared_counters_and_reset_invalidates_live_guards() {
    let map = ShardedHashMap::new(1);
    map.insert(1, 1);
    assert!(map.lock_profile_details().is_empty());
    map.enable_profiling(true);
    let other = map.clone();
    assert_eq!(other.get(&1), Some(1));
    let detail = map.lock_profile_details();
    assert_eq!(detail.len(), 3);
    for target in [
        LockTarget::Routing,
        LockTarget::Directory,
        LockTarget::Shard(0),
    ] {
        let row = detail.iter().find(|p| p.target == target).unwrap();
        assert_eq!(row.access, LockAccess::Read);
        assert_eq!(row.acquisitions, 1);
    }
    other.enable_profiling(false);
    assert_eq!(map.insert(1, 2), Some(1));
    assert_eq!(other.lock_profile_details(), detail);
    map.enable_profiling(true);
    let (ready, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            other.read_with(&1, |v| {
                ready.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                *v
            })
        });
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        map.reset_lock_profiles();
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Some(2));
    });
    assert!(map.lock_profile_details().is_empty());
    map.get(&1);
    assert_eq!(map.lock_profiles()[0].reads, 1);
}

#[test]
fn poison_and_unwind_are_counted_without_losing_shard_data() {
    let map = ShardedHashMap::new(1);
    map.insert(1, 1);
    map.enable_profiling(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        map.compute_if_present(&1, |_| panic!("injected update panic"));
    }));
    assert!(result.is_err());
    assert_eq!(map.get(&1), Some(1));
    let details = map.lock_profile_details();
    let read = details
        .iter()
        .find(|s| s.target == LockTarget::Shard(0) && s.access == LockAccess::Read)
        .unwrap();
    assert_eq!(read.poison_recoveries, 1);
    let summary = &map.lock_profiles()[0];
    assert_eq!((summary.reads, summary.writes), (1, 1));
}

#[test]
fn snapshots_and_migration_report_real_slots_and_keep_the_last_two_layouts() {
    let map = ShardedHashMap::new(1);
    map.enable_profiling(true);
    map.insert(42, 7);
    map.start_rebalance_online(13).unwrap();
    assert!(map.lock_profiles().is_empty());
    assert_eq!(map.get(&42), Some(7));
    assert_eq!(map.snapshot_view().len(), 1);
    map.advance_rebalance(1);
    let details = map.lock_profile_details();
    assert!(details.iter().any(|s| s.generation == 0
        && s.target == LockTarget::Routing
        && s.access == LockAccess::Write));
    assert!(details.iter().any(|s| s.generation == 1
        && s.target == LockTarget::PreviousShard(0)
        && s.access == LockAccess::Read
        && s.acquisitions == 3));
    let active = map.lock_profiles();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].writes, 1);
    map.snapshot_view();
    let active_again = map.lock_profiles();
    assert_eq!(active_again.len(), 1);
    assert_eq!(active_again[0].shard_id, active[0].shard_id);
    assert_eq!(active_again[0].reads, 1);
    map.start_rebalance_online(2).unwrap();
    map.advance_rebalance(13);
    let rows = map.lock_profile_details();
    assert!(rows.iter().all(|p| matches!(p.generation, 1 | 2)));
    assert!(rows.iter().any(|p| p.generation == 2));
}

#[test]
fn concurrent_readers_contribute_exact_published_counts() {
    let map = ShardedHashMap::new(1);
    map.insert(0, 7);
    map.enable_profiling(true);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..512 {
                    assert_eq!(map.batch_get(&[0, 0]), [Some(7); 2]);
                }
            });
        }
    });
    let details = map.lock_profile_details();
    assert_eq!(details.len(), 3);
    for row in details {
        assert_eq!(row.acquisitions, 2048);
        assert_eq!(row.access, LockAccess::Read);
        assert!(row.max_wait_ns <= row.total_wait_ns);
        assert!(row.max_hold_ns <= row.total_hold_ns);
        assert!(row.total_hold_ns > 0);
    }
}

#[cfg(feature = "async")]
async fn check_cancellation() {
    use starshard::AsyncShardedHashMap;
    use std::future::Future;
    use std::task::{Context, Waker};

    let map = AsyncShardedHashMap::new(1);
    map.insert(1, 7).await;
    map.enable_profiling(true);
    let other = map.clone();
    let (ready, entered) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(other.compute_if_present(&1, |v| {
                ready.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                Some(v + 1)
            }))
    });
    entered.await.unwrap();
    tokio::task::yield_now().await;
    {
        let mut cancelled = std::pin::pin!(map.get(&1));
        assert!(
            cancelled
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    let mut reader = std::pin::pin!(map.get(&1));
    assert!(
        reader
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .unwrap(),
        Some(8)
    );
    assert_eq!(worker.join().unwrap(), Some(8));
    let details = map.lock_profile_details().await;
    let read = details
        .iter()
        .find(|s| s.target == LockTarget::Shard(0) && s.access == LockAccess::Read)
        .unwrap();
    assert_eq!(
        (read.acquisitions, read.cancelled, read.contention_count),
        (1, 1, 1)
    );
    assert!(read.total_wait_ns > 0);
    assert_eq!(read.budget_exhausted, 0);
    let write = details
        .iter()
        .find(|s| s.target == LockTarget::Shard(0) && s.access == LockAccess::Write)
        .unwrap();
    assert!(write.total_hold_ns > 0);
    assert_eq!(map.lock_profiles().await[0].reads, 1);
    map.reset_lock_profiles();
    assert!(map.lock_profiles().await.is_empty());
    tokio::time::timeout(Duration::from_secs(10), map.start_rebalance_online(3))
        .await
        .unwrap()
        .unwrap();
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelled_readers_release_the_queue() {
    check_cancellation().await;
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_readers_release_the_queue_across_workers() {
    check_cancellation().await;
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cooperative_yields_on_an_idle_map_are_not_lock_contention() {
    let map = starshard::AsyncShardedHashMap::new(1);
    map.insert(1, 7).await;
    map.enable_profiling(true);
    // No other task can hold these locks. Repeated acquisitions force
    // cooperative yields without relying on a particular budget size.
    for _ in 0..1024 {
        assert_eq!(map.get(&1).await, Some(7));
    }
    let rows = map.lock_profile_details().await;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|row| row.budget_exhausted > 0));
    for row in rows {
        assert_eq!(row.acquisitions, 1024);
        assert_eq!(row.contention_count, 0, "{row:?}");
    }
    assert_eq!(map.lock_profiles().await[0].contention_count, 0);
}
