//! Run with `--release --features async --example batch_write_bench -- sync 64 64 500 integer`.
//! Arguments are backend, shard count, batch width, samples and payload.
//! `hot-large` repeats a single key at full width with 1 KiB inline values.
//! Input construction, preload and map destruction are excluded. Throughput,
//! per-call latency and allocation counts are measured in separate passes.
//! Allocation requests include reallocations and do not measure peak RSS.

#[path = "diagnostics/allocations.rs"]
mod allocations;

use serde_json::json;
use std::hash::Hash;
use std::hint::black_box;
use std::time::{Duration, Instant};

struct Config {
    backend: String,
    shards: usize,
    width: usize,
    samples: usize,
    payload: String,
}

async fn measure<M, T>(
    config: &Config,
    operation: &str,
    setup: impl AsyncFn() -> (M, T),
    apply: impl AsyncFn(&M, T) -> usize,
    expected: usize,
) {
    for _ in 0..4 {
        let (map, input) = setup().await;
        assert_eq!(apply(&map, input).await, expected);
    }
    // Keep the working set bounded while amortizing clock overhead.
    let mut elapsed = Duration::ZERO;
    let mut completed = 0;
    let mut maps = Vec::with_capacity(8);
    let mut inputs = Vec::with_capacity(8);
    while completed < config.samples {
        let chunk = (config.samples - completed).min(8);
        for _ in 0..chunk {
            let (map, input) = setup().await;
            maps.push(map);
            inputs.push(input);
        }
        let mut total = 0;
        let start = Instant::now();
        for (map, input) in maps.iter().zip(inputs.drain(..)) {
            total += apply(map, black_box(input)).await;
        }
        elapsed += start.elapsed();
        assert_eq!(total, chunk * expected);
        maps.clear();
        completed += chunk;
    }
    let mut latencies = Vec::with_capacity(config.samples);
    for _ in 0..config.samples {
        let (map, input) = setup().await;
        let start = Instant::now();
        let result = apply(&map, black_box(input)).await;
        latencies.push(start.elapsed().as_nanos());
        assert_eq!(result, expected);
    }
    let (map, input) = setup().await;
    allocations::begin();
    let result = apply(&map, input).await;
    let [calls, bytes, deallocations] = allocations::finish();
    assert_eq!(result, expected);
    latencies.sort_unstable();
    let quantile = |p: usize| latencies[(config.samples * p).div_ceil(100) - 1];
    println!(
        "{}",
        json!({
            "backend": config.backend, "payload": config.payload, "workload": operation,
            "shards": config.shards, "batch_size": config.width, "samples": config.samples,
            "batches_per_second": completed as f64 / elapsed.as_secs_f64(),
            "throughput_elapsed_ns": elapsed.as_nanos(), "throughput_batches": completed,
            "p50_ns": quantile(50), "p95_ns": quantile(95), "p99_ns": quantile(99),
            "allocation_calls": calls, "allocated_requested_bytes": bytes,
            "deallocation_calls": deallocations, "counter_operations": 1,
        })
    );
}

async fn exercise<K, V>(config: &Config, keys: Vec<K>, original: V, replacement: V)
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    let pairs = |value: &V| {
        keys.iter()
            .cloned()
            .map(|k| (k, value.clone()))
            .collect::<Vec<_>>()
    };
    let seed = pairs(&original);
    let changed = pairs(&replacement);
    // The two APIs use identical fixtures. Only Tokio awaits each operation.
    match config.backend.as_str() {
        "sync" => {
            run(
                config,
                keys,
                seed,
                changed,
                || starshard::ShardedHashMap::<K, V>::new(config.shards),
                async |map, entries| map.batch_insert(entries),
                async |map, keys| map.batch_remove(keys),
            )
            .await
        }
        #[cfg(feature = "async")]
        "async" => {
            run(
                config,
                keys,
                seed,
                changed,
                || starshard::AsyncShardedHashMap::<K, V>::new(config.shards),
                async |map, entries| map.batch_insert(entries).await,
                async |map, keys| map.batch_remove(keys).await,
            )
            .await
        }
        _ => panic!("expected sync or async (requires feature async)"),
    }
}

async fn run<K: Clone, V: Clone, M>(
    config: &Config,
    keys: Vec<K>,
    seed: Vec<(K, V)>,
    changed: Vec<(K, V)>,
    new: impl Fn() -> M,
    insert: impl AsyncFn(&M, Vec<(K, V)>) -> usize,
    remove: impl AsyncFn(&M, Vec<K>) -> usize,
) {
    let distinct = if config.payload == "hot-large" {
        1
    } else {
        config.width
    };
    measure(
        config,
        "insert",
        async || (new(), seed.clone()),
        &insert,
        distinct,
    )
    .await;
    let populated = async || {
        let map = new();
        assert_eq!(insert(&map, seed.clone()).await, distinct);
        map
    };
    measure(
        config,
        "replace",
        async || (populated().await, changed.clone()),
        &insert,
        0,
    )
    .await;
    measure(
        config,
        "remove",
        async || (populated().await, keys.clone()),
        remove,
        distinct,
    )
    .await;
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let config = Config {
        backend: args.next().expect("backend"),
        shards: args.next().expect("shards").parse().unwrap(),
        width: args.next().expect("width").parse().unwrap(),
        samples: args.next().expect("samples").parse().unwrap(),
        payload: args.next().expect("payload"),
    };
    assert!(args.next().is_none() && (1..=starshard::MAX_SHARDS).contains(&config.shards));
    assert!(config.width > 0 && config.samples > 0);
    let ids = 0..config.width;
    match config.payload.as_str() {
        "integer" => exercise(&config, ids.collect(), 1usize, 2usize).await,
        "string" => {
            exercise(
                &config,
                ids.map(|i| format!("{i:0256}")).collect(),
                1usize,
                2usize,
            )
            .await
        }
        "large" => exercise(&config, ids.collect(), [1u8; 1024], [2u8; 1024]).await,
        "hot-large" => {
            exercise(
                &config,
                vec![0usize; config.width],
                [1u8; 1024],
                [2u8; 1024],
            )
            .await
        }
        _ => panic!("expected integer, string, large or hot-large"),
    }
}
