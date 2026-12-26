//! Measure the overhead of lock timing on a prefilled 90/10 lookup/replace loop.
//! Run `profile_bench sync off 1000000` and `profile_bench async on 1000000`.
//! Compare identical flags except `advanced`, then compare off/on in one build.
//! Timings are local diagnostics. The profiled operations should observe one
//! shard, directory and routing acquisition per call.
//! Append `alloc` for a separate allocation pass without throughput reporting.

#[path = "diagnostics/allocations.rs"]
mod allocations;

use serde_json::json;
use std::hint::black_box;
use std::time::Instant;

const KEYS: usize = 4096;

// This example has its own counting allocator and a single test. Keep the
// measurement apart from multi-threaded integration tests and initialization.
#[cfg(all(test, feature = "async", feature = "advanced"))]
#[tokio::test]
async fn warmed_profiled_lookups_do_not_allocate_per_read() {
    let map = starshard::AsyncShardedHashMap::new(1);
    map.insert(1, 7).await;
    map.enable_profiling(true);
    for _ in 0..1024 {
        assert_eq!(map.get(&1).await, Some(7));
    }
    allocations::begin();
    for _ in 0..4096 {
        assert_eq!(map.get(&1).await, Some(7));
    }
    let [calls, bytes, _] = allocations::finish();
    assert!(calls < 8, "{calls} allocation requests for {bytes} bytes");
    samples(map.lock_profile_details().await, true, 5120);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let backend = args.next().unwrap_or_else(|| "sync".to_owned());
    let enabled = match args.next().as_deref() {
        Some("on") => true,
        Some("off") | None => false,
        _ => panic!("expected on or off"),
    };
    assert!(
        !enabled || cfg!(feature = "advanced"),
        "enable the advanced feature for on"
    );
    let operations: usize = args
        .next()
        .map_or(1_000_000, |s| s.parse().expect("operation count"));
    let count = match args.next().as_deref() {
        Some("alloc") => true,
        None => false,
        _ => panic!("expected alloc or no fourth argument"),
    };
    assert!(operations > 0 && args.next().is_none());
    let (elapsed_ns, samples, allocation_counts) = match backend.as_str() {
        "sync" => {
            let map = starshard::ShardedHashMap::new(64);
            map.batch_insert((0..KEYS).map(|i| (i, i)));
            #[cfg(feature = "advanced")]
            map.enable_profiling(enabled);
            if count {
                allocations::begin();
            }
            let start = Instant::now();
            for i in 0..operations {
                let k = black_box(i % KEYS);
                let value = if i % 10 == 0 {
                    map.insert(k, k)
                } else {
                    map.get(&k)
                };
                assert_eq!(value, Some(k));
            }
            let elapsed = start.elapsed().as_nanos();
            let allocation_counts = count.then(allocations::finish);
            #[cfg(feature = "advanced")]
            let counts = samples(map.lock_profile_details(), enabled, operations);
            #[cfg(not(feature = "advanced"))]
            let counts = serde_json::Value::Null;
            (elapsed, counts, allocation_counts)
        }
        #[cfg(feature = "async")]
        "async" => tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let map = starshard::AsyncShardedHashMap::new(64);
                map.batch_insert((0..KEYS).map(|i| (i, i))).await;
                #[cfg(feature = "advanced")]
                map.enable_profiling(enabled);
                if count {
                    allocations::begin();
                }
                let start = Instant::now();
                for i in 0..operations {
                    let k = black_box(i % KEYS);
                    let value = if i % 10 == 0 {
                        map.insert(k, k).await
                    } else {
                        map.get(&k).await
                    };
                    assert_eq!(value, Some(k));
                }
                let elapsed = start.elapsed().as_nanos();
                let allocation_counts = count.then(allocations::finish);
                #[cfg(feature = "advanced")]
                let counts = samples(map.lock_profile_details().await, enabled, operations);
                #[cfg(not(feature = "advanced"))]
                let counts = serde_json::Value::Null;
                (elapsed, counts, allocation_counts)
            }),
        _ => panic!("expected sync or async (async requires --features async)"),
    };
    println!(
        "{}",
        json!({
            "backend": backend, "advanced": cfg!(feature = "advanced"), "enabled": enabled,
            "operations": operations, "elapsed_ns": (!count).then_some(elapsed_ns), "samples": samples,
            "ops_per_second": (!count).then_some(operations as f64 * 1e9 / elapsed_ns as f64),
            "allocation_calls": allocation_counts.map(|a| a[0]),
            "requested_bytes": allocation_counts.map(|a| a[1])
        })
    );
}

#[cfg(feature = "advanced")]
fn samples(
    rows: Vec<starshard::LockProfileDetail>,
    enabled: bool,
    operations: usize,
) -> serde_json::Value {
    use starshard::LockTarget;
    let expected = if enabled { operations as u64 } else { 0 };
    let mut counts = [0u64; 3];
    let mut wait = [0u64; 3];
    let mut hold = [0u64; 3];
    let mut contended = [0u64; 3];
    let mut budget = [0u64; 3];
    for row in rows {
        let index = match row.target {
            LockTarget::Routing => 0,
            LockTarget::Directory => 1,
            LockTarget::Shard(_) => 2,
            _ => panic!("unexpected migration sample"),
        };
        counts[index] += row.acquisitions;
        wait[index] += row.total_wait_ns;
        hold[index] += row.total_hold_ns;
        contended[index] += row.contention_count;
        budget[index] += row.budget_exhausted;
        assert_eq!(row.cancelled, 0);
    }
    assert_eq!(counts, [expected; 3]);
    assert_eq!(contended, [0; 3], "single task cannot contend with itself");
    let pending = [0, 1, 2].map(|i| contended[i] + budget[i]);
    json!({
        "order": ["routing", "directory", "shard"], "acquisitions": counts,
        "total_wait_ns": wait, "total_hold_ns": hold,
        "pending_or_blocked": pending,
        "contention_count": contended, "budget_exhausted": budget,
    })
}
