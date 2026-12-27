#![cfg(feature = "advanced")]

use starshard::autoscale::{AutoScaleConfig, AutoScaler, ScaleDecision, ScaleSample};
use starshard::{MAX_SHARDS, ShardedHashMap};
use std::time::{Duration, Instant};

fn config() -> AutoScaleConfig {
    AutoScaleConfig {
        min_shards: 3,
        max_shards: 7,
        grow_above: 8,
        shrink_below: 3,
        consecutive_samples: 2,
        cooldown: Duration::from_secs(10),
        memory_limit_bytes: Some(4096),
        ..Default::default()
    }
}

fn clock() -> impl Fn(u64) -> ScaleSample {
    let start = Instant::now();
    move |seconds| ScaleSample {
        now: start + Duration::from_secs(seconds),
        memory_bytes: 1024,
        single_hot_key: false,
    }
}

#[test]
fn rejects_invalid_bounds_or_unstable_thresholds() {
    let map = ShardedHashMap::<u64, u64>::new(4);
    for invalid in [
        AutoScaleConfig {
            min_shards: 0,
            ..config()
        },
        AutoScaleConfig {
            max_shards: MAX_SHARDS + 1,
            ..config()
        },
        AutoScaleConfig {
            max_shards: 2,
            ..config()
        },
        AutoScaleConfig {
            shrink_below: 5,
            ..config()
        },
        AutoScaleConfig {
            consecutive_samples: 0,
            ..config()
        },
    ] {
        assert!(AutoScaler::new(map.clone(), invalid).is_err());
    }
}

#[test]
fn advice_and_opt_in_obey_cooldown_limits_and_memory_pressure() {
    let map = ShardedHashMap::new(4);
    map.batch_insert((0..128).map(|k| (k, k)));
    let old = map.snapshot_view();
    let mut controller = AutoScaler::new(map.clone(), config()).unwrap();
    let sample = clock();
    assert_eq!(
        controller.tick(sample(0)).unwrap().decision,
        ScaleDecision::Pending
    );
    assert_eq!(
        controller.tick(sample(0)).unwrap().decision,
        ScaleDecision::Stale
    );
    let recommendation = controller.tick(sample(1)).unwrap();
    assert_eq!(recommendation.decision, ScaleDecision::Resize { target: 7 });
    assert!(recommendation.worker.is_none());
    assert_eq!(map.shard_count(), 4);

    controller.set_enabled(true);
    assert_eq!(
        controller.tick(sample(2)).unwrap().decision,
        ScaleDecision::Pending
    );
    let blocked = controller
        .tick(ScaleSample {
            memory_bytes: 4096,
            ..sample(3)
        })
        .unwrap();
    assert_eq!(blocked.decision, ScaleDecision::MemoryLimit);
    assert_eq!(
        controller.tick(sample(4)).unwrap().decision,
        ScaleDecision::Pending
    );
    let started = controller.tick(sample(5)).unwrap();
    assert!(started.worker.unwrap().join().unwrap().completed);
    assert_eq!(map.shard_count(), 7);
    assert_eq!(
        controller.tick(sample(6)).unwrap().decision,
        ScaleDecision::Cooldown
    );
    assert_eq!(
        controller.tick(sample(16)).unwrap().decision,
        ScaleDecision::Stable
    );
    map.clear();
    assert_eq!(
        controller.tick(sample(17)).unwrap().decision,
        ScaleDecision::Pending
    );
    let shrunk = controller.tick(sample(18)).unwrap();
    assert!(shrunk.worker.unwrap().join().unwrap().completed);
    assert_eq!(map.shard_count(), 4);
    assert_eq!(old.len(), 128);
    assert!(map.is_empty());
}

#[test]
fn alternating_load_hot_keys_and_manual_migration_interrupt_debounce() {
    let map = ShardedHashMap::new(4);
    let mut controller = AutoScaler::new(map.clone(), config()).unwrap();
    controller.set_enabled(true);
    let sample = clock();
    for second in 0..40 {
        if second % 2 == 0 {
            map.batch_insert((0..128).map(|k| (k, k)));
        } else {
            map.clear();
        }
        assert_eq!(
            controller.tick(sample(second)).unwrap().decision,
            ScaleDecision::Pending
        );
    }
    map.insert(7, 7);
    assert_eq!(
        controller
            .tick(ScaleSample {
                single_hot_key: true,
                ..sample(40)
            })
            .unwrap()
            .decision,
        ScaleDecision::Hotspot
    );
    assert_eq!(map.rebalance_telemetry().generation, 0);
    map.start_rebalance_online(6).unwrap();
    assert!(map.pause_rebalance());
    assert_eq!(
        controller.tick(sample(41)).unwrap().decision,
        ScaleDecision::Busy
    );
    assert!(map.rebalance_telemetry().paused);
    map.resume_rebalance();
    map.advance_rebalance(4);
    assert_eq!(
        controller.tick(sample(42)).unwrap().decision,
        ScaleDecision::Cooldown
    );
    assert_eq!(
        controller.tick(sample(51)).unwrap().decision,
        ScaleDecision::Cooldown
    );
    assert_eq!(
        controller.tick(sample(52)).unwrap().decision,
        ScaleDecision::Pending
    );
    controller.set_enabled(false);
    assert_eq!(
        controller.tick(sample(53)).unwrap().decision,
        ScaleDecision::Pending
    );
    let recommendation = controller.tick(sample(54)).unwrap();
    assert_eq!(recommendation.decision, ScaleDecision::Resize { target: 3 });
    assert!(recommendation.worker.is_none());
    assert_eq!(map.shard_count(), 6);
    assert_eq!(map.get(&7), Some(7));
}

#[test]
fn concentrated_data_is_not_mistaken_for_global_pressure() {
    use std::hash::BuildHasher;
    let routing = rustc_hash::FxBuildHasher;
    let map = ShardedHashMap::with_shards_and_hasher(4, routing);
    let keys = (0u64..)
        .filter(|k| routing.hash_one(k).is_multiple_of(4))
        .take(128);
    map.batch_insert(keys.map(|k| (k, k)));
    assert_eq!(map.initialized_shards(), 1);
    let mut controller = AutoScaler::new(map, config()).unwrap();
    assert_eq!(
        controller.tick(clock()(0)).unwrap().decision,
        ScaleDecision::Hotspot
    );
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokio_advice_worker_join_and_manual_takeover() {
    let map = starshard::AsyncShardedHashMap::new(4);
    map.batch_insert((0..128).map(|k| (k, k))).await;
    let sample = clock();
    let mut controller = AutoScaler::new(
        map.clone(),
        AutoScaleConfig {
            consecutive_samples: 1,
            ..config()
        },
    )
    .unwrap();
    let advice = controller.tick(sample(0)).await.unwrap();
    assert_eq!(advice.decision, ScaleDecision::Resize { target: 7 });
    assert!(advice.worker.is_none());
    controller.set_enabled(true);
    let started = controller.tick(sample(1)).await.unwrap();
    assert!(started.worker.unwrap().join().await.unwrap().completed);
    assert_eq!(map.shard_count(), 7);
    map.start_rebalance_online(5).await.unwrap();
    assert!(map.pause_rebalance().await);
    assert_eq!(
        controller.tick(sample(2)).await.unwrap().decision,
        ScaleDecision::Busy
    );
    assert!(map.rebalance_telemetry().paused);
    controller.set_enabled(false);
    assert!(map.resume_rebalance().await);
    map.advance_rebalance(7).await;
    assert_eq!(map.shard_count(), 5);
    for k in 0..128 {
        assert_eq!(map.get(&k).await, Some(k));
    }
}

#[test]
fn concurrent_manual_resize_invalidates_an_already_sampled_target() {
    use std::hash::{BuildHasher, DefaultHasher};
    use std::sync::{Arc, Mutex, mpsc};

    // Worker preparation clones the hasher after sampling but before taking
    // exclusive routing. Hold that step while another caller changes layout.
    #[derive(Default)]
    struct Gate(Arc<Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>>>);
    impl Clone for Gate {
        fn clone(&self) -> Self {
            let armed = self.0.lock().unwrap().take();
            if let Some(ready) = armed {
                let (release, resume) = mpsc::channel();
                ready.send(release).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            Self(self.0.clone())
        }
    }
    impl BuildHasher for Gate {
        type Hasher = DefaultHasher;
        fn build_hasher(&self) -> Self::Hasher {
            DefaultHasher::new()
        }
    }

    let gate = Gate::default();
    let map = ShardedHashMap::with_shards_and_hasher(4, gate.clone());
    map.batch_insert((0..128).map(|k| (k, k)));
    let mut controller = AutoScaler::new(
        map.clone(),
        AutoScaleConfig {
            consecutive_samples: 1,
            ..config()
        },
    )
    .unwrap();
    controller.set_enabled(true);
    let (ready, wait) = mpsc::channel();
    *gate.0.lock().unwrap() = Some(ready);
    let worker = std::thread::spawn(move || controller.tick(clock()(1)).unwrap());
    let resume = wait.recv_timeout(Duration::from_secs(10)).unwrap();
    map.start_rebalance_online(6).unwrap();
    map.advance_rebalance(4);
    resume.send(()).unwrap();
    let report = worker.join().unwrap();
    assert_eq!(report.decision, ScaleDecision::Busy);
    assert!(report.worker.is_none());
    assert_eq!(map.shard_count(), 6);
    assert_eq!(map.rebalance_telemetry().generation, 1);
    assert_eq!(map.len(), 128);
}

#[test]
fn a_tick_only_scans_shards_to_check_a_growth_candidate() {
    let map = ShardedHashMap::new(4);
    let sample = clock();
    let mut scaler = AutoScaler::new(map.clone(), config()).unwrap();
    map.enable_profiling(true);
    assert_eq!(
        scaler.tick(sample(0)).unwrap().decision,
        ScaleDecision::Pending
    );
    map.batch_insert((0..32).map(|k| (k, k)));
    map.reset_lock_profiles();
    assert_eq!(
        scaler.tick(sample(1)).unwrap().decision,
        ScaleDecision::Stable
    );
    assert!(map.lock_profile_details().is_empty());
    map.insert(32, 32);
    map.reset_lock_profiles();
    assert_eq!(
        scaler
            .tick(ScaleSample {
                single_hot_key: true,
                ..sample(2)
            })
            .unwrap()
            .decision,
        ScaleDecision::Hotspot
    );
    let exact = 4096 - 7 * size_of::<usize>();
    assert_eq!(
        scaler
            .tick(ScaleSample {
                memory_bytes: exact + 1,
                ..sample(3)
            })
            .unwrap()
            .decision,
        ScaleDecision::MemoryLimit
    );
    assert!(map.lock_profile_details().is_empty());
    assert_eq!(
        scaler
            .tick(ScaleSample {
                memory_bytes: exact,
                ..sample(4)
            })
            .unwrap()
            .decision,
        ScaleDecision::Pending
    );
    assert!(!map.lock_profile_details().is_empty());
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_shrink_advice_does_not_wait_for_a_locked_shard() {
    let map = starshard::AsyncShardedHashMap::new(4);
    map.insert(1, 10).await;
    let mut scaler = AutoScaler::new(map.clone(), config()).unwrap();
    let (ready, entered) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(map.compute_if_present(&1, |old| {
                ready.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                Some(old + 1)
            }))
    });
    entered.await.unwrap();
    let mut tick = std::pin::pin!(scaler.tick(clock()(0)));
    let result = tick
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    release.send(()).unwrap();
    assert_eq!(writer.join().unwrap(), Some(11));
    let std::task::Poll::Ready(Ok(report)) = result else {
        panic!("shrink advice waited for a data lock")
    };
    assert_eq!(report.decision, ScaleDecision::Pending);
}

#[test]
fn migration_headroom_filters_growth_and_restarts_debounce() {
    let map = ShardedHashMap::new(4);
    map.batch_insert((0..128).map(|k| (k, k)));
    let mut scaler = AutoScaler::new(map.clone(), config()).unwrap();
    let sample = clock();
    assert_eq!(
        scaler.tick(sample(0)).unwrap().decision,
        ScaleDecision::Pending
    );
    scaler.set_copy_bytes_per_entry(16);
    assert_eq!(
        scaler.tick(sample(1)).unwrap().decision,
        ScaleDecision::Pending
    );
    assert_eq!(
        scaler.tick(sample(2)).unwrap().decision,
        ScaleDecision::Resize { target: 7 }
    );
    scaler.set_copy_bytes_per_entry(usize::MAX);
    assert_eq!(
        scaler.tick(sample(3)).unwrap().decision,
        ScaleDecision::MemoryLimit
    );
    assert_eq!(map.shard_count(), 4);
}

#[test]
fn opt_in_scaler_uses_shared_batches() {
    let map = ShardedHashMap::new(4);
    map.batch_insert((0..128).map(|i| (i, i)));
    let mut scaler = AutoScaler::new(map.clone(), config()).unwrap();
    scaler.set_rebalance_mode(starshard::RebalanceMode::Shared);
    scaler.set_enabled(true);
    let sample = clock();
    scaler
        .tick(sample(0))
        .unwrap()
        .worker
        .unwrap_or_else(|| scaler.tick(sample(1)).unwrap().worker.unwrap())
        .join()
        .unwrap();
    assert!(map.rebalance_timings().shared_batches > 0);
    assert_eq!(map.shard_count(), 7);
}
