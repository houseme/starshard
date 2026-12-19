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
        map.batch_insert((0..config.keys).map(|key| (key, key))),
        config.keys
    );
    let barrier = Arc::new(Barrier::new(config.workers));
    let mut handles = Vec::new();
    for worker in 0..config.workers {
        let map = map.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let schedule = config.schedule(worker);
            let stride = config.operations.div_ceil(4096);
            let mut stats = Stats::default();
            barrier.wait();
            let start = Instant::now();
            for (i, (key, op)) in schedule.enumerate() {
                let sample = i.is_multiple_of(stride).then(Instant::now);
                let old = match op {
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
    workload::report("sync", config, workers, map.len(), map.snapshot_view());
}
