//! cargo run --release --features advanced --example stress_test_transaction
//! Competing writers reverse their key order. Every coherent snapshot must
//! contain a matching version on both sides of each pair, even during resize.

#[cfg(not(feature = "advanced"))]
fn main() {
    eprintln!("Run with cargo run --release --features advanced --example stress_test_transaction");
}

#[cfg(feature = "advanced")]
fn main() {
    use rand::{RngExt, SeedableRng, rngs::SmallRng};
    use starshard::{
        RebalanceOptions, ShardedHashMap, SnapshotMode, Transaction, TransactionResult,
    };
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    const WORKERS: usize = 8;
    const PAIRS: usize = 50;
    const TRANSACTIONS: usize = 10_000;
    const CHECK_EVERY: usize = 250;
    let map = ShardedHashMap::with_snapshot_mode(16, SnapshotMode::Cow);
    map.batch_insert((0..2 * PAIRS).map(|key| (key, 0)));
    let verify = |map: &ShardedHashMap<usize, usize>| {
        let view = map.snapshot_view();
        assert_eq!(view.len(), 2 * PAIRS);
        let mut values = [None; 2 * PAIRS];
        for (&key, &value) in view.iter() {
            assert!(values[key].replace(value).is_none(), "duplicate key {key}");
        }
        for [left, right] in values.as_chunks::<2>().0 {
            assert_eq!(
                left,
                right,
                "torn transaction at version {}",
                view.version()
            );
        }
    };
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let (finished, done) = mpsc::channel();
    let mut workers = Vec::new();
    for worker in 0..WORKERS {
        let map = map.clone();
        let barrier = barrier.clone();
        let finished = finished.clone();
        workers.push(thread::spawn(move || {
            let mut rng = SmallRng::seed_from_u64(worker as u64);
            barrier.wait();
            for i in 0..TRANSACTIONS {
                if i % CHECK_EVERY == 0 {
                    if worker == 0 {
                        let target = if map.shard_count() == 16 { 31 } else { 16 };
                        map.start_rebalance_online(target).unwrap();
                        map.advance_rebalance_with_options(&RebalanceOptions {
                            batch_size: 7,
                            ..Default::default()
                        });
                    }
                    verify(&map);
                }
                let first = 2 * rng.random_range(0..PAIRS) + worker % 2;
                let version = worker * TRANSACTIONS + i + 1;
                let mut txn = Transaction::new();
                txn.write(first, version);
                txn.write(first ^ 1, version);
                txn.read(first);
                assert!(matches!(
                    map.execute_transaction(txn),
                    TransactionResult::Committed(())
                ));
            }
            finished.send(()).unwrap();
        }));
    }
    drop(finished);
    let start = Instant::now();
    barrier.wait();
    for _ in 0..WORKERS {
        done.recv_timeout(Duration::from_secs(60))
            .expect("worker panicked or failed to finish within 60 seconds");
    }
    let elapsed = start.elapsed();
    for worker in workers {
        worker.join().unwrap();
    }
    map.advance_rebalance(usize::MAX);
    assert_eq!(map.rebalance_status().state, "idle");
    assert_eq!(map.len(), 2 * PAIRS);
    verify(&map);
    println!(
        "{}",
        serde_json::json!({
            "workers": WORKERS, "transactions": WORKERS * TRANSACTIONS,
            "snapshots_checked": WORKERS * TRANSACTIONS.div_ceil(CHECK_EVERY) + 1,
            "elapsed_ns": elapsed.as_nanos(),
            "transactions_per_second": (WORKERS * TRANSACTIONS) as f64 / elapsed.as_secs_f64()
        })
    );
}
