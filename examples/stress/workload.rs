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
    pub read_width: usize,
    pub resize_every: usize,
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
        let read_width = args
            .next()
            .map_or(1, |s| s.parse().expect("invalid read width"));
        let resize_every = args
            .next()
            .map_or(0, |s| s.parse().expect("invalid resize interval"));
        assert!(
            read_width == 1 || read_width >= 3,
            "batch reads require room for two control keys"
        );
        assert!(
            args.next().is_none(),
            "expected workers ops keys shards hot_percent seed [read_width [resize_every]]"
        );
        assert!(workers > 0 && operations > 0 && keys > 0);
        assert!((1..=starshard::MAX_SHARDS).contains(&shards) && hot_percent <= 100);
        workers
            .checked_mul(operations)
            .and_then(|calls| calls.checked_mul(read_width))
            .and_then(|probes| probes.checked_add(keys))
            .expect("operation count overflow");
        Self {
            workers,
            operations,
            keys,
            shards,
            hot_percent,
            seed,
            read_width,
            resize_every,
        }
    }

    pub fn initial_len(self) -> usize {
        self.keys + usize::from(self.read_width > 1)
    }

    pub fn resize_target(self, current: usize) -> usize {
        if current != self.shards {
            self.shards
        } else if current == starshard::MAX_SHARDS {
            current - 1
        } else {
            current + 1
        }
    }

    pub fn schedule(self, worker: usize) -> impl FnMut(&mut [usize]) -> Op {
        let mut rng = SmallRng::seed_from_u64(self.seed.wrapping_add(worker as u64));
        let sample_key = move |rng: &mut SmallRng| {
            if rng.random_range(0..100) < self.hot_percent {
                0
            } else {
                rng.random_range(0..self.keys)
            }
        };
        move |keys| {
            // Choose keys independently of operations so the same key can
            // experience reads, overwrites, successful deletes and misses.
            keys[0] = sample_key(&mut rng);
            let op = match rng.random_range(0..10) {
                0 => Op::Insert,
                1 => Op::Remove,
                _ => Op::Read,
            };
            if matches!(op, Op::Read) && self.read_width > 1 {
                let (probes, controls) = keys.split_at_mut(self.read_width - 2);
                for key in &mut probes[1..] {
                    *key = sample_key(&mut rng);
                }
                // Mutations never touch these keys, even during migration.
                controls.copy_from_slice(&[self.keys, self.keys + 1]);
            }
            op
        }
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
    pub fn record_batch(
        &mut self,
        keys: &[usize],
        values: &[Option<usize>],
        sample: Option<Instant>,
    ) {
        if let Some(start) = sample {
            self.samples.push(start.elapsed().as_nanos());
        }
        assert_eq!(values.len(), keys.len());
        let control = keys.len() - 2;
        assert_eq!(&values[control..], &[Some(keys[control]), None]);
        for (&key, &value) in keys.iter().zip(values) {
            if let Some(value) = value {
                assert_eq!(value, key, "wrong batch position for key {key}");
                self.hits += 1;
            }
        }
        self.reads += keys.len();
    }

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
    generations: u64,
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
    assert_eq!(config.initial_len() + totals.created, len + totals.removed);
    assert_eq!(view.len(), len);
    let mut seen = vec![false; config.initial_len()];
    for (&key, &value) in view.iter() {
        assert_eq!(key, value);
        assert!(!seen[key], "duplicate key {key} in final snapshot");
        seen[key] = true;
    }

    if config.read_width > 1 {
        assert!(seen[config.keys], "permanent control key was lost");
    }
    let ops = config.workers * config.operations;
    let reads = totals.reads / config.read_width;
    let key_ops = ops - reads + totals.reads;
    let elapsed = end.duration_since(start);
    totals.samples.sort_unstable();
    let latency =
        |percent: usize| totals.samples[(totals.samples.len() * percent).div_ceil(100) - 1];
    println!(
        "{}",
        json!({
            "backend": backend, "workers": config.workers, "operations": ops,
            "keys": config.keys, "shards": config.shards, "hot_percent": config.hot_percent, "seed": config.seed,
            "read_width": config.read_width, "resize_every": config.resize_every, "generations": generations,
            "key_operations": key_ops, "read_probes": totals.reads, "reads": reads, "hits": totals.hits, "inserts": totals.inserts, "created": totals.created,
            "removes": ops - reads - totals.inserts, "removed": totals.removed, "final_len": len,
            "elapsed_ns": elapsed.as_nanos(), "ops_per_second": ops as f64 / elapsed.as_secs_f64(),
            "latency_samples": totals.samples.len(), "p50_ns": latency(50), "p95_ns": latency(95), "p99_ns": latency(99)
        })
    );
}
