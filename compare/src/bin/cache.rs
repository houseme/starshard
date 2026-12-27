//! Cold-start serial cache comparison. Identical keys, unit or mixed weights, no expiry during replay.
//! Foreground calls include any automatic policy maintenance. Moka's best-effort
//! budget can overshoot between explicit drains; no cross-policy speed ranking.

use quick_cache::{OptionsBuilder, Weighter, sync::DefaultLifecycle};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use rustc_hash::FxBuildHasher;
use serde_json::json;
use starshard::{EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode};
use std::{
    collections::HashSet,
    hash::BuildHasher,
    time::{Duration, Instant},
};

fn trace(workload: &str, n: usize, cap: usize, seed: u64) -> Vec<u64> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut mass = 0.0;
    let cdf: Vec<_> = (1..=cap * 8)
        .map(|rank| {
            mass += (rank as f64).powf(-1.1);
            mass
        })
        .collect();
    (0..n)
        .map(|i| {
            let key = match workload {
                "zipf" => {
                    let p = rng.random::<f64>() * mass;
                    cdf.partition_point(|&x| x <= p).min(cdf.len() - 1)
                }
                "scan" if i % (4 * cap) < 2 * cap => rng.random_range(0..cap / 2),
                "scan" => 8 * cap + i,
                "shift" if rng.random_ratio(9, 10) => {
                    rng.random_range(0..cap / 2) + usize::from(i >= n / 2) * cap
                }
                "uniform" | "shift" => rng.random_range(0..8 * cap),
                _ => unreachable!(),
            };
            key as u64
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Weights(bool);
impl Weights {
    fn units(self, key: u64) -> u64 {
        if self.0 && key % 8 == 7 { 8 } else { 1 }
    }

    fn options<V>(self, cap: usize) -> EvictionOptions<u64, V> {
        let options = EvictionOptions::new(EvictionConfig {
            max_entries: (!self.0).then_some(cap),
            background_enabled: false,
            ..Default::default()
        });
        if self.0 {
            options.with_memory_budget(cap, move |k: &u64, _| self.units(*k) as usize)
        } else {
            options
        }
    }
}
impl Weighter<u64, u64> for Weights {
    fn weight(&self, key: &u64, _: &u64) -> u64 {
        self.units(*key)
    }
}

#[derive(Default)]
struct Stats {
    hits: usize,
    hit_weight: u64,
    resident_weight: u64,
    rejected: u64,
    evicted: Option<u64>,
    elapsed: Duration,
    inserts: Duration,
    drains: Duration,
    drain_calls: usize,
}

// Calls and miss inserts are measured together. For Moka, interval zero
// requests just one drain at the end. Hit checks and miss timers are included.
// Construction and final resident-set verification are untimed.
fn replay(
    trace: &[u64],
    weights: Weights,
    get: impl Fn(&u64) -> Option<u64>,
    put: impl Fn(u64, u64),
    interval: usize,
    drain: Option<impl Fn()>,
) -> Stats {
    let mut stats = Stats::default();
    let start = Instant::now();
    for chunk in trace.chunks(if interval == 0 { trace.len() } else { interval }) {
        for &k in chunk {
            if let Some(v) = get(&k) {
                assert_eq!(v, !k);
                stats.hits += 1;
                stats.hit_weight += weights.units(k);
            } else {
                let insert = Instant::now();
                put(k, !k);
                stats.inserts += insert.elapsed();
            }
        }
        if let Some(drain) = &drain {
            let at = Instant::now();
            drain();
            stats.drains += at.elapsed();
            stats.drain_calls += 1;
        }
    }
    stats.elapsed = start.elapsed();
    stats
}

fn run(
    backend: &str,
    keys: &[u64],
    cap: usize,
    interval: usize,
    weights: Weights,
) -> (Stats, usize) {
    let inline = None::<fn()>;
    let (mut stats, residents): (_, Vec<_>) = match backend {
        "starshard" | "reuse" => {
            let options = weights.options(cap);
            let window = if backend == "reuse" {
                2 * cap as u64
            } else {
                0
            };
            let map = ShardedHashMap::try_with_manual_eviction(
                1,
                FxBuildHasher,
                SnapshotMode::Clone,
                options.with_lru_reuse_window(window),
            )
            .unwrap();
            let mut s = replay(
                keys,
                weights,
                |k| map.get(k),
                |k, v| {
                    map.insert(k, v);
                },
                interval,
                inline,
            );
            let metrics = map.metrics_snapshot();
            assert_eq!(metrics.hits as usize, s.hits);
            assert_eq!(metrics.total_inserts as usize, keys.len() - s.hits);
            assert_eq!(metrics.evictions as usize + map.len(), keys.len() - s.hits);
            s.evicted = Some(metrics.evictions);
            (s, map.iter().collect())
        }
        "admission" | "loading" => {
            use starshard::loading::{CacheConfig, LoadingMap};
            let map = LoadingMap::<u64, u64, ()>::try_with_cache(
                1,
                1,
                CacheConfig {
                    capacity: weights.options(cap),
                    ttl: Duration::from_secs(3600),
                    time_to_idle: None,
                    admission_width: (backend == "admission").then_some(cap * 4),
                },
            )
            .unwrap();
            let mut s = Stats::default();
            let start = Instant::now();
            for &k in keys {
                let mut miss = None;
                let value = map
                    .try_get_with(k, || {
                        miss = Some(Instant::now());
                        Ok(!k)
                    })
                    .unwrap();
                assert_eq!(*value, !k);
                match miss {
                    Some(from) => s.inserts += from.elapsed(),
                    None => {
                        s.hits += 1;
                        s.hit_weight += weights.units(k);
                    }
                }
            }
            s.elapsed = start.elapsed();
            let stats = map.cache_stats().unwrap();
            assert_eq!(
                stats.entries + stats.evicted as usize + stats.rejected as usize,
                keys.len() - s.hits
            );
            assert!(stats.entries <= cap);
            s.rejected = stats.rejected;
            s.evicted = Some(stats.evicted);
            let residents = keys
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .into_iter()
                .filter_map(|k| map.get(&k).map(|v| (k, *v)))
                .collect();
            (s, residents)
        }
        "quick_cache" => {
            let options = OptionsBuilder::new()
                .weight_capacity(cap as u64)
                .shards(1)
                .build()
                .unwrap();
            let map = quick_cache::sync::Cache::with_options(
                options,
                weights,
                FxBuildHasher,
                DefaultLifecycle::default(),
            );
            assert_eq!(map.capacity(), cap as u64);
            let s = replay(
                keys,
                weights,
                |k| map.get(k),
                |k, v| map.insert(k, v),
                interval,
                inline,
            );
            (s, map.iter().collect())
        }
        "moka" => {
            let builder = moka::sync::Cache::builder().max_capacity(cap as u64);
            let builder = if weights.0 {
                builder.weigher(move |key: &u64, _: &u64| weights.units(*key) as u32)
            } else {
                builder
            };
            let map = builder.build_with_hasher(FxBuildHasher);
            let s = replay(
                keys,
                weights,
                |k| map.get(k),
                |k, v| map.insert(k, v),
                interval,
                Some(|| map.run_pending_tasks()),
            );
            (s, map.iter().map(|(k, v)| (*k, v)).collect())
        }
        _ => panic!("expected all, starshard, reuse, loading, admission, moka or quick_cache"),
    };
    let mut unique: HashSet<_> = keys.iter().copied().collect();
    assert!(stats.hits <= keys.len() - unique.len());
    for &(k, v) in &residents {
        assert_eq!(v, !k);
        stats.resident_weight += weights.units(k);
        assert!(unique.remove(&k), "unknown or duplicate key");
    }
    if backend != "moka" {
        assert!(stats.resident_weight <= cap as u64);
    }
    (stats, residents.len())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let backend = args.next().unwrap_or_else(|| "all".into());
    let mut number = |default: usize| args.next().map_or(default, |s| s.parse().unwrap());
    let (n, cap, seed, interval) = (number(50000), number(1024), number(42) as u64, number(256));
    let weights = match args.next().as_deref() {
        None | Some("unit") => Weights(false),
        Some("weighted") => Weights(true),
        _ => panic!("expected unit or weighted"),
    };
    assert!(
        args.next().is_none()
            && (!weights.0 || cap >= 8)
            && n.checked_mul(8).is_some()
            && n > 0
            && cap >= 2
            && cap.checked_mul(8).and_then(|s| s.checked_add(n)).is_some()
    );
    let backends: &[&str] = if backend == "all" {
        &[
            "starshard",
            "reuse",
            "moka",
            "quick_cache",
            "loading",
            "admission",
        ]
    } else {
        &[backend.as_str()]
    };
    for workload in ["uniform", "zipf", "scan", "shift"] {
        let keys = trace(workload, n, cap, seed);
        let fingerprint = FxBuildHasher.hash_one(&keys);
        let requested_weight = keys.iter().map(|k| weights.units(*k)).sum::<u64>();
        for &name in backends {
            let (s, resident) = run(name, &keys, cap, interval, weights);
            let misses = n - s.hits;
            // Only expose rates for backends that reported exact policy events.
            let admitted = s.evicted.map(|_| misses as u64 - s.rejected);
            println!(
                "{}",
                json!({
                    "backend":name,"workload":workload,"seed":seed,"trace_hash":fingerprint,
                    "capacity":cap,"reuse_window":(name=="reuse").then_some(2 * cap),"resident":resident,"overshoot_after_drain":s.resident_weight.saturating_sub(cap as u64),
                    "weighted":weights.0,"resident_weight":s.resident_weight,"requested_weight":requested_weight,"hit_weight":s.hit_weight,"weight_hit_ratio":s.hit_weight as f64/requested_weight as f64,
                    "rejected":s.rejected,"requests":n,"hits":s.hits,"misses":misses,
                    "admitted":admitted,"evicted":s.evicted,
                    "admission_per_miss":admitted.map(|v|v as f64/misses as f64),
                    "evictions_per_request":s.evicted.map(|v|v as f64/n as f64),"hit_ratio":s.hits as f64/n as f64,
                    "elapsed_ns":s.elapsed.as_nanos(),"miss_insert_ns":s.inserts.as_nanos(),
                    "maintenance_interval":(name=="moka").then_some(interval),
                    "drain_calls":s.drain_calls,"drain_ns":s.drains.as_nanos()
                })
            );
        }
    }
}

#[test]
fn every_backend_returns_one_miss_per_key_when_all_fit() {
    for backend in [
        "starshard",
        "reuse",
        "moka",
        "quick_cache",
        "loading",
        "admission",
    ] {
        let (stats, resident) = run(backend, &[0, 1, 2, 1, 0, 0, 2, 0], 64, 3, Weights(false));
        assert_eq!(stats.hits, 5);
        assert_eq!(resident, 3);
        assert_eq!(stats.drain_calls, if backend == "moka" { 3 } else { 0 });
    }
}
