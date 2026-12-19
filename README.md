# Starshard

[![Build](https://github.com/houseme/starshard/workflows/Build/badge.svg)](https://github.com/houseme/starshard/actions?query=workflow%3ABuild)
[![crates.io](https://img.shields.io/crates/v/starshard.svg)](https://crates.io/crates/starshard)
[![docs.rs](https://docs.rs/starshard/badge.svg)](https://docs.rs/starshard/)
[![License](https://img.shields.io/crates/l/starshard)](./LICENSE-APACHE)
[![Downloads](https://img.shields.io/crates/d/starshard)](https://crates.io/crates/starshard)

English | [简体中文](README_CN.md)

Starshard is a concurrent Rust hash map with synchronous and Tokio APIs. It allocates shards on demand, supports atomic per-key updates and captures consistent snapshots while the shard layout changes.

**2.5.0** reduces work during online resizing, avoids allocating empty shards for conditional misses and protects bulk removals from a failed copy-on-write preparation. See the [changelog](CHANGELOG.md) and [upgrade guide](MIGRATION-1X-TO-2X.md).

[Getting started](#getting-started) · [Operations](#operations) · [Snapshots](#snapshots) · [Resizing](#resizing) · [Eviction](#capacity-eviction) · [Stress tests](#reproducible-stress-runs)

## Getting started

For the 2.5.0 release, use this dependency. When testing an unpublished checkout, use a local `path` dependency instead of the registry version.

```toml
[dependencies]
starshard = "2.5.0"
```

```rust
use starshard::ShardedHashMap;

let counters = ShardedHashMap::<String, u64>::new(64);
let key = String::from("requests");
assert_eq!(counters.get_or_insert_with(key.clone(), || 0), 0);
counters.compute_if_present(&key, |n| Some(*n + 1));
assert_eq!(counters.get_borrowed("requests"), Some(1));
assert_eq!(counters.read_with("requests", |n| *n > 0), Some(true));
```

Cloning the map shares the same data and locks. `get` clones the value. `read_with` lets you compute a result from a borrowed value under the shard read lock. A stored `String` key accepts `&str` queries through `get_borrowed`, `contains_borrowed` and `remove_borrowed`.

### Tokio

Add Tokio directly for the runtime and macros. This configuration also enables timed capacity maintenance.

```toml
[dependencies]
starshard = { version = "2.5.0", features = ["async", "lifecycle"] }
tokio = { version = "1", features = ["macros", "rt", "time"] }
```

```rust
use starshard::AsyncShardedHashMap;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let map = AsyncShardedHashMap::new(16);
    let added = map.batch_insert([(1, 10), (2, 20), (1, 30)]).await;
    assert_eq!(added, 2);
    assert_eq!(map.batch_get(&[1, 3, 1]).await, vec![Some(30), None, Some(30)]);
    assert_eq!(map.batch_remove([1, 1]).await, 1);
}
```

### Feature flags

| Feature | Capabilities |
| --- | --- |
| `rayon` (default) | Parallel collection for large synchronous scans and parallel `IterBuilder` filtering with `lifecycle` |
| `async` | `AsyncShardedHashMap` backed by Tokio read/write locks |
| `serde` | Sync map serialization and deserialization, plus serializable snapshot views |
| `lifecycle` | Operation metrics, allocation statistics, `drain`, capacity policies and maintenance workers |
| `advanced` | Compare-and-swap, transactions, versioned snapshots and, with `async`, replicated writes |
| `full` | All of the above |

For a minimal synchronous build, set `default-features = false`. The async API requires `'static` keys and values. Its access methods are asynchronous, while constructors, `shard_count()`, `rebalance_status()` and `rebalance_telemetry()` are synchronous.

### Choosing a shard count

`new(0)` selects 64 slots. Counts need not be powers of two. The default cap is 262,144. Infallible constructors clamp oversized requests. Use `try_with_shards_and_hasher` or `try_with_shards_and_hasher_capped` to return a `ShardCountError` instead. `with_shards_and_hasher_and_snapshot_mode` combines a custom hasher and a snapshot policy.

`shard_utilization()` reads the fraction of initialized slots as a percentage without locking their data. `shard_stats()` also samples occupancy, empty shards and maximum load. Both describe the active generation. During resizing, `memory_stats()` includes both generations. Tune shard counts using key distribution and contention, since a single hot key still serializes writers.

## Operations

| Goal | Sync | Tokio |
| --- | --- | --- |
| Insert or replace | `insert(k, v)` | `insert(k, v).await` |
| Read or check presence | `get(&k)`, `contains(&k)` | `get(&k).await`, `contains(&k).await` |
| Delete | `remove(&k)` | `remove(&k).await` |
| Initialize once if absent | `get_or_insert_with(k, f)` | `get_or_insert_with(k, f).await` |
| Change or delete if present | `compute_if_present(&k, f)` | `compute_if_present(&k, f).await` |
| Bulk write | `batch_insert(pairs)` | `batch_insert(pairs).await` |
| Read in input order | `batch_get(&keys)` | `batch_get(&keys).await` |
| Bulk delete | `batch_remove(keys)` | `batch_remove(keys).await` |
| Capture a view | `snapshot_view()` | `snapshot_view().await` |

```rust
use starshard::ShardedHashMap;

let map = ShardedHashMap::new(8);
map.entry("jobs").or_insert(0);
map.entry("jobs").and_modify(|n| *n += 1);
assert_eq!(map.get(&"jobs"), Some(1));
```

- An entry variant records what existed when the handle was created. Each mutating method rechecks the key under lock. A chain of calls has no shared lock across methods.
- `compute_if_absent` is an alias for get-or-create. The synchronous `compute_if_present` callback receives `&V` and the async one receives an owned clone. Returning `None` deletes the key.
- User callbacks running under shard locks must avoid reentering the same map, including through a clone. Keep these callbacks short.
- `batch_insert` counts new logical keys and the last value for a duplicate key wins. `batch_remove` counts successful deletions. `batch_get` preserves duplicates and returns `None` for each miss.
- Stable layouts group work by shard. Batches can become visible in parts and cancellation can leave completed work in place. `len()` is an atomic counter that matches the stored key count once writes settle. For a single consistent read across keys, use a snapshot.

## Snapshots

| Mode | Capture cost and reuse |
| --- | --- |
| `Clone` (default) | Build fresh owned snapshots. `snapshot_view()` copies initialized shards. |
| `Cached` | Reuse the materialized `shared_snapshot()` until a write. A view still copies shards. |
| `Cow` | `snapshot_view()` shares shard allocations. A write copies a touched shard if a view retains it. |

```rust
use starshard::{ShardedHashMap, SnapshotMode};

let map = ShardedHashMap::with_snapshot_mode(8, SnapshotMode::Cow);
map.insert(1, String::from("draft"));
let before = map.snapshot_view();
map.insert(1, String::from("ready"));

assert_eq!(before.iter().next().unwrap().1, "draft");
assert_eq!(map.get(&1).as_deref(), Some("ready"));
assert_ne!(before.version(), map.snapshot_view().version());
```

Capture locks the directories and reads shards in order across both generations. Writers may wait for this cut. A Cow view supports borrowed traversal after the locks have been released. Keeping old views alive retains their allocations. Before `clear` or `drain` removes entries, all required Cow copies are prepared. A panic while cloning leaves the contents and data version intact.

`shared_snapshot()` materializes an `Arc<Vec<(K, V)>>`. Cached and Cow hits validate the epoch without acquiring routing. `iter()` returns owned copies, as an iterator for sync and a vector for async. `keys()` and `values()` clone only the requested side. With `advanced`, `cow_snapshot()` also uses the materialized representation. Versions identify changes, and `snapshot_at_version` only returns a matching current version.

With `serde`, a sync map serializes as an object with `shard_count` and `entries`. Deserialization rebuilds the hasher with `S::default()`. Serializing a `SnapshotView` or the async `async_snapshot_serializable().await` wrapper produces an array of key/value pairs. Capture the view first to serialize a Cow snapshot without cloning its entries.

## Resizing

Choose the target shard count explicitly. `rebalance_to(target, RebalanceOptions::default())` stages the replacement under exclusive routing. With `background = true` it advances cooperatively and still waits for completion.

### Manual online migration

```rust
use starshard::{RebalanceOptions, ShardedHashMap};

let map = ShardedHashMap::new(8);
map.batch_insert((0..1_000).map(|k| (k, k)));
map.start_rebalance_online(32).unwrap();
let options = RebalanceOptions {
    batch_size: 64,
    max_pause_ns: 100_000,
    ..Default::default()
};
while map.rebalance_status().state == "migrating" {
    let batch = map.advance_rebalance_with_options(&options);
    assert!(batch.moved_entries <= options.batch_size);
}
assert_eq!(map.len(), 1_000);
assert_eq!(map.shard_count(), 32);
```

During migration, new writes target the active layout. Reads check active shards before falling back to previous shards. Ordinary `remove`, `remove_borrowed` and `batch_remove` delete from the generation holding the key, avoiding promotion and allocation of an empty destination. Batch reads hold directories for bounded groups of keys so cold-shard initialization can progress between groups.

`advance_rebalance(n)` counts source slots. `advance_rebalance_with_options` limits entries with `batch_size` and checks `max_pause_ns` at safe boundaries. Zero disables the time cutoff. Lock waits, shard copies and user code can exceed a requested pause. Check `rebalance_telemetry()` for measured pauses and overruns.

### Supervised workers

```rust
use starshard::{RebalanceOptions, ShardedHashMap};

let map = ShardedHashMap::<u64, u64>::new(8);
map.insert(1, 10);
let handle = map.spawn_rebalance(32, RebalanceOptions::default()).unwrap();
assert!(handle.join().unwrap().completed);
assert_eq!(map.get(&1), Some(10));
```

`pause_rebalance()` and `resume_rebalance()` control advancement. A handle supports `cancel()` and `join()`. Dropping it requests cancellation. An async handle also aborts pending awaits. Entries remain reachable in both generations and a later worker or manual call can resume. Automatic load-based target selection is outside the current API.

## Capacity eviction

Enable `lifecycle`. Choose LRU or LFU with `EvictionConfig`, or FIFO with `EvictionOptions`. Configure either `max_entries` globally or `max_items_per_shard` for each active route. Zero is a valid limit. A weight budget can accompany either limit.

```rust
use starshard::{CapacityPolicy, EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode};
use std::collections::hash_map::RandomState;

let options = EvictionOptions::new(EvictionConfig {
    max_entries: Some(2),
    background_enabled: false,
    ..EvictionConfig::default()
})
.with_policy(CapacityPolicy::Fifo)
.with_memory_budget(1024, |k: &String, v: &Vec<u8>| k.len() + v.len());

let cache = ShardedHashMap::try_with_manual_eviction(
    4, RandomState::new(), SnapshotMode::Clone, options,
).unwrap();
cache.insert("first".into(), vec![1]);
cache.insert("second".into(), vec![2]);
cache.insert("third".into(), vec![3]);
assert_eq!(cache.len(), 2);
assert_eq!(cache.get_borrowed("first"), None);
```

The estimator runs under lock and should give stable weights for unchanged entries. It excludes retained snapshots and allocator overhead. FIFO preserves insertion age on replacement. LRU and LFU use logical access history. Snapshot scans and migration preserve ranking.

- **Scheduling.** `try_with_manual_eviction` requires `background_enabled = false`. Mutations still enforce limits. The sync manual constructor accepts borrowed data. Worker-capable constructors require `'static` data. `try_with_eviction` and `try_with_eviction_options` return startup errors, while `with_eviction` panics on failure.
- **Workers.** With background maintenance enabled, the last external map clone owns the worker lifetime. Async startup requires an entered Tokio runtime with time enabled. `spawn_eviction_task()` starts an explicit worker with cancellation and join support. `eviction_worker_status()` reports its state.
- **Recovery.** In-flight operations, cancellation, panics and resizing may leave pending maintenance. Inspect `eviction_runtime_stats()` and call `enforce_eviction_limits()` or wait for a mutation or tick. `evict(n)` and `evict_lru(n)` target a remaining count and return the number removed.
- **Callbacks.** `set_evict_callback` runs synchronously after map and metadata locks are released. It may reenter the map. Callback panics are isolated and nested dispatch on the same thread is suppressed. `clear_evict_callback` removes the callback.
- **Metrics.** `metrics_snapshot()` and `reset_metrics()` operate on shared per-element counters even without a policy. Counters are sampled individually. Check exact totals after writers stop.

Constructors reject TTL, custom predicates and conflicting count limits. Capacity-managed maps reject replicated writes before applying them.

## Transactions and replication

Enable `advanced` for multi-key writes. Transactions acquire active shard locks in index order followed by previous-generation locks in index order.

```rust
use starshard::{ShardedHashMap, Transaction, TransactionResult};

let map = ShardedHashMap::new(4);
let mut txn = Transaction::new();
txn.write("left", 7);
txn.write("right", 7);
assert!(matches!(map.execute_transaction(txn), TransactionResult::Committed(())));
assert!(map.compare_and_swap(&"left", &7, 8).is_success());
```

`Transaction::read` adds a participating key and returns no data. A panic can leave earlier operations committed. A failed CAS returns the current value, or the proposed value when the key is absent. `lock_profiles()` currently returns no timing samples.

With `async` and `advanced`, configure remote replicas via `try_with_replication`. Both replica count and quorum include the primary. Replicated writes apply locally first. A single timeout covers queueing, local application and fanout. Outstanding calls stay ordered across map clones. Errors or cancellation can leave applied writes in place. Ordinary reads and writes stay local. Replication requires Tokio time support and provides neither consensus nor quorum reads.

## Benchmarks

Run from a checkout. Criterion measures batch timing and throughput. `migration_access` isolates reads and deletes against the previous generation. The contention benchmarks use persistent workers. Additional filters include `concurrent_read_paths`, `concurrent_cached_snapshot`, `snapshot_modes` and `shared_snapshot`.

```bash
cargo bench --locked --bench bench_main -- concurrent_mixed
cargo bench --locked --features async --bench bench_main -- batch_reads
cargo bench --locked --features async --bench bench_main -- batch_mutations
cargo bench --locked --features async --bench bench_main -- migration_access
cargo bench --locked --all-features --bench bench_main -- snapshot_rebuild
```

### Reproducible stress runs

The first three examples take workers, operations per worker, key count, shard count, hot-key percentage and seed. They prefill the map and select operations independently of keys with 80% reads, 10% inserts and 10% removes. The hot percentage selects key zero directly. The remaining requests sample the whole key space. The seed reproduces each worker's schedule, while execution order can vary.

```bash
cargo run --locked --release --example stress_test -- 8 100000 10000 64 0 42
cargo run --locked --release --features async --example stress_test_async -- 8 100000 10000 64 0 42
cargo run --locked --release --example stress_test_mixed -- 16 50000 100 16 90 42
cargo run --locked --release --features advanced --example stress_test_transaction
```

Each mixed run checks returned values, successful insertions and deletions, final length and snapshot uniqueness. JSON throughput includes request generation and in-loop checks. Latency samples cover up to 4,096 calls per worker and include clock overhead. The transaction example checks paired updates during concurrent resizing with opposing write orders.

### Migration diagnostics

The final argument sets the pause budget in nanoseconds. Zero gives repeatable batches of up to 128 entries. Omit it for this driver's 50,000 ns cutoff.

```bash
cargo run --locked --release --features async --example roadmap_ab_bench -- migration sync 16384 1 7 cow 0
cargo run --locked --release --features async --example roadmap_ab_bench -- migration async 16384 1 7 cow 0
```

The driver collects allocation and clone counts in a separate pass. Requested bytes do not measure peak memory. Use identical options and inputs on an idle machine, alternate baseline and candidate in A1/B1/B2/A2 order, and check baseline drift before interpreting timing.

## Validation

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo test --locked --all-features --doc -- --include-ignored
bash scripts/verify_feature_matrix.sh
cargo doc --locked --all-features --no-deps
```

## License

Choose either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
