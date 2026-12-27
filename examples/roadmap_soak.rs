//! cargo run --release --locked --features full --example roadmap_soak -- 6h 60 250
//! Arguments are duration (seconds or Nh), report interval (seconds), and
//! sleep between rounds (milliseconds). Sample process RSS using the logged PID.
//! Each round rotates through two disjoint key ranges. FIFO makes the exact
//! survivors and victims predictable even while readers change recency.
//! A separate profiled LRU cache must retain a repeatedly updated hot key
//! through one full cache of new scan entries each round.

use rustc_hash::FxBuildHasher;
use serde_json::{Value, json};
use starshard::{
    AsyncShardedHashMap, CapacityPolicy, EvictionConfig, EvictionOptions, EvictionRuntimeStats,
    RebalanceOptions, RebalanceTelemetry, ShardedHashMap, SnapshotMode, SnapshotView,
};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LIMIT: usize = 512;
const WIDTH: usize = 32;
const BATCHES: usize = LIMIT / WIDTH;
type Map = ShardedHashMap<usize, usize>;
type AsyncMap = AsyncShardedHashMap<usize, usize>;

fn options() -> EvictionOptions<usize, usize> {
    EvictionOptions::new(EvictionConfig {
        max_entries: Some(LIMIT),
        background_enabled: false,
        ..Default::default()
    })
    .with_policy(CapacityPolicy::Fifo)
}

fn entries(round: usize, batch: usize) -> impl Iterator<Item = (usize, usize)> {
    let start = round * LIMIT + batch * WIDTH;
    (start..start + WIDTH).map(|stamp| (stamp % (2 * LIMIT), stamp))
}

fn check_view(view: &SnapshotView<usize, usize>, round: usize, stable: bool) {
    let mut seen = [false; 2 * LIMIT];
    for (&key, &stamp) in view.iter() {
        assert_eq!(key, stamp % (2 * LIMIT));
        assert_eq!(view.get(&key), Some(&stamp));
        assert!(!std::mem::replace(&mut seen[key], true), "duplicate {key}");
        assert!(stamp / LIMIT == round || (!stable && stamp / LIMIT + 1 == round));
    }
    if stable {
        assert_eq!(view.len(), LIMIT);
    } else {
        // One writer can publish at most one batch before enforcing capacity.
        assert!((LIMIT..=LIMIT + WIDTH).contains(&view.len()));
    }
}

fn check_read(round: usize, keys: &[usize], values: &[Option<usize>]) {
    assert_eq!(keys.len(), values.len());
    for (&key, &value) in keys.iter().zip(values) {
        if let Some(stamp) = value {
            assert_eq!(stamp % (2 * LIMIT), key);
            assert!(stamp / LIMIT == round || stamp / LIMIT + 1 == round);
        }
    }
}

#[derive(Default)]
struct Stats {
    victims: Arc<Mutex<Vec<usize>>>,
    reads: Vec<u64>,
    writes: Vec<u64>,
    max_pause_ns: u64,
}

impl Stats {
    fn callback(&self) -> impl Fn(&usize, &usize) + Send + Sync + 'static {
        let victims = self.victims.clone();
        move |&key, &stamp| {
            assert_eq!(stamp % (2 * LIMIT), key);
            victims.lock().unwrap().push(stamp);
        }
    }

    fn verify(
        &mut self,
        round: usize,
        eviction: EvictionRuntimeStats,
        evicted: u64,
        migration: RebalanceTelemetry,
    ) {
        assert_eq!(eviction.tracked_entries, LIMIT);
        assert!(!eviction.pending && !eviction.dirty);
        assert_eq!(eviction.callback_panics + eviction.suppressed_callbacks, 0);
        assert_eq!(evicted, (round * LIMIT) as u64);
        let mut victims = self.victims.lock().unwrap();
        victims.sort_unstable();
        assert!(victims.drain(..).eq((round - 1) * LIMIT..round * LIMIT));
        assert!(migration.complete && !migration.worker_running && !migration.paused);
        assert_eq!(migration.generation, round as u64);
        assert_eq!(migration.completed_shards, migration.total_shards);
        self.max_pause_ns = self.max_pause_ns.max(migration.max_pause_ns);
    }

    fn report(&self, capacity: usize) -> Value {
        let p99 = |samples: &[u64]| {
            let mut sorted = samples.to_vec();
            sorted.sort_unstable();
            sorted[(sorted.len() * 99).div_ceil(100) - 1]
        };
        json!({
            "capacity_slots": capacity, "migration_max_pause_ns": self.max_pause_ns,
            "latency_samples_per_operation": self.reads.len(),
            "batch_get_p99_ns": p99(&self.reads), "batch_insert_p99_ns": p99(&self.writes)
        })
    }
}

// Keep a bounded, rolling window of the most recent 256 rounds per operation.
fn record(samples: &mut Vec<u64>, round: usize, times: [u64; BATCHES]) {
    if samples.len() < 256 * BATCHES {
        samples.extend(times);
    } else {
        let offset = ((round - 1) % 256) * BATCHES;
        samples[offset..offset + BATCHES].copy_from_slice(&times);
    }
}

fn sync_round(map: &Map, stats: &mut Stats, round: usize, target: usize) {
    let old = map.snapshot_view();
    let options = RebalanceOptions {
        batch_size: 8,
        ..Default::default()
    };
    map.start_rebalance_online(target).unwrap();
    assert_eq!(
        map.advance_rebalance_with_options(&options).moved_entries,
        8
    );
    assert!(map.pause_rebalance());
    let cancelled = map.spawn_rebalance(target, options.clone()).unwrap();
    cancelled.cancel();
    assert!(!cancelled.join().unwrap().completed);
    assert!(!map.rebalance_telemetry().worker_running);
    check_view(&map.snapshot_view(), round - 1, true);
    let worker = map.spawn_rebalance(target, options).unwrap();
    let gate = Barrier::new(2);
    let mut writes = [0; BATCHES];
    let reads = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            gate.wait();
            let mut reads = [0; BATCHES];
            for (batch, time) in reads.iter_mut().enumerate() {
                let keys = probes(round, batch);
                let start = Instant::now();
                let values = map.batch_get(&keys);
                *time = start.elapsed().as_nanos() as u64;
                check_read(round, &keys, &values);
                check_view(&map.snapshot_view(), round, false);
            }
            reads
        });
        gate.wait();
        assert!(map.resume_rebalance());
        for (batch, time) in writes.iter_mut().enumerate() {
            let start = Instant::now();
            let added = map.batch_insert(entries(round, batch));
            *time = start.elapsed().as_nanos() as u64;
            assert_eq!(added, WIDTH);
        }
        reader.join().unwrap()
    });
    assert!(worker.join().unwrap().completed);
    map.enforce_eviction_limits();
    assert_eq!(map.len(), LIMIT);
    check_view(&old, round - 1, true);
    let current = map.snapshot_view();
    check_view(&current, round, true);
    assert_eq!(old.diff(&current).count(), 2 * LIMIT);
    record(&mut stats.reads, round, reads);
    record(&mut stats.writes, round, writes);
    stats.verify(
        round,
        map.eviction_runtime_stats(),
        map.metrics_snapshot().evictions,
        map.rebalance_telemetry(),
    );
}

fn probes(round: usize, batch: usize) -> [usize; WIDTH] {
    // Probe both generations with interleaved keys and a repeated hot key.
    std::array::from_fn(|i| {
        if i.is_multiple_of(4) {
            0
        } else {
            (batch * WIDTH + i + (round + i) % 2 * LIMIT) % (2 * LIMIT)
        }
    })
}

async fn async_round(map: &AsyncMap, stats: &mut Stats, round: usize, target: usize) {
    let old = map.snapshot_view().await;
    let options = RebalanceOptions {
        batch_size: 8,
        ..Default::default()
    };
    map.start_rebalance_online(target).await.unwrap();
    assert_eq!(
        map.advance_rebalance_with_options(&options)
            .await
            .moved_entries,
        8
    );
    assert!(map.pause_rebalance().await);
    let cancelled = map.spawn_rebalance(target, options.clone()).await.unwrap();
    cancelled.cancel();
    assert!(!cancelled.join().await.unwrap().completed);
    assert!(!map.rebalance_telemetry().worker_running);
    check_view(&map.snapshot_view().await, round - 1, true);
    let worker = map.spawn_rebalance(target, options).await.unwrap();
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let reader = tokio::spawn({
        let map = map.clone();
        let gate = gate.clone();
        async move {
            gate.wait().await;
            let mut reads = [0; BATCHES];
            for (batch, time) in reads.iter_mut().enumerate() {
                let keys = probes(round, batch);
                let start = Instant::now();
                let values = map.batch_get(&keys).await;
                *time = start.elapsed().as_nanos() as u64;
                check_read(round, &keys, &values);
                check_view(&map.snapshot_view().await, round, false);
            }
            reads
        }
    });
    gate.wait().await;
    assert!(map.resume_rebalance().await);
    let mut writes = [0; BATCHES];
    for (batch, time) in writes.iter_mut().enumerate() {
        let start = Instant::now();
        let added = map.batch_insert(entries(round, batch)).await;
        *time = start.elapsed().as_nanos() as u64;
        assert_eq!(added, WIDTH);
    }
    let reads = reader.await.unwrap();
    assert!(worker.join().await.unwrap().completed);
    map.enforce_eviction_limits().await;
    assert_eq!(map.len().await, LIMIT);
    check_view(&old, round - 1, true);
    let current = map.snapshot_view().await;
    check_view(&current, round, true);
    assert_eq!(old.diff(&current).count(), 2 * LIMIT);
    record(&mut stats.reads, round, reads);
    record(&mut stats.writes, round, writes);
    stats.verify(
        round,
        map.eviction_runtime_stats(),
        map.metrics_snapshot().evictions,
        map.rebalance_telemetry(),
    );
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let mut args = std::env::args().skip(1);
    let duration = args.next().unwrap_or_else(|| "10".into());
    let seconds = match duration.strip_suffix('h') {
        Some(hours) => hours.parse::<u64>().unwrap().checked_mul(3600).unwrap(),
        None => duration.parse().expect("expected seconds or Nh"),
    };
    let interval = args.next().map_or(2, |s| s.parse().unwrap());
    let sleep_ms = args.next().map_or(10, |s| s.parse().unwrap());
    assert!(seconds > 0 && interval > 0 && args.next().is_none());
    let duration = Duration::from_secs(seconds);
    let interval = Duration::from_secs(interval);
    let mut sync_stats = Stats::default();
    let mut async_stats = Stats::default();
    let sync_map =
        Map::try_with_manual_eviction(17, FxBuildHasher, SnapshotMode::Cow, options()).unwrap();
    let async_map =
        AsyncMap::try_with_manual_eviction(17, FxBuildHasher, SnapshotMode::Cow, options())
            .unwrap();
    let cache = AsyncMap::try_with_manual_eviction(
        4,
        FxBuildHasher,
        SnapshotMode::Clone,
        EvictionOptions::new(EvictionConfig {
            max_entries: Some(WIDTH),
            background_enabled: false,
            ..Default::default()
        })
        .with_lru_reuse_window(2 * WIDTH as u64),
    )
    .unwrap();
    cache.insert(0, 0).await;
    cache.enable_profiling(true);
    sync_map.set_evict_callback(sync_stats.callback());
    async_map.set_evict_callback(async_stats.callback());
    let initial = (0..LIMIT).map(|k| (k, k));
    sync_map.batch_insert(initial.clone());
    async_map.batch_insert(initial).await;
    println!(
        "{}",
        json!({
            "event":"start", "pid":std::process::id(), "duration_s":seconds,
            "interval_s":interval.as_secs(), "sleep_ms":sleep_ms, "entries":LIMIT, "batch_width":WIDTH
        })
    );
    // Exercise unconfigured point stripes as well as the bounded maps
    // above. A new worker cohort periodically crosses a layout change.
    let points = ShardedHashMap::new(64);
    points.batch_insert((0..4usize).map(|k| (k, 0usize)));
    let initial_version = points.snapshot_view().version();
    let mut point_rounds = 0usize;
    let start = Instant::now();
    let mut last = start;
    let mut rounds = 0usize;
    loop {
        rounds += 1;
        if (rounds - 1).is_multiple_of(64) {
            let base = point_rounds * 128;
            let gate = Barrier::new(5);
            thread::scope(|scope| {
                for k in 0..4 {
                    let (map, gate) = (&points, &gate);
                    scope.spawn(move || {
                        let initial = map.get(&k);
                        gate.wait();
                        assert_eq!(initial, Some(base));
                        for step in 0..128 {
                            assert!(
                                map.read_with(&0, |v| (base..=base + 128).contains(v))
                                    .unwrap()
                            );
                            assert_eq!(map.insert(k, base + step + 1), Some(base + step));
                        }
                    });
                }
                gate.wait();
                points
                    .rebalance_to_with_mode(
                        if point_rounds.is_multiple_of(2) {
                            17
                        } else {
                            64
                        },
                        RebalanceOptions {
                            batch_size: 2,
                            max_pause_ns: 50_000,
                            ..Default::default()
                        },
                        starshard::RebalanceMode::Shared,
                    )
                    .unwrap();
            });
            point_rounds += 1;
            let cut = points.snapshot_view();
            assert_eq!(cut.len(), 4);
            assert!(cut.values().all(|&v| v == point_rounds * 128));
            assert_eq!(cut.version(), initial_version + point_rounds as u64 * 512);
        }
        let target = if rounds.is_multiple_of(2) { 17 } else { 61 };
        sync_round(&sync_map, &mut sync_stats, rounds, target);
        async_round(&async_map, &mut async_stats, rounds, target).await;
        assert_eq!(cache.update_with(&0, |v| *v += 1).await, Some(()));
        let end = rounds * WIDTH;
        cache
            .batch_insert((end - WIDTH + 1..=end).map(|k| (k, k)))
            .await;
        assert_eq!(cache.try_get(&0), Ok(Some(rounds)));
        assert_eq!(cache.get(&0).await, Some(rounds));
        assert_eq!(cache.len().await, WIDTH);
        assert_eq!(cache.metrics_snapshot().evictions as usize, 1 + end - WIDTH);
        if last.elapsed() >= interval || start.elapsed() >= duration {
            println!(
                "{}",
                json!({
                    "point_rounds":point_rounds,"point_writes":point_rounds*512,
                    "event":"progress", "elapsed_ms":start.elapsed().as_millis(), "rounds":rounds,
                    "scan_entries":end, "hot_key":rounds, "cache_evictions":cache.metrics_snapshot().evictions,
                    "callbacks_per_map":rounds * LIMIT, "worker_joins_per_map":rounds * 2,
                    "sync":sync_stats.report(sync_map.memory_stats().total_capacity),
                    "async":async_stats.report(async_map.memory_stats().await.total_capacity)
                })
            );
            last = Instant::now();
        }
        if start.elapsed() >= duration {
            break;
        }
        if sleep_ms != 0 {
            tokio::time::sleep(
                Duration::from_millis(sleep_ms).min(duration.saturating_sub(start.elapsed())),
            )
            .await;
        }
    }
    points.clear();
    assert!(points.is_empty());
    sync_map.clear();
    async_map.clear().await;
    cache.clear().await;
    assert!(cache.is_empty().await);
    assert_eq!(cache.eviction_runtime_stats().tracked_entries, 0);
    assert!(!cache.lock_profile_details().await.is_empty());
    assert!(sync_map.is_empty() && async_map.is_empty().await);
    assert_eq!(sync_map.eviction_runtime_stats().tracked_entries, 0);
    assert_eq!(async_map.eviction_runtime_stats().tracked_entries, 0);
    drop((sync_map, async_map));
    for stats in [sync_stats, async_stats] {
        assert_eq!(Arc::strong_count(&stats.victims), 1);
        assert!(stats.victims.lock().unwrap().is_empty());
    }
    println!(
        "{}",
        json!({
            "point_rounds":point_rounds,"point_writes":point_rounds*512,
            "event":"complete", "elapsed_ms":start.elapsed().as_millis(), "rounds":rounds,
            "scan_entries":rounds * WIDTH, "hot_key":rounds,
            "callbacks":rounds * 2 * LIMIT, "worker_joins":rounds * 4, "cancellations":rounds * 2,
            "worker_leases_remaining":0, "tracked_entries_after_clear":0
        })
    );
}
