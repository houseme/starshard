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
fn shared_migration_releases_both_guards_between_runs() {
    for (max_pause_ns, run_limit) in [(0, 4), (u64::MAX, 16)] {
        let map = ShardedHashMap::new(2);
        map.batch_insert((0..256usize).map(|key| (key, key)));
        map.start_rebalance_online(1).unwrap();
        map.enable_profiling(true);
        let batch = map.advance_rebalance_shared(&starshard::RebalanceOptions {
            batch_size: 33,
            max_pause_ns,
            ..Default::default()
        });
        assert_eq!(batch.moved_entries, 33);
        let details = map.lock_profile_details();
        for target in [LockTarget::Shard(0), LockTarget::PreviousShard(0)] {
            let writes = details
                .iter()
                .find(|p| p.target == target && p.access == LockAccess::Write)
                .unwrap();
            assert_eq!(
                writes.acquisitions,
                batch.moved_entries.div_ceil(run_limit) as u64
            );
        }
    }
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
    let waits = map.lock_wait_breakdown().await;
    let shard = waits
        .iter()
        .find(|w| w.class == starshard::LockClass::Shard && w.access == LockAccess::Read)
        .unwrap();
    assert_eq!(shard.acquisitions, 1);
    assert_eq!(shard.cancelled, 1);
    assert_eq!(shard.contended_ns, read.total_wait_ns);
    assert_eq!(shard.budget_ns + shard.immediate_ns, 0);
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

#[test]
fn dense_batches_acquire_one_directory_guard_per_call() {
    let map = ShardedHashMap::new(8);
    let keys: Vec<_> = (0..256u64).collect();
    map.batch_insert(keys.iter().map(|k| (*k, *k)));
    assert_eq!(map.initialized_shards(), 8);
    map.enable_profiling(true);
    assert!(
        map.batch_get(&keys)
            .into_iter()
            .eq(keys.iter().copied().map(Some))
    );
    assert!(
        map.batch_update_with(&keys, |v| {
            *v += 1;
            *v
        })
        .into_iter()
        .eq(keys.iter().map(|k| Some(k + 1)))
    );
    let rows = map.lock_profile_details();
    assert_eq!(
        rows.iter()
            .find(|row| row.target == LockTarget::Directory)
            .unwrap()
            .acquisitions,
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row.target, LockTarget::Shard(_)))
            .map(|row| row.acquisitions)
            .sum::<u64>(),
        16
    );
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_dense_batches_acquire_one_directory_guard_per_call() {
    let map = starshard::AsyncShardedHashMap::new(8);
    let keys: Vec<_> = (0..256u64).collect();
    map.batch_insert(keys.iter().map(|k| (*k, *k))).await;
    assert_eq!(map.initialized_shards().await, 8);
    map.enable_profiling(true);
    assert!(
        map.batch_get(&keys)
            .await
            .into_iter()
            .eq(keys.iter().copied().map(Some))
    );
    assert!(
        map.batch_update_with(&keys, |v| {
            *v += 1;
            *v
        })
        .await
        .into_iter()
        .eq(keys.iter().map(|k| Some(k + 1)))
    );
    let rows = map.lock_profile_details().await;
    assert_eq!(
        rows.iter()
            .find(|row| row.target == LockTarget::Directory)
            .unwrap()
            .acquisitions,
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row.target, LockTarget::Shard(_)))
            .map(|row| row.acquisitions)
            .sum::<u64>(),
        16
    );
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_publication_and_profiling_can_be_toggled_independently() {
    let map = starshard::AsyncShardedHashMap::new(1);
    map.insert(1, 1).await;
    let other = map.clone();
    for _ in 0..3 {
        map.enable_profiling(true);
        assert_eq!(other.publish_read_directory().await, 1);
        other.enable_profiling(false);
        map.reset_lock_profiles();
        assert_eq!(map.insert(1, 2).await, Some(1));
        assert_eq!(other.get(&1).await, Some(2));
        assert!(map.lock_profile_details().await.is_empty());
        other.enable_profiling(true);
        assert!(map.release_read_directory().await);
        map.reset_lock_profiles();
        assert_eq!(other.insert(1, 1).await, Some(2));
        assert_eq!(map.get_borrowed(&1).await, Some(1));
        let rows = map.lock_profile_details().await;
        for target in [
            LockTarget::Routing,
            LockTarget::Directory,
            LockTarget::Shard(0),
        ] {
            assert_eq!(
                rows.iter()
                    .filter(|row| row.target == target)
                    .map(|row| row.acquisitions)
                    .sum::<u64>(),
                2
            );
        }
    }
}

#[test]
fn direct_layout_changes_do_not_clear_profiling_or_publication() {
    let map = ShardedHashMap::new(3);
    map.insert(0u64, 7);
    let other = map.clone();
    for count in [64, 17, 1, 3] {
        map.enable_profiling(true);
        assert_eq!(other.publish_read_directory(), 1);
        other.enable_profiling(false);
        assert!(map.release_read_directory());
        assert_eq!(other.get(&0), Some(7));

        map.enable_profiling(true);
        other.start_rebalance_online(count).unwrap();
        other.advance_rebalance(64);
        map.reset_lock_profiles();
        assert_eq!(other.get(&0), Some(7));
        assert!(
            map.lock_profile_details()
                .iter()
                .any(|row| { row.target == LockTarget::Routing && row.access == LockAccess::Read })
        );
        other.enable_profiling(false);
        assert_eq!(map.insert(0, 7), Some(7));
        assert_eq!(map.shard_count(), count);
    }
}

#[test]
fn grouped_waits_account_for_each_sample_once_and_reset() {
    let map = ShardedHashMap::new(64);
    map.enable_profiling(true);
    for k in 0..1024 {
        map.insert(k, k);
        map.get(&k);
    }
    map.start_rebalance_online(32).unwrap();
    map.advance_rebalance(64);
    map.enable_profiling(false);
    let rows = map.lock_wait_breakdown();
    let details = map.lock_profile_details();
    assert!(rows.len() <= 20 && rows.len() < details.len());
    assert_eq!(
        rows.iter().map(|r| r.acquisitions).sum::<u64>(),
        details.iter().map(|d| d.acquisitions).sum::<u64>()
    );
    assert_eq!(
        rows.iter()
            .map(|r| r.immediate_ns + r.budget_ns + r.contended_ns)
            .sum::<u64>(),
        details.iter().map(|d| d.total_wait_ns).sum::<u64>()
    );
    map.reset_lock_profiles();
    assert!(map.lock_wait_breakdown().is_empty());
}

#[test]
fn repeated_active_overwrites_do_not_acquire_old_locks() {
    let map = ShardedHashMap::new(1);
    map.batch_insert([(0, 0), (1, 10)]);
    map.start_rebalance_online(8).unwrap();
    map.enable_profiling(true);
    for i in 1..=128 {
        assert_eq!(map.insert(0, i), Some(i - 1));
    }
    let rows = map.lock_profile_details();
    for target in [LockTarget::PreviousDirectory, LockTarget::PreviousShard(0)] {
        let n = rows
            .iter()
            .filter(|r| r.target == target)
            .map(|r| r.acquisitions)
            .sum::<u64>();
        assert_eq!(n, 1, "{target:?}");
    }
    assert_eq!(map.len(), 2);
    assert_eq!(map.get(&1), Some(10));
}
