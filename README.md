# Starshard

[![Build](https://github.com/houseme/starshard/workflows/Build/badge.svg)](https://github.com/houseme/starshard/actions?query=workflow%3ABuild)
[![crates.io](https://img.shields.io/crates/v/starshard.svg)](https://crates.io/crates/starshard)
[![docs.rs](https://docs.rs/starshard/badge.svg)](https://docs.rs/starshard/)
[![License](https://img.shields.io/crates/l/starshard)](./LICENSE-APACHE)
[![Downloads](https://img.shields.io/crates/d/starshard)](https://crates.io/crates/starshard)

English | [简体中文](README_CN.md)

Starshard is a concurrent Rust hash map with synchronous and Tokio APIs. It allocates shards on demand, supports atomic per-key updates and captures consistent snapshots while the shard layout changes.

**2.5.0** reduces work during online resizing, avoids allocating empty shards for conditional misses and protects bulk removals from a failed copy-on-write preparation. See the [changelog](CHANGELOG.md) and [upgrade guide](MIGRATION-1X-TO-2X.md).

[Getting started](#getting-started) · [Operations](#operations) · [Snapshots](#snapshots) · [Resizing](#resizing) · [Eviction](#capacity-eviction) · [Stress tests](#reproducible-stress-runs) · [Roadmap](ROADMAP.md)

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

The table describes the development checkout. Use a local path dependency for changes since 2.5.0.

| Feature | Capabilities |
| --- | --- |
| `rayon` (default) | Parallel collection for large synchronous scans and parallel `IterBuilder` filtering with `lifecycle` |
| `async` | `AsyncShardedHashMap` backed by Tokio read/write locks |
| `serde` | Sync map serialization and deserialization, plus serializable snapshot views |
| `lifecycle` | Operation metrics, allocation statistics, `drain`, capacity policies, maintenance workers and separate TTL maps |
| `advanced` | Compare-and-swap, transactions, versioned snapshots, lock timing, resize advice and, with `async`, replicated writes |
| `persistence` | Versioned JSON checkpoints and a synchronized mutation log. Enables `serde` and `serde_json` |
| `full` | All of the above |

For a minimal synchronous build, set `default-features = false`. The async API requires `'static` keys and values. Immediate access methods are synchronous, as are constructors, `shard_count()`, `rebalance_status()` and `rebalance_telemetry()`.

### Choosing a shard count

`new(0)` selects 64 slots. Counts need not be powers of two. The default cap is 262,144. Infallible constructors clamp oversized requests. Use `try_with_shards_and_hasher` or `try_with_shards_and_hasher_capped` to return a `ShardCountError` instead. `with_shards_and_hasher_and_snapshot_mode` combines a custom hasher and a snapshot policy.

`shard_utilization()` reads the fraction of initialized slots as a percentage without locking their data. `shard_stats()` also samples occupancy, empty shards and maximum load. Both describe the active generation. During resizing, `memory_stats()` includes both generations. Tune shard counts using key distribution and contention, since a single hot key still serializes writers.

On the development branch, shard selection still uses the remainder of the original hash. Inside each shard the table folds higher bits into the bucket index, reducing clustering for power-of-two shard counts. Iteration order may change. Stored formats are unchanged.

On Linux, ordinary synchronous reads and inserts can reach a warm shard directly. The index covers the first `min(shard_count, 64)` slots at first use. One atomic load checks both the layout and routing flags. Under the data lock, the expected shard count must match the entire routing word, including clear publication and profiling flags. Up to 64 initialized lock handles can stay allocated for the lifetime of the map. Resizing detaches their old tables, waits for in-flight operations and may allocate replacement locks. Other slots and platforms use a lazy directory with 16 striped reader locks. A busy stripe falls back to normal routing. A warm read uses a mask for power-of-two shard counts and a full-width remainder otherwise. Layout changes wait for users of the old directory to finish. Synchronous data shards use `parking_lot` and separate the lock counter from table metadata while preserving recovery after a writer panic. Allow for extra space per initialized shard and a slot index even in sparse maps. Measure throughput, P99 and memory with your key distribution.

In the default `Clone` mode, synchronous point writes accumulate version changes in directory stripes. Snapshot capture sums the counters with all data shards pinned. Resizing and clearing preserve the counters. `Cached` and `Cow` still validate the cache against one version counter.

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

- An entry variant records what existed when the handle was created. Each mutating method rechecks the key under lock. A chain of calls has no shared lock across methods. In this checkout, `OccupiedEntry::remove_entry()` and its Tokio counterpart return the key stored at removal time, which can differ from the lookup key even when both compare equal.
- `compute_if_absent` is an alias for get-or-create. The synchronous `compute_if_present` callback receives `&V` and the async one receives an owned clone. Returning `None` deletes the key.
- User callbacks running under shard locks must avoid reentering the same map, including through a clone. Keep these callbacks short.
- `batch_insert` counts new logical keys and the last value for a duplicate key wins. `batch_remove` counts successful deletions. `batch_get` preserves duplicates and returns `None` for each miss.
- Stable layouts group work by shard. Batches can become visible in parts and cancellation can leave completed work in place. `len()` is an atomic counter that matches the stored key count once writes settle. For a single consistent read across keys, use a snapshot.

### Immediate access and atomic edits

```rust
use starshard::{ShardedHashMap, SnapshotMode};

let jobs = ShardedHashMap::with_snapshot_mode(8, SnapshotMode::Cow);
jobs.insert(String::from("queued"), 2_u64);
let before = jobs.snapshot_view();
assert_eq!(jobs.update_with("queued", |n| { *n += 1; *n }), Some(3));
assert_eq!(jobs.try_get("queued"), Ok(Some(3)));
assert_eq!(jobs.try_insert("extra".into(), 4), Ok(None));
assert_eq!(jobs.try_remove("extra"), Ok(Some(4)));
assert_eq!(before.batch_get(["queued", "unknown"]), [Some(&2), None]);
let after = jobs.snapshot_view();
assert_eq!(before.diff(&after).count(), 1);
assert_eq!(jobs.remove_if("queued", |_, n| *n == 3), Some(("queued".into(), 3)));
```

Both map types return `Err(WouldBlock)` immediately if a required read lock is unavailable. A miss returns `Ok(None)`. `try_get` and `try_read_with` are synchronous on both maps. The latter borrows the value for a short callback. Use `.await` for Tokio updates and conditional removals. An update callback runs once on a hit and may leave partial changes if it panics. Do not reenter the map from a callback.

Call `try_insert(key, value)` and `try_remove(&key)` synchronously on either map. Contention returns the original `Err((key, value))` on insert and `Err(WouldBlock)` on removal. Success returns the previous value inside `Ok`, or `Ok(None)` when absent. Tokio also provides `get_timeout`, `insert_timeout` and `remove_timeout`. Append a `Duration` and use `.await` with a time driver. Timeout returns the same errors as contention. Dropping the future drops its inputs. The budget covers Tokio lock waits. Synchronous user code and policy bookkeeping cannot be preempted. Immediate and timed mutations update weights on commit and can exceed limits until an ordinary mutation, worker or explicit `enforce_eviction_limits()` runs.

On either map, `try_entry` runs a synchronous decision under the write lock. Return `Keep`, `Set` or `Remove` along with an application result. If busy, it returns `Err((key, decide))` with the uncalled closure for retry. Keep the closure short, never reenter the map, and do not await. Capacity sweeps are deferred as with `try_insert`.

```rust
use starshard::{EntryAction, ShardedHashMap};

let jobs = ShardedHashMap::<u64, u32>::new(8);
let result = jobs.try_entry(42, |old| {
    let count = old.copied().unwrap_or(0);
    if count >= 3 {
        (EntryAction::Keep, false)
    } else {
        (EntryAction::Set(count + 1), true)
    }
});
assert_eq!(result.ok(), Some(true));
```

Linux direct reads use the normal shard read lock. A striped read holds its directory stripe while probing the shard. On macOS it spins once and retries, then yields once before waiting on a busy shard. On other systems it makes up to three spin retries before waiting. Immediate reads never yield. Tokio falls back to ordinary routing on contention. Both maps use ordinary routing for migration, profiling and configured eviction. Use `batch_read_with` for projections and `batch_update_with` for in-place edits. String maps can take `&[&str]` through `batch_read_borrowed` and `batch_update_borrowed`. Results and duplicate-key edits preserve input order. Keep callbacks short and non-reentrant. Edits can be visible across shards in parts.

`with_capacity(entries, shards)` starts with lazy per-shard hints. `try_reserve(additional)` spreads the requested headroom across active slots. Skew can still trigger growth. `shrink_to_fit()` skips tables retained by Cow views. Reserve and shrink are asynchronous on the Tokio map.

### Coalescing concurrent misses

```rust
use starshard::loading::LoadingMap;

# tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
let cache = LoadingMap::<u64, String, std::io::Error>::new(8, 16);
let value = cache.try_get_with_async(42, async { Ok("ready".to_owned()) }).await.unwrap();
assert_eq!(value.as_str(), "ready");
# });
```

Use `try_get_with` for blocking callers. Both APIs share the same reservations. Only the leader polls the async initializer. Explicit inserts and removals invalidate stale loads. Cancelling the leader wakes waiters with `LoadError::Cancelled`. Wrap the call in a Tokio timeout if needed. The limit applies to distinct active loads, including superseded initializers that have not exited. The plain `LoadingMap::new` constructor leaves residency unbounded.

Use `try_get_with_source` or `try_get_with_source_async` for per-call attribution. A success is a resident `Hit`, a value `Loaded` by this caller or a `Shared` result from another caller. A load can succeed without admission. `invalidate_all()` clears physical residents and supersedes registered loads. Waiters receive `Invalidated`. Running initializers keep their permits until exit. Notifications run after unlocking, when new entries may already exist.

With `lifecycle`, `try_with_cache` shares residency across sync and Tokio loaders. Reads refresh time-to-idle up to the original TTL. Set `admission_width` to `None` to disable the frequency sketch. Under pressure, a new load must beat each required victim. A rejected load still returns the same value to its callers and increments `cache_stats().unwrap().rejected`. Explicit writes bypass admission. Removal and replacement invalidate earlier loads. Use `clean_expired` for periodic cleanup and `set_removal_callback` for after-unlock notifications. Registration and residency use synchronous locks. No data lock spans a loader.

Before sharing a bounded loading cache, use `set_expiry` to choose the hard lifetime of future writes and successful loads by key and value. The callback runs outside locks. Existing deadlines stay intact and idle resets respect the selected limit. `Duration::ZERO` shares a load without retaining it. On loading caches and both TTL maps, `peek` checks visibility without renewing, promoting or reclaiming a record.

With a weight budget and admission enabled, sketches of at least 256 columns track recently rejected loads. A burst of repeated rejections resets frequency history so a new hot set can compete. This leaves resident values, deadlines and weight limits intact. The extra bitmap takes 512 bytes at width 4,096. False positives can age history early, so check both scan and hot-set hit rates.

```rust
use starshard::{EvictionConfig, EvictionOptions, loading::{CacheConfig, LoadingMap}};
use std::time::Duration;

let config = CacheConfig {
    capacity: EvictionOptions::new(EvictionConfig {
        max_entries: Some(1_024),
        background_enabled: false,
        ..Default::default()
    }),
    ttl: Duration::from_secs(600),
    time_to_idle: Some(Duration::from_secs(60)),
    admission_width: Some(4_096),
};
let mut cache = LoadingMap::<u64, String, ()>::try_with_cache(8, 16, config).unwrap();
cache.set_expiry(|_, value| {
    if value.is_empty() { Duration::ZERO } else { Duration::from_secs(300) }
}).unwrap();
let (value, source) = cache.try_get_with_source(42, || Ok("ready".to_owned())).unwrap();
assert_eq!(source, starshard::loading::LoadSource::Loaded);
assert_eq!(cache.peek(&42).as_deref(), Some(value.as_ref()));
assert_eq!(cache.cache_stats().unwrap().entries, 1);
assert_eq!(cache.cache_metadata().unwrap().entries, 1);
assert_eq!(cache.invalidate_all(), 1);
```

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

`shared_snapshot()` materializes an `Arc<Vec<(K, V)>>`. Cached and Cow hits validate the epoch without acquiring routing. `iter()` returns owned copies, as an iterator for sync and a vector for async. `keys()` and `values()` clone only the requested side. With `advanced`, `cow_snapshot()` also uses the materialized representation. After mutations, `release_stale_snapshot()` drops the map’s stale cache reference without rebuilding it. Previously returned views remain valid. Versions identify changes, and `snapshot_at_version` only returns a matching current version.

With `serde`, a sync map serializes as an object with `shard_count` and `entries`. Deserialization rebuilds the hasher with `S::default()`. Serializing a `SnapshotView` or the async `async_snapshot_serializable().await` wrapper produces an array of key/value pairs. Capture the view first to serialize a Cow snapshot without cloning its entries.

A view supports borrowed `get`, `contains`, `keys`, `values`, ordered `batch_get` and lazy `diff`. Lookups check at most one shard in each generation without live map locks. `capacity()` sums held table slots. `older.additional_capacity(&newer)` excludes allocations shared with the newer view. These counts exclude key and value heap storage.

Use `latest.retained_stats([&first, &second], |_, value| value.len())` to count extra tables, entries, capacity and estimated weight across older views. Each physical table counts once, excluding tables held by the reference view. The estimator decides how to account for sharing inside values.

## Resizing

Choose the target shard count explicitly. `rebalance_to(target, RebalanceOptions::default())` stages the replacement under exclusive routing. With `background = true` it advances cooperatively and still waits for completion.

The development branch also supports shared routing while resizing in the caller. `RebalanceMode::Shared` always advances in batches, resuming and finishing an existing migration before reaching the requested layout. `moved_entries` counts moves made by this call, excluding other assistants and foreground promotions. On Tokio, append `.await`. Cancellation leaves the migration resumable. `Exclusive` preserves the options of `rebalance_to`.

```rust
use starshard::{RebalanceMode, RebalanceOptions, ShardedHashMap};

let map = ShardedHashMap::new(8);
map.insert(42, 7);
let report = map.rebalance_to_with_mode(
    16,
    RebalanceOptions { batch_size: 128, ..Default::default() },
    RebalanceMode::Shared,
).unwrap();
assert_eq!(report.to_shards, 16);
assert_eq!(map.get(&42), Some(7));
```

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

During migration, new writes target the active layout. On Linux, ordinary synchronous point operations skip the invalidated directory stripes while migration is active. Reads check active shards before falling back to previous shards. During a synchronous fallback read, the previous directory stays read-locked through the projection so the operation can borrow the source handle. Keep the callback short and non-reentrant. Ordinary `remove`, `remove_borrowed` and `batch_remove` delete from the generation holding the key, avoiding promotion and allocation of an empty destination. Batch reads hold directories for bounded groups of keys so cold-shard initialization can progress between groups.

For read-heavy layouts, `publish_read_directory()` atomically publishes an immutable copy of active shard handles under the routing lock. Point reads bypass the directory lock for those slots and still observe live data. Cold slots use normal lookup until republished. Layout replacement invalidates the copy. Call `release_read_directory()` to release it earlier. Both methods use `.await` on Tokio.

During synchronous migration, a foreground promotion that reaches an unallocated table requests its estimated share of the live entries under the destination lock. This can allocate space earlier and avoids repeated copies as later batches fill the table. Migration time budgets are cooperative. Allocations, user code and lock waits can exceed it.

During an online resize, synchronous inserts and batch inserts probe the destination once when it has spare capacity and no retained Cow view. If the source holds the key, the operation moves the stored key and writes the new value directly. Full or shared tables keep their staged growth and copy-on-write paths.

Synchronous shared migration releases the source and destination locks after at most 4 keys per run without a time budget, or 16 keys with a budget. Both modes still respect the overall batch size. In timed shared runs, both sync and Tokio reuse writable tables while the two shard locks are held if no snapshot shares either table. Cancellation and time budgets are still checked between keys.

For manual progress, `advance_rebalance_shared(&options)` moves keys under shared routing. Each move locks its destination and rechecks the source, skipping keys already deleted or promoted. Subsequent calls retire empty slots under exclusive routing. Repeat until complete and resume first if paused. Reported intervals include shared work and cannot be interpreted as global pauses.

Use `spawn_rebalance_with_mode(target, options, RebalanceMode::Shared)` or `AutoScaler::set_rebalance_mode` for shared workers. Exclusive batches remain the default. `rebalance_timings()` separates routing waits, shared work including data-lock waits, and exclusive holds. Shared moves report zero for `last_pause_ns`.

`advance_rebalance(n)` counts source slots. `advance_rebalance_with_options` limits entries with `batch_size` and checks `max_pause_ns` at safe boundaries. Zero disables the time cutoff. Lock waits, shard copies and user code can exceed a requested pause. Check `rebalance_telemetry()` for measured pauses and overruns. Progress is published at batch boundaries, including completed moves on cancellation or unwind.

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

For scans interleaved with a small hot set, try `EvictionOptions::new(config).with_lru_reuse_window(2048)`. After a second access, LRU ranks the entry as if its last access occurred 2,048 policy events later. A new hit refreshes this advantage. Longer windows can delay adaptation to a new hot set. Zero preserves the default. This option leaves FIFO, LFU, entry limits and weight budgets unchanged.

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

- **Scheduling.** `try_with_manual_eviction` requires `background_enabled = false`. Ordinary mutations still enforce limits. The sync manual constructor accepts borrowed data. Worker-capable constructors require `'static` data. `try_with_eviction` and `try_with_eviction_options` return startup errors, while `with_eviction` panics on failure.
- **Workers.** With background maintenance enabled, the last external map clone owns the worker lifetime. Async startup requires an entered Tokio runtime with time enabled. `spawn_eviction_task()` starts an explicit worker with cancellation and join support. `eviction_worker_status()` reports its state.
- **Recovery.** In-flight operations, cancellation, panics and resizing may leave pending maintenance. Inspect `eviction_runtime_stats()` and call `enforce_eviction_limits()` or wait for a mutation or tick. `evict(n)` and `evict_lru(n)` target a remaining count and return the number removed.
- **Callbacks.** `set_evict_callback` runs synchronously after map and metadata locks are released. It may reenter the map. Callback panics are isolated and nested dispatch on the same thread is suppressed. `clear_evict_callback` removes the callback.
- **Metrics.** `metrics_snapshot()` and `reset_metrics()` operate on shared per-element counters even without a policy. Counters are sampled individually. Check exact totals after writers stop.

Ordinary sharded map constructors reject legacy TTL settings, custom predicates and conflicting count limits. Capacity-managed maps reject replicated writes before applying them.

### Combining TTL and capacity limits

Both TTL maps provide `clear` to remove timers and reset admission history. The count includes expired records, and listeners distinguish expiration from explicit removal. `metadata()` and the loading cache's `cache_metadata()` report table allocations, timer and policy record layouts, and sketch storage separately. Measure tree slack, heap payloads and allocator overhead separately.

`ttl::TtlMap` and `ttl::AsyncTtlMap` accept manual capacity options with a TTL on each write. Global limits use a shared policy index. Writers lock the target, then reacquire the necessary expiry and victim slots in order and recheck the plan. A large expiry wave can still touch every shard. Expiration precedes capacity selection. Use `set_removal_callback` to receive `Expired`, `Capacity` or `Explicit` after unlocking. `ttl_stats()` reports these counts and physical occupancy including pending expirations. Each removal advances the version once. Replacing a live value counts as a write. Sliding renewal keeps the content version. A zero TTL retires the record immediately.

```rust
use starshard::{EvictionConfig, EvictionOptions, ttl::TtlMap};
use std::time::Duration;

let limits = EvictionOptions::new(EvictionConfig {
    max_entries: Some(2),
    background_enabled: false,
    ..Default::default()
}).with_memory_budget(4, |_: &u64, value: &String| value.len());
let cache = TtlMap::try_with_eviction(4, limits).unwrap();
let ttl = Duration::from_secs(60);
cache.insert(1, "one".to_owned(), ttl).unwrap();
cache.insert(2, "two".to_owned(), ttl).unwrap();
assert_eq!(cache.ttl_stats().evicted, 1);
assert_eq!(cache.metadata().entries, 1);
assert_eq!(cache.get_and_refresh(&2, ttl).unwrap().as_deref(), Some("two"));
```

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

`Transaction::read` adds a participating key and returns no data. A panic can leave earlier operations committed. A failed CAS returns the current value, or the proposed value when the key is absent.

With `async` and `advanced`, configure remote replicas via `try_with_replication`. Both replica count and quorum include the primary. Replicated writes apply locally first. A single timeout covers queueing, local application and fanout. Outstanding calls stay ordered across map clones. Errors or cancellation can leave applied writes in place. Ordinary reads and writes stay local. Replication requires Tokio time support and provides neither consensus nor quorum reads.

## Diagnostics and optional controllers

```rust
use starshard::{ShardedHashMap, autoscale::{AutoScaler, ScaleSample}};
use std::time::Instant;

let map = ShardedHashMap::new(32);
map.enable_profiling(true);
map.insert(1, 10);
assert!(map.lock_profile_details().iter().any(|s| s.acquisitions > 0));
map.enable_profiling(false);
let mut scaler = AutoScaler::new(map.clone(), Default::default())?;
let report = scaler.tick(ScaleSample {
    now: Instant::now(), memory_bytes: 0, single_hot_key: false,
})?;
assert!(report.worker.is_none());
# Ok::<(), Box<dyn std::error::Error>>(())
```

`lock_wait_breakdown()` groups by generation, lock class and access in at most 20 rows. Successful waits are classified as immediate, contended or budget-only. Cancellation and collector recording costs are reported separately. Waits include scheduling delays and nested holds overlap.

Lock timing is off by default. `lock_profiles()` summarizes the current active shards. `lock_profile_details()` splits the last two generations by target and access, including wait, hold, cancellation and poison recovery. Tokio counts waits with budget remaining as contention. Waits observed only when the task exhausted its cooperative budget appear separately in `budget_exhausted`. They can include both scheduling and lock delays. Disable to keep completed samples, or use `reset_lock_profiles()` to discard them and ignore older in-flight samples. Instrumentation itself costs time. Internal eviction and replication locks are outside this scope.

Drive `AutoScaler::tick` periodically from your application. Supply current memory usage and a single-hot-key signal. Stable and shrinking layouts use atomic occupancy samples. Only growth candidates with multiple shards scan shard loads for skew. Advice is the default. Call `set_enabled(true)` to allow workers, then retain and join each returned handle. Directory admission checks estimated headroom. Copies during migration can use more memory.

- With `lifecycle`, use `ttl::TtlMap` or `ttl::AsyncTtlMap` for expiration. Their layout is fixed. Reads and snapshots hide expired items immediately. Use `get_and_refresh` for sliding expiry and call `clean_expired(budget)` periodically to reclaim space. A zero count may only mean the scanned slots were idle. Snapshot visibility depends on both version and capture time.
- With `persistence`, open a dedicated, trusted local directory with `persistence::DurableMap::create` or `open`. This blocking adapter synchronizes each log append before acknowledging it. Keep a stable, JSON-round-trippable schema. `checkpoint()` compacts the log. After an ambiguous write, stop and reopen to check the sequence. If you store the last acknowledged sequence independently, `open_at_least(dir, sequence)` rejects an intact but older log. `repair_incomplete_tail_at_least` checks the same minimum before truncating. Equal sequence numbers cannot distinguish two different histories. See the [recovery contract](src/persistence.rs).
- With `persistence`, `async` and `advanced`, `DurableReplica::recover(store).await` returns an in-memory primary and a local disk follower. Only replicated operations enter the log. A successful replicated call requires both acknowledgements. A timeout may leave the append in flight. Quiesce writers and reconcile the disk watermark before resuming.

With `serde`, serialize metric snapshots, lock details and rebalance telemetry directly. Process-local instants are omitted. Call `set_copy_bytes_per_entry` on the scaler to include estimated temporary copying in memory admission.

`DurableMap::commit_batch` synchronizes a sequence of `persistence::Change` operations in one log flush. An interrupted batch can recover a complete prefix. `set_log_limit` caps mutation bytes for the current handle and triggers checkpoint compaction as needed. Reapply it on reopen. Snapshot and staging space are additional.

### Incremental checkpoints and automatic group commit

`checkpoint_incremental()` opts into format 2. It writes nonempty shards once and reuses unchanged files. Quiesce writers and copy the entire directory, including referenced `.part` files. Older readers reject format 2. Call `checkpoint()` before downgrading to return to single-file format 1. Automatic compaction preserves the selected format.

`into_group_commit` bounds group size and collection time. `submit` can block for queue space. Wait for the receipt before acknowledging success. Tokio callers can use `commit_async`. Abandoning a receipt never cancels a queued write. Validation errors reject the collected group. After ambiguous I/O reopen and reconcile the sequence. `finish()` drains and returns the store.

```no_run
use starshard::persistence::{Change, DurableMap};
use std::time::Duration;

# fn main() -> std::io::Result<()> {
let mut store = DurableMap::<u64, String>::open("store")?;
store.checkpoint_incremental()?;
let writer = store.into_group_commit(64, Duration::from_millis(2))?;
let receipt = writer.submit(Change::Insert(42, "ready".to_owned()))?;
let ack = receipt.wait()?;
let mut store = writer.finish()?;
assert!(store.sequence()? >= ack.sequence);
let stats = store.checkpoint_incremental()?;
assert_eq!(stats.sequence, store.sequence()?);
# Ok(())
# }
```

## Benchmarks

For migration P99, append a positive repeat count after `shared` or `exclusive` in [tail_bench](examples/tail_bench.rs). With multiple runs, it pools foreground samples, reports median migration time and keeps each trial. The [soak runner](scripts/run_release_soak.sh) checks process exit and cleanup and records RSS separately.

The [development measurements](ROADMAP_VALIDATION.md) cover DashMap, disabled Tokio diagnostics, weighted hit rates and a small Linux host. With sampling disabled, Tokio point operations check a shared routing flag. TRACE spans and `advanced` lock profiling have independent switches.

The [comparison workspace](compare/README.md) isolates competitor dependencies. The [approved plan](docs/ROADMAP-2.6-2.9.md) describes workload parity and release criteria.

Run from a checkout. Criterion measures batch timing and throughput. `migration_access` isolates reads and deletes against the previous generation. The contention benchmarks use persistent workers. Additional filters include `concurrent_read_paths`, `concurrent_cached_snapshot`, `snapshot_modes` and `shared_snapshot`.

```bash
cargo bench --locked --bench bench_main -- concurrent_mixed
cargo bench --locked --features async --bench bench_main -- batch_reads
cargo bench --locked --features async --bench bench_main -- batch_mutations
cargo bench --locked --features async --bench bench_main -- migration_access
cargo bench --locked --all-features --bench bench_main -- snapshot_rebuild
cargo bench --locked --all-features --bench bench_main -- global_trim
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

### Batch reads during resizing

Append a read width and a resize interval to any mixed run. Width 1 keeps scalar reads. Widths of 3 or more reserve the last two positions for a permanent hit and a permanent miss. Inserts and removes still operate on one key. A positive interval makes worker zero advance one source slot every N calls, starting at call zero and alternating between adjacent shard counts. Zero disables resizing. The final drain of pending migration work runs outside timing.

```bash
cargo run --locked --release --all-features --example stress_test -- 8 10000 4096 127 0 99 64 40
cargo run --locked --release --all-features --example stress_test_async -- 8 10000 4096 127 0 99 64 40
```

`operations` and latency samples count foreground calls. `key_operations` counts all positions plus single-key writes. `hits` counts positions among `read_probes`. Throughput includes in-loop migration work. See the [measurement plan](ROADMAP.md) for comparison criteria.

For allocation counts, the arguments after the backend are resident entries, iterations, samples, snapshot mode, batch width and shards. Every fourth position misses. The counter pass covers 16 batches. Divide `allocation_calls` by `counter_operations` to obtain calls per batch.

```bash
cargo run --locked --release --features async --example roadmap_ab_bench -- batch-read sync 1024 1024 7 cow 1024 64
cargo run --locked --release --features async --example roadmap_ab_bench -- batch-read async 1024 1024 7 cow 1024 64
```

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
