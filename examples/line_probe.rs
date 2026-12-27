//! Hardware control for point-version counters. Keep the operation,
//! allocation, and worker count identical. Only change counter placement.
//! Use on machines where the physical cache line is known to be 128 B.
//! cargo run --release --example line_probe -- packed 8 4096
//! cargo run --release --example line_probe -- separated 8 4096

use serde_json::json;
use std::{
    sync::{
        Barrier,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

const LANES: usize = 16;
const BLOCK: usize = 256;

#[repr(align(128))]
#[derive(Default)]
struct Line([AtomicU64; LANES]);

fn measure(separated: bool, workers: usize, blocks: usize) -> (u128, u128) {
    assert!((1..=LANES).contains(&workers) && blocks > 0);
    let lines: [Line; LANES] = std::array::from_fn(|_| Line::default());
    let gate = Barrier::new(workers);
    let counters: Vec<_> = (0..workers)
        .map(|i| {
            if separated {
                &lines[i].0[0]
            } else {
                &lines[0].0[i]
            }
        })
        .collect();
    for (i, counter) in counters.iter().enumerate() {
        let addr = std::ptr::from_ref(*counter).addr();
        let base = std::ptr::from_ref(counters[0]).addr();
        assert_eq!(addr - base, i * if separated { 128 } else { 8 });
    }
    let mut elapsed = 0;
    let mut samples = Vec::with_capacity(workers * blocks);
    // Separate the throughput pass from the timed blocks. Each worker
    // owns a distinct counter, even when they occupy the same line.
    for timed in [false, true] {
        let windows = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for &counter in &counters {
                let gate = &gate;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::with_capacity(blocks);
                    gate.wait();
                    let start = Instant::now();
                    for _ in 0..blocks {
                        let stamp = timed.then(Instant::now);
                        for _ in 0..BLOCK {
                            counter.fetch_add(1, Ordering::Release);
                        }
                        if let Some(t) = stamp {
                            local.push(t.elapsed().as_nanos());
                        }
                    }
                    (start, Instant::now(), local)
                }));
            }
            handles
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        if timed {
            samples.extend(windows.into_iter().flat_map(|w| w.2));
        } else {
            let first = windows.iter().map(|w| w.0).min().unwrap();
            let last = windows.iter().map(|w| w.1).max().unwrap();
            elapsed = last.duration_since(first).as_nanos();
        }
    }
    for counter in counters {
        assert_eq!(
            counter.load(Ordering::Acquire),
            2 * blocks as u64 * BLOCK as u64
        );
    }
    samples.sort_unstable();
    (elapsed, samples[(99 * samples.len()).div_ceil(100) - 1])
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("packed or separated");
    let workers = args.next().unwrap().parse::<usize>().unwrap();
    let blocks = args.next().unwrap().parse::<usize>().unwrap();
    assert!(args.next().is_none() && matches!(mode.as_str(), "packed" | "separated"));
    let (elapsed, p99) = measure(mode == "separated", workers, blocks);
    println!(
        "{}",
        json!({"mode":mode,"workers":workers,"block":BLOCK,"blocks_per_worker":blocks,
        "elapsed_ns":elapsed,"ops_per_second":(workers*blocks*BLOCK) as f64*1e9/elapsed as f64,
        "p99_ns":p99})
    );
}

#[test]
fn distinct_counters_have_the_requested_spacing_and_count() {
    for separated in [false, true] {
        measure(separated, LANES, 20);
    }
}
