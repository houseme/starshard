//! cargo run --release --example stress_test_async --features async -- 8 100000 10000 64 0 42
#[cfg(feature = "async")]
#[path = "stress/workload.rs"]
mod workload;

#[cfg(not(feature = "async"))]
fn main() {
    eprintln!("Run with cargo run --release --features async --example stress_test_async");
}

#[cfg(feature = "async")]
#[tokio::main]
async fn main() {
    use starshard::AsyncShardedHashMap;
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::sync::Barrier;
    use workload::{Config, Op, Stats};

    let config = Config::parse([8, 100_000, 10_000, 64, 0]);
    let map = AsyncShardedHashMap::new(config.shards);
    assert_eq!(
        map.batch_insert((0..config.keys).map(|key| (key, key)))
            .await,
        config.keys
    );
    let barrier = Arc::new(Barrier::new(config.workers));
    let mut handles = Vec::new();
    for worker in 0..config.workers {
        let map = map.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            let schedule = config.schedule(worker);
            let stride = config.operations.div_ceil(4096);
            let mut stats = Stats::default();
            barrier.wait().await;
            let start = Instant::now();
            for (i, (key, op)) in schedule.enumerate() {
                let sample = i.is_multiple_of(stride).then(Instant::now);
                let old = match op {
                    Op::Read => map.get(&key).await,
                    Op::Insert => map.insert(key, key).await,
                    Op::Remove => map.remove(&key).await,
                };
                stats.record(key, op, old, sample);
            }
            (start, Instant::now(), stats)
        }));
    }
    let mut workers = Vec::new();
    for handle in handles {
        workers.push(handle.await.expect("worker panicked"));
    }
    workload::report(
        "async",
        config,
        workers,
        map.len().await,
        map.snapshot_view().await,
    );
}
