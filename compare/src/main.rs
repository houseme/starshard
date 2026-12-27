//! Pre-filled, hit-only reads and overwrites. See README.md for the comparison contract.

use rand::{RngExt, SeedableRng, rngs::StdRng};
use rustc_hash::FxBuildHasher;
use serde_json::json;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::hint::black_box;
use std::sync::{Barrier, RwLock};
use std::time::Instant;

const SHARED: [&str; 6] = ["rwlock", "starshard", "dashmap", "scc", "papaya", "flurry"];

struct Config {
    workers: usize,
    calls: usize,
    keys: usize,
    reads: usize,
    distribution: String,
    access: String,
    bytes: usize,
    key_kind: String,
    seed: u64,
    shards: usize,
    worker_cpus: Vec<usize>,
}

#[cfg(target_os = "linux")]
fn worker_cpus(workers: usize) -> Vec<usize> {
    use rustix::thread::{CpuSet, sched_getaffinity};
    let allowed = sched_getaffinity(None).expect("read allowed CPUs");
    let cpus: Vec<_> = (0..CpuSet::MAX_CPU)
        .filter(|&cpu| allowed.is_set(cpu))
        .take(workers)
        .collect();
    assert_eq!(cpus.len(), workers, "need one allowed CPU per worker");
    cpus
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Op {
    key: usize,
    write: bool,
}

impl Config {
    fn trace(&self) -> Vec<Op> {
        let mut rng = StdRng::seed_from_u64(self.seed);
        let mut sum = 0.0;
        let mut cdf = Vec::new();
        if self.distribution == "zipf" {
            for rank in 1..=self.keys {
                sum += 1.0 / rank as f64;
                cdf.push(sum);
            }
        }
        (0..self
            .calls
            .checked_mul(self.workers)
            .expect("trace too long"))
            .map(|i| {
                let write = if self.distribution == "burst" {
                    (i % self.calls) % 100 >= self.reads
                } else {
                    rng.random_range(0..100) >= self.reads
                };
                let key = match self.distribution.as_str() {
                    "scan" => i % self.keys,
                    "zipf" => {
                        let p = rng.random::<f64>() * sum;
                        cdf.partition_point(|&v| v <= p).min(self.keys - 1)
                    }
                    "hot" if rng.random_bool(0.9) => 0,
                    "moving" if rng.random_bool(0.9) => {
                        let phase = (i % self.calls) * 4 / self.calls;
                        self.keys * phase / 4
                    }
                    "uniform" | "hot" | "moving" | "burst" => rng.random_range(0..self.keys),
                    _ => panic!("expected uniform, scan, zipf, hot, moving or burst"),
                };
                Op { key, write }
            })
            .collect()
    }
}

fn replay(
    trace: &[Op],
    latency: bool,
    mut op: impl FnMut(Op),
    start: &Barrier,
    cpu: Option<usize>,
) -> (Instant, Instant, Vec<u64>) {
    #[cfg(target_os = "linux")]
    let pinned = cpu.map(|id| {
        use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
        let mut set = CpuSet::new();
        set.set(id);
        sched_setaffinity(None, &set)
            .and_then(|()| sched_getaffinity(None))
            .map(|actual| actual == set)
    });
    #[cfg(not(target_os = "linux"))]
    debug_assert!(cpu.is_none());
    let mut samples = Vec::with_capacity(if latency { trace.len() } else { 0 });
    start.wait();
    // Report affinity errors only after releasing every peer from the barrier.
    #[cfg(target_os = "linux")]
    if let Some(result) = pinned {
        assert_eq!(result, Ok(true), "worker CPU affinity failed");
    }
    let from = Instant::now();
    for &item in trace {
        let before = latency.then(Instant::now);
        op(item);
        if let Some(before) = before {
            samples.push(before.elapsed().as_nanos() as u64);
        }
    }
    (from, Instant::now(), samples)
}

fn verify<K>(keys: &[K], trace: &[Op], read: impl Fn(&K) -> Option<u64>) {
    let mut written = vec![false; keys.len()];
    for op in trace {
        written[op.key] |= op.write;
    }
    for (i, key) in keys.iter().enumerate() {
        let id = i as u64;
        assert_eq!(read(key), Some(if written[i] { !id } else { id }));
    }
}

fn measure<K: Clone + Sync, const N: usize>(
    keys: &[K],
    config: &Config,
    trace: &[Op],
    latency: bool,
    read: impl Fn(&K) -> Option<u64> + Sync,
    put: impl Fn(K, [u64; N]) -> bool + Sync,
    len: impl Fn() -> usize,
) -> (u128, Vec<u64>) {
    for (i, key) in keys.iter().enumerate() {
        assert!(!put(key.clone(), [i as u64; N]));
    }
    assert_eq!(len(), keys.len());
    let execute = |op: Op| {
        let key = &keys[op.key];
        let id = op.key as u64;
        if op.write {
            assert!(put(key.clone(), [!id; N]));
        } else {
            let value = read(key).expect("unexpected miss");
            assert!(value == id || value == !id);
        }
    };
    let start = Barrier::new(config.workers);
    let windows: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = trace
            .chunks_exact(config.calls)
            .enumerate()
            .map(|(i, chunk)| {
                let cpu = config.worker_cpus.get(i).copied();
                let start = &start;
                let execute = &execute;
                scope.spawn(move || replay(chunk, latency, execute, start, cpu))
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let from = windows.iter().map(|w| w.0).min().unwrap();
    let to = windows.iter().map(|w| w.1).max().unwrap();
    let samples = windows.into_iter().flat_map(|w| w.2).collect();
    assert_eq!(len(), keys.len());
    verify(keys, trace, read);
    (to.duration_since(from).as_nanos(), samples)
}

fn run<K: Clone + Hash + Ord + Send + Sync + 'static, const N: usize>(
    backend: &str,
    config: &Config,
    keys: &[K],
    trace: &[Op],
) {
    let clone_value = config.access == "clone";
    let project = |v: &[u64; N]| {
        if clone_value { black_box(*v)[0] } else { v[0] }
    };
    let pass = |latency| {
        // Each backend starts empty, uses the same hasher, and releases
        // references before the next operation. Dispatch is outside the loop.
        macro_rules! bench {
            ($map:ident, $read:expr, $put:expr) => {
                measure::<K, N>(keys, config, trace, latency, $read, $put, || $map.len())
            };
        }
        match backend {
            "std" => {
                assert_eq!(config.workers, 1, "std is single-thread only");
                let mut map = HashMap::with_hasher(FxBuildHasher);
                for (i, key) in keys.iter().enumerate() {
                    assert!(map.insert(key.clone(), [i as u64; N]).is_none());
                }
                let (from, to, samples) = replay(
                    trace,
                    latency,
                    |op| {
                        let key = &keys[op.key];
                        let id = op.key as u64;
                        if op.write {
                            assert!(map.insert(key.clone(), [!id; N]).is_some());
                        } else {
                            let value = project(&map[key]);
                            assert!(value == id || value == !id);
                        }
                    },
                    &Barrier::new(1),
                    config.worker_cpus.first().copied(),
                );
                assert_eq!(map.len(), keys.len());
                verify(keys, trace, |key| map.get(key).map(project));
                (to.duration_since(from).as_nanos(), samples)
            }
            "rwlock" => {
                let map = RwLock::new(HashMap::with_hasher(FxBuildHasher));
                measure::<K, N>(
                    keys,
                    config,
                    trace,
                    latency,
                    |k| map.read().unwrap().get(k).map(project),
                    |k, v| map.write().unwrap().insert(k, v).is_some(),
                    || map.read().unwrap().len(),
                )
            }
            "starshard" => {
                let map =
                    starshard::ShardedHashMap::with_shards_and_hasher(config.shards, FxBuildHasher);
                bench!(map, |k| map.read_with(k, project), |k, v| map
                    .insert(k, v)
                    .is_some())
            }
            "dashmap" => {
                let map =
                    dashmap::DashMap::with_hasher_and_shard_amount(FxBuildHasher, config.shards);
                bench!(map, |k| map.get(k).map(|v| project(&v)), |k, v| map
                    .insert(k, v)
                    .is_some())
            }
            "scc" => {
                let map = scc::HashMap::with_hasher(FxBuildHasher);
                bench!(map, |k| map.read_sync(k, |_, v| project(v)), |k, v| map
                    .upsert_sync(k, v)
                    .is_some())
            }
            "papaya" => {
                let map = papaya::HashMap::with_hasher(FxBuildHasher);
                bench!(map, |k| map.pin().get(k).map(project), |k, v| map
                    .pin()
                    .insert(k, v)
                    .is_some())
            }
            "flurry" => {
                let map = flurry::HashMap::with_hasher(FxBuildHasher);
                bench!(map, |k| map.pin().get(k).map(project), |k, v| map
                    .pin()
                    .insert(k, v)
                    .is_some())
            }
            _ => panic!("unknown backend {backend}"),
        }
    };
    let elapsed = pass(false).0;
    let mut samples = pass(true).1;
    samples.sort_unstable();
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(1000) - 1];
    println!(
        "{}",
        json!({
            "backend":backend, "workers":config.workers, "operations":trace.len(),
            "read_percent":config.reads, "writes":trace.iter().filter(|op| op.write).count(),
            "key_count":config.keys, "key_kind":config.key_kind, "value_bytes":config.bytes,
            "shards":matches!(backend, "starshard"|"dashmap").then_some(config.shards),
            "seed":config.seed, "trace_hash":format!("{:016x}", FxBuildHasher.hash_one(trace)),
            "distribution":config.distribution, "access":config.access, "hasher":"FxBuildHasher",
            "worker_cpus":config.worker_cpus,
            "map_defaults":cfg!(feature = "map-defaults"),
            "elapsed_ns":elapsed, "ops_per_second":trace.len() as f64 * 1e9 / elapsed as f64,
            "latency_samples":samples.len(), "p50_ns":percentile(500), "p95_ns":percentile(950),
            "p99_ns":percentile(990), "p999_ns":percentile(999)
        })
    );
}

fn compare<const N: usize>(backend: &str, config: &Config, trace: &[Op]) {
    let ids = 0..config.keys as u64;
    match config.key_kind.as_str() {
        "integer" => run::<_, N>(backend, config, &ids.collect::<Vec<_>>(), trace),
        "short" | "long" => {
            let width = if config.key_kind == "short" { 16 } else { 256 };
            let keys: Vec<_> = ids.map(|i| format!("{i:0width$x}")).collect();
            run::<_, N>(backend, config, &keys, trace);
        }
        _ => panic!("expected integer, short or long"),
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let arg = |i: usize, default: &str| args.get(i).cloned().unwrap_or_else(|| default.to_owned());
    let backend = arg(0, "all");
    let workers = arg(1, "4").parse().unwrap();
    let config = Config {
        workers,
        calls: arg(2, "100000").parse().unwrap(),
        keys: arg(3, "10000").parse().unwrap(),
        reads: arg(4, "80").parse().unwrap(),
        distribution: arg(5, "uniform"),
        access: arg(6, "project"),
        bytes: arg(7, "8").parse().unwrap(),
        key_kind: arg(8, "integer"),
        seed: arg(9, "42").parse().unwrap(),
        shards: arg(10, "64").parse().unwrap(),
        worker_cpus: match args.get(11).map(String::as_str) {
            None => Vec::new(),
            #[cfg(target_os = "linux")]
            Some("pin") => worker_cpus(workers),
            _ => panic!("only Linux accepts the optional pin argument"),
        },
    };
    assert!(
        args.len() <= 12
            && (1..=64).contains(&config.workers)
            && config.calls > 0
            && config.keys > 0
            && config.reads <= 100
    );
    assert!(matches!(config.access.as_str(), "project" | "clone"));
    assert!(
        (2..=starshard::MAX_SHARDS).contains(&config.shards) && config.shards.is_power_of_two()
    );
    let trace = config.trace();
    if backend == "all" && config.workers == 1 {
        // Include the unsynchronized baseline only when it is meaningful.
        dispatch("std", &config, &trace);
    }
    let backends: &[&str] = if backend == "all" {
        &SHARED
    } else {
        &[backend.as_str()]
    };
    for &name in backends {
        dispatch(name, &config, &trace);
    }
}

fn dispatch(name: &str, config: &Config, trace: &[Op]) {
    match config.bytes {
        8 => compare::<1>(name, config, trace),
        64 => compare::<8>(name, config, trace),
        256 => compare::<32>(name, config, trace),
        1024 => compare::<128>(name, config, trace),
        16384 => compare::<2048>(name, config, trace),
        _ => panic!("expected 8, 64, 256, 1024 or 16384 value bytes"),
    }
}
