//! Shared deterministic 80/10/10 workload for threads and Tokio tasks.

use rand::{RngExt, SeedableRng, rngs::SmallRng};
use serde_json::json;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Config {
    pub workers: usize,
    pub operations: usize,
    pub keys: usize,
    pub shards: usize,
    hot_percent: usize,
    seed: u64,
}

impl Config {
    pub fn parse(defaults: [usize; 5]) -> Self {
        let mut args = std::env::args().skip(1);
        let [workers, operations, keys, shards, hot_percent] = defaults.map(|default| {
            args.next().map_or(default, |arg| {
                arg.parse().expect("expected an unsigned integer")
            })
        });
        let seed = args
            .next()
            .map_or(42, |arg| arg.parse().expect("invalid seed"));
        assert!(
            args.next().is_none(),
            "expected workers ops keys shards hot_percent seed"
        );
        assert!(workers > 0 && operations > 0 && keys > 0);
        assert!((1..=starshard::MAX_SHARDS).contains(&shards) && hot_percent <= 100);
        workers
            .checked_mul(operations)
            .expect("operation count overflow");
        Self {
            workers,
            operations,
            keys,
            shards,
            hot_percent,
            seed,
        }
    }

    pub fn schedule(self, worker: usize) -> impl Iterator<Item = (usize, Op)> {
        let mut rng = SmallRng::seed_from_u64(self.seed.wrapping_add(worker as u64));
        (0..self.operations).map(move |_| {
            // Choose keys independently of operations so the same key can
            // experience reads, overwrites, successful deletes and misses.
            let key = if rng.random_range(0..100) < self.hot_percent {
                0
            } else {
                rng.random_range(0..self.keys)
            };
            let op = match rng.random_range(0..10) {
                0 => Op::Insert,
                1 => Op::Remove,
                _ => Op::Read,
            };
            (key, op)
        })
    }
}

#[derive(Clone, Copy)]
pub enum Op {
    Read,
    Insert,
    Remove,
}

#[derive(Default)]
pub struct Stats {
    reads: usize,
    hits: usize,
    inserts: usize,
    created: usize,
    removed: usize,
    samples: Vec<u128>,
}

impl Stats {
    pub fn record(&mut self, key: usize, op: Op, old: Option<usize>, sample: Option<Instant>) {
        if let Some(start) = sample {
            self.samples.push(start.elapsed().as_nanos());
        }
        if let Some(value) = old {
            assert_eq!(key, value, "unexpected value for key {key}");
        }
        match op {
            Op::Read => {
                self.reads += 1;
                self.hits += usize::from(old.is_some());
            }
            Op::Insert => {
                self.inserts += 1;
                self.created += usize::from(old.is_none());
            }
            Op::Remove => self.removed += usize::from(old.is_some()),
        }
    }
}

pub fn report(
    backend: &str,
    config: Config,
    workers: Vec<(Instant, Instant, Stats)>,
    len: usize,
    view: starshard::SnapshotView<usize, usize>,
) {
    let start = workers.iter().map(|w| w.0).min().unwrap();
    let end = workers.iter().map(|w| w.1).max().unwrap();
    let mut totals = Stats::default();
    for (_, _, stats) in workers {
        totals.reads += stats.reads;
        totals.hits += stats.hits;
        totals.inserts += stats.inserts;
        totals.created += stats.created;
        totals.removed += stats.removed;
        totals.samples.extend(stats.samples);
    }

    // Each successful structural operation changes cardinality exactly once.
    assert_eq!(config.keys + totals.created, len + totals.removed);
    assert_eq!(view.len(), len);
    let mut seen = vec![false; config.keys];
    for (&key, &value) in view.iter() {
        assert_eq!(key, value);
        assert!(!seen[key], "duplicate key {key} in final snapshot");
        seen[key] = true;
    }

    let ops = config.workers * config.operations;
    let elapsed = end.duration_since(start);
    totals.samples.sort_unstable();
    let latency =
        |percent: usize| totals.samples[(totals.samples.len() * percent).div_ceil(100) - 1];
    println!(
        "{}",
        json!({
            "backend": backend, "workers": config.workers, "operations": ops,
            "keys": config.keys, "shards": config.shards, "hot_percent": config.hot_percent, "seed": config.seed,
            "reads": totals.reads, "hits": totals.hits, "inserts": totals.inserts, "created": totals.created,
            "removes": ops - totals.reads - totals.inserts, "removed": totals.removed, "final_len": len,
            "elapsed_ns": elapsed.as_nanos(), "ops_per_second": ops as f64 / elapsed.as_secs_f64(),
            "latency_samples": totals.samples.len(), "p50_ns": latency(50), "p95_ns": latency(95), "p99_ns": latency(99)
        })
    );
}
