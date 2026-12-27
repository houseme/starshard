# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Added

- Add `rebalance_to_with_mode` to both maps. Callers can complete a shared online resize without managing a worker or a manual loop.

- Add `LoadingMap::invalidate_all` and per-caller load attribution for synchronous and Tokio callers. Both TTL maps now support bulk clearing and structural memory reports.
- Report waiting, cancellation and collector recording costs by generation and lock class through `lock_wait_breakdown`. Add a concurrent expiry and loading probe.

- Add nonblocking `try_entry` on both maps. A single callback selects keep, set or remove. Busy attempts return ownership of the key and callback.
- Choose individual lifetimes with `LoadingMap::set_expiry`. Inspect a live value with `peek` on loading caches and synchronous or Tokio TTL maps.

- Add batched projections and in-place updates for owned and borrowed query slices.
- Combine coalesced loading, TTL, idle expiry, weight limits and optional frequency admission with `LoadingMap::try_with_cache`.
- Support shared-routing workers and autoscaling with separate migration wait and hold counters.
- Opt into incremental format-2 checkpoints and bounded automatic group commit. Full checkpoints return to the original file format.

- Add immediate insert and removal on both maps, with Tokio timeouts that return uncommitted insert inputs. These operations defer capacity sweeps.
- Support manual count and weight limits, removal reasons and occupancy counters on TTL maps.
- Publish optional read directories, advance one migration source under shared routing and estimate storage retained across multiple snapshot views.

- Add an opt-in LRU reuse window for scans interleaved with hot keys. It reuses the existing access and frequency metadata.
- Query a `SnapshotView` by borrowed key, inspect retained capacity and iterate logical changes across views with `diff`.
- Add `try_get`, `try_read_with`, `update_with`, `remove_if` and lazy capacity management for sync and Tokio maps.
- Coalesce concurrent fallible loads with `loading::LoadingMap`. Limit in-flight initializers and invalidate pending loads on explicit edits.
- Share a log sync across ordered changes with `DurableMap::commit_batch`. A crash can leave a replayable prefix. Configure a per-handle mutation log limit and inspect `log_bytes`.
- Export metrics through the existing `serde` feature and include estimated copy costs in resize admission decisions.
- Enable lock timing and application-driven resize recommendations with `advanced`. Enable worker startup explicitly and retain the returned handle.
- Add separate sync and Tokio TTL maps with sliding refresh and budgeted reclamation under `lifecycle`.
- Add the optional `persistence` feature for blocking local checkpoints, ordered log recovery and 2.5 snapshot import. With `async` and `advanced`, `DurableReplica::recover` restores a strict two-member primary and local disk follower. `full` includes persistence. Default features remain unchanged.

### Changed

- Migration progress is published per batch, including partial work on cancellation and unwind. Timed migrations bound key preparation. Snapshot views skip empty shards, and `release_stale_snapshot` allows explicit cache reclamation.
- Choose in-place or bucket grouping for bulk writes according to batch density. Bound candidate memory for known-size trims while preserving policy and callback order.

### Fixed

- Separate Tokio cooperative budget exhaustion from observed lock contention. Report the same elapsed time in the migration batch and its telemetry. Cancellation during key cloning stops the worker before it moves a prepared key.
- Add minimum-sequence checks for opening or repairing a durable log. Recovery can reject an intact stale prefix when the caller supplies an independent watermark.
- Sync and async occupied entries now return the actual stored key from `remove_entry`, including after reinsertion with an equivalent key or during migration.

### Performance

- Borrow the source handle during synchronous migration reads. Linux point reads and inserts skip the invalidated stripe directory during migration.
- Add `map-defaults` to the standalone comparison to measure the library defaults alongside the original feature set.

- Read the Linux point layout and routing flags together and keep striped fallback outside the direct path.
- Reuse unique Cow tables within timed shared migration runs, retaining per-key cancellation and deadline checks.

- On Linux, reach up to 64 warm synchronous shards without acquiring a directory stripe. Validate the layout under the data lock and move retired tables out of reusable handles during resize. Additional slots keep the striped path.

- Combine foreground promotion and overwrite for unshared synchronous migration targets with spare capacity. Preserve the stored key and avoid cloning it or inserting the old value first.
- Add optional per-worker Linux CPU pinning and report verified affinity in the standalone comparison driver.

- On macOS, retry a contended synchronous point read once, then yield once before blocking. Immediate reads and Tokio keep their existing behavior.
- Size empty synchronous migration targets before foreground promotion to avoid repeated growth and cloning under the source lock. Release both shard locks every four entries in untimed shared batches.

- Probe the synchronous point directory without waiting for layout invalidation. Use a mask for warm reads with power-of-two shard counts and preserve full-width remainder routing for other layouts.

- Skip source locking on active-generation write hits, including immediate operations. Shared foreground batches no longer require a routing write gate before each batch.
- Spread synchronous Clone-mode point write accounting over existing directory stripes. Preserve cached view validation.

- Maintain ordinary TTL LRU order through a ring of live record IDs. A hit no longer moves an ordered-tree entry. Keep exact ranking for reuse windows, LFU and FIFO.
- Reuse the routing hash on overwrite hits for thin owning keys as well as wide keys.

- Reuse the routing hash across a bounded cache miss, flight registration and insertion.
- Combine dense batch heads and position links in one buffer, and use masking for power-of-two batch layouts.

- Spread initial bucket positions inside each data shard while preserving routing and checkpoint formats. Reuse the routing hash when a Tokio read queues for a busy shard.
- Reuse TTL hashes for lookups and writes, retain the stored key on replacement, and expire weighted admission rejection history when a smaller entry cap ages the sketch.

- Pin a shared lazy directory through striped locks for synchronous point reads and inserts. Use `parking_lot` for synchronous data shards with writer poison recovery and 128-byte alignment. This adds a dependency and increases per-shard storage.
- Combine directory publication and profiling flags. Avoid wrapping Tokio point futures when TRACE spans are disabled. Owned-key reads now emit a single entry span.
- Track repeated admission rejections in weighted loading caches to age stale frequencies after a hot-set switch. Unit budgets and explicit writes retain their admission behavior.

- Borrow initialized shard handles under one directory guard for dense read and update batches. Reuse wide-key routing hashes on overwrites.
- Publish per-stripe weight summaries with exact overflow fallback. Skip redundant plain LRU ranking work on repeated TTL hits.

- Skip metadata stripes that cannot supply the next LRU or FIFO victim. Reuse routing hashes on wide batched queries and during migration. Publish in-place update counts once per locked shard.
- Keep unchanged TTL deadlines in place and share the lookup hash with the admission sketch.

- Probe stable plain Tokio maps directly under the directory guard. Recheck global TTL budgets with ordered expiry and eviction indexes, locking only participating shards.

- Reuse routing hashes on point removals with a fallback for different shard seeds.

- Reuse the routing hash for in-place updates and record plain-map updates with one counter increment. Warm Tokio point operations check nested locks before queueing. Profiled point reads keep the future inline.
- Move entries between uniquely owned shards under exclusive routing without reacquiring both shard locks for each key. Preserve lock profiling, shared-handle fallback and Tokio cancellation boundaries.
- Reuse routing hashes on point hits and retry mismatched shard hashes on misses. Stream format-1 checkpoints and decode canonical rows directly into the recovered map.
- Reuse the input buffer for single-shard write batches, even in large directories. Single-key replacement keeps the old value in a caller-owned slot until policy hooks finish.
- Size weighted eviction candidates from the average entry weight and verify the selected prefix before removal. Avoid scanning shards for stable or shrinking layouts and reading the clock on empty TTL buckets.

- Compute the global weight excess once per exclusive eviction pass. Select a bounded policy prefix for small weighted trims and fall back to full ordering when zero-weight entries leave a shortfall.
- Poll one Tokio lock future for both timed and untimed acquisitions, preserving cancellation accounting.
- Use flat position lists for stable batch reads, with direct paths for singleton requests and single-shard maps. Preserve duplicate positions and per-shard access order.
- For global count-only eviction, select the required victims before sorting them. Tokio avoids a directory-sized scratch buffer and stops routing after the global limit is satisfied.

### Validation

- Add batch allocation diagnostics, concurrent batch reads during online resizing, and Criterion coverage for global eviction. See the [roadmap](ROADMAP.md) for the measurement plan.

## [2.5.0] - 2026-12-20

### Upgrade notes

- Existing public signatures, feature defaults and serialization formats are preserved. See the [2.5 upgrade guide](MIGRATION-1X-TO-2X.md#47-upgrading-from-242-to-250) for changes that affect shard allocation and diagnostics.
- Refresh the English and Chinese guides and run their Rust examples in all-feature doctests.

### Fixed

- Prepare all retained Cow shards before synchronous clear or drain removes any entry. A user Clone panic during preparation leaves contents, length, snapshot version and migration progress intact.
- Keep uninitialized shard slots empty on missing deletes, conditional updates and CAS attempts, including misses during online migration. Preserve lifecycle read accounting.
- Delete unmigrated keys directly from their source shard on ordinary single and batch deletes. A retained, unrelated destination no longer triggers user Clone during deletion.

### Changed

- Reuse routing hashes across generations and source entry handles during promotion. Read migration batches in bounded groups under the directory locks, keeping active entries pinned through fallback.
- Reuse prepared migration keys, pinned directories and the batch cursor. Store retired values and tables only when needed. Keep the source reachable until destination preparation succeeds.
- Group dense batches by direct shard index and keep sparse grouping proportional to input size. Batch reads store input positions and preserve duplicate results in order.
- Remove duplicate transaction key lists and reuse routing hashes across lock acquisition and commit. Compute shard statistics in one pass and read utilization without locking individual shards.

### Tests and benchmarks

- Add sync and async batch-read benchmarks, model comparisons, copy counts and panic regressions. Extend the migration driver with a fixed-entry mode and the stress examples with seeded workloads, sampled latencies and consistency checks.
- Cover cold destinations, stale entry handles, concurrent promotion and removal, and opposing transaction orders during resizing. Add Criterion measurements of reads and deletions against the previous generation.

### Dependencies

- Update rustc-hash to 2.1.5, Tokio to 1.54.2, serde to 1.0.230, tracing to 0.1.45 and the locked development dependencies.

## [2.4.2] - 2026-12-02

### Added

- Add `lifecycle` capacity tracking for LRU/LFU and FIFO through `CapacityPolicy`/`EvictionOptions`, with mutually exclusive global/per-shard entry limits and optional estimator-based live-entry weight budgets.
- Add fallible/manual configured constructors, `evict`, `evict_lru`, `enforce_eviction_limits`, and sync/async periodic eviction handles with duplicate-start protection, cancellation/join, typed startup errors, and shutdown after the last external map clone is dropped.
- Add shared eviction callbacks and runtime diagnostics for pending/dirty repair, estimated weight, maintenance timing, callback panics, and suppressed recursive dispatch. Integrate completed per-element operation metrics on maps built with `lifecycle`, including maps without a configured capacity policy.
- Add `SnapshotView` and sync/async `snapshot_view()` with borrowed iteration, a coherent data version, and captured active shard count. Cow views share immutable shard allocations without cloning keys or values.
- Add `advance_rebalance_with_options()` with per-batch entry limits and a cooperative time budget checked at safe commit boundaries.
- Add supervised sync/async `spawn_rebalance()` handles with cancellation and join, plus pause/resume operations. Cancelled work leaves both shard generations reachable for subsequent advancement.
- Add migration telemetry for generation, entries, completed source shards, batch count, elapsed time, measured pauses, and budget overruns, with tracing events and adaptive worker batch reduction after overruns.

### Changed

- Enforce configured capacity after completed mutations and periodic maintenance. Interrupted operations retain visible pending/dirty state for a later mutation, explicit maintenance, or worker tick; in-flight operations do not have a hard capacity guarantee.
- Use linear single-victim selection for global one-entry excess, shard-local candidate queries for per-shard maintenance, and bounded weight checks after deletions. Allocate metadata stripes on configuration, start collision buckets with one slot, and drain only populated retirement stripes.
- Commit eviction data, length/version metadata and counters before invoking callbacks outside map/metadata locks. Isolate callback panics and suppress nested callback dispatch while allowing reentrant mutations to enforce limits.
- Preserve existing `EvictionConfig` literals and `EvictionPolicy` variants; FIFO and weight budgets use the new options wrapper. Reject global/per-shard limit conflicts and unsupported TTL/custom configurations explicitly. Estimated weight excludes allocator overhead and retained Cow snapshots.
- Reject replicated insert/remove on capacity-configured maps before any local commit or fanout. Background-enabled constructors now start a real worker; async startup requires an entered Tokio runtime with time enabled. Worker-capable new constructors require `'static` data, while the manual sync constructor permits borrowed types.
- Implement shard-level copy-on-write storage for `SnapshotMode::Cow`. A write copies a shard retained by a snapshot view. Retained versions can increase memory use and write costs, so workload-specific mode selection remains important.
- Capture Cow views under ordered shard read locks, then materialize owned snapshots and projections after releasing map locks. Existing `shared_snapshot()` and advanced `cow_snapshot()` APIs continue to provide materialized shared entry vectors.
- Serialize sync maps and async snapshot wrappers by borrowing entries from a captured view. Cow serialization avoids key/value cloning and retains the established object/array formats.
- Reserve expected destination capacity before the first entry moves into an empty migration shard. Uniform migrations avoid repeated growth copies, while occupied or skewed destinations retain panic-safe staging.
- Apply entry/time budgets to cooperative `rebalance_to(background = true)`, which returns after completion. `spawn_rebalance()` returns a supervised worker handle. User Hash/Clone/Drop work and lock waits can exceed the requested time budget, and observed overruns are reported.

### Compatibility

- Preserve the synchronous map and entry handles' unwind safety traits when the `lifecycle` feature is enabled.

### Tests and benchmarks

- Add C-series policy, maintenance, callback, recovery and scheduler regression coverage, an eight-lane feature matrix, and a serial capacity-policy benchmark. Local correctness checks pass, while the 20% overhead target remains open for workload-specific validation.
- Cover retained Cow views across ordinary, conditional, transaction, batch, clear/drain and migration paths, including Clone panics, missing-key removals and serializer failures.
- Cover migration budgets, pause/resume, worker cancellation and restart, generation replacement, worker panics, hasher Clone failures, and cancellation of async join while routing is blocked.
- Add a sync/async A/B diagnostic driver with separate throughput, latency and allocation/clone-count passes, baseline adapters, and explicitly labelled migration work units.
- Extend rebalance and Cow examples and the English/Chinese usage guidance.

### Dependencies and CI

- Refresh the locked dependencies since 2.4.1, including hashbrown 0.17.2 and rand 0.10.4.
- Update GitHub Actions and the SARIF tools. Use the checked-in Cargo.lock for CI and crates.io publishing.

## [2.4.1] - 2026-11-07

### Upgrade notes

- Existing public API signatures and error variants are retained. See the [2.4.0 patch upgrade notes](MIGRATION-1X-TO-2X.md#46-upgrading-from-240-to-241) for panic-recovery and local-first replication boundaries.
- Refresh dependencies, including Tokio 1.54.1, and retain the documented limits for lifecycle scheduling, lock profiling, migration budgets, and workload-specific validation.

### Fixed

- Keep previous-generation entries reachable if key cloning, destination hashing, or growth panics during single-key or transaction promotion. Prepare growth in a temporary destination before detaching the source.
- Publish actual length and snapshot-epoch changes on unwinding from single-key insertion/removal, conditional operations, CAS, and transaction mutations, extending the existing batch accounting guard. A panicking transaction does not roll back already executed operations.
- Count both active and previous generations in async memory statistics, and read rebalance state/progress as one coherent status instead of independently sampled counters.
- Clone all replication fanout inputs before spawning remote tasks, preventing a later Clone panic from leaving a partially dispatched operation behind a released ordering lock.

### Tests

- Add regression coverage for promotion Hash/Clone failures, destination growth failure, key/value destructor failures, migration statistics, concurrent status reads, and fanout preparation failure.

### CI

- Remove unused system-package installation from the Rust documentation workflow, retain locked all-feature documentation builds, and bound the job runtime.

## [2.4.0] - 2026-10-02

### Upgrade notes

- Existing CRUD signatures and `ReplicaError` variants are retained. Review the [2.3.x upgrade guide](MIGRATION-1X-TO-2X.md#45-upgrading-from-23x-to-240) for corrected snapshot-version semantics, stricter replication validation, and snapshot locking tradeoffs.
- Release evidence includes deterministic concurrency, allocation, hashing, and metadata-publication checks. General throughput, p99, cross-platform runtime behavior, and real replica failures must be validated for the deployment workload.

### Fixed

- Pin shard routing for each operation so resize cannot invalidate in-flight indices, and serialize migration publication while keeping source entries reachable until commit.
- Make conditional initialization, CAS, transactions, snapshots, retain, and drain include both migration generations without duplicate length accounting or resurrecting old values.
- Preserve committed length and snapshot epochs across async cancellation and retain-predicate panics; prepare migration replacements before user Hash/Clone/Eq can interrupt publication.
- Consume caller-provided batch iterators before locking to preserve reentrant lazy producers.
- Label versioned snapshots with their committed data epoch; repeated snapshots without writes retain the same version and stale version queries return `None`.

### Added

- Add `shared_snapshot()` for immutable shared snapshot handles and `get_borrowed`, `contains_borrowed`, `remove_borrowed`, and `read_with` without changing existing CRUD signatures.

### Changed

- Aggregate stable-layout batch length and write-epoch publication once per touched shard. A scoped mutation guard publishes committed changes before unlocking, including Hash/Eq or key/value destructor unwinding; versions remain change tokens, not operation counters.
- Rebuild snapshots behind a dedicated builder gate using shared routing, retained directory reads, and ordered shard read guards. This preserves coherent cuts and coalesces cache misses while permitting ordinary reads subject to lock fairness; writers and topology changes still wait.
- Preallocate snapshot output from frozen shard lengths, remove async migration deduplication hashing, and flatten synchronous Rayon scans without a temporary Vec per shard.
- Serve valid Cached/Cow snapshots without acquiring routing, validating the immutable data and write epoch together. Sync handle capture uses a short cache critical section to avoid shared-reader/refcount contention.
- Clone owned cached iteration results and destroy retired cached values after releasing routing. Reject obsolete snapshot versions without rebuilding, while retaining Tokio cooperative scheduling for cache hits and early version misses.
- Build Cached/Cow snapshots lazily instead of cloning entire shards on each write. Cache misses hold shard read locks to build a consistent view; both modes currently use a whole-map cache.
- Use read access for initialized shard directories, avoid allocating shards for read misses, clone async snapshot entries once, and collect keys/values without copying the unused counterpart.
- Return no lock profiling samples until actual instrumentation exists, rather than fabricated zero measurements.

### Tests

- Cover reader progress during rebuild, cold-slot stability, coalesced builds, builder cancellation/panic recovery, migration transaction cuts, and projection clone/hash counts.
- Cover batch Hash/Eq/Drop unwinding, cancellation between committed shard buckets, duplicate keys, empty/miss-only cache reuse, and different-shard length accumulation.
- Cover cached reads during exclusive topology changes, invalidated-cache waits, coherent transaction snapshots, writer progress during value cloning/destruction outside routing, and current-thread Tokio scheduling fairness.
- Add sync/async regressions for migration interleavings, shrinking, atomic initialization, CAS/transactions, cancellation, panic recovery, lazy producer reentry, snapshot versions, and clone counts.

### Replication

- Count the primary toward write quorum and validate replica counts, quorum values, duplicate handles, and nonzero deadlines.
- Add `try_with_replication`; invalid configuration uses the existing `ReplicaError::Rejected` variant. `with_replication` now panics for invalid topology instead of silently accepting it.
- Enforce one deadline across queueing, local application, and remote fanout. Acknowledge quorum early while tracking bounded remaining work in order across map clones; dropping the last map cancels that work.
- Document primary-first local application: failure/cancellation does not roll back writes, ordinary local operations are outside replica ordering, and quorum reads/consensus are not implemented.
- Implement `Display` and `Error` for `ReplicaError` without adding enum variants; enable Tokio time only when async and advanced features are combined.
- Add quorum, cancellation, clone lifetime, timeout cleanup, queued timeout, replica panic, and ordering regression tests.

### Iteration utilities

- Honor `IterBuilder::parallel` for large filtered inputs with Rayon while preserving input order, filter-before-limit behavior, and sequential callbacks; retain a sequential fallback without Rayon.
- Correct `DrainIterator::size_hint()` to match its exact remaining length.
- Add parallel-filter, callback, ordering, and drain-size regression tests.

### Benchmarks and documentation

- Add sync/async stable and migrating snapshot-rebuild benchmarks plus batch insertion/removal workloads, with setup, invalidation, input generation, and output destruction outside timing.
- Add persistent-worker comparisons of ordinary reads, projected reads, initialization hits, and fixed-batch cached-snapshot/read mixtures; document cache-hit versus rebuild locking boundaries.
- Pre-generate benchmark keys and reuse worker threads; cover thread counts, skewed key distributions, value sizes, write ratios, owned snapshots, and shared cache hits.
- Strengthen the locked feature matrix with isolated lifecycle, advanced, async, and async-combination lanes.
- Update English/Chinese usage guidance and document migration pauses, lazy snapshot tradeoffs, pessimistic transaction semantics, and unimplemented TTL/metrics/profiling scheduling capabilities.
- Performance evidence is workload-specific: clone-count regressions verify zero full-shard clones on Cow writes and one value clone per async Clone snapshot entry. No general throughput, p99, or memory guarantee is implied.

## [2.3.0] - 2026-08-25

### Added

- Added Entry-style APIs for sync and async maps:
  - `ShardedHashMap::entry(...) -> Entry`
  - `AsyncShardedHashMap::entry(...).await -> AsyncEntry`
  - `Entry::{or_insert, or_insert_with, and_modify, insert, remove}`
  - `OccupiedEntry` / `VacantEntry` and async equivalents
- Added atomic get-or-create helpers for sync and async maps:
  - `ShardedHashMap::get_or_insert_with(...)`
  - `AsyncShardedHashMap::get_or_insert_with(...).await`

### Changed

- Unified `compute_if_absent`, `get_or_insert_with`, and Entry insertion paths through a shared internal hot path to avoid patch-on-patch public API forwarding.
- Preserved online-rebalance fallback semantics for get-or-create operations, including active-first + previous-shard fallback lookup.
- Pinned dependency version requirements and refreshed the lockfile for the release.
- Included examples and integration tests in the packaged crate so declared targets resolve cleanly during packaging.

### Tests

- Added sync and async coverage for Entry operations, atomic get-or-insert behavior, concurrent single-initializer execution, COW snapshot updates, and online rebalance fallback behavior.

## [2.2.2] - 2026-07-16

### Changed

- Simplified the optional Tokio dependency used by the `async` feature to `rt` + `sync`, so downstream users are no longer forced onto Tokio's multi-thread runtime.
- Made the dev Tokio dependency explicit with `default-features = false` while keeping `macros`, `rt-multi-thread`, and `sync` for tests and examples.
- Refreshed dependency lock state for the release.

## [2.2.1] - 2026-06-14

### Changed

- Refactored `lib.rs` into focused modules: `types.rs`, `error.rs`, `rebalance.rs`.
- Extracted tests into `tests/` module with `sync.rs`, `async_tests.rs`, `batch.rs`, `snapshot.rs`.
- `lib.rs` reduced from 1349 to 290 lines (-78.5%).

### Documentation

- Added module-level doc comments (`//!`) to all source modules (`types`, `error`, `rebalance`, `core`, `serde`).
- Added doc comments to all complex private functions in `core/sync_impl.rs` and `core/async_impl.rs`.
- Added doc comments to `core/helpers.rs` utility functions (`std_read_guard`, `std_write_guard`, `normalized_shard_count`, `strict_shard_count`, `capped_shard_count`).
- Added doc comments to `RebalanceTracker` internals in `rebalance.rs`.
- Added inline comments explaining COW merge algorithm (3-phase), iteration branching (epoch cache / COW / standard / rayon), and batch operation migration fallback.

## [2.2.0] - 2026-05-15

### Added

- **Snapshot mode APIs (sync + async)**:
    - Added `SnapshotMode::{Clone, Cached, Cow}`.
    - Added constructors:
      - `with_snapshot_mode(...)`
      - `with_shards_and_hasher_and_snapshot_mode(...)`
      - `with_shards_and_hasher_capped_and_snapshot_mode(...)`
    - Added write epoch + snapshot cache flow for repeated snapshot reads.
    - Added COW snapshot shard path for snapshot-heavy workloads.
    - Added snapshot mode benchmark groups in `benches/bench_main.rs`.
    - Added snapshot mode examples:
      - `snapshot_mode_clone_demo`
      - `snapshot_mode_cached_demo`
      - `snapshot_mode_cow_demo`
      - `mixed_workload_snapshot_tradeoff_demo`

### Changed

- **Snapshot concurrency hardening**:
    - Eliminated snapshot cache race windows in sync/async paths.
    - Strengthened COW snapshot + rebalance interaction consistency under concurrent writes.
    - Refined snapshot/rebalance internal flow to reduce patch-on-patch branching in hot paths.

### Documentation

- Updated release documentation and roadmap status to `v2.2.0`.
- Refreshed snapshot mode guidance and runnable examples in `README.md` and `README_CN.md`.

## [2.1.0] - 2026-05-15

### Added

- **Adaptive rebalance APIs (sync + async)**:
    - Added stop-the-world rebalance:
      - `ShardedHashMap::rebalance_to(...)`
      - `AsyncShardedHashMap::rebalance_to(...).await`
    - Added online incremental rebalance lifecycle:
      - `start_rebalance_online(...)`
      - `advance_rebalance(...)`
    - Added status snapshot API:
      - `rebalance_status() -> RebalanceStatus`
    - Added data models:
      - `RebalanceOptions`
      - `RebalanceReport`
      - `RebalanceStatus`

### Changed

- **Routing internals for shard expansion**:
    - Reworked internal shard-count storage to allow safe runtime shard-count transitions.
    - Added previous-epoch shard storage for online migration fallback reads.
    - Updated read/write paths so online migration follows active-first, previous-fallback semantics.

### Tests

- Added rebalance test coverage for:
    - stop-the-world sync/async migration correctness
    - status lifecycle correctness
    - online incremental sync/async migration path

## [2.0.0] - 2026-05-15

### Changed

- **Version bump**:
    - Crate version updated from `1.2.0` to `2.0.0`.

- **Shard safety hardening (public API + behavior update)**:
    - Added `MAX_SHARDS` default hard cap to guard infallible constructors against oversized allocations.
    - Added `ShardCountError` and strict constructors:
      `try_with_shards_and_hasher(...)` and `try_with_shards_and_hasher_capped(...)`
      for both sync and async maps.
    - Added capped constructors:
      `with_shards_and_hasher_capped(...)` for both sync and async maps.
    - Updated constructor behavior so oversized requests are clamped (infallible constructors)
      or rejected (strict constructors) instead of allocating unbounded shard vectors.

- **Internal architecture refactor**:
    - Split core sync implementation out of `src/lib.rs` into `src/core/sync_impl.rs`.
    - Split core async implementation out of `src/lib.rs` into `src/core/async_impl.rs`.
    - Extracted serde implementation into `src/serde/sync_serde.rs` and `src/serde/async_snapshot.rs`.
    - Added core internal split files: `src/core/types.rs` and `src/core/helpers.rs`.
    - Reduced `lib.rs` complexity by moving implementation details into focused modules.

- **Batch-path performance optimization**:
    - Reworked sync/async `batch_insert`, `batch_remove`, and `batch_get` grouping to sparse per-touched-shard buckets.
    - Eliminated shard-count-sized per-call bucket preallocation in batch grouping paths.
    - Improved async `compute_if_present` to evaluate closure before removal, aligning sync/async behavior and avoiding unnecessary remove+reinsert work.

### Added

- **Refactor guardrails and verification scripts**:
    - Added `scripts/export_api_surface.sh` for API-surface snapshot/export.
    - Added `scripts/verify_feature_matrix.sh` for repeatable feature-matrix validation.

- **CI hardening**:
    - Added dedicated feature matrix job in GitHub Actions.
    - Added dedicated doctest job in GitHub Actions.

### Documentation

- Updated `README.md` and `README_CN.md` for `2.0.0` version references.
- Synced feature matrix and performance notes with current `v2.0` implementation status.

## [1.2.0] - 2026-05-15

### Added

- **Lifecycle API completion**:
    - Added `memory_stats()` for `ShardedHashMap` and `AsyncShardedHashMap` under `lifecycle`.
    - Added `drain()` for `ShardedHashMap` and `AsyncShardedHashMap` under `lifecycle`.
    - Added async `per_shard_load()` for `AsyncShardedHashMap` under `lifecycle`.
- **Tests**:
    - Added regression tests for shard empty-count accounting.
    - Added lifecycle tests for memory stats and drain behavior (sync + async).

### Fixed

- **Shard statistics correctness**:
    - Fixed `ShardStats.empty` calculation in both sync and async `shard_stats()` implementations.

### Documentation

- Updated `README.md` lifecycle section to match current implementation and added examples for:
    - `per_shard_load()` (sync + async)
    - `memory_stats()` (sync + async)
    - `drain()` (sync + async)

## [1.1.0] - 2026-02-03

### Added

- **Shard Introspection**:
    - `per_shard_load()`: Returns detailed load statistics (`PerShardLoad`) for each initialized shard, including entry
      count and capacity. Available for both `ShardedHashMap` and `AsyncShardedHashMap` when the `lifecycle` feature is
      enabled.

- **Logging**:
    - Added `#[tracing::instrument]` to public APIs and core helpers across sync/async maps and lifecycle/advanced
      modules.

### Changed

- **Robust Error Handling**:
    - Replaced `unwrap()` in shard initialization and transaction shard lookup with logged fallbacks; transactions abort
      safely on missing shard indices.
- **Refactoring**:
    - Introduced shared std `RwLock` guard helpers to reduce repetitive poisoned-lock handling.

## [1.0.1] - 2026-02-02

### Changed

- **Feature Consolidation**:
    - Merged `ttl`, `metrics`, and `advanced-iter` features into a single `lifecycle` feature.
    - Merged `transactions`, `cas`, `cow-snapshot`, `replication`, and `diagnostics` features into a single `advanced`
      feature.
    - Promoted `batch` operations to core functionality (removed `batch` feature flag).
    - Updated `full` feature to include `async`, `rayon`, `serde`, `lifecycle`, and `advanced`.

### Optimized

- **Batch Operations**:
    - Optimized `batch_insert` and `batch_remove` to acquire the shard lock only once per shard group, significantly
      reducing lock contention.

## [1.0.0] - 2026-01-31

### Added

#### Advanced Concurrency & Distributed Features

- **Atomic Transactions (MVCC-based)**:
    - `Transaction<K, V>`: Multi-key atomic operations with read/write/remove support
    - `execute_transaction()`: Sync and async transaction execution with deadlock prevention
    - `TransactionResult<T>`: Result enum (Committed, Aborted, Conflict)
    - Shard-level locking with sorted indices to prevent deadlocks

- **Compare-And-Swap (CAS) Operations**:
    - `compare_and_swap(key, expected, new)`: Atomic value replacement
    - `compare_and_remove(key, expected)`: Conditional removal
    - `CasResult<V>`: Success/Failure result with current value
    - Full support for both sync and async variants

- **Copy-On-Write Snapshots**:
    - `cow_snapshot()`: Zero-allocation snapshot for read-heavy workloads
    - `CowSnapshot<K, V>`: Immutable snapshot with version tracking
    - Minimal lock contention during snapshot creation
    - Iterator support with snapshot isolation guarantees

- **Snapshot Isolation & Versioning**:
    - `versioned_snapshot()`: Create timestamped snapshots for time-travel queries
    - `snapshot_at_version(version)`: Retrieve snapshot at specific version
    - `IsolatedSnapshot<K, V>`: Version-tagged snapshot with age tracking
    - Monotonic version counter for consistency

- **Lock Profiling & Diagnostics**:
    - `lock_profiles()`: Per-shard lock contention statistics
    - `enable_profiling(bool)`: Toggle profiling with minimal overhead
    - `LockProfile`: Metrics including reads, writes, contention count, wait times
    - Runtime-configurable profiling for production diagnostics

- **Distributed Replication Framework** (async only):
    - `Replica<K, V>` trait: Interface for custom replica implementations
    - `with_replication()`: Configure map with replica set and quorum
    - `insert_replicated()` / `remove_replicated()`: Quorum-based operations
    - `ReplicationOp<K, V>`: Serializable operation types (Insert, Remove, Clear)
    - `QuorumConfig`: Majority and strict quorum configurations
    - Parallel async replication with configurable timeouts
    - `ReplicaError`: Comprehensive error handling for replication failures

### Implementation Details

- **Type Safety**: All generic types use `'static` bounds for async compatibility
- **Zero External Dependencies**: No `dashmap` or `parking_lot` - uses only `hashbrown` and std library
- **Type Aliases**: `ReplicaList<K, V>` to reduce type complexity (clippy-clean)
- **Version Tracking**: `Arc<AtomicUsize>` for lock-free version increments
- **Feature Flags**: All functionality behind `advanced` feature flag

### Testing

- **40+ Test Cases**: Comprehensive coverage for all features
    - Transaction tests (5): basic commit, multi-shard, read ops, empty, async
    - CAS tests (11): success/failure scenarios, multi-threaded, async variants
    - CoW snapshot tests (6): creation, isolation, iteration, race conditions
    - Versioned snapshot tests (8): ordering, version queries, time-travel
    - Lock profiling tests (3): enable/disable, structure validation
    - Replication tests (4): quorum configs, insert/remove operations
    - Integration tests (3): cross-feature interactions

### Fixed

- Type complexity warning (clippy): Added `ReplicaList<K, V>` type alias
- Lifetime errors: Added `'static` bounds to K and V types for async compatibility
- Test race conditions: Used `Barrier` for proper synchronization
- Quorum validation: Corrected replica count matching in tests

### Documentation

- 14 detailed documentation files covering implementation and fixes
- API documentation with examples for all public methods
- Comprehensive test suite serving as usage examples
- Full async/await pattern documentation

## [0.9.0] - 2026-01-31

### Added

#### Production Features (v0.9.0)

- **TTL & Eviction System**:
    - `EvictionPolicy` enum: LRU, LFU, TimeToLive, Custom predicates
    - `EvictionConfig`: Configurable policy, max_entries, check intervals
    - Background eviction task with atomic control
    - Per-shard eviction statistics tracking
- **Metrics Collection**:
    - `MetricsStats`: Comprehensive operation counters
    - `AtomicMetrics`: Lock-free metrics aggregation
    - `MemoryStats`: Memory utilization tracking
    - Hit rate calculation and snapshot functionality
    - `reset_metrics()`: Clear accumulated statistics
- **Advanced Iteration Builders**:
    - `IterBuilder<K, V>`: Fluent API for complex iteration patterns
    - Filter, limit, and parallel control
    - `collect()`, `for_each()` execution methods
- **Drain Operation**:
    - `DrainIterator<K, V>`: Efficient bulk removal
    - Lock-per-shard acquisition
    - ExactSizeIterator implementation
    - Zero intermediate allocation
- **Extended Introspection**:
    - `memory_stats()`: Shard allocation and load factor
    - `per_shard_load()`: Per-shard entry counts
    - Detailed shard distribution metrics

#### Infrastructure (v0.9.0)

- New feature flags: `ttl`, `metrics`, `advanced-iter`
- Type aliases for reduced complexity
- Comprehensive test suite (30+ tests)
- Performance benchmarking infrastructure
- Documentation examples for each feature

### Configuration Changes

**Cargo.toml**:

- Added optional dependencies: `parking_lot`
- New feature flags for modular enablement
- Updated `full` feature set

#### v0.8.0 & v1.0.0 Modules (Specification)

- `eviction.rs`: TTL, eviction policies, metrics, advanced iteration framework
- `advanced.rs`: Transactions, CAS, CoW snapshots, replication, diagnostics framework

## [0.8.0] - 2026-01-30

### Added

#### Core Features (v0.8.0)

- **Conditional Update Operations**: Efficient in-place updates with single shard lock
    - `compute_if_present()`: Update value only if key exists; remove if closure returns None
    - `compute_if_absent()`: Insert only if key is absent; return final value
    - Single lock acquisition per operation (no extra contention)
    - Ideal for check-then-update patterns common in concurrent scenarios
- **Batch Operations**: Amortized lock acquisition for multiple keys
    - `batch_insert()`: Insert multiple key-value pairs in grouped shard batches
    - `batch_remove()`: Remove multiple keys with efficient per-shard grouping
    - `batch_get()`: Fetch multiple keys in one call, preserving order
- **Filtering & Retention**:
    - `retain()`: Remove entries where predicate returns false (per-shard locking)
- **Collection Views**:
    - `keys()`: Iterate over all keys (snapshot-based)
    - `values()`: Iterate over all values (snapshot-based)
    - `iter()`: Full key-value pair iteration with optional rayon parallelism
- **Shard Introspection**:
    - `shard_stats()`: Returns `ShardStats` with detailed shard distribution metrics
    - `shard_utilization()`: Percentage of initialized shards for capacity planning
    - Per-shard load tracking and distribution analysis
- **Async Equivalents**: All v0.8.0 methods available on `AsyncShardedHashMap`

#### Infrastructure

- New feature flags: `batch` (Entry API provided as methods, not as traditional enum)
- Conditional operations available on both `ShardedHashMap` and `AsyncShardedHashMap`
- Comprehensive test suite (50+ new unit tests for conditional operations, batch ops, filtering)
- Example programs: `v080_entry_api.rs` (conditional operations & views), `v080_async_batch.rs` (async variants)
- ROADMAP.md: Multi-version development plan (v0.8, v0.9, v1.0)
- IMPLEMENTATION_SUMMARY.md: Design decisions, architecture, performance characteristics

## [0.7.0] - 2026-01-30

- add cross-platform test
- chore(deps): bump tokio from 1.48.0 to 1.49.0 and serde_json from 1.0.145 to 1.0.149

## [0.6.0] - 2025-11-23

- set `starshard` version 0.6.0
- upgrade `actions/checkout` from `v5` to `v6`
- upgrade crates version
- chore(deps): bump github/codeql-action from 3 to 4 (#1)

## [0.5.0] - 2025-09-29

- Replace `fxhash` with `rustc-hash` for improved hashing performance and compatibility

## [0.4.0] - 2025-09-26

- improve for README
- feat(serde): finalize serde support, add async snapshot serialization, doc updates

## [0.3.0] - 2025-09-26

- improve for v0.3.0

## [0.2.0] - 2025-09-25

- rename async func
- fmt MIT License
- chore(init): bootstrap starshard crate (sync/async sharded HashMap)
