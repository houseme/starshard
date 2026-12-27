use starshard::{RebalanceOptions, ShardedHashMap, SnapshotMode};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Key(usize, Arc<dyn Fn() + Send + Sync>);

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
impl Clone for Key {
    fn clone(&self) -> Self {
        (self.1)();
        Self(self.0, self.1.clone())
    }
}

#[test]
fn timed_preparation_commits_a_window_before_cloning_the_next() {
    let clones = AtomicUsize::new(0);
    let on_clone = Arc::new(move || {
        let count = clones.fetch_add(1, Ordering::Relaxed);
        assert_ne!(count, 128, "injected second-window failure");
    });
    let map = ShardedHashMap::new(1);
    let key = |i| Key(i, on_clone.clone());
    map.batch_insert((0..256).map(|i| (key(i), i)));
    map.start_rebalance_online(2).unwrap();
    let options = RebalanceOptions {
        batch_size: 256,
        max_pause_ns: u64::MAX,
        ..Default::default()
    };
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        map.advance_rebalance_with_options(&options)
    }));
    assert!(failure.is_err());
    let progress = map.rebalance_telemetry();
    assert_eq!(progress.batches, 1);
    assert_eq!(progress.moved_entries, 128);
    assert_eq!(progress.completed_shards, 0);
    assert_eq!(map.len(), 256);
    assert!(map.advance_rebalance_with_options(&options).complete);
    let progress = map.rebalance_telemetry();
    assert_eq!(progress.moved_entries, 256);
    assert_eq!(progress.completed_shards, 1);
    for i in 0..256 {
        assert_eq!(map.get(&key(i)), Some(i));
    }
}

#[test]
fn foreground_promotion_does_not_force_repeated_clones_during_shrink() {
    struct Counted(usize, Arc<AtomicUsize>);
    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.1.fetch_add(1, Ordering::Relaxed);
            Self(self.0, self.1.clone())
        }
    }

    let copies = Arc::new(AtomicUsize::new(0));
    let value = |i| Counted(i, copies.clone());
    let map = ShardedHashMap::new(17);
    map.batch_insert((0..2048).map(|i| (i, value(i))));
    map.start_rebalance_online(1).unwrap();
    assert_eq!(map.initialized_shards(), 0);
    assert_eq!(map.insert(0, value(2048)).unwrap().0, 0);
    copies.store(0, Ordering::Relaxed);
    let options = RebalanceOptions {
        batch_size: 32,
        max_pause_ns: 50_000,
        ..Default::default()
    };
    // Each call must move a key or retire at least one source slot.
    for _ in 0..(2047 + 17) {
        let batch = map.advance_rebalance_shared(&options);
        if batch.complete {
            break;
        }
        assert!(batch.moved_entries > 0 || batch.completed_shards > 0);
    }
    let progress = map.rebalance_telemetry();
    assert!(progress.complete);
    assert_eq!(progress.moved_entries, 2047);
    assert_eq!(map.len(), 2048);
    assert_eq!(map.read_with(&0, |v| v.0), Some(2048));
    assert_eq!(copies.load(Ordering::Relaxed), 0);
}

#[test]
fn budgeted_shrink_preserves_retained_views_and_publishes_exact_totals() {
    let map = ShardedHashMap::with_snapshot_mode(127, SnapshotMode::Cow);
    map.batch_insert((0..1024).map(|i| (i, i)));
    let views: Vec<_> = (0..8)
        .map(|i| {
            let view = map.snapshot_view();
            assert_eq!(map.insert(i, i + 1), Some(i));
            view
        })
        .collect();
    let options = RebalanceOptions {
        batch_size: 73,
        max_pause_ns: u64::MAX,
        ..Default::default()
    };
    map.start_rebalance_online(1).unwrap();
    let mut moved = 0;
    let mut slots = 0;
    for batches in 1..=1024 {
        let report = map.advance_rebalance_with_options(&options);
        moved += report.moved_entries;
        slots += report.completed_shards;
        let telemetry = map.rebalance_telemetry();
        assert_eq!(telemetry.moved_entries, moved);
        assert_eq!(telemetry.completed_shards, slots);
        assert_eq!(telemetry.batches, batches);
        assert_eq!(telemetry.complete, report.complete);
        assert_eq!(telemetry.last_pause_ns, report.elapsed_ns);
        if report.complete {
            break;
        }
        assert_eq!(report.moved_entries, options.batch_size);
    }
    assert_eq!((moved, slots), (1024, 127));
    for (stamp, view) in views.iter().enumerate() {
        assert_eq!(view.shard_count(), 127);
        assert_eq!(view.len(), 1024);
        for (&k, &v) in view.iter() {
            assert_eq!(v, k + usize::from(k < stamp));
        }
    }
    for k in 0..1024 {
        assert_eq!(map.get(&k), Some(k + usize::from(k < 8)));
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancellation_publishes_partial_progress_before_another_batch_resumes() {
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.batch_insert((0..1024).map(|i| (i, i))).await;
    let held = map.snapshot_view().await;
    map.start_rebalance_online(7).await.unwrap();
    let options = RebalanceOptions {
        batch_size: 1024,
        max_pause_ns: u64::MAX,
        ..Default::default()
    };
    tokio::task::yield_now().await;
    {
        // Exhaust Tokio's cooperative budget while the only source still holds data.
        let mut batch = std::pin::pin!(map.advance_rebalance_with_options(&options));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(batch.as_mut(), &mut cx).is_pending());
    }
    let progress = map.rebalance_telemetry();
    assert_eq!(progress.batches, 1);
    assert!((1..1024).contains(&progress.moved_entries));
    assert_eq!(progress.completed_shards, 0);
    assert_eq!(map.len().await, 1024);
    let report = map.advance_rebalance_with_options(&options).await;
    assert!(report.complete);
    assert_eq!(report.moved_entries + progress.moved_entries, 1024);
    let final_state = map.rebalance_telemetry();
    assert_eq!(final_state.moved_entries, 1024);
    assert_eq!(final_state.last_pause_ns, report.elapsed_ns);
    assert_eq!(map.snapshot_view().await.version(), held.version());
    for (&k, &v) in held.iter() {
        assert_eq!(map.get(&k).await, Some(v));
    }
}

#[test]
fn worker_cancellation_during_key_preparation_stops_before_commit() {
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    let clones = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Barrier::new(2));
    let (entered, ready) = mpsc::channel();
    let gate: Arc<dyn Fn() + Send + Sync> = Arc::new({
        let release = release.clone();
        let clones = clones.clone();
        move || {
            if clones.fetch_add(1, Ordering::Relaxed) == 0 {
                entered.send(()).unwrap();
                release.wait();
            }
        }
    });
    let map = ShardedHashMap::new(1);
    map.batch_insert((0..1024).map(|n| (Key(n, gate.clone()), n)));
    let worker = map.spawn_rebalance(4, RebalanceOptions::default()).unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.cancel();
    release.wait();
    let result = worker.join().unwrap();
    assert_eq!(clones.load(Ordering::Relaxed), 1);
    assert!(!result.completed);
    assert_eq!(result.report.moved_entries, 0);
    assert_eq!(map.rebalance_telemetry().completed_shards, 0);
    assert_eq!(map.advance_rebalance(1), 1);
    for n in 0..1024 {
        assert_eq!(map.get(&Key(n, gate.clone())), Some(n));
    }
}

#[test]
fn shared_batches_allow_foreground_progress_and_pause_between_moves() {
    use std::sync::{Barrier, atomic::AtomicBool};
    let gated = Arc::new(AtomicBool::new(false));
    let rendezvous = Arc::new(Barrier::new(2));
    let pause = gated.clone();
    let control = rendezvous.clone();
    let hook = Arc::new(move || {
        if pause.swap(false, Ordering::SeqCst) {
            control.wait();
            control.wait();
        }
    });
    let key = |k| Key(k, hook.clone());
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.insert(key(1), 1);
    let before = map.snapshot_view();
    map.start_rebalance_online(8).unwrap();
    let options = RebalanceOptions::default();
    gated.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let batch = scope.spawn(|| map.advance_rebalance_shared(&options));
        rendezvous.wait();
        let read = map.try_get(&key(1));
        rendezvous.wait();
        assert_eq!(read, Ok(Some(1)));
        assert_eq!(batch.join().unwrap().moved_entries, 1);
    });
    assert_eq!(map.insert(key(1), 2), Some(1));
    assert!(map.pause_rebalance());
    assert!(!map.advance_rebalance_shared(&options).complete);
    assert!(map.resume_rebalance());
    assert!(map.advance_rebalance_shared(&options).complete);
    assert_eq!(map.get(&key(1)), Some(2));
    assert_eq!(before.get(&key(1)), Some(&1));
    assert_eq!(map.rebalance_telemetry().moved_entries, 1);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelling_a_shared_batch_keeps_progress_and_can_resume_exclusively() {
    use std::future::Future;
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.batch_insert((0..1024).map(|k| (k, k))).await;
    let before = map.snapshot_view().await;
    map.start_rebalance_online(4).await.unwrap();
    let options = RebalanceOptions::default();
    tokio::task::yield_now().await;
    {
        let mut future = std::pin::pin!(map.advance_rebalance_shared(&options));
        assert!(
            future
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
    }
    let moved = map.rebalance_telemetry().moved_entries;
    assert!((1..1024).contains(&moved));
    assert_eq!(map.snapshot_view().await.diff(&before).count(), 0);
    assert_eq!(map.advance_rebalance(1).await, 1);
    assert_eq!(map.rebalance_telemetry().moved_entries, 1024);
    assert_eq!(map.snapshot_view().await.diff(&before).count(), 0);
}

#[test]
fn prepared_keys_cannot_resurrect_deletes_or_overwrite_newer_foreground_values() {
    use std::sync::{Barrier, atomic::AtomicBool};
    #[derive(Clone)]
    struct PausedHash(u64, Arc<AtomicBool>, Arc<Barrier>);
    impl PartialEq for PausedHash {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for PausedHash {}
    impl Hash for PausedHash {
        fn hash<H: Hasher>(&self, state: &mut H) {
            if self.1.swap(false, Ordering::SeqCst) {
                self.2.wait();
                self.2.wait();
            }
            self.0.hash(state);
        }
    }
    let armed = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(Barrier::new(2));
    let key = |k| PausedHash(k, armed.clone(), gate.clone());
    let map = ShardedHashMap::new(1);
    map.insert(key(1), 1);
    map.insert(key(2), 2);
    map.start_rebalance_online(3).unwrap();
    armed.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| map.advance_rebalance_shared(&RebalanceOptions::default()));
        gate.wait();
        let removed = map.try_remove(&key(1));
        let replaced = map
            .try_insert(key(2), 20)
            .map_err(|_| starshard::WouldBlock);
        gate.wait();
        assert_eq!(removed, Ok(Some(1)));
        assert_eq!(replaced, Ok(Some(2)));
        assert_eq!(worker.join().unwrap().moved_entries, 0);
    });
    assert!(
        map.advance_rebalance_shared(&RebalanceOptions::default())
            .complete
    );
    assert_eq!(map.get(&key(1)), None);
    assert_eq!(map.get(&key(2)), Some(20));
    assert_eq!(map.len(), 1);
}

#[test]
fn shared_worker_separates_routing_time_and_resets_on_new_generation() {
    let map = ShardedHashMap::new(3);
    map.batch_insert((0..128).map(|i| (i, i)));
    let before = map.snapshot_view();
    let worker = map
        .spawn_rebalance_with_mode(
            9,
            RebalanceOptions {
                batch_size: 11,
                ..Default::default()
            },
            starshard::RebalanceMode::Shared,
        )
        .unwrap();
    assert!(worker.join().unwrap().completed);
    assert_eq!(map.snapshot_view().diff(&before).count(), 0);
    let t = map.rebalance_timings();
    assert!(t.shared_batches >= 12 && t.exclusive_batches > 0);
    assert_eq!(
        t.shared_batches + t.exclusive_batches,
        map.rebalance_telemetry().batches
    );
    assert_eq!(t.total_ns, t.wait_ns + t.shared_ns + t.exclusive_ns);
    assert_eq!(map.rebalance_telemetry().moved_entries, 128);
    map.start_rebalance_online(1).unwrap();
    assert_eq!(map.rebalance_timings().total_ns, 0);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_shared_worker_cancels_while_paused_and_resumes() {
    let map = starshard::AsyncShardedHashMap::new(3);
    map.batch_insert((0..128).map(|i| (i, i))).await;
    map.start_rebalance_online(9).await.unwrap();
    assert!(map.pause_rebalance().await);
    let spawn =
        || map.spawn_rebalance_with_mode(9, Default::default(), starshard::RebalanceMode::Shared);
    let worker = spawn().await.unwrap();
    worker.cancel();
    assert!(!worker.join().await.unwrap().completed);
    assert_eq!(map.rebalance_timings().shared_batches, 0);
    assert!(map.resume_rebalance().await);
    assert!(spawn().await.unwrap().join().await.unwrap().completed);
    assert!(map.rebalance_timings().shared_batches > 0);
    assert_eq!(map.len().await, 128);
}

#[test]
fn timed_shared_runs_preserve_views_before_and_between_batches() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.batch_insert((0..512).map(|i| (i, i)));
    let original = map.snapshot_view();
    map.start_rebalance_online(2).unwrap();
    let options = RebalanceOptions {
        batch_size: 64,
        max_pause_ns: u64::MAX,
        ..Default::default()
    };
    let first = map.advance_rebalance_shared(&options);
    assert_eq!(first.moved_entries, 64);
    let partial = map.snapshot_view();
    assert_eq!(partial.diff(&original).count(), 0);
    for _ in 0..7 {
        let batch = map.advance_rebalance_shared(&options);
        assert_eq!(batch.moved_entries, 64);
    }
    assert!(map.advance_rebalance_shared(&options).complete);
    assert_eq!(map.rebalance_telemetry().moved_entries, 512);
    assert_eq!(map.snapshot_view().version(), original.version());
    for i in 0..512 {
        assert_eq!(map.insert(i, i + 1), Some(i));
        assert_eq!(partial.get(&i), Some(&i));
        assert_eq!(original.get(&i), Some(&i));
    }
}

#[test]
fn shared_migration_hashes_each_route_once_before_locking_targets() {
    #[derive(Clone)]
    struct Counted(usize, Arc<AtomicUsize>);
    impl PartialEq for Counted {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Counted {}
    impl Hash for Counted {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.hash(state)
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let map = ShardedHashMap::new(1);
    let key = |n| Counted(n, calls.clone());
    for i in 0..512 {
        map.insert(key(i), i);
    }
    map.start_rebalance_online(8).unwrap();
    map.try_reserve(8192).unwrap();
    calls.store(0, Ordering::Relaxed);
    let report = map.advance_rebalance_shared(&Default::default());
    assert_eq!(report.moved_entries, 512);
    // Reuse the routing hash on the source. The destination hashes once.
    assert_eq!(calls.load(Ordering::Relaxed), 512 * 2);
    assert!(map.advance_rebalance_shared(&Default::default()).complete);
    for i in 0..512 {
        assert_eq!(map.get(&key(i)), Some(i));
    }
}
