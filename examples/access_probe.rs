//! Per-process cache and batch diagnostics. Run the same source on both versions.
//! Example: cargo run --release --locked --all-features --example access_probe -- int 256 6400
//! Arguments are the workload, resident count (batch width for int/long), and
//! calls per timed pass. Rate, nearest-rank P99 and allocations use separate
//! loops on the warmed map. The allocation pass reports requests, not RSS.

use rustc_hash::FxBuildHasher;
use serde_json::json;
use starshard::{
    CapacityPolicy, EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode,
    loading::{CacheConfig, LoadingMap},
    ttl::TtlMap,
};
use std::{
    hash::Hash,
    hint::black_box,
    time::{Duration, Instant},
};

#[path = "diagnostics/allocations.rs"]
mod allocations;

fn measure(mode: &str, count: usize, size: usize, mut call: impl FnMut(usize)) {
    for i in 0..size.min(4096) {
        call(i);
    }
    let start = Instant::now();
    for i in 0..count {
        call(i);
    }
    let elapsed = start.elapsed();
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let start = Instant::now();
        call(i);
        samples.push(start.elapsed().as_nanos() as u64);
    }
    samples.sort_unstable();
    let probes = count.min(1024);
    allocations::begin();
    for i in 0..probes {
        call(i);
    }
    let [requests, bytes, _] = allocations::finish();
    println!(
        "{}",
        json!({"mode":mode,"ops":count,"size":size,
        "rate":count as f64/elapsed.as_secs_f64(),"p99_ns":samples[(99*count).div_ceil(100)-1],
        "probes":probes,"requests":requests,"bytes":bytes})
    );
}

fn batch<K: Clone + Eq + Hash + Send + Sync>(mode: &str, keys: Vec<K>, count: usize) {
    let map = ShardedHashMap::new(64);
    let size = keys.len();
    map.batch_insert(keys.iter().cloned().zip(0..size));
    let mut updates = 0;
    if mode.ends_with("edit") {
        measure(mode, count, size, |_| {
            let out = map.batch_update_with(black_box(&keys), |v| {
                *v += 1;
                *v
            });
            updates += 1;
            assert_eq!(black_box(out)[size - 1], Some(size - 1 + updates));
        });
    } else {
        measure(mode, count, size, |_| {
            let out = map.batch_get(black_box(&keys));
            assert_eq!(black_box(out)[size - 1], Some(size - 1));
        });
    }
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(map.get(k), Some(i + updates));
    }
}

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    assert_eq!(args.len(), 4, "expected workload, size and calls per pass");
    let mode = args[1].as_str();
    let size = args[2].parse::<usize>().unwrap();
    let count = args[3].parse::<usize>().unwrap();
    assert!(size > 0 && count > 0 && size <= usize::MAX / 8192 && count <= usize::MAX / 100);
    let config = EvictionConfig {
        max_entries: Some(size),
        background_enabled: false,
        ..Default::default()
    };
    let ttl = Duration::from_secs(3600);
    match mode {
        "lru" | "fifo" | "reuse" | "weighted" | "under" => {
            let policy = if mode == "fifo" {
                CapacityPolicy::Fifo
            } else {
                CapacityPolicy::Lru
            };
            let opts = EvictionOptions::new(config)
                .with_policy(policy)
                .with_lru_reuse_window(if mode == "reuse" { 2 * size as u64 } else { 0 });
            let opts = match mode {
                "weighted" => EvictionOptions::new(EvictionConfig {
                    background_enabled: false,
                    ..Default::default()
                })
                .with_memory_budget(size * 4096, |_, _| 4096),
                "under" => opts.with_memory_budget(size * 8192, |_, _| 4096),
                _ => opts,
            };
            let map = ShardedHashMap::try_with_manual_eviction(
                64,
                FxBuildHasher,
                SnapshotMode::Clone,
                opts,
            )
            .unwrap();
            map.batch_insert((0..size).map(|i| (i, i)));
            if mode == "under" {
                measure(mode, count, size, |i| {
                    let k = i % size;
                    assert_eq!(map.insert(k, k), Some(k));
                });
                assert_eq!(map.eviction_runtime_stats().estimated_weight, size * 4096);
                return;
            }
            let mut next = size;
            measure(mode, count, size, |_| {
                assert!(map.insert(next, next).is_none());
                next += 1;
            });
            assert_eq!(map.len(), size);
            for k in next - size..next {
                assert_eq!(map.get(&k), Some(k));
            }
        }
        "ttl" | "ttl-fifo" | "ttl-hot" => {
            let opts = EvictionOptions::new(config).with_policy(if mode != "ttl-fifo" {
                CapacityPolicy::Lru
            } else {
                CapacityPolicy::Fifo
            });
            let map = TtlMap::try_with_eviction(64, opts).unwrap();
            for i in 0..size {
                map.insert(i, i, ttl).unwrap();
            }
            measure(mode, count, size, |i| {
                let k = if mode == "ttl-hot" && i % 10 != 0 {
                    0
                } else {
                    i.wrapping_mul(131) % size
                };
                assert_eq!(map.get(black_box(&k)), Some(k));
            });
        }
        "load-scan" | "load-long" => {
            // Two laps of the capacity guarantee a miss even at pass
            // boundaries. Keep string construction outside all three loops.
            let width = if mode == "load-long" { 4096 } else { 256 };
            let keys: Vec<std::sync::Arc<str>> = (0..2 * size)
                .map(|i| format!("{i:0width$x}").into())
                .collect();
            let map = LoadingMap::<_, usize, ()>::try_with_cache(
                64,
                1,
                CacheConfig {
                    capacity: EvictionOptions::new(config),
                    ttl,
                    time_to_idle: None,
                    admission_width: None,
                },
            )
            .unwrap();
            let mut position = 0;
            let mut loads = 0;
            measure(mode, count, size, |_| {
                let i = position % keys.len();
                position += 1;
                let value = map
                    .try_get_with(keys[i].clone(), || {
                        loads += 1;
                        Ok(i)
                    })
                    .unwrap();
                assert_eq!(*value, i);
            });
            assert_eq!(loads, position);
            assert_eq!(map.cache_stats().unwrap().entries, size);
        }
        "admission" | "tti" => {
            let map = LoadingMap::<usize, usize, ()>::try_with_cache(
                64,
                16,
                CacheConfig {
                    capacity: EvictionOptions::new(config),
                    ttl,
                    time_to_idle: (mode == "tti").then_some(ttl / 2),
                    admission_width: Some(size * 4),
                },
            )
            .unwrap();
            for i in 0..size {
                map.insert(i, i);
            }
            measure(mode, count, size, |i| {
                let k = i.wrapping_mul(131) % size;
                assert_eq!(*map.get(black_box(&k)).unwrap(), k);
            });
        }
        "long" | "long-edit" => batch(
            mode,
            (0..size).map(|k| format!("{k:0256x}")).collect(),
            count,
        ),
        "int" | "int-edit" => batch(mode, (0..size).collect(), count),
        _ => panic!(
            "expected int, long, int-edit, long-edit, lru, fifo, reuse, under, weighted, ttl, ttl-hot, ttl-fifo, load-scan, load-long, admission or tti"
        ),
    }
}
