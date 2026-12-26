//! Local A/B diagnostics, not a production latency or scalability claim.
//!
//! Build: `cargo build --release --example roadmap_ab_bench --features async`.
//! Run: `roadmap_ab_bench snapshot-write sync 4096 1000 3 cow`.
//! Arguments: workload, sync|async, entries, iterations, samples, cow|cached|clone.
//! For batch-read, append batch size and shard count (defaults 1024 and 64).
//! Each group of four probes has one miss. Keys are prepared outside timing.
//! For migration only, append max_pause_ns (default 50000). Use 0 for
//! repeatable 128-entry batches with no clock-based cutoffs.
//! Workloads: read, batch-read, snapshot-hit, snapshot-write, snapshot-scan, shared-write,
//! migration, background (candidate only). Async uses a current-thread runtime constructed before measurement.
//!
//! To build the same driver against baseline 16deb5b, copy this example to that
//! checkout and use `cargo rustc --release --example roadmap_ab_bench`
//! `--features async -- --cfg roadmap_baseline`. The adapter labels the
//! baseline's Arc<Vec> snapshot and whole-source-shard migration explicitly;
//! these are equivalent end results, not equivalent per-step work budgets.
//! Run each workload A1/B1/B2/A2, retain every JSONL row, and examine baseline
//! drift before interpreting differences. Audit other workloads separately.
//!
//! Snapshot/read throughput runs at least 100 ms; latency uses the configured
//! iteration count. Throughput and latency use separate passes; no allocation/clone counters are
//! enabled in those passes (the allocator flag check remains). Latency percentiles are nearest-rank observations
//! of the named operation/cycle, including clock overhead, not service p99.
//! Counts use a third pass with a 256-byte inline value, avoiding driver payload
//! allocations. Allocation bytes are requested bytes (including reallocations),
//! not RSS or peak/live memory. Final map destruction and setup are excluded.

use serde_json::json;
use starshard::{ShardedHashMap, SnapshotMode};
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[path = "diagnostics/allocations.rs"]
mod allocations;

static KEY_CLONES: AtomicU64 = AtomicU64::new(0);
static VALUE_CLONES: AtomicU64 = AtomicU64::new(0);

#[derive(Eq, PartialEq, Hash)]
struct Key<const COUNT: bool>(usize);

impl<const COUNT: bool> Clone for Key<COUNT> {
    fn clone(&self) -> Self {
        if COUNT {
            KEY_CLONES.fetch_add(1, Ordering::Relaxed);
        }
        Self(self.0)
    }
}

struct Value<const COUNT: bool>([u8; 256]);

impl<const COUNT: bool> Value<COUNT> {
    fn new(value: usize) -> Self {
        Self([value as u8; 256])
    }
}

impl<const COUNT: bool> Clone for Value<COUNT> {
    fn clone(&self) -> Self {
        if COUNT {
            VALUE_CLONES.fetch_add(1, Ordering::Relaxed);
        }
        Self(self.0)
    }
}

type Map<const COUNT: bool> = ShardedHashMap<Key<COUNT>, Value<COUNT>>;
#[cfg(feature = "async")]
type AsyncMap<const COUNT: bool> = starshard::AsyncShardedHashMap<Key<COUNT>, Value<COUNT>>;

// Scope the custom baseline cfg to this adapter; no library feature or Cargo
// dependency changes are needed to compile the identical source against A/B.
#[allow(unexpected_cfgs)]
mod adapter {
    use super::*;

    pub enum Held<const COUNT: bool> {
        Legacy(Arc<Vec<(Key<COUNT>, Value<COUNT>)>>),
        #[cfg(not(roadmap_baseline))]
        View(starshard::SnapshotView<Key<COUNT>, Value<COUNT>>),
    }

    impl<const COUNT: bool> Held<COUNT> {
        pub fn len(&self) -> usize {
            match self {
                Self::Legacy(items) => items.len(),
                #[cfg(not(roadmap_baseline))]
                Self::View(view) => view.len(),
            }
        }

        pub fn checksum(&self) -> u64 {
            match self {
                Self::Legacy(items) => items.iter().fold(0_u64, |sum, (key, value)| {
                    sum.wrapping_add(black_box(key.0 as u64 + value.0[0] as u64))
                }),
                #[cfg(not(roadmap_baseline))]
                Self::View(view) => view.iter().fold(0_u64, |sum, (key, value)| {
                    sum.wrapping_add(black_box(key.0 as u64 + value.0[0] as u64))
                }),
            }
        }
    }

    pub fn hold<const COUNT: bool>(map: &Map<COUNT>, shared: bool) -> Held<COUNT> {
        #[cfg(roadmap_baseline)]
        {
            let _ = shared;
            Held::Legacy(map.shared_snapshot())
        }
        #[cfg(not(roadmap_baseline))]
        if shared {
            Held::Legacy(map.shared_snapshot())
        } else {
            Held::View(map.snapshot_view())
        }
    }

    #[cfg(feature = "async")]
    pub async fn async_hold<const COUNT: bool>(map: &AsyncMap<COUNT>, shared: bool) -> Held<COUNT> {
        #[cfg(roadmap_baseline)]
        {
            let _ = shared;
            Held::Legacy(map.shared_snapshot().await)
        }
        #[cfg(not(roadmap_baseline))]
        if shared {
            Held::Legacy(map.shared_snapshot().await)
        } else {
            Held::View(map.snapshot_view().await)
        }
    }

    pub fn advance<const COUNT: bool>(map: &Map<COUNT>, max_pause_ns: u64) {
        #[cfg(roadmap_baseline)]
        let _ = max_pause_ns;
        #[cfg(roadmap_baseline)]
        black_box(map.advance_rebalance(1));
        #[cfg(not(roadmap_baseline))]
        black_box(
            map.advance_rebalance_with_options(&starshard::RebalanceOptions {
                background: false,
                batch_size: 128,
                max_pause_ns,
            }),
        );
    }

    #[cfg(feature = "async")]
    pub async fn async_advance<const COUNT: bool>(map: &AsyncMap<COUNT>, max_pause_ns: u64) {
        #[cfg(roadmap_baseline)]
        let _ = max_pause_ns;
        #[cfg(roadmap_baseline)]
        black_box(map.advance_rebalance(1).await);
        #[cfg(not(roadmap_baseline))]
        black_box(
            map.advance_rebalance_with_options(&starshard::RebalanceOptions {
                background: false,
                batch_size: 128,
                max_pause_ns,
            })
            .await,
        );
    }

    pub fn background(config: &Config, sample: usize) {
        #[cfg(roadmap_baseline)]
        println!(
            "{}",
            json!({"sample": sample, "workload": "background", "status": "unsupported_by_baseline"})
        );
        #[cfg(roadmap_baseline)]
        let _ = config;
        #[cfg(not(roadmap_baseline))]
        background_report(
            config,
            sample,
            background_sync_pass::<false>(config, false),
            background_sync_pass::<false>(config, true),
            background_sync_pass::<true>(config, false),
        );
    }

    #[cfg(feature = "async")]
    pub async fn async_background(config: &Config, sample: usize) {
        #[cfg(roadmap_baseline)]
        println!(
            "{}",
            json!({"sample": sample, "workload": "background", "status": "unsupported_by_baseline"})
        );
        #[cfg(roadmap_baseline)]
        let _ = config;
        #[cfg(not(roadmap_baseline))]
        background_report(
            config,
            sample,
            background_async_pass::<false>(config, false).await,
            background_async_pass::<false>(config, true).await,
            background_async_pass::<true>(config, false).await,
        );
    }

    #[cfg(not(roadmap_baseline))]
    struct BackgroundPass {
        read_ns: u128,
        migration_ns: u128,
        reads: usize,
        latencies: Vec<u128>,
        counts: [u64; 5],
    }

    #[cfg(not(roadmap_baseline))]
    fn background_sync_pass<const COUNT: bool>(config: &Config, latency: bool) -> BackgroundPass {
        let map = populate::<COUNT>(config);
        let mut latencies = Vec::with_capacity(config.iterations);
        if COUNT {
            begin_counts();
        }
        let started = Instant::now();
        // The public spawn API's internal worker creation is part of lifecycle
        // time. Foreground timing starts only after that API has returned.
        let handle = map
            .spawn_rebalance(
                64,
                starshard::RebalanceOptions {
                    background: true,
                    batch_size: 128,
                    max_pause_ns: 50_000,
                },
            )
            .unwrap();
        let read_start = Instant::now();
        let mut reads = 0;
        if !COUNT {
            while map.rebalance_status().state == "migrating" {
                let before = (latency && latencies.len() < config.iterations).then(Instant::now);
                black_box(map.get(&Key(reads % config.entries)));
                if let Some(before) = before {
                    latencies.push(before.elapsed().as_nanos());
                }
                reads += 1;
                if read_start.elapsed().as_secs() >= 10 {
                    handle.cancel();
                    panic!("background measurement exceeded 10 seconds");
                }
            }
        }
        let read_ns = read_start.elapsed().as_nanos();
        assert!(handle.join().unwrap().completed);
        let migration_ns = started.elapsed().as_nanos();
        let counts = if COUNT { finish_counts() } else { [0; 5] };
        assert_eq!(map.len(), config.entries);
        for index in 0..config.entries {
            assert!(map.get(&Key(index)).is_some());
        }
        BackgroundPass {
            read_ns,
            migration_ns,
            reads,
            latencies,
            counts,
        }
    }

    #[cfg(all(not(roadmap_baseline), feature = "async"))]
    async fn background_async_pass<const COUNT: bool>(
        config: &Config,
        latency: bool,
    ) -> BackgroundPass {
        let map = async_populate::<COUNT>(config).await;
        let mut latencies = Vec::with_capacity(config.iterations);
        if COUNT {
            begin_counts();
        }
        let started = Instant::now();
        let handle = map
            .spawn_rebalance(
                64,
                starshard::RebalanceOptions {
                    background: true,
                    batch_size: 128,
                    max_pause_ns: 50_000,
                },
            )
            .await
            .unwrap();
        let read_start = Instant::now();
        let mut reads = 0;
        if !COUNT {
            while map.rebalance_status().state == "migrating" {
                let before = (latency && latencies.len() < config.iterations).then(Instant::now);
                black_box(map.get(&Key(reads % config.entries)).await);
                if let Some(before) = before {
                    latencies.push(before.elapsed().as_nanos());
                }
                reads += 1;
                if read_start.elapsed().as_secs() >= 10 {
                    handle.cancel();
                    panic!("background measurement exceeded 10 seconds");
                }
            }
        }
        let read_ns = read_start.elapsed().as_nanos();
        assert!(handle.join().await.unwrap().completed);
        let migration_ns = started.elapsed().as_nanos();
        let counts = if COUNT { finish_counts() } else { [0; 5] };
        assert_eq!(map.len().await, config.entries);
        for index in 0..config.entries {
            assert!(map.get(&Key(index)).await.is_some());
        }
        BackgroundPass {
            read_ns,
            migration_ns,
            reads,
            latencies,
            counts,
        }
    }

    #[cfg(not(roadmap_baseline))]
    fn background_report(
        config: &Config,
        sample: usize,
        throughput: BackgroundPass,
        mut latency: BackgroundPass,
        counts: BackgroundPass,
    ) {
        latency.latencies.sort_unstable();
        let quantile = |percent: usize| {
            latency
                .latencies
                .get(
                    (latency.latencies.len() * percent)
                        .div_ceil(100)
                        .saturating_sub(1),
                )
                .copied()
        };
        println!(
            "{}",
            json!({
                "sample": sample, "workload": "background", "candidate_only": true,
                "runtime": if config.asynchronous { "async_current_thread" } else { "sync_foreground_and_background_thread" },
                "entries": config.entries, "snapshot_mode": config.mode_name,
                "throughput_operations": throughput.reads, "throughput_elapsed_ns": throughput.read_ns,
                "throughput_per_second": if throughput.reads > 0 && throughput.read_ns > 0 {
                    Some(throughput.reads as f64 * 1e9 / throughput.read_ns as f64)
                } else { None },
                "operation_unit": "foreground_get_while_worker_migrates", "latency_unit": "foreground_get",
                "latency_sampling": "first_N_reads_of_separate_migration_run_including_clock_overhead",
            "foreground_driver_overhead": "status_polling_and_cooperative_deadline_checks",
                "latency_samples": latency.latencies.len(), "has_foreground_latency_evidence": !latency.latencies.is_empty(), "has_foreground_throughput_evidence": throughput.reads > 0, "p50_ns": quantile(50), "p95_ns": quantile(95), "p99_ns": quantile(99),
                "migration_elapsed_ns": throughput.migration_ns, "migration_timing_includes": "public_spawn_and_join_worker_lifecycle",
                "counter_scope": "separate_migration_without_foreground_reads", "allocation_calls": counts.counts[0],
                "allocated_requested_bytes": counts.counts[1], "deallocation_calls": counts.counts[2], "key_clones": counts.counts[3], "value_clones": counts.counts[4],
                "scope": "local_diagnostic_no_resource_isolation_or_production_latency_claim"
            })
        );
    }

    pub const SNAPSHOT_API: &str = if cfg!(roadmap_baseline) {
        "baseline_shared_arc_vec"
    } else {
        "candidate_snapshot_view"
    };
    pub fn migration_budget(max_pause_ns: u64) -> String {
        if cfg!(roadmap_baseline) {
            "one_complete_source_shard_per_call".to_owned()
        } else if max_pause_ns == 0 {
            "128_entries_per_call_no_time_limit".to_owned()
        } else {
            format!("128_entries_or_{max_pause_ns}ns_cooperative_per_call")
        }
    }
}

struct Config {
    workload: String,
    asynchronous: bool,
    entries: usize,
    iterations: usize,
    samples: usize,
    mode: SnapshotMode,
    mode_name: String,
    max_pause_ns: u64,
    batch_size: usize,
    shards: usize,
}

impl Config {
    fn parse() -> Self {
        let args: Vec<_> = std::env::args().collect();
        let workload = args.get(1).map(String::as_str).unwrap_or("snapshot-write");
        assert!(
            matches!(
                workload,
                "read"
                    | "batch-read"
                    | "snapshot-hit"
                    | "snapshot-write"
                    | "snapshot-scan"
                    | "shared-write"
                    | "migration"
                    | "background"
            ),
            "unknown workload"
        );
        let number = |index: usize, default| {
            args.get(index)
                .map(|arg| arg.parse().expect("expected positive integer"))
                .unwrap_or(default)
        };
        let mode_name = args.get(6).cloned().unwrap_or_else(|| "cow".into());
        let mode = match mode_name.as_str() {
            "cow" => SnapshotMode::Cow,
            "cached" => SnapshotMode::Cached,
            "clone" => SnapshotMode::Clone,
            _ => panic!("mode must be cow, cached or clone"),
        };
        assert!(
            args.get(2)
                .is_none_or(|arg| arg == "sync" || arg == "async"),
            "runtime must be sync or async"
        );
        assert!(
            args.len() <= 7
                || (args.len() == 8 && workload == "migration")
                || (args.len() <= 9 && workload == "batch-read"),
            "extra arguments apply only to migration or batch-read"
        );
        let result = Self {
            workload: workload.into(),
            batch_size: if workload == "batch-read" {
                number(7, 1024)
            } else {
                0
            },
            shards: if workload == "batch-read" {
                number(8, 64)
            } else {
                32
            },
            max_pause_ns: args
                .get(7)
                .filter(|_| workload == "migration")
                .map_or(50_000, |s| s.parse().expect("invalid max_pause_ns")),
            asynchronous: args.get(2).is_some_and(|arg| arg == "async"),
            entries: number(3, 4096),
            iterations: number(4, 1000),
            samples: number(5, 3),
            mode,
            mode_name,
        };
        assert!(result.entries > 0 && result.iterations > 0 && result.samples > 0);
        if workload == "batch-read" {
            assert!(result.batch_size > 0 && (1..=starshard::MAX_SHARDS).contains(&result.shards));
        }
        result
    }

    fn batch_keys<const COUNT: bool>(&self) -> Vec<Key<COUNT>> {
        (0..self.batch_size)
            .map(|i| {
                let key = i % self.entries;
                Key(if i % 4 == 3 { key + self.entries } else { key })
            })
            .collect()
    }

    fn shared(&self) -> bool {
        self.workload == "shared-write"
    }
}

fn populate<const COUNT: bool>(config: &Config) -> Map<COUNT> {
    let map = Map::with_snapshot_mode(config.shards, config.mode);
    for index in 0..config.entries {
        map.insert(Key(index), Value::new(index));
    }
    map
}

#[cfg(feature = "async")]
async fn async_populate<const COUNT: bool>(config: &Config) -> AsyncMap<COUNT> {
    let map = AsyncMap::with_snapshot_mode(config.shards, config.mode);
    for index in 0..config.entries {
        map.insert(Key(index), Value::new(index)).await;
    }
    map
}

fn operation<const COUNT: bool>(
    map: &Map<COUNT>,
    config: &Config,
    index: usize,
    scan: Option<&adapter::Held<COUNT>>,
    batch: &[Key<COUNT>],
) {
    match config.workload.as_str() {
        "read" => {
            black_box(map.get(&Key(index % config.entries)));
        }
        "batch-read" => {
            black_box(map.batch_get(black_box(batch)));
        }
        "snapshot-hit" => {
            black_box(adapter::hold(map, false).len());
        }
        "snapshot-scan" => {
            black_box(scan.expect("prepared snapshot").checksum());
        }
        "snapshot-write" | "shared-write" => {
            let held = adapter::hold(map, config.shared());
            black_box(map.insert(Key(index % config.entries), Value::new(index)));
            let updated = adapter::hold(map, config.shared());
            black_box((held.len(), updated.len()));
        }
        _ => unreachable!("migration has its own driver"),
    }
}

#[cfg(feature = "async")]
async fn async_operation<const COUNT: bool>(
    map: &AsyncMap<COUNT>,
    config: &Config,
    index: usize,
    scan: Option<&adapter::Held<COUNT>>,
    batch: &[Key<COUNT>],
) {
    match config.workload.as_str() {
        "read" => {
            black_box(map.get(&Key(index % config.entries)).await);
        }
        "batch-read" => {
            black_box(map.batch_get(black_box(batch)).await);
        }
        "snapshot-hit" => {
            black_box(adapter::async_hold(map, false).await.len());
        }
        "snapshot-scan" => {
            black_box(scan.expect("prepared snapshot").checksum());
        }
        "snapshot-write" | "shared-write" => {
            let held = adapter::async_hold(map, config.shared()).await;
            black_box(
                map.insert(Key(index % config.entries), Value::new(index))
                    .await,
            );
            let updated = adapter::async_hold(map, config.shared()).await;
            black_box((held.len(), updated.len()));
        }
        _ => unreachable!("migration has its own driver"),
    }
}

fn begin_counts() {
    KEY_CLONES.store(0, Ordering::Relaxed);
    VALUE_CLONES.store(0, Ordering::Relaxed);
    allocations::begin();
}

fn finish_counts() -> [u64; 5] {
    let [calls, bytes, deallocations] = allocations::finish();
    [
        calls,
        bytes,
        deallocations,
        KEY_CLONES.load(Ordering::Relaxed),
        VALUE_CLONES.load(Ordering::Relaxed),
    ]
}

struct Measurements {
    elapsed_ns: u128,
    latencies: Vec<u128>,
    counts: [u64; 5],
    counter_operations: usize,
    completed_operations: usize,
}

fn sync_snapshot(config: &Config) -> Measurements {
    let mut elapsed_ns = 0;
    let mut completed_operations = 0;
    let mut latencies = Vec::with_capacity(config.iterations);
    for latency_pass in [false, true] {
        let map = populate::<false>(config);
        let batch = config.batch_keys();
        let scan = (config.workload == "snapshot-scan").then(|| adapter::hold(&map, false));
        for index in 0..16 {
            operation(&map, config, index, scan.as_ref(), &batch);
        }
        let start = Instant::now();
        if latency_pass {
            for index in 0..config.iterations {
                let started = Instant::now();
                operation(&map, config, index, scan.as_ref(), &batch);
                latencies.push(started.elapsed().as_nanos());
            }
        } else {
            loop {
                for offset in 0..config.iterations {
                    operation(
                        &map,
                        config,
                        completed_operations + offset,
                        scan.as_ref(),
                        &batch,
                    );
                }
                completed_operations += config.iterations;
                if start.elapsed().as_millis() >= 100 {
                    break;
                }
            }
            elapsed_ns = start.elapsed().as_nanos();
        }
        assert_eq!(map.len(), config.entries);
    }
    let map = populate::<true>(config);
    let batch = config.batch_keys();
    let scan = (config.workload == "snapshot-scan").then(|| adapter::hold(&map, false));
    for index in 0..16 {
        operation(&map, config, index, scan.as_ref(), &batch);
    }
    begin_counts();
    for index in 0..16 {
        operation(&map, config, index, scan.as_ref(), &batch);
    }
    let counts = finish_counts();
    Measurements {
        elapsed_ns,
        latencies,
        counts,
        counter_operations: 16,
        completed_operations,
    }
}

#[cfg(feature = "async")]
async fn async_snapshot(config: &Config) -> Measurements {
    let mut elapsed_ns = 0;
    let mut completed_operations = 0;
    let mut latencies = Vec::with_capacity(config.iterations);
    for latency_pass in [false, true] {
        let map = async_populate::<false>(config).await;
        let batch = config.batch_keys();
        let scan = if config.workload == "snapshot-scan" {
            Some(adapter::async_hold(&map, false).await)
        } else {
            None
        };
        for index in 0..16 {
            async_operation(&map, config, index, scan.as_ref(), &batch).await;
        }
        let start = Instant::now();
        if latency_pass {
            for index in 0..config.iterations {
                let started = Instant::now();
                async_operation(&map, config, index, scan.as_ref(), &batch).await;
                latencies.push(started.elapsed().as_nanos());
            }
        } else {
            loop {
                for offset in 0..config.iterations {
                    async_operation(
                        &map,
                        config,
                        completed_operations + offset,
                        scan.as_ref(),
                        &batch,
                    )
                    .await;
                }
                completed_operations += config.iterations;
                if start.elapsed().as_millis() >= 100 {
                    break;
                }
            }
            elapsed_ns = start.elapsed().as_nanos();
        }
        assert_eq!(map.len().await, config.entries);
    }
    let map = async_populate::<true>(config).await;
    let batch = config.batch_keys();
    let scan = if config.workload == "snapshot-scan" {
        Some(adapter::async_hold(&map, false).await)
    } else {
        None
    };
    for index in 0..16 {
        async_operation(&map, config, index, scan.as_ref(), &batch).await;
    }
    begin_counts();
    for index in 0..16 {
        async_operation(&map, config, index, scan.as_ref(), &batch).await;
    }
    let counts = finish_counts();
    Measurements {
        elapsed_ns,
        latencies,
        counts,
        counter_operations: 16,
        completed_operations,
    }
}

fn sync_migration(config: &Config) -> Measurements {
    let mut latencies = Vec::with_capacity(config.entries + 64);
    let mut elapsed_ns = 0;
    for latency_pass in [false, true] {
        let map = populate::<false>(config);
        let start = Instant::now();
        map.start_rebalance_online(64).unwrap();
        while map.rebalance_status().state == "migrating" {
            let step = latency_pass.then(Instant::now);
            adapter::advance(&map, config.max_pause_ns);
            if let Some(step) = step {
                latencies.push(step.elapsed().as_nanos());
            }
        }
        if !latency_pass {
            elapsed_ns = start.elapsed().as_nanos();
        }
        assert_eq!(map.len(), config.entries);
        for index in 0..config.entries {
            assert!(map.get(&Key(index)).is_some());
        }
    }
    let map = populate::<true>(config);
    begin_counts();
    map.start_rebalance_online(64).unwrap();
    let mut steps = 0;
    while map.rebalance_status().state == "migrating" {
        adapter::advance(&map, config.max_pause_ns);
        steps += 1;
    }
    let counts = finish_counts();
    Measurements {
        elapsed_ns,
        latencies,
        counts,
        counter_operations: steps,
        completed_operations: config.entries,
    }
}

#[cfg(feature = "async")]
async fn async_migration(config: &Config) -> Measurements {
    let mut latencies = Vec::with_capacity(config.entries + 64);
    let mut elapsed_ns = 0;
    for latency_pass in [false, true] {
        let map = async_populate::<false>(config).await;
        let start = Instant::now();
        map.start_rebalance_online(64).await.unwrap();
        while map.rebalance_status().state == "migrating" {
            let step = latency_pass.then(Instant::now);
            adapter::async_advance(&map, config.max_pause_ns).await;
            if let Some(step) = step {
                latencies.push(step.elapsed().as_nanos());
            }
        }
        if !latency_pass {
            elapsed_ns = start.elapsed().as_nanos();
        }
        assert_eq!(map.len().await, config.entries);
        for index in 0..config.entries {
            assert!(map.get(&Key(index)).await.is_some());
        }
    }
    let map = async_populate::<true>(config).await;
    begin_counts();
    map.start_rebalance_online(64).await.unwrap();
    let mut steps = 0;
    while map.rebalance_status().state == "migrating" {
        adapter::async_advance(&map, config.max_pause_ns).await;
        steps += 1;
    }
    let counts = finish_counts();
    Measurements {
        elapsed_ns,
        latencies,
        counts,
        counter_operations: steps,
        completed_operations: config.entries,
    }
}

fn report(config: &Config, sample: usize, mut data: Measurements) {
    data.latencies.sort_unstable();
    let quantile = |percent: usize| {
        data.latencies
            .get(
                (data.latencies.len() * percent)
                    .div_ceil(100)
                    .saturating_sub(1),
            )
            .copied()
    };
    let unit = match config.workload.as_str() {
        "migration" => "advance_api_call",
        "batch-read" => {
            let hits = config.batch_size - config.batch_size / 4;
            assert_eq!(data.counts[3], 0);
            assert_eq!(data.counts[4], (hits * data.counter_operations) as u64);
            "batch_get"
        }
        _ => "named_workload_cycle",
    };
    println!(
        "{}",
        json!({
            "sample": sample, "workload": config.workload,
            "runtime": if config.asynchronous { "async_current_thread" } else { "sync_single_thread" },
            "snapshot_mode": config.mode_name, "snapshot_api": (config.batch_size == 0).then_some(if config.shared() { "shared_arc_vec" } else { adapter::SNAPSHOT_API }),
            "entries": config.entries, "initial_shards": config.shards, "value_bytes": 256,
            "batch_size": config.batch_size,
            "throughput_operations": data.completed_operations, "throughput_elapsed_ns": data.elapsed_ns,
            "throughput_per_second": data.completed_operations as f64 * 1e9 / data.elapsed_ns as f64,
            "operation_unit": if config.workload == "migration" { "migrated_entry" } else { unit },
            "latency_unit": unit,
            "latency_samples": data.latencies.len(), "p50_ns": quantile(50), "p95_ns": quantile(95), "p99_ns": quantile(99),
            "migration_elapsed_ns": (config.workload == "migration").then_some(data.elapsed_ns),
            "migration_budget": (config.workload == "migration").then(|| adapter::migration_budget(config.max_pause_ns)),
            "counter_operations": data.counter_operations,
            "counter_operation_unit": unit,
            "counter_scope": if config.workload == "migration" { "full_migration_of_entries_steps_may_differ_from_timing_pass" } else { "16_separate_workload_cycles_after_warmup" },
            "allocation_calls": data.counts[0],
            "allocated_requested_bytes": data.counts[1], "deallocation_calls": data.counts[2],
            "key_clones": data.counts[3], "value_clones": data.counts[4],
            "scope": "local_diagnostic_no_resource_isolation_or_production_latency_claim"
        })
    );
}

fn main() {
    let config = Config::parse();
    if config.workload == "background" {
        if config.asynchronous {
            #[cfg(feature = "async")]
            {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                for sample in 0..config.samples {
                    runtime.block_on(adapter::async_background(&config, sample));
                }
            }
            #[cfg(not(feature = "async"))]
            panic!("build with --features async for async workloads");
        } else {
            for sample in 0..config.samples {
                adapter::background(&config, sample);
            }
        }
        return;
    }
    if config.asynchronous {
        #[cfg(feature = "async")]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            for sample in 0..config.samples {
                let data = runtime.block_on(async {
                    if config.workload == "migration" {
                        async_migration(&config).await
                    } else {
                        async_snapshot(&config).await
                    }
                });
                report(&config, sample, data);
            }
        }
        #[cfg(not(feature = "async"))]
        panic!("build with --features async for async workloads");
    } else {
        for sample in 0..config.samples {
            let data = if config.workload == "migration" {
                sync_migration(&config)
            } else {
                sync_snapshot(&config)
            };
            report(&config, sample, data);
        }
    }
}
