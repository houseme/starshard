#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(missing_docs)]
#![doc = r#"
Starshard: a high-performance, lazily sharded concurrent HashMap.

Features
---------
- `async`: enables `AsyncShardedHashMap` backed by `tokio::sync::RwLock`.
- `rayon`: enables parallel large synchronous snapshots and optional iterator-builder filtering.
- `serde` serializes views and supports sync map round trips.
- `lifecycle` adds capacity policies, maintenance workers, TTL maps, metrics and drain.
- `advanced` adds transactions, CAS, versioned snapshots, lock timing, scaling and optional async replication.
- `persistence` adds a blocking durable map with versioned checkpoints and ordered recovery.
- `full` enables all of these features.

Serde Semantics
---------------
`ShardedHashMap`:
- Serialized form: { shard_count: usize, entries: Vec<(K,V)> }.
- Hasher state is *not* preserved; deserialization rebuilds with `S::default()`.
- Requires `K: Eq + Hash + Clone + Send + Sync + Serialize + Deserialize`, `V: Clone + Send + Sync + Serialize + Deserialize`,
  `S: BuildHasher + Clone + Send + Sync + Default`.

`AsyncShardedHashMap`:
- No direct `Serialize`/`Deserialize` (locks need `await`).
- Use `async_snapshot_serializable().await` to obtain a snapshot wrapper implementing `Serialize`.
- To rebuild: create a new async map, then bulk insert entries.

Design Goals
-------------
1. Minimize contention via sharding (coarse dynamic set of RwLocks).
2. Lazy shard materialization to reduce cold-start memory (slots are `None` until touched).
3. O(1) (amortized) length via atomic counter (fast cloning, no full scan).
4. Parallel iteration using `rayon` if enabled (snapshots each shard then flattens).
5. Async version mirrors sync semantics with cancellation-safe mutation accounting.
6. Predictable memory layout leveraging `hashbrown::HashMap` and user-supplied hasher.

Consistency Model
------------------
- Per-shard operations are linearizable with respect to that shard.
- Snapshot rebuilds serialize behind a dedicated gate, pin directories with shared
  routing, and acquire all shard read locks in order. This preserves a global view
  across both generations while permitting ordinary reads subject to lock fairness.
  Writers and topology changes wait for the corresponding snapshot locks.
- Cow `snapshot_view()` shares immutable shard allocations at that capture point.
  Borrowed traversal and later materialization run after map locks are released.
  Writes copy a shard while an external view still retains its allocation.
- Supervised rebalance workers migrate caller-selected shard layouts in bounded
  entry batches. Time budgets are checked at safe commit boundaries, and telemetry
  records user-operation or lock-wait overruns. Cancellation retains reachable data
  in both generations so another worker or manual caller can resume.
- `len()` reflects committed length changes. In-flight mutations may not yet be reflected;
  after all operations complete it matches the number of stored logical keys.

Thread / Task Safety
---------------------
- Each shard uses a parking_lot or Tokio read/write lock.
- Routed operations pin the layout. Direct Linux point operations recheck the layout
  under the shard lock before accessing the table.
- Multiple shard locks follow active-before-previous generation order, with ascending
  indices for transactions. Callbacks under shard locks must not reenter the
  map. Eviction notifications run after those locks are released.
- Mutation metadata is published before shard write locks are released; batches
  aggregate length and version updates per touched shard, including during unwind.
- `Clone` bounds on `K`,`V` needed for iteration snapshot flattening.

Performance Notes (Indicative, not guaranteed)
-----------------------------------------------
- Read-heavy sync workloads: sharding reduces write interference vs a single map + RwLock.
- Large synchronous scans may use Rayon; gains depend on workload and need measurement.
- Lazy shards allocate storage only for initialized slots; read misses do not initialize them.

Hasher Choice
--------------
- Default `FxBuildHasher`: speed oriented (non-cryptographic).
- For DoS / adversarial key defense use: `std::collections::hash_map::RandomState`.
  Example:
  ```
  use starshard::ShardedHashMap;
  use std::collections::hash_map::RandomState;
  let map: ShardedHashMap<String, u64, RandomState> =
      ShardedHashMap::with_shards_and_hasher(128, RandomState::default());
  ```

Limitations
------------
- Supports stop-the-world shard rebalancing via `rebalance_to(...)` and online incremental migration via
  `start_rebalance_online(...)` + `advance_rebalance(...)`.
- TTL maps support optional capacity limits and explicit cleanup. No TTL worker starts automatically.
- Immediate and timed mutations leave global capacity maintenance pending.
  Use ordinary writes, a worker or explicit maintenance to enforce limits.
- Iteration allocates temporary vectors proportional to initialized shards (to snapshot).
- Not lock-free; large writer pressure can still cause convoying on hot shards.

Online migration
----------------
- The caller selects the destination shard count. Reads check the active
  generation first. Ordinary removals delete directly from the owning shard.
- `advance_rebalance(n)` limits source slots. Use `advance_rebalance_with_options`
  for entry and cooperative time budgets, or `spawn_rebalance` for a worker.
- A retained Cow view keeps old shard allocations alive. Clear and drain
  prepare every required copy before the first committed removal.

Examples
---------
Sync (default features):
```
use starshard::ShardedHashMap;
use rustc_hash::FxBuildHasher;

let map: ShardedHashMap<String, i32, FxBuildHasher> = ShardedHashMap::new(64);
map.insert("a".into(), 1);
assert_eq!(map.get(&"a".into()), Some(1));
assert_eq!(map.len(), 1);
```

Async (enable `async` feature):
```ignore
#[cfg(feature = "async")]
#[tokio::main]
async fn main() {
    use starshard::AsyncShardedHashMap;
    let map: AsyncShardedHashMap<String, i32> = AsyncShardedHashMap::new(64);
    map.insert("k".into(), 7).await;
    assert_eq!(map.get(&"k".into()).await, Some(7));
}
```

Parallel iteration (enable `rayon`):
```
use starshard::ShardedHashMap;
let map: ShardedHashMap<String, u32> = ShardedHashMap::new(32);
for i in 0..10_000 {
    map.insert(format!("k{i}"), i);
}
let count = map.iter().count(); // internally parallel if `rayon` feature active
assert_eq!(count, 10_000);
```

Async + Rayon (enable `async,rayon`):
```ignore
#[cfg(all(feature="async", feature="rayon"))]
#[tokio::main]
async fn main() {
    use starshard::AsyncShardedHashMap;
    let m: AsyncShardedHashMap<u32, u32> = AsyncShardedHashMap::new(64);
    for i in 0..1000 { m.insert(i, i*i).await; }
    let items = m.iter().await; // clones each value once without synchronously waiting for Rayon
    assert_eq!(items.len(), 1000);
}
```

Custom hasher (RandomState):
```
use starshard::ShardedHashMap;
use std::collections::hash_map::RandomState;
let secure: ShardedHashMap<String, i64, RandomState> =
    ShardedHashMap::with_shards_and_hasher(64, RandomState::default());
secure.insert("x".into(), 1);
```
"#]

use hashbrown::HashMap;
pub use hashbrown::TryReserveError;
#[cfg(feature = "rayon")]
use rayon::prelude::*;
use rustc_hash::FxBuildHasher;
use std::hash::{BuildHasher, Hash};
use std::sync::{
    Arc, Mutex as StdMutex, RwLock as StdRwLock, RwLockReadGuard as StdReadGuard,
    RwLockWriteGuard as StdWriteGuard,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

#[cfg(feature = "async")]
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

/* ======================== Module Declarations ======================== */

/// Capacity eviction, maintenance workers, operation metrics, and iteration utilities.
#[cfg(feature = "lifecycle")]
pub mod eviction;

/// Version 1.0.0 features: Transactions, CAS, replication, and diagnostics.
#[cfg(feature = "advanced")]
pub mod advanced;

#[cfg(feature = "advanced")]
mod profiling;
#[cfg(feature = "advanced")]
pub use profiling::{LockAccess, LockClass, LockProfileDetail, LockTarget, LockWaitBreakdown};

/// Opt-in load-based recommendations and supervised resizing.
#[cfg(feature = "advanced")]
pub mod autoscale;

/// Expiring maps with explicit expiry and refresh operations.
#[cfg(feature = "lifecycle")]
pub mod ttl;

/// Coalesced, bounded same-key loading for synchronous and Tokio callers.
pub mod loading;

/// Versioned checkpoints and ordered local recovery.
#[cfg(feature = "persistence")]
pub mod persistence;
#[cfg(all(feature = "persistence", feature = "async", feature = "advanced"))]
pub use core::replication::durable::DurableReplica;

// Re-export key v0.9.0 types
#[cfg(all(feature = "lifecycle", feature = "async"))]
pub use eviction::AsyncEvictionHandle;
#[cfg(feature = "lifecycle")]
pub use eviction::{
    AtomicMetrics, CapacityPolicy, DrainIterator, EvictionConfig, EvictionError, EvictionHandle,
    EvictionOptions, EvictionPolicy, EvictionRuntimeStats, EvictionSchedulerError,
    EvictionWorkerStatus, EvictionWorkerStop, IterBuilder, MemoryStats, MetricsStats, PerShardLoad,
};

// Re-export key v1.0.0 types
#[cfg(feature = "advanced")]
pub use advanced::{
    CasResult, CowSnapshot, IsolatedSnapshot, LockProfile, QuorumConfig, Replica, ReplicaError,
    ReplicationOp, Transaction, TransactionResult, TxnOp,
};

pub(crate) use crate::core::StdShardVecArc;
type CapturedSnapshot<K, V> = (u64, Arc<Vec<(K, V)>>);
type SnapshotCache<K, V> = Arc<StdRwLock<Option<CapturedSnapshot<K, V>>>>;

#[cfg(feature = "async")]
pub(crate) use crate::core::AsyncShardVecArc;

#[cfg(all(feature = "async", feature = "advanced"))]
pub(crate) use crate::core::ReplicaList;

/* ======================== Extracted Modules ======================== */

mod error;
mod rebalance;
mod snapshot;
mod types;

pub use error::{ShardCountError, WouldBlock};
#[cfg(feature = "async")]
pub use rebalance::AsyncRebalanceHandle;
pub(crate) use rebalance::RebalanceTracker;
pub use rebalance::{
    RebalanceBatchReport, RebalanceError, RebalanceHandle, RebalanceMode, RebalanceOptions,
    RebalanceOutcome, RebalanceReport, RebalanceStatus, RebalanceTelemetry, RebalanceTimings,
};
pub use snapshot::{RetainedStats, SnapshotChange, SnapshotView};
pub use types::{DEFAULT_SHARDS, MAX_SHARDS, ShardStats, SnapshotMode};

/* ============================== Sync Map =============================== */

/// Sharded concurrent HashMap (synchronous).
///
/// Cloning the map is cheap (`Arc` handles + atomic length).
#[derive(Clone)]
pub struct ShardedHashMap<K, V, S = FxBuildHasher>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
    S: BuildHasher + Clone + Send + Sync,
{
    snapshot_mode: SnapshotMode,
    shards: StdShardVecArc<K, V, S>,
    points: core::types::PointRoutes<K, V, S>,
    routing_lock: core::types::StdRouting<K, V, S>,
    snapshot_build_lock: Arc<StdMutex<()>>,
    previous_shards: Arc<StdRwLock<Option<crate::core::StdShardVec<K, V, S>>>>,
    hasher: S,
    shard_count: Arc<AtomicUsize>,
    capacity_hint: Arc<AtomicUsize>,
    previous_shard_count: Arc<AtomicUsize>,
    total_len: Arc<AtomicUsize>,
    write_epoch: Arc<AtomicU64>,
    snapshot_cache: SnapshotCache<K, V>,
    rebalance_tracker: Arc<RebalanceTracker>,
    #[cfg(feature = "lifecycle")]
    lifecycle: Arc<crate::eviction::LifecycleState<K, V>>,
    #[cfg(feature = "lifecycle")]
    lifecycle_owner: Option<Arc<crate::eviction::scheduler::SchedulerOwner>>,
    #[cfg(feature = "advanced")]
    profiling: Arc<profiling::Profiler>,
}

mod core;
mod entry;

pub use entry::{Entry, EntryAction, OccupiedEntry, VacantEntry};

/* ---------------------- Serde for ShardedHashMap ------------------------ */

#[cfg(feature = "serde")]
mod serde;

/* ============================== Async Map =============================== */

/// Asynchronous sharded concurrent HashMap (Tokio `RwLock`).
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
#[cfg(feature = "async")]
#[derive(Clone)]
pub struct AsyncShardedHashMap<K, V, S = FxBuildHasher>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
    S: BuildHasher + Clone + Send + Sync,
{
    snapshot_mode: SnapshotMode,
    shards: AsyncShardVecArc<K, V, S>,
    routing_lock: core::types::AsyncRouting<K, V, S>,
    snapshot_build_lock: Arc<TokioMutex<()>>,
    previous_shards: Arc<TokioRwLock<Option<crate::core::AsyncShardVec<K, V, S>>>>,
    hasher: S,
    shard_count: Arc<AtomicUsize>,
    capacity_hint: Arc<AtomicUsize>,
    previous_shard_count: Arc<AtomicUsize>,
    total_len: Arc<AtomicUsize>,
    write_epoch: Arc<AtomicU64>,
    snapshot_cache: SnapshotCache<K, V>,
    rebalance_lock: Arc<TokioMutex<()>>,
    rebalance_tracker: Arc<RebalanceTracker>,
    #[cfg(feature = "lifecycle")]
    lifecycle: Arc<crate::eviction::LifecycleState<K, V>>,
    #[cfg(feature = "lifecycle")]
    lifecycle_owner: Option<Arc<crate::eviction::scheduler::SchedulerOwner>>,
    #[cfg(feature = "advanced")]
    profiling: Arc<profiling::Profiler>,
    #[cfg(feature = "advanced")]
    replicas: ReplicaList<K, V>,
    #[cfg(feature = "advanced")]
    replication_state: Arc<crate::core::replication::ReplicationState>,
    #[cfg(feature = "advanced")]
    quorum_config: Arc<StdRwLock<Option<QuorumConfig>>>,
}

#[cfg(all(feature = "async", feature = "serde"))]
pub use serde::AsyncShardedHashMapSnapshot;

#[cfg(feature = "async")]
mod async_entry;

#[cfg(feature = "async")]
pub use async_entry::{AsyncEntry, AsyncOccupiedEntry, AsyncVacantEntry};

/* ================================ Tests ================================ */

#[cfg(test)]
mod tests;

// Keep the examples shipped on crates.io and in the Chinese guide executable.
#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../README_CN.md")]
mod readme_cn {}
