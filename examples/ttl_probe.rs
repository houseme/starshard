//! Real-clock TTL reclamation with equal workloads on sync and Tokio maps.
//! Run with: cargo run --release --locked --features 'async lifecycle' --example ttl_probe -- 16384 64 128

#[cfg(not(all(feature = "async", feature = "lifecycle")))]
fn main() {
    eprintln!("Run ttl_probe with --features 'async lifecycle'");
}

#[cfg(all(feature = "async", feature = "lifecycle"))]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    use serde_json::json;
    use starshard::ttl::{AsyncTtlMap, TtlMap};
    use std::time::{Duration, Instant};

    let mut args = std::env::args().skip(1);
    let [size, shards, budget] = [16384_usize, 64, 128].map(|default| {
        args.next()
            .map_or(default, |s| s.parse().expect("expected integer"))
    });
    assert!(args.next().is_none() && size >= 4 && size.is_multiple_of(4));
    assert!(budget > 0 && (1..=starshard::MAX_SHARDS).contains(&shards));

    let sync = TtlMap::new(shards);
    let tokio = AsyncTtlMap::new(shards);
    let short = Duration::from_millis(5);
    let long = Duration::from_secs(600);
    for key in 0..size {
        let ttl = if key.is_multiple_of(2) { short } else { long };
        sync.insert(key, key, ttl).unwrap();
        tokio.insert(key, key, ttl).await.unwrap();
        if key.is_multiple_of(4) {
            // Replace a short deadline, allowing for expiry during prefill.
            sync.insert(key, key, long).unwrap();
            tokio.insert(key, key, long).await.unwrap();
        } else if key % 4 == 1 {
            assert_eq!(sync.get_and_refresh(&key, long), Ok(Some(key)));
            assert_eq!(tokio.get_and_refresh(&key, long).await, Ok(Some(key)));
        }
    }
    // All short deadlines precede this wait. No upper bound on scheduling delay.
    tokio::time::sleep(short).await;

    for backend in ["sync", "async"] {
        let mut removed = 0;
        let mut samples = Vec::new();
        let started = Instant::now();
        while removed < size / 4 {
            let call = Instant::now();
            let count = if backend == "sync" {
                sync.clean_expired(budget)
            } else {
                tokio.clean_expired(budget).await
            };
            samples.push(call.elapsed().as_nanos());
            assert!(count <= budget);
            removed += count;
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "cleanup timed out"
            );
        }
        let elapsed = started.elapsed();
        assert_eq!(removed, size / 4);
        let view = if backend == "sync" {
            sync.snapshot()
        } else {
            tokio.snapshot().await
        };
        assert_eq!(view.entries.len(), size - removed);
        assert!(view.entries.iter().all(|&(k, v)| k % 4 != 2 && k == v));
        assert_eq!(view.version, (size + 3 * size / 4) as u64);
        samples.sort_unstable();
        println!(
            "{}",
            json!({
                "backend": backend, "entries": size, "shards": shards, "budget": budget,
                "removed": removed, "live": view.entries.len(), "calls": samples.len(),
                "cleanup_ns": elapsed.as_nanos(), "p99_call_ns": samples[(samples.len() * 99).div_ceil(100) - 1]
            })
        );
    }
}
