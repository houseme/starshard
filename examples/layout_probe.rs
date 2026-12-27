//! cargo run --release --features advanced --example layout_probe -- starshard 4 20000 16384 32 64 90 42 off
//! Arguments: starshard|pinned|padded|published, workers, calls per worker, key count,
//! initial slots, final slots, hot-key percent, seed, off|on. Equal slot counts
//! disable migration. Measure with profiling off first. Only Starshard has metrics.
//!
//! The controls exercise the same prefilled 90/10 read/replace trace. Pinned
//! borrows the initial directory. Published clones the current Arc under a
//! short read lock. Both forward one source slot at a time and publish the new
//! directory once under a write lock. No lock-free publication is assumed.
//! These single-resizer integer prototypes omit production metadata, callbacks,
//! panic recovery and coherent snapshots. Compare pinned against published
//! to estimate the combined directory lock and Arc cost on stable layouts.
//! Padded adds 128 bytes between adjacent pinned slots. A timing difference
//! includes footprint and locality effects and cannot prove false sharing.
//! Per-call clocks and record storage are included in throughput. Check overlap
//! before interpreting migration results: P99 covers the full foreground run.

use hashbrown::HashMap;
use rand::{RngExt, SeedableRng, rngs::SmallRng};
use rustc_hash::FxBuildHasher;
use serde_json::{Value, json};
use starshard::{MAX_SHARDS, ShardedHashMap};
use std::hash::BuildHasher;
use std::sync::{Arc, Barrier, OnceLock, RwLock};
use std::time::Instant;

type Slot = OnceLock<RwLock<Option<HashMap<usize, usize, FxBuildHasher>>>>;

struct Directory<const PAD: usize> {
    // A slot is empty until initialized. None inside a lock means forwarded.
    slots: Box<[(Slot, [u8; PAD])]>,
    next: OnceLock<Arc<Self>>,
}

impl<const PAD: usize> Directory<PAD> {
    fn new(count: usize) -> Self {
        Self {
            slots: (0..count).map(|_| (OnceLock::new(), [0; PAD])).collect(),
            next: OnceLock::new(),
        }
    }

    fn access(&self, key: usize, write: Option<usize>) -> Option<usize> {
        let hash = FxBuildHasher.hash_one(key);
        let mut dir = self;
        loop {
            let slot = &dir.slots[(hash % dir.slots.len() as u64) as usize].0;
            if let Some(value) = write {
                let lock = slot.get_or_init(|| RwLock::new(Some(HashMap::default())));
                if let Some(map) = lock.write().unwrap().as_mut() {
                    return map.insert(key, value);
                }
            } else if let Some(map) = slot.get()?.read().unwrap().as_ref() {
                return map.get(&key).copied();
            }
            dir = dir.next.get().expect("destination precedes forwarding");
        }
    }

    // Hold only one old slot and at most one destination lock. Readers on
    // this slot cannot observe the marker until all its entries have moved.
    fn forward(&self, index: usize) {
        let dest = self.next.get().unwrap();
        let slot = self.slots[index].0.get_or_init(|| RwLock::new(None));
        let mut guard = slot.write().unwrap();
        if let Some(table) = guard.take() {
            for (key, value) in table {
                assert_eq!(dest.access(key, Some(value)), None);
            }
        }
    }

    fn contents(&self) -> Vec<(usize, usize)> {
        let mut result = Vec::new();
        for slot in self.slots.iter().filter_map(|(slot, _)| slot.get()) {
            let guard = slot.read().unwrap();
            result.extend(guard.as_ref().unwrap().iter().map(|(&k, &v)| (k, v)));
        }
        result
    }
}

struct Config {
    backend: String,
    workers: usize,
    operations: usize,
    keys: usize,
    from: usize,
    to: usize,
    hot: usize,
    seed: u64,
    profile: bool,
}

impl Config {
    fn parse() -> Self {
        let mut args = std::env::args().skip(1);
        let backend = args.next().unwrap_or_else(|| "starshard".into());
        let [workers, operations, keys, from, to, hot] = [4usize, 20000, 16384, 32, 64, 90]
            .map(|v| args.next().map_or(v, |s| s.parse().unwrap()));
        let seed = args.next().map_or(42, |s| s.parse().unwrap());
        let profile = match args.next().as_deref() {
            None | Some("off") => false,
            Some("on") => true,
            _ => panic!("profile must be off or on"),
        };
        assert!(
            args.next().is_none()
                && matches!(
                    backend.as_str(),
                    "starshard" | "pinned" | "padded" | "published"
                )
        );
        assert!(!profile || (backend == "starshard" && cfg!(feature = "advanced")));
        assert!((1..=MAX_SHARDS).contains(&from) && (1..=MAX_SHARDS).contains(&to));
        assert!(workers > 0 && operations > 0 && keys > 0 && hot <= 100);
        assert!(
            workers
                .checked_mul(operations)
                .and_then(|n| n.checked_add(1))
                .and_then(|n| n.checked_mul(keys))
                .is_some()
        );
        Self {
            backend,
            workers,
            operations,
            keys,
            from,
            to,
            hot,
            seed,
            profile,
        }
    }
}

fn p99(samples: &mut [u128]) -> Option<u128> {
    samples.sort_unstable();
    let rank = (samples.len() * 99).div_ceil(100);
    rank.checked_sub(1).map(|n| samples[n])
}

// Keep observations worker-local and verify replacement history after timing.
fn measure(
    c: &Config,
    access: impl Fn(usize, Option<usize>) -> Option<usize> + Sync,
    resize: impl FnOnce(),
    contents: impl FnOnce() -> Vec<(usize, usize)>,
) -> Value {
    let total = c.workers * c.operations;
    let mut rng = SmallRng::seed_from_u64(c.seed);
    let trace: Vec<_> = (1..=total)
        .map(|n| {
            let key = if rng.random_range(0..100) < c.hot {
                0
            } else {
                rng.random_range(0..c.keys)
            };
            (
                key,
                (rng.random_range(0..10) == 0).then_some(n * c.keys + key),
            )
        })
        .collect();
    let gate = Barrier::new(c.workers + 1);
    let (observations, migration) = std::thread::scope(|scope| {
        let workers: Vec<_> = trace
            .chunks_exact(c.operations)
            .map(|calls| {
                let (gate, access) = (&gate, &access);
                scope.spawn(move || {
                    let mut records = Vec::with_capacity(calls.len());
                    gate.wait();
                    for &(key, write) in calls {
                        let start = Instant::now();
                        let value = access(key, write);
                        let end = Instant::now();
                        records.push((value.expect("lost a prefilled key"), start, end));
                    }
                    records
                })
            })
            .collect();
        gate.wait();
        let migration = (c.from != c.to).then(|| {
            let start = Instant::now();
            resize();
            (start, Instant::now())
        });
        (
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>(),
            migration,
        )
    });
    let start = observations.iter().map(|w| w[0].1).min().unwrap();
    let end = observations
        .iter()
        .map(|w| w.last().unwrap().2)
        .max()
        .unwrap();
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    let mut overlap = 0;
    let mut retired = HashMap::with_hasher(FxBuildHasher);
    for ((_, write), &(value, _, finish)) in trace.iter().zip(observations.iter().flatten()) {
        if write.is_some() {
            assert!(
                retired.insert(value, finish).is_none(),
                "stamp replaced twice"
            );
        }
    }
    for (&(key, write), &(value, begin, finish)) in trace.iter().zip(observations.iter().flatten())
    {
        assert_eq!(value % c.keys, key);
        if value >= c.keys {
            let i = value / c.keys - 1;
            assert_eq!(trace[i], (key, Some(value)));
            assert!(
                observations[i / c.operations][i % c.operations].1 <= finish,
                "observed a future write"
            );
        }
        if migration.is_some_and(|(a, b)| begin < b && finish > a) {
            overlap += 1;
        }
        let elapsed = finish.duration_since(begin).as_nanos();
        if write.is_some() {
            writes.push(elapsed);
        } else {
            assert!(
                retired.get(&value).is_none_or(|&t| begin <= t),
                "stale read"
            );
            reads.push(elapsed);
        }
    }
    // Check that every key has one final, previously issued, unretired stamp.
    // This is a history sanity check, not a full linearizability proof.
    let mut seen = vec![false; c.keys];
    for (key, value) in contents() {
        assert!(!std::mem::replace(&mut seen[key], true), "duplicate key");
        assert!(!retired.contains_key(&value), "retired value resurfaced");
        if key != value {
            assert!(value >= c.keys);
            assert_eq!(trace[value / c.keys - 1], (key, Some(value)));
        }
    }
    assert!(seen.into_iter().all(|b| b), "missing key");
    json!({
        "backend": c.backend, "workers": c.workers, "operations": total, "keys": c.keys,
        "from": c.from, "to": c.to, "hot_percent": c.hot, "seed": c.seed, "profile": c.profile,
        "elapsed_ns": end.duration_since(start).as_nanos(),
        "ops_per_second": total as f64 / end.duration_since(start).as_secs_f64(),
        "migration_ns": migration.map(|(a,b)| b.duration_since(a).as_nanos()),
        "calls_overlapping_migration": overlap, "reads": reads.len(), "writes": writes.len(),
        "read_p99_ns": p99(&mut reads), "write_p99_ns": p99(&mut writes),
    })
}

fn run(c: &Config) -> Value {
    if c.backend == "starshard" {
        let map = ShardedHashMap::new(c.from);
        for key in 0..c.keys {
            assert_eq!(map.insert(key, key), None);
        }
        #[cfg(feature = "advanced")]
        map.enable_profiling(c.profile);
        let mut result = measure(
            c,
            |key, write| match write {
                None => map.get(&key),
                Some(v) => map.insert(key, v),
            },
            || {
                map.start_rebalance_online(c.to).unwrap();
                for _ in 0..c.from {
                    assert_eq!(map.advance_rebalance(1), 1);
                }
                assert!(map.rebalance_telemetry().complete);
            },
            || {
                #[cfg(feature = "advanced")]
                map.enable_profiling(false);
                map.iter().collect()
            },
        );
        result["final_shards"] = json!(map.shard_count());
        #[cfg(feature = "advanced")]
        if c.profile {
            use starshard::{LockAccess, LockTarget};
            let mut sums = [[0u64; 4]; 6];
            for row in map.lock_profile_details() {
                let group = match row.target {
                    LockTarget::Routing => 0,
                    LockTarget::Directory | LockTarget::PreviousDirectory => 1,
                    LockTarget::Shard(_) | LockTarget::PreviousShard(_) => 2,
                };
                let values = &mut sums[group * 2 + usize::from(row.access == LockAccess::Write)];
                values[0] += row.acquisitions;
                values[1] += row.contention_count;
                values[2] += row.total_wait_ns;
                values[3] += row.total_hold_ns;
            }
            #[cfg(feature = "serde")]
            {
                result["wait_breakdown"] = json!(map.lock_wait_breakdown());
            }
            result["locks"] = json!({"rows":["routing_read","routing_write","directory_read","directory_write","shard_read","shard_write"],
                "columns":["acquisitions","contended","wait_ns","hold_ns"],"samples":sums});
        }
        return result;
    }

    if c.backend == "padded" {
        control::<128>(c)
    } else {
        control::<0>(c)
    }
}

fn control<const PAD: usize>(c: &Config) -> Value {
    let initial = Arc::new(Directory::<PAD>::new(c.from));
    for key in 0..c.keys {
        assert_eq!(initial.access(key, Some(key)), None);
    }
    let old = Arc::downgrade(&initial);
    let pinned = (c.backend != "published").then(|| initial.clone());
    let current = RwLock::new(initial);
    let mut result = measure(
        c,
        |key, write| {
            if let Some(dir) = &pinned {
                return dir.access(key, write);
            }
            let dir = current.read().unwrap().clone();
            dir.access(key, write)
        },
        || {
            let dir = current.read().unwrap().clone();
            let dest = dir.next.get_or_init(|| Arc::new(Directory::new(c.to)));
            for index in 0..c.from {
                dir.forward(index);
            }
            *current.write().unwrap() = dest.clone();
        },
        || current.read().unwrap().contents(),
    );
    drop(pinned);
    assert_eq!(old.upgrade().is_none(), c.from != c.to);
    result["final_shards"] = json!(current.read().unwrap().slots.len());
    result["slot_bytes"] = json!(size_of::<(Slot, [u8; PAD])>());
    result
}

fn main() {
    let c = Config::parse();
    let result = run(&c);
    assert_eq!(result["final_shards"], c.to);
    println!("{result}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuming_at_an_already_forwarded_slot_preserves_newer_writes() {
        let old = Directory::<0>::new(19);
        let new = old.next.get_or_init(|| Arc::new(Directory::new(7)));
        old.access(0, Some(0));
        old.forward(0);
        let k = (1usize..100)
            .find(|&k| FxBuildHasher.hash_one(k) % 19 == 0)
            .unwrap();
        assert_eq!(old.access(k, Some(123)), None);
        assert_eq!(old.access(0, Some(9)), Some(0));
        for i in 0..19 {
            old.forward(i);
        }
        assert_eq!(new.access(k, None), Some(123));
        assert_eq!(new.access(0, None), Some(9));
        assert_eq!(new.contents().len(), 2);
    }

    #[test]
    fn replacement_histories_survive_growth_shrink_and_stable_layouts() {
        for backend in ["starshard", "pinned", "padded", "published"] {
            for to in [3, 7, 19] {
                let c = Config {
                    backend: backend.into(),
                    workers: 4,
                    operations: 2000,
                    keys: 512,
                    from: 7,
                    to,
                    hot: 90,
                    seed: 42,
                    profile: backend == "starshard" && cfg!(feature = "advanced"),
                };
                assert_eq!(run(&c)["final_shards"], to);
            }
        }
    }
}
