//! Run with `cargo run --release --locked --all-features --example hot_key_bench`.
//! One sampling reader probes key zero while eight writers update 4096 keys.
//! Compare summed busy / summed samples, alongside writer elapsed time.
//! Scheduling can extend the requested 100 us sleep, especially during resize.

use serde_json::json;
use starshard::ShardedHashMap;
use std::{
    sync::{
        Barrier,
        atomic::{
            AtomicUsize,
            Ordering::{Acquire, Release},
        },
    },
    thread,
    time::{Duration, Instant},
};

fn run(hot: bool, migrate: bool) {
    const WORKERS: usize = 8;
    const KEYS: usize = 4096;
    const OPS: usize = KEYS * 128;
    let map = ShardedHashMap::new(64);
    map.batch_insert((0..KEYS).map(|k| (k, 0usize)));
    let active = AtomicUsize::new(WORKERS);
    let barrier = Barrier::new(WORKERS + 2);
    let mut busy = 0usize;
    let mut n = 0usize;
    let mut last = 0usize;
    let elapsed = thread::scope(|scope| {
        for worker in 0..WORKERS {
            let (active, barrier, map) = (&active, &barrier, &map);
            scope.spawn(move || {
                barrier.wait();
                for i in 0..OPS {
                    let key = if hot && i % 2 == 0 {
                        0
                    } else {
                        (i / if hot { 2 } else { 1 } + worker * 521) % KEYS
                    };
                    map.update_with(&key, |v| *v += 1).unwrap();
                }
                active.fetch_sub(1, Release);
            });
        }
        scope.spawn(|| {
            barrier.wait();
            if migrate {
                for next in [17, 64].into_iter().cycle().take(24) {
                    map.start_rebalance_online(next).unwrap();
                    while map.rebalance_status().state != "idle" {
                        map.advance_rebalance(1);
                        thread::yield_now();
                    }
                }
            }
        });
        barrier.wait();
        let start = Instant::now();
        while active.load(Acquire) > 0 {
            thread::sleep(Duration::from_micros(100));
            if active.load(Acquire) == 0 {
                break;
            }
            n += 1;
            match map.try_read_with(&0, |n| *n) {
                Ok(Some(v)) => {
                    assert!(v >= last);
                    last = v;
                }
                Ok(None) => panic!("lost prefilled key"),
                Err(starshard::WouldBlock) => busy += 1,
            }
        }
        start.elapsed()
    });
    let cut = map.snapshot_view();
    assert_eq!(cut.len(), KEYS);
    for (&key, &n) in cut.iter() {
        let hits = if hot {
            64 + usize::from(key == 0) * OPS / 2
        } else {
            128
        };
        assert_eq!(n, WORKERS * hits);
    }
    assert!(n > 0);
    println!(
        "{}",
        json!({"hot":hot,"migrate":migrate,"updates":OPS*WORKERS,"busy":busy,"samples":n,"elapsed_us":elapsed.as_micros(),"generations":map.rebalance_telemetry().generation})
    );
}
fn main() {
    for _ in 0..3 {
        for (hot, migrate) in [(false, false), (true, false), (true, true), (false, true)] {
            run(hot, migrate);
        }
    }
}
