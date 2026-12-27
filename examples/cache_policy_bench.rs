//! Serial cache-policy simulation. Run with
//! `cargo run --release --locked --example cache_policy_bench -- 100000 1024 42`
//! (requests, capacity in 64-byte units, seed). All policies replay the same
//! cold-start trace. Logical time advances one tick per operation. Expiry runs
//! before lookups, invalidation or capacity eviction. Weighted traces share a
//! Zipf schedule; TTL is fixed on admission, TTI renews on every hit, and the
//! invalidate trace replaces every 16th TTL read with an explicit removal.
//! Trees provide deterministic ordering and exact TTL removal. Timings describe
//! this simulator only. Allocation counts are a separate replay, excluding input.
//!
//! S3-FIFO follows Yang et al., SOSP 2023, Algorithm 1, with weighted queue
//! thresholds and a count-bounded ghost history. CLOCK marks a second chance
//! on hits. TinyLFU uses aging Count-Min admission with LRU eviction, no
//! window or doorkeeper. Invalidation preserves popularity history.
//! With variable weights a candidate must beat *each* required LRU victim.

#[path = "diagnostics/allocations.rs"]
mod allocations;

use rand::{RngExt, SeedableRng, rngs::SmallRng};
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde_json::json;
use std::collections::{BTreeSet, VecDeque};
use std::hash::BuildHasher;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Fifo,
    Lru,
    Lfu,
    Clock,
    S3Fifo,
    TinyLfuLru,
}
use Policy::*;
const POLICIES: [Policy; 6] = [Fifo, Lru, Lfu, Clock, S3Fifo, TinyLfuLru];

#[derive(Clone, Copy)]
struct Request {
    key: usize,
    weight: usize,
    ttl: Option<usize>,
    refresh: bool,
    invalidate: bool,
}

fn trace(workload: &str, n: usize, capacity: usize, seed: u64) -> Vec<Request> {
    let mut rng = SmallRng::seed_from_u64(seed);
    let space = capacity * 8;
    let mut mass = 0.0;
    let cdf: Vec<_> = (1..=space)
        .map(|rank| {
            mass += (rank as f64).powf(-1.1);
            mass
        })
        .collect();
    (0..n)
        .map(|tick| {
            let key = match workload {
                "uniform" => rng.random_range(0..space),
                "scan" => {
                    // Alternate a hot set with a sequential scan twice the cache size.
                    if tick % (4 * capacity) < 2 * capacity {
                        rng.random_range(0..capacity / 2)
                    } else {
                        space + tick
                    }
                }
                "shift" if rng.random_ratio(9, 10) => {
                    usize::from(tick >= n / 2) * capacity + rng.random_range(0..capacity / 2)
                }
                "shift" => rng.random_range(0..space),
                "zipf" | "weighted" | "weighted-ttl" | "weighted-tti" | "weighted-invalidate" => {
                    let sample = rng.random::<f64>() * mass;
                    cdf.partition_point(|&p| p <= sample).min(space - 1)
                }
                _ => unreachable!(),
            };
            let weight = if workload.starts_with("weighted") && key % 8 == 7 {
                8
            } else {
                1
            };
            let ttl = workload
                .starts_with("weighted-")
                .then_some(if key % 4 == 0 {
                    capacity / 2
                } else {
                    4 * capacity
                });
            Request {
                key,
                weight,
                ttl,
                refresh: workload == "weighted-tti",
                invalidate: workload == "weighted-invalidate" && tick % 16 == 15,
            }
        })
        .collect()
}

// Four salted rows. Counters saturate at 15 and halve every 10C requests.
struct Sketch {
    counters: Vec<u8>,
}

impl Sketch {
    fn slots(&self, key: usize) -> [usize; 4] {
        let width = self.counters.len() / 4;
        std::array::from_fn(|row| {
            let hash = FxBuildHasher.hash_one((row, key));
            row * width + (hash as usize % width)
        })
    }

    fn record(&mut self, key: usize, decay: bool) {
        if decay {
            for count in &mut self.counters {
                *count /= 2;
            }
        }
        for slot in self.slots(key) {
            let count = &mut self.counters[slot];
            *count = (*count + 1).min(15);
        }
    }

    fn estimate(&self, key: usize) -> u8 {
        self.slots(key)
            .map(|i| self.counters[i])
            .into_iter()
            .min()
            .unwrap()
    }
}

struct Item {
    weight: usize,
    deadline: Option<usize>,
    stamp: usize,
    freq: usize,
    small: bool,
}

impl Item {
    fn rank(&self, policy: Policy, key: usize) -> (usize, usize, usize) {
        (if policy == Lfu { self.freq } else { 0 }, self.stamp, key)
    }
}

#[derive(Default, Debug, PartialEq)]
struct Stats {
    hits: usize,
    hit_units: usize,
    admitted: usize,
    evicted: usize,
    expired: usize,
    deleted: usize,
    probes: usize,
    queue_writes: usize,
}

struct Cache {
    policy: Policy,
    cap: usize,
    used: usize,
    small_used: usize,
    seq: usize,
    items: FxHashMap<usize, Item>,
    // Queue zero is the main queue. Only S3-FIFO also has a probation queue.
    queues: [BTreeSet<(usize, usize, usize)>; 2],
    deadlines: BTreeSet<(usize, usize)>,
    ghost: FxHashMap<usize, usize>,
    history: VecDeque<(usize, usize)>,
    sketch: Sketch,
    stats: Stats,
}

impl Cache {
    fn new(policy: Policy, cap: usize) -> Self {
        Self {
            policy,
            cap,
            used: 0,
            small_used: 0,
            seq: 0,
            items: FxHashMap::default(),
            queues: Default::default(),
            deadlines: BTreeSet::new(),
            ghost: FxHashMap::default(),
            history: VecDeque::new(),
            sketch: Sketch {
                counters: vec![0; if policy == TinyLfuLru { 4 * cap } else { 0 }],
            },
            stats: Stats::default(),
        }
    }

    fn detach(&mut self, key: usize) -> Item {
        let item = self.items.remove(&key).unwrap();
        self.used -= item.weight;
        if item.small {
            self.small_used -= item.weight;
        }
        self.queues[item.small as usize].remove(&item.rank(self.policy, key));
        if let Some(deadline) = item.deadline {
            self.deadlines.remove(&(deadline, key));
        }
        self.stats.queue_writes += 1;
        item
    }

    fn enqueue(&mut self, key: usize, mut item: Item) {
        self.seq += 1;
        item.stamp = self.seq;
        self.used += item.weight;
        if item.small {
            self.small_used += item.weight;
        }
        self.queues[item.small as usize].insert(item.rank(self.policy, key));
        if let Some(deadline) = item.deadline {
            self.deadlines.insert((deadline, key));
        }
        self.items.insert(key, item);
        self.stats.queue_writes += 1;
    }

    fn evict(&mut self) {
        let mut small = self.small_used >= self.cap.div_ceil(10) || self.queues[0].is_empty();
        loop {
            self.stats.probes += 1;
            let key = self.queues[small as usize].first().unwrap().2;
            let mut item = self.detach(key);
            if small && item.freq > 1 {
                item.small = false;
                self.enqueue(key, item);
                small = self.used - self.small_used < self.cap * 9 / 10 && self.small_used > 0;
            } else if !small && matches!(self.policy, Clock | S3Fifo) && item.freq > 0 {
                item.freq -= 1;
                self.enqueue(key, item);
            } else {
                if small {
                    self.ghost.insert(key, item.stamp);
                    self.history.push_back((key, item.stamp));
                    if self.history.len() > self.cap * 9 / 10 {
                        let (old, stamp) = self.history.pop_front().unwrap();
                        if self.ghost.get(&old) == Some(&stamp) {
                            self.ghost.remove(&old);
                        }
                    }
                }
                self.stats.evicted += 1;
                return;
            }
        }
    }

    fn access(&mut self, tick: usize, req: Request) -> bool {
        let Request {
            key,
            weight,
            ttl,
            refresh,
            invalidate,
        } = req;
        while let Some(&(deadline, old)) = self.deadlines.first() {
            if deadline > tick {
                break;
            }
            self.detach(old);
            self.stats.expired += 1;
        }
        if invalidate {
            if self.items.contains_key(&key) {
                self.detach(key);
                self.stats.deleted += 1;
            }
            return false;
        }
        if self.policy == TinyLfuLru {
            self.sketch
                .record(key, tick > 0 && tick.is_multiple_of(10 * self.cap));
        }
        if let Some(item) = self.items.get_mut(&key) {
            self.stats.hits += 1;
            self.stats.hit_units += item.weight;
            if refresh && let (Some(old), Some(duration)) = (item.deadline, ttl) {
                self.deadlines.remove(&(old, key));
                item.deadline = Some(tick + duration);
                self.deadlines.insert((tick + duration, key));
            }
            match self.policy {
                Fifo => {}
                Clock => item.freq = 1,
                S3Fifo => item.freq = (item.freq + 1).min(3),
                Lru | TinyLfuLru | Lfu => {
                    let queue = &mut self.queues[0];
                    queue.remove(&item.rank(self.policy, key));
                    self.seq += 1;
                    item.stamp = self.seq;
                    item.freq += 1;
                    queue.insert(item.rank(self.policy, key));
                    self.stats.queue_writes += 2;
                }
            }
            return true;
        }
        if weight > self.cap || ttl == Some(0) {
            return false;
        }
        if self.policy == TinyLfuLru && self.used + weight > self.cap {
            // Decide before changing the queue, including on a multi-victim rejection.
            let estimate = self.sketch.estimate(key);
            let mut space = self.cap - self.used;
            for &(_, _, victim) in &self.queues[0] {
                self.stats.probes += 1;
                if estimate <= self.sketch.estimate(victim) {
                    return false;
                }
                space += self.items[&victim].weight;
                if space >= weight {
                    break;
                }
            }
        }
        while self.used + weight > self.cap {
            self.evict();
        }
        let small = self.policy == S3Fifo && self.ghost.remove(&key).is_none();
        self.enqueue(
            key,
            Item {
                weight,
                deadline: ttl.map(|ttl| tick + ttl),
                stamp: 0,
                freq: usize::from(self.policy == Lfu),
                small,
            },
        );
        self.stats.admitted += 1;
        false
    }
}

fn replay(policy: Policy, cap: usize, requests: &[Request]) -> Cache {
    let mut cache = Cache::new(policy, cap);
    for (tick, &req) in requests.iter().enumerate() {
        cache.access(tick, req);
        assert!(cache.used <= cap);
    }
    cache
}

fn main() {
    let mut args = std::env::args().skip(1);
    let n = args.next().map_or(100000, |s| s.parse().unwrap());
    let cap = args.next().map_or(1024, |s| s.parse().unwrap());
    let seed = args.next().map_or(42, |s| s.parse().unwrap());
    assert!(
        args.next().is_none()
            && n > 0
            && n <= usize::MAX / 16
            && (16..=usize::MAX / 16).contains(&cap)
    );
    for workload in [
        "uniform",
        "zipf",
        "scan",
        "shift",
        "weighted",
        "weighted-ttl",
        "weighted-tti",
        "weighted-invalidate",
    ] {
        let requests = trace(workload, n, cap, seed);
        let reads = requests.iter().filter(|req| !req.invalidate).count();
        let total_units: usize = requests
            .iter()
            .filter(|req| !req.invalidate)
            .map(|req| req.weight)
            .sum();
        for policy in POLICIES {
            let start = Instant::now();
            let cache = replay(policy, cap, &requests);
            let elapsed = start.elapsed().as_nanos();
            let stats = &cache.stats;
            assert_eq!(
                cache.used,
                cache.items.values().map(|i| i.weight).sum::<usize>()
            );
            assert_eq!(
                stats.admitted,
                stats.evicted + stats.expired + stats.deleted + cache.items.len()
            );
            allocations::begin();
            let counted = replay(policy, cap, &requests);
            let [calls, bytes, _] = allocations::finish();
            assert_eq!(&counted.stats, stats);
            println!(
                "{}",
                json!({
                    "workload":workload,"seed":seed,"policy":format!("{policy:?}"),"capacity_units":cap,
                    "operations":n,"requests":reads,"hits":stats.hits,"hit_ratio":stats.hits as f64 / reads as f64,
                    "byte_hit_ratio":stats.hit_units as f64 / total_units as f64,
                    "admissions":stats.admitted,"admission_per_miss":stats.admitted as f64 / (reads-stats.hits) as f64,
                    "invalidations":n-reads,"deleted":stats.deleted,
                    "capacity_evictions":stats.evicted,"expirations":stats.expired,"resident_entries":cache.items.len(),
                    "resident_units":cache.used,"queue_writes":stats.queue_writes,"victim_probes":stats.probes,
                    "history_slots":cache.history.len(),"sketch_bytes":cache.sketch.counters.len(),
                    "allocation_calls":calls,"requested_bytes":bytes,"simulator_ns":elapsed,
                })
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(key: usize, weight: usize) -> Request {
        Request {
            key,
            weight,
            ttl: None,
            refresh: false,
            invalidate: false,
        }
    }

    #[test]
    fn eviction_order_distinguishes_frequency_recency_and_second_chances() {
        let requests = [1, 2, 1, 1, 2, 3].map(|key| req(key, 1));
        for (policy, victim) in [(Fifo, 1), (Clock, 1), (Lru, 1), (Lfu, 2)] {
            let result = replay(policy, 2, &requests);
            assert_eq!(result.stats.hits, 3);
            assert_eq!(result.stats.evicted, 1);
            assert!(!result.items.contains_key(&victim), "{policy:?}");
            assert_eq!(result.stats.probes, if policy == Clock { 3 } else { 1 });
        }
        let requests = [1, 2, 1, 3].map(|key| req(key, 1));
        assert!(replay(Clock, 2, &requests).items.contains_key(&1));
        assert!(replay(Lru, 2, &requests).items.contains_key(&1));
    }

    #[test]
    fn s3fifo_promotes_reused_entries_and_returns_ghost_hits_to_main() {
        let mut cache = replay(S3Fifo, 10, &(0..10).map(|k| req(k, 1)).collect::<Vec<_>>());
        for (tick, key) in [(10, 0), (11, 0), (12, 10)] {
            cache.access(tick, req(key, 1));
        }
        assert!(!cache.items[&0].small);
        assert!(cache.ghost.contains_key(&1));
        assert!(!cache.access(13, req(1, 1)));
        assert!(!cache.ghost.contains_key(&1));
        assert!(!cache.items[&1].small);
        assert_eq!(cache.used, 10);
        assert_eq!(cache.small_used, 8);
    }

    #[test]
    fn tiny_lfu_rejects_without_removing_any_victims_and_ages_history() {
        let mut cache = Cache::new(TinyLfuLru, 16);
        for tick in 0..8 {
            cache.access(tick, req(usize::from(tick != 0), 8));
        }
        for tick in 8..10 {
            cache.access(tick, req(2, 16));
        }
        assert_eq!(cache.items.len(), 2);
        assert_eq!(cache.stats.evicted, 0);
        assert_eq!(cache.stats.admitted, 2);
        let before = cache.sketch.estimate(1);
        cache.access(160, req(1, 8));
        assert_eq!(cache.sketch.estimate(1), before / 2 + 1);
    }

    #[test]
    fn expiration_precedes_capacity_pressure_and_does_not_slide_on_hits() {
        for policy in POLICIES {
            let mut cache = Cache::new(policy, 16);
            let expiring = Request {
                ttl: Some(3),
                ..req(1, 8)
            };
            assert!(!cache.access(0, expiring));
            assert!(!cache.access(1, req(2, 8)));
            assert!(cache.access(2, expiring));
            assert!(!cache.access(3, req(3, 8)));
            assert_eq!(cache.stats.expired, 1);
            assert_eq!(cache.stats.evicted, 0);
            assert_eq!(cache.stats.hit_units, 8);
            assert!(!cache.items.contains_key(&1));
            assert!(cache.deadlines.is_empty());
        }
    }

    #[test]
    fn refresh_and_invalidation_preserve_new_incarnations_and_accounting() {
        for policy in POLICIES {
            let mut cache = Cache::new(policy, 16);
            let entry = Request {
                ttl: Some(3),
                refresh: true,
                ..req(4, 8)
            };
            assert!(!cache.access(0, entry));
            assert!(cache.access(2, entry));
            assert!(cache.access(3, entry));
            cache.access(
                4,
                Request {
                    invalidate: true,
                    ..entry
                },
            );
            assert_eq!(cache.used, 0);
            assert!(cache.deadlines.is_empty());
            assert!(!cache.access(5, entry));
            assert!(cache.access(6, entry));
            assert_eq!(cache.stats.deleted, 1);
            assert_eq!(cache.stats.evicted + cache.stats.expired, 0);
        }
    }

    #[test]
    fn every_ordered_index_matches_live_items_and_capacity() {
        let requests = trace("weighted-ttl", 4096, 32, 7);
        for policy in POLICIES {
            let mut cache = Cache::new(policy, 32);
            for (tick, &request) in requests.iter().enumerate() {
                cache.access(tick, request);
                assert!(cache.used <= cache.cap);
                assert_eq!(cache.deadlines.len(), cache.items.len());
                assert_eq!(
                    cache.queues[0].len() + cache.queues[1].len(),
                    cache.items.len()
                );
                assert!(cache.ghost.len() <= cache.history.len() && cache.history.len() <= 28);
                for (&key, item) in &cache.items {
                    let deadline = item.deadline.unwrap();
                    assert!(deadline > tick && cache.deadlines.contains(&(deadline, key)));
                    assert!(cache.queues[item.small as usize].contains(&item.rank(policy, key)));
                    assert!(!cache.ghost.contains_key(&key));
                }
            }
        }
    }
}
