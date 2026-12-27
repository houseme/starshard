#[path = "workload.rs"]
mod workload;

use starshard::ShardedHashMap;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;
use workload::{Config, Op, Stats};

pub fn run(defaults: [usize; 5]) {
    let config = Config::parse(defaults);
    let map = ShardedHashMap::new(config.shards);
    assert_eq!(
        map.batch_insert((0..config.initial_len()).map(|key| (key, key))),
        config.initial_len()
    );
    let barrier = Arc::new(Barrier::new(config.workers));
    let mut handles = Vec::new();
    for worker in 0..config.workers {
        let map = map.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut schedule = config.schedule(worker);
            let mut keys = vec![0; config.read_width];
            let stride = config.operations.div_ceil(4096);
            let mut stats = Stats::default();
            barrier.wait();
            let start = Instant::now();
            for i in 0..config.operations {
                if worker == 0 && config.resize_every != 0 && i.is_multiple_of(config.resize_every)
                {
                    let target = config.resize_target(map.shard_count());
                    map.start_rebalance_online(target).unwrap();
                    map.advance_rebalance(1);
                }
                let op = schedule(&mut keys);
                let key = keys[0];
                let sample = i.is_multiple_of(stride).then(Instant::now);
                let old = match op {
                    Op::Read if config.read_width > 1 => {
                        let values = map.batch_get(&keys);
                        stats.record_batch(&keys, &values, sample);
                        continue;
                    }
                    Op::Read => map.get(&key),
                    Op::Insert => map.insert(key, key),
                    Op::Remove => map.remove(&key),
                };
                stats.record(key, op, old, sample);
            }
            (start, Instant::now(), stats)
        }));
    }
    let workers = handles
        .into_iter()
        .map(|handle| handle.join().expect("worker panicked"))
        .collect();
    if config.resize_every != 0 {
        map.advance_rebalance(usize::MAX);
        assert_eq!(map.rebalance_status().state, "idle");
    }
    workload::report(
        "sync",
        config,
        workers,
        map.len(),
        map.snapshot_view(),
        map.rebalance_telemetry().generation,
    );
}
