//! Isolate one migration and its foreground read/write latency per process.
//! cargo run --locked --release --features async --example tail_bench -- sync 16384 32 64 128 50000 1 90
//! Arguments: backend, entries, source and target shards, batch, budget ns,
//! retained Cow views, hot-key percent, optional exclusive/shared mode,
//! optional repetitions (default 1). Multiple runs pool foreground samples and
//! report median migration time alongside all individual runs. Set source=1 for one giant shard,
//! budget=0 for fixed batches. Use an external process monitor for peak RSS.
//! Timings include scheduling. Clone and live-value counts use a separate pass.

use rand::{RngExt, SeedableRng, rngs::SmallRng};
use serde_json::json;
use starshard::{RebalanceOptions, ShardedHashMap, SnapshotMode, SnapshotView};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Barrier};
use std::time::Instant;

static CLONES: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);

struct Value<const COUNT: bool>(usize);
impl<const COUNT: bool> Value<COUNT> {
    fn new(n: usize) -> Self {
        if COUNT {
            LIVE.fetch_add(1, Relaxed);
        }
        Self(n)
    }
}
impl<const COUNT: bool> Clone for Value<COUNT> {
    fn clone(&self) -> Self {
        if COUNT {
            CLONES.fetch_add(1, Relaxed);
        }
        Self::new(self.0)
    }
}
impl<const COUNT: bool> Drop for Value<COUNT> {
    fn drop(&mut self) {
        if COUNT {
            LIVE.fetch_sub(1, Relaxed);
        }
    }
}

struct Config {
    backend: String,
    entries: usize,
    from: usize,
    to: usize,
    options: RebalanceOptions,
    views: usize,
    hot: usize,
    shared: bool,
}
impl Config {
    fn parse() -> (Self, usize) {
        let mut args = std::env::args().skip(1);
        let backend = args.next().unwrap_or_else(|| "sync".into());
        let mut number = |default| {
            args.next()
                .map_or(default, |s| s.parse().expect("expected integer"))
        };
        let config = Self {
            backend,
            entries: number(16384),
            from: number(32),
            to: number(64),
            options: RebalanceOptions {
                batch_size: number(128),
                max_pause_ns: number(50000) as u64,
                ..Default::default()
            },
            views: number(1),
            hot: number(0),
            shared: match args.next().as_deref() {
                None | Some("exclusive") => false,
                Some("shared") => true,
                _ => panic!("expected shared or exclusive"),
            },
        };
        let repeats: usize = args.next().map_or(1, |v| v.parse().expect("repetitions"));
        assert!(repeats > 0 && args.next().is_none());
        assert!(config.entries > 0 && config.options.batch_size > 0);
        assert!((1..=starshard::MAX_SHARDS).contains(&config.from));
        assert!((1..=starshard::MAX_SHARDS).contains(&config.to));
        assert!(config.from != config.to && config.hot <= 100);
        (config, repeats)
    }

    fn key(&self, rng: &mut SmallRng) -> usize {
        if rng.random_range(0..100) < self.hot {
            0
        } else {
            rng.random_range(0..self.entries)
        }
    }
}

enum Map<const COUNT: bool> {
    Sync(ShardedHashMap<usize, Value<COUNT>>),
    #[cfg(feature = "async")]
    Async(starshard::AsyncShardedHashMap<usize, Value<COUNT>>),
}

impl<const COUNT: bool> Map<COUNT> {
    async fn new(c: &Config) -> Self {
        let entries = (0..c.entries).map(|i| (i, Value::new(i)));
        match c.backend.as_str() {
            "sync" => {
                let map = ShardedHashMap::with_snapshot_mode(c.from, SnapshotMode::Cow);
                assert_eq!(map.batch_insert(entries), c.entries);
                Self::Sync(map)
            }
            #[cfg(feature = "async")]
            "async" => {
                let map =
                    starshard::AsyncShardedHashMap::with_snapshot_mode(c.from, SnapshotMode::Cow);
                assert_eq!(map.batch_insert(entries).await, c.entries);
                Self::Async(map)
            }
            _ => panic!("select sync or build with --features async for async"),
        }
    }
    async fn read(&self, key: usize) -> Option<usize> {
        match self {
            Self::Sync(map) => map.read_with(&key, |v| v.0),
            #[cfg(feature = "async")]
            Self::Async(map) => map.read_with(&key, |v| v.0).await,
        }
    }
    async fn write(&self, key: usize, value: usize) -> Option<usize> {
        let value = Value::new(value);
        match self {
            Self::Sync(map) => map.insert(key, value),
            #[cfg(feature = "async")]
            Self::Async(map) => map.insert(key, value).await,
        }
        .map(|v| v.0)
    }
    async fn view(&self) -> SnapshotView<usize, Value<COUNT>> {
        match self {
            Self::Sync(map) => map.snapshot_view(),
            #[cfg(feature = "async")]
            Self::Async(map) => map.snapshot_view().await,
        }
    }
    async fn shared(&self) -> Arc<Vec<(usize, Value<COUNT>)>> {
        match self {
            Self::Sync(map) => map.shared_snapshot(),
            #[cfg(feature = "async")]
            Self::Async(map) => map.shared_snapshot().await,
        }
    }
    async fn migrate(&self, c: &Config) -> starshard::RebalanceTelemetry {
        match self {
            Self::Sync(map) => map.start_rebalance_online(c.to).unwrap(),
            #[cfg(feature = "async")]
            Self::Async(map) => map.start_rebalance_online(c.to).await.unwrap(),
        }
        loop {
            let batch = match self {
                Self::Sync(map) if c.shared => map.advance_rebalance_shared(&c.options),
                #[cfg(feature = "async")]
                Self::Async(map) if c.shared => map.advance_rebalance_shared(&c.options).await,
                Self::Sync(map) => map.advance_rebalance_with_options(&c.options),
                #[cfg(feature = "async")]
                Self::Async(map) => map.advance_rebalance_with_options(&c.options).await,
            };
            assert!(batch.moved_entries <= c.options.batch_size);
            if batch.complete {
                break;
            }
            assert!(c.shared || batch.moved_entries != 0 || batch.completed_shards != 0);
            std::thread::yield_now();
        }
        match self {
            Self::Sync(map) => map.rebalance_telemetry(),
            #[cfg(feature = "async")]
            Self::Async(map) => map.rebalance_telemetry(),
        }
    }

    async fn retain_views(&self, c: &Config) -> Vec<SnapshotView<usize, Value<COUNT>>> {
        let mut rng = SmallRng::seed_from_u64(42);
        let mut views = Vec::new();
        for stamp in 0..c.views {
            views.push(self.view().await);
            assert_eq!(self.write(0, stamp + 1).await, Some(stamp));
            // Force a different generation for each view. Key zero encodes
            // the generation and all other values remain equal to their key.
            for _ in 0..127 {
                let k = c.key(&mut rng);
                let value = if k == 0 { stamp + 1 } else { k };
                assert_eq!(self.write(k, value).await, Some(value));
            }
        }
        views
    }
}

fn p99(samples: &mut [u128]) -> Option<u128> {
    samples.sort_unstable();
    let rank = (samples.len() * 99).div_ceil(100);
    rank.checked_sub(1).map(|i| samples[i])
}

fn run(c: &Config) -> (serde_json::Value, Vec<u128>, Vec<u128>) {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    };
    let rt = runtime();
    let map = rt.block_on(Map::<false>::new(c));
    let views = rt.block_on(map.retain_views(c));
    let mut model: Vec<_> = (0..c.entries).collect();
    model[0] = c.views;
    let mut rng = SmallRng::seed_from_u64(99);
    let mut reads = Vec::with_capacity(65536);
    let mut writes = Vec::with_capacity(65536);
    let start = Barrier::new(2);
    let (progress, elapsed) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let rt = runtime();
            start.wait();
            let now = Instant::now();
            let progress = rt.block_on(map.migrate(c));
            (progress, now.elapsed().as_nanos())
        });
        rt.block_on(async {
            start.wait();
            while !worker.is_finished() {
                let key = c.key(&mut rng);
                let now = Instant::now();
                let value = map.read(key).await;
                let ns = now.elapsed().as_nanos();
                assert_eq!(value, Some(model[key]));
                let key = c.key(&mut rng);
                let update = model[key].wrapping_add(1);
                let now = Instant::now();
                let previous = map.write(key, update).await;
                let write_ns = now.elapsed().as_nanos();
                assert_eq!(previous, Some(model[key]));
                model[key] = update;
                if reads.len() < 65536 {
                    reads.push(ns);
                    writes.push(write_ns);
                }
            }
        });
        worker.join().unwrap()
    });
    let timings = match &map {
        Map::Sync(m) => m.rebalance_timings(),
        #[cfg(feature = "async")]
        Map::Async(m) => m.rebalance_timings(),
    };
    assert_eq!(
        timings.shared_batches + timings.exclusive_batches,
        progress.batches
    );
    assert!(progress.complete);
    assert_eq!(progress.completed_shards, c.from);
    for (stamp, view) in views.iter().enumerate() {
        assert_eq!(view.len(), c.entries);
        assert_eq!(view.shard_count(), c.from);
        if stamp > 0 {
            assert!(view.version() > views[stamp - 1].version());
        }
        for (&k, v) in view.iter() {
            assert_eq!(v.0, if k == 0 { stamp } else { k });
        }
    }
    let release = Instant::now();
    drop(views);
    let release_ns = release.elapsed().as_nanos();
    let rebuild = Instant::now();
    let captured = rt.block_on(map.shared());
    let rebuild_ns = rebuild.elapsed().as_nanos();
    let hit = Instant::now();
    let cached = rt.block_on(map.shared());
    let hit_ns = hit.elapsed().as_nanos();
    assert!(Arc::ptr_eq(&captured, &cached));
    let mut observed = vec![None; c.entries];
    for (k, v) in captured.iter() {
        assert!(observed[*k].replace(v.0).is_none());
    }
    assert!(observed.into_iter().zip(model).all(|(a, b)| a == Some(b)));
    drop((captured, cached, map));
    // Separate pass, with no foreground writes during migration. Count live
    // payload objects, not allocator bytes, peak RSS or the materialized cache.
    let (view_clones, migration_clones, before_release, after_release) = rt.block_on(async {
        let map = Map::<true>::new(c).await;
        CLONES.store(0, Relaxed);
        let views = map.retain_views(c).await;
        let view_clones = CLONES.swap(0, Relaxed);
        assert!(map.migrate(c).await.complete);
        let migration_clones = CLONES.load(Relaxed);
        let before = LIVE.load(Relaxed);
        drop(views);
        let after = LIVE.load(Relaxed);
        assert_eq!(after, c.entries);
        (view_clones, migration_clones, before, after)
    });
    assert_eq!(LIVE.load(Relaxed), 0);
    let report = json!({
        "backend": c.backend, "entries": c.entries, "from": c.from, "to": c.to,
        "batch_size": c.options.batch_size, "budget_ns": c.options.max_pause_ns, "hot_percent": c.hot,
        "shared":c.shared,"routing_wait_ns":timings.wait_ns,"shared_ns":timings.shared_ns,"exclusive_ns":timings.exclusive_ns,
        "max_shared_ns":timings.max_shared_ns,"max_total_ns":timings.max_total_ns,
        "views": c.views, "migration_ns": elapsed, "batches": progress.batches,
        "moved": progress.moved_entries, "max_pause_ns": progress.max_pause_ns,
        "overruns": progress.budget_overruns, "foreground_pairs_sampled": reads.len(),
        "read_p99_ns": p99(&mut reads), "write_p99_ns": p99(&mut writes),
        "view_release_ns": release_ns, "shared_rebuild_ns": rebuild_ns, "shared_hit_ns": hit_ns,
        "retention_write_clones": view_clones, "migration_clones_no_foreground": migration_clones,
        "live_values_before_release": before_release, "live_values_after_release": after_release,
    });
    (report, reads, writes)
}

fn main() {
    let (c, repeats) = Config::parse();
    let mut runs = Vec::new();
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for _ in 0..repeats {
        let (report, r, w) = run(&c);
        if repeats == 1 {
            println!("{report}");
            return;
        }
        assert!(
            !r.is_empty(),
            "no foreground operation overlapped this migration"
        );
        runs.push(report);
        reads.extend(r);
        writes.extend(w);
    }
    let mut elapsed: Vec<_> = runs
        .iter()
        .map(|r| r["migration_ns"].as_u64().unwrap())
        .collect();
    elapsed.sort_unstable();
    let mid = elapsed.len() / 2;
    let median = elapsed[mid].midpoint(elapsed[(elapsed.len() - 1) / 2]);
    println!(
        "{}",
        json!({"backend":c.backend,"entries":c.entries,"from":c.from,"to":c.to,
        "shared":c.shared,"budget_ns":c.options.max_pause_ns,"batch_size":c.options.batch_size,
        "hot_percent":c.hot,"views":c.views,"repetitions":repeats,"runs":runs,
        "foreground_pairs_sampled":reads.len(),"read_p99_ns":p99(&mut reads),
        "write_p99_ns":p99(&mut writes),"migration_ns":median})
    );
}
