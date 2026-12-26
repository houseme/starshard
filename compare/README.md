# Starshard comparative benchmarks

This Cargo project has its own workspace, dependencies, lockfile and target directory. Starshard is built from the parent checkout with default features disabled. Run from the repository root.

```sh
cargo test --locked --manifest-path compare/Cargo.toml
cargo build --locked --release --manifest-path compare/Cargo.toml --bins
compare/target/release/starshard-compare all 4 100000 10000 80 uniform project 8 integer 42 64
compare/target/release/snapshot all 10000 64 500 128 8 42
```

## Point operations

The first command-line example gives the defaults in positional order.

| Argument | Accepted values |
| --- | --- |
| Backend | `starshard`, `rwlock` (standard RwLock over HashMap), `dashmap`, `scc`, `papaya`, `flurry`, `std` (plain HashMap, one worker only), or `all` |
| Workers | 1–64 OS threads. `all` includes `std` only with one worker |
| Calls per worker | Positive integer. Allow enough samples for meaningful tail percentiles |
| Key count | Positive integer. Every key is prefilled |
| Read percentage | 0–100. All writes overwrite existing keys |
| Distribution | `uniform`, `zipf` (exponent 1), `scan`, `hot` (90% key zero), `moving` (90% hotspot moving in four phases per worker), `burst` (uniform keys, writes at the end of each 100 calls per worker) |
| Access | `project` reads one word by reference. `clone` copies the entire inline value through `black_box` before projecting that word |
| Value bytes | 8, 64, 256, 1024, 16384. Check memory requirements first, especially at large key counts |
| Key type | `integer` (u64), `short` or `long` (16 or 256 ASCII bytes) |
| Seed | u64, paired with the pinned rand version in Cargo.lock |
| Shards | Power of two, 2 through 262144. Applies to Starshard and DashMap only |

Each pass starts with zero requested capacity and the same FxBuildHasher. Prefill uses identical sequential keys and values. Internal table layouts, capacity rounding, hash routing and resizing remain specific to each library. The test pre-generates keys and a seeded operation trace once. Match `trace_hash`, operation count, writes and all input options across runs. Thread scheduling and the interleaving of writes remain nondeterministic. Burst read percentages are exact for multiples of 100 calls per worker.

A barrier aligns workers. Throughput measures the earliest worker start through the latest finish. A second pass on a fresh map records each operation with clock overhead. Percentiles use nearest rank. Both passes include key cloning for writes, per-operation locking or pinning, and validation. Each read checks its key's initial or overwritten marker. Each write must replace a key. The final map length and every key's expected marker are checked outside timing. Repeated writes of one key use the same marker so the final values are schedule-independent. This check cannot prove linearizability.

## Immutable views and publication

The snapshot command accepts backend, entries, shards, steps, lookups per view, retained views and seed. It runs a single writer and reader sequentially. Every step overwrites one key, acquires a fresh view, checks a batch of seeded lookups and retains the requested number of views across updates.

| Backend | Write and publish | Acquire |
| --- | --- | --- |
| `starshard` | Update a Cow map | Capture a coherent view of its shards |
| `published` | Update the Cow map and publish a new view with ArcSwap | Load a full Arc to the published view |
| `arc-swap` | Clone and update a standard HashMap, then publish with ArcSwap | Load a full Arc to that table |
| `all` | Run those three scenarios in sequence | For smoke checks |

Capture moves work between readers and writers. Compare `write_and_publish`, `acquire`, `lookup_batch` and `release` together. Release samples cover views leaving the retention window, excluding final cleanup. Every view is checked on acquisition, on release or at the end. Integer nanosecond measurements can be zero below clock resolution. The experiment does not measure concurrent publication, multiple writers or migration.

Run the eventual-consistency control separately. The example uses `evmap::new()` with RandomState because its custom hasher API requires unsafe code. Each write step reads the preceding value, replaces the value bag, then calls `publish` to make the change visible. Each acquisition enters a live read guard. Retaining that guard could block publication. This backend requires zero retained views and is excluded from `all` and from like-for-like throughput rankings.

```sh
compare/target/release/snapshot evmap 10000 64 500 128 0 42
```

## Optional cache and storage comparisons

Build these binaries separately so their Starshard features stay out of the point and snapshot experiments.

```sh
cargo run --release --locked --manifest-path compare/Cargo.toml --features cache --bin cache -- all 50000 1024 42 256
cargo run --release --locked --manifest-path compare/Cargo.toml --features storage --bin storage -- starshard 32 64
cargo run --release --locked --manifest-path compare/Cargo.toml --features storage --bin storage -- redb 32 64
```

The cache comparison enables `starshard/lifecycle`. Its arguments are backend (`starshard`, `reuse`, `moka`, `quick_cache` or `all`), operations, entry limit, seed and interval between explicit Moka maintenance calls. The `reuse` backend sets Starshard's LRU reuse window to twice the entry limit. Both Starshard variants use the same capacity and single-shard layout. Set the Moka interval to 1 for every request or 0 for a single final drain. The cold, single-threaded traces use integer keys and values. Moka can converge to capacity after writes, so compare total cost including explicit maintenance alongside hit rates.

The storage comparison enables `starshard/persistence`. Its arguments are backend, number of commit groups and writes per group. Each run writes unique sequential u64 keys and complementary values in a separate temporary directory. The timed region excludes setup, verification, close and reopen. Each group shares a synchronization boundary. Starshard can recover an unacknowledged complete prefix after interruption, while redb Immediate commits a transaction. Report each durability contract alongside its timing.

## Interpreting a comparison

Use `all` for correctness smoke tests. For inference use separate processes on the same idle host, record compiler, commit, lockfile, feature set, hardware, flags and the raw JSON lines, and run each pair in A1/B1/B2/A2 order. Use repeated samples and compare medians. Discard timing conclusions if A1 and A2 throughput or P99 drift by more than 5%. Keep projected and copied reads separate. The point driver measures synchronous hits and overwrites, excluding setup, cold misses, inserts of new keys, removals, cache admission and disk durability. Use separate experiments for other semantics. See the [measurement plan](../docs/ROADMAP-2.6-2.9.md).
