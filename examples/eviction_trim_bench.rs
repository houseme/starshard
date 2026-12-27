//! Burst insert + synchronous capacity maintenance on a single hot shard.
//! Run with `--features "async lifecycle" --example eviction_trim_bench -- sync 8192 64 10 count`.
//! Args: sync|async, entries after the burst before trimming, victims, samples,
//! count|weight|shard, optional uniform weight (default 1, weight mode only).
//! Each sample uses a fresh map. Prefill and survivor checks are outside timing.
//! A separate pass counts allocation calls and requested bytes, including
//! reallocations. Collect process peak RSS externally, one configuration per run.

#[cfg(feature = "lifecycle")]
#[path = "diagnostics/allocations.rs"]
mod allocations;

#[cfg(not(feature = "lifecycle"))]
fn main() {
    eprintln!("Enable --features lifecycle for capacity eviction diagnostics");
}

#[cfg(feature = "lifecycle")]
fn main() {
    use serde_json::json;
    use starshard::{
        CapacityPolicy, EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode,
    };
    use std::time::Instant;

    let mut args = std::env::args().skip(1);
    let backend = args.next().expect("expected sync|async");
    let entries: usize = args.next().expect("expected entries").parse().unwrap();
    let victims: usize = args.next().expect("expected victims").parse().unwrap();
    let samples: usize = args.next().expect("expected samples").parse().unwrap();
    let limit = args.next().expect("expected count|weight|shard");
    let unit = if limit == "weight" {
        args.next()
            .map_or(1, |s| s.parse::<usize>().expect("weight unit"))
    } else {
        1
    };
    assert!(unit > 0 && entries.checked_mul(unit).is_some());
    assert!(args.next().is_none() && samples != 0 && (1..entries).contains(&victims));
    assert!(matches!(limit.as_str(), "count" | "weight" | "shard"));
    let keep = entries - victims;
    let options = || {
        let config = EvictionConfig {
            max_entries: (limit == "count").then_some(keep),
            max_items_per_shard: (limit == "shard").then_some(keep),
            background_enabled: false,
            ..Default::default()
        };
        let options = EvictionOptions::new(config).with_policy(CapacityPolicy::Fifo);
        if limit == "weight" {
            options.with_memory_budget(keep * unit, move |_: &usize, _: &usize| unit)
        } else {
            options
        }
    };
    #[cfg(feature = "async")]
    let runtime = (backend == "async").then(|| {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    });
    let mut timings = Vec::with_capacity(samples);
    let mut counted = [0; 3];
    // Make setup, measured lifetime and postconditions identical for both APIs.
    let mut measure = |count: bool, insert: &mut dyn FnMut() -> usize| {
        if count {
            allocations::begin();
            let inserted = insert();
            counted = allocations::finish();
            assert_eq!(inserted, victims);
        } else {
            let start = Instant::now();
            let inserted = insert();
            timings.push(start.elapsed().as_nanos());
            assert_eq!(inserted, victims);
        }
    };
    for sample in 0..=samples {
        let initial = (0..keep).map(|key| (key, key));
        let burst = || (keep..entries).map(|key| (key, key));
        let (view, metrics, stats) = match backend.as_str() {
            "sync" => {
                let map = ShardedHashMap::try_with_manual_eviction(
                    1,
                    rustc_hash::FxBuildHasher,
                    SnapshotMode::Cow,
                    options(),
                )
                .unwrap();
                assert_eq!(map.batch_insert(initial), keep);
                measure(sample == 0, &mut || map.batch_insert(burst()));
                (
                    map.snapshot_view(),
                    map.metrics_snapshot(),
                    map.eviction_runtime_stats(),
                )
            }
            #[cfg(feature = "async")]
            "async" => {
                let rt = runtime.as_ref().unwrap();
                let map = starshard::AsyncShardedHashMap::try_with_manual_eviction(
                    1,
                    rustc_hash::FxBuildHasher,
                    SnapshotMode::Cow,
                    options(),
                )
                .unwrap();
                assert_eq!(rt.block_on(map.batch_insert(initial)), keep);
                measure(sample == 0, &mut || rt.block_on(map.batch_insert(burst())));
                (
                    rt.block_on(map.snapshot_view()),
                    map.metrics_snapshot(),
                    map.eviction_runtime_stats(),
                )
            }
            _ => panic!("expected sync or async (requires the async feature)"),
        };
        assert_eq!(view.len(), keep);
        assert_eq!(metrics.evictions as usize, victims);
        assert_eq!(stats.tracked_entries, keep);
        assert!(!stats.pending && !stats.dirty);
        if limit == "weight" {
            assert_eq!(stats.estimated_weight, keep * unit);
        }
        assert!(
            view.iter()
                .all(|(&k, &v)| k == v && (victims..entries).contains(&k))
        );
    }
    timings.sort_unstable();
    let percentile = |percent: usize| timings[(samples * percent).div_ceil(100) - 1];
    let elapsed: u128 = timings.iter().sum();
    println!(
        "{}",
        json!({
            "workload":"fifo_burst_with_trim", "backend":backend, "limit":limit,
            "entries":entries, "victims":victims, "shards":1, "samples":samples, "weight_unit":unit,
            "p50_ns":percentile(50), "p95_ns":percentile(95), "p99_ns":percentile(99),
            "bursts_per_second":samples as f64 * 1e9 / elapsed as f64,
            "allocation_calls":counted[0], "allocated_requested_bytes":counted[1],
            "deallocation_calls":counted[2], "counter_operations":1,
        })
    );
}
