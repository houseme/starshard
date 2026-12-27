# Starshard

[![Build](https://github.com/houseme/starshard/workflows/Build/badge.svg)](https://github.com/houseme/starshard/actions?query=workflow%3ABuild)
[![crates.io](https://img.shields.io/crates/v/starshard.svg)](https://crates.io/crates/starshard)
[![docs.rs](https://docs.rs/starshard/badge.svg)](https://docs.rs/starshard/)
[![License](https://img.shields.io/crates/l/starshard)](./LICENSE-APACHE)
[![Downloads](https://img.shields.io/crates/d/starshard)](https://crates.io/crates/starshard)

[English](README.md) | 简体中文

Starshard 是一个支持同步和 Tokio 异步调用的 Rust 并发哈希表。分片按需分配，单键更新具有原子性，在线调整分片数量时仍可获取一致快照。

**3.0.0** 新增非阻塞条目操作、共享在线迁移、支持过期的加载缓存和可选本地持久化。详见 [3.0 升级说明](CHANGELOG.md#300---2026-12-27)和[此前的 1.x 到 2.x 升级指南](MIGRATION-1X-TO-2X_CN.md)。

[快速开始](#快速开始) · [常用操作](#常用操作) · [快照](#快照) · [调整分片数量](#调整分片数量) · [容量淘汰](#容量淘汰) · [并发压测](#可复现的并发压测) · [路线图](ROADMAP.md)

## 快速开始

从 2.x 升级时，请将 Cargo 依赖版本改为 3.0.0。默认仍只开启 `rayon`。

```toml
[dependencies]
starshard = "3.0.0"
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

克隆 map 会共享底层数据和锁。`get` 会复制值，`read_with` 可以在分片读锁内借用值并返回计算结果。键类型为 `String` 时，`get_borrowed`、`contains_borrowed` 和 `remove_borrowed` 都能直接接受 `&str`。

### Tokio

在应用中直接添加 Tokio 依赖，用于启动运行时和使用宏。以下配置也支持定时容量维护。

```toml
[dependencies]
starshard = { version = "3.0.0", features = ["async", "lifecycle"] }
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

### 特性开关

3.0 的 `full` 还会启用 `persistence`。不需要本地持久化时，可按需选择特性。

| 特性 | 能力 |
| --- | --- |
| `rayon`（默认） | 并行收集大型同步快照，配合 `lifecycle` 支持 `IterBuilder` 并行过滤 |
| `async` | 使用 Tokio 读写锁的 `AsyncShardedHashMap` |
| `serde` | 同步 map 的序列化和反序列化，以及可序列化的快照视图 |
| `lifecycle` | 操作计数、内存统计、`drain`、容量策略、维护任务和独立 TTL 映射 |
| `advanced` | 比较交换、事务、版本快照、锁计时、扩缩容建议，配合 `async` 支持副本写入 |
| `persistence` | 版本化 JSON 检查点与同步写入的变更日志，启用 `serde` 和 `serde_json` |
| `full` | 启用以上全部特性 |

只需要基础同步操作时，可设置 `default-features = false`。异步 map 要求键和值满足 `'static`。数据操作通常需要 `.await`，构造器、`shard_count()`、`rebalance_status()` 和 `rebalance_telemetry()` 可同步调用。

### 选择分片数量

`new(0)` 使用默认的 64 个槽位。分片数可以不是 2 的幂。默认上限为 262,144，普通构造器会将超出上限的请求截断。希望显式处理错误时，使用返回 `ShardCountError` 的 `try_with_shards_and_hasher` 或 `try_with_shards_and_hasher_capped`。`with_shards_and_hasher_and_snapshot_mode` 可同时指定哈希器和快照策略。

`shard_utilization()` 仅读取目录，返回已初始化槽位的百分比。`shard_stats()` 还统计条目分布、空分片数和最大负载。两者只反映当前代。迁移期间 `memory_stats()` 会计入新旧两代。选择分片数时应结合键分布和竞争情况，针对同一个热点键的写入仍会串行执行。

3.0 仍按原始哈希取余选择分片。分片内部将哈希高位折入桶索引，减少分片数为 2 的幂时的桶聚集。遍历顺序可能变化，持久化格式保持不变。

Linux 稳定布局下，普通同步点读和插入可直接访问已初始化的分片。首次建立索引时覆盖前 `min(分片数, 64)` 个槽位。一次原子读取同时检查布局和路由标记，持有数据锁后再将预期分片数与整个路由状态比较，确认布局和开关仍允许直接访问。映射存续期间最多保留 64 个已初始化的锁句柄，换代时会移出旧表，可能需要新建锁。其他槽位和平台按需使用 16 条读锁保护共享目录。目录条带遇忙时回到常规路由。热读命中时，分片数为 2 的幂则使用掩码，其他布局保留完整的 64 位取余。切换布局前会等待使用旧目录的操作退出。同步数据分片使用 `parking_lot`，将锁计数与表元数据分开对齐，并保留写入 panic 后的恢复与诊断。已经初始化的分片会增加内存开销，稀疏大目录也需要额外的槽位索引。请用实际键分布同时测吞吐、P99 和内存。

默认 `Clone` 模式的同步点写在目录条带内累计版本变化，生成快照时在所有数据分片受保护的情况下汇总。扩缩容与清空不会重置计数。`Cached` 和 `Cow` 继续用单个版本计数验证缓存。

## 常用操作

| 目标 | 同步 | Tokio |
| --- | --- | --- |
| 插入或替换 | `insert(k, v)` | `insert(k, v).await` |
| 读取或判断存在 | `get(&k)`、`contains(&k)` | `get(&k).await`、`contains(&k).await` |
| 删除 | `remove(&k)` | `remove(&k).await` |
| 缺失时初始化 | `get_or_insert_with(k, f)` | `get_or_insert_with(k, f).await` |
| 存在时更新或删除 | `compute_if_present(&k, f)` | `compute_if_present(&k, f).await` |
| 批量写入 | `batch_insert(pairs)` | `batch_insert(pairs).await` |
| 按输入顺序读取 | `batch_get(&keys)` | `batch_get(&keys).await` |
| 批量删除 | `batch_remove(keys)` | `batch_remove(keys).await` |
| 捕获快照视图 | `snapshot_view()` | `snapshot_view().await` |

```rust
use starshard::ShardedHashMap;

let map = ShardedHashMap::new(8);
map.entry("jobs").or_insert(0);
map.entry("jobs").and_modify(|n| *n += 1);
assert_eq!(map.get(&"jobs"), Some(1));
```

- `Entry` 的类型反映句柄创建时的状态。每个修改方法都会在锁内重新检查键，链式调用不会一直持有同一把锁。
- `compute_if_absent` 等价于缺失时初始化。`compute_if_present` 的同步回调接收 `&V`，异步回调接收复制出的 `V`。回调返回 `None` 时删除该键。
- 持锁执行的回调应尽量简短，不能通过原 map 或它的克隆再次操作同一张表。
- 在 3.0 中，同步和异步 `OccupiedEntry::remove_entry()` 都返回删除时实际存储的键值对。按 `Eq` 相等的查询键和存储键可以携带不同信息。
- `batch_insert` 返回新增逻辑键数，重复键保留最后写入的值。`batch_remove` 返回实际删除数。`batch_get` 保留输入顺序和重复位置，缺失位置返回 `None`。
- 分片布局稳定时，批量操作按分片分组。其他调用可以观察到部分完成的批次，取消后已提交的修改仍会保留。`len()` 使用原子计数，写入结束后与实际键数一致。跨键读取需要同一时点的数据时，请使用快照。

### 非阻塞访问和原子编辑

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

若任一必要读锁不可用，两个映射都立即返回 `Err(WouldBlock)`。缺失返回 `Ok(None)`。`try_get` 和 `try_read_with` 在两端都是同步方法，后者仅在短回调内借用值。Tokio 的原地更新和条件删除需要 `.await`。更新命中时闭包只执行一次，发生 panic 时已完成的修改可能保留。回调不得重入映射。

两端都可以同步调用 `try_insert(key, value)` 和 `try_remove(&key)`。写入遇忙返回原始 `Err((key, value))`，删除遇忙返回 `Err(WouldBlock)`。成功时返回 `Ok(旧值)`，无旧值为 `Ok(None)`。Tokio 的 `get_timeout`、`insert_timeout`、`remove_timeout` 在相应参数后追加 `Duration` 并使用 `.await`，需要开启时间驱动。超时沿用遇忙返回值，取消 Future 会丢弃输入。超时约束 Tokio 锁等待，同步用户代码和策略记账无法抢占。立即和限时写删在提交时更新权重，容量清理由常规修改、维护任务或显式 `enforce_eviction_limits()` 完成。在此之前可能超限。

两种映射的 `try_entry` 都是同步调用。在同一个临界区内，闭包可根据当前值选择 `Keep`、`Set` 或 `Remove` 并返回业务结果。获取不到锁时返回 `Err((key, decide))`，闭包尚未调用，可稍后重试。闭包不能重入映射，也不能等待异步操作。容量维护与 `try_insert` 一样延后执行。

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

Linux 直接索引命中后使用常规分片读锁。通过目录条带访问时，同步热读在条带保护下尝试读取分片。macOS 上遇忙时短暂自旋后重试一次，仍遇忙则让出一次执行机会，再按常规方式等待读锁。其他平台保留最多三次自旋重试。立即读不会让步。Tokio 遇到争用时回到常规路由。迁移期间、启用锁采集或配置淘汰时，两端均使用常规路由。用 `batch_read_with` 批量投影、`batch_update_with` 批量原地更新，按输入位置返回结果。对于 `String` 键，可向 `batch_read_borrowed` 和 `batch_update_borrowed` 直接传入 `&[&str]`。同键按输入顺序处理，跨分片不保证原子性。闭包须简短且不得重入。

`with_capacity(预期条目数, 分片数)` 保留惰性分配。`try_reserve(额外条目数)` 按活动槽均摊预留，分布倾斜仍可能触发扩容。`shrink_to_fit()` 跳过仍被 Cow 视图持有的表。Tokio 版预留、收缩均需等待。

### 合并同键加载

```rust
use starshard::loading::LoadingMap;

# tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
let cache = LoadingMap::<u64, String, std::io::Error>::new(8, 16);
let value = cache.try_get_with_async(42, async { Ok("ready".to_owned()) }).await.unwrap();
assert_eq!(value.as_str(), "ready");
# });
```

同步调用方使用 `try_get_with`，两端共享同一轮加载。仅发起方执行初始化，主动写入或删除会阻止旧加载结果回填。取消发起方会令等待者收到 `LoadError::Cancelled`，需要超时时可在调用处使用 Tokio 的超时机制。上限约束尚未结束的加载，含被覆盖后仍在执行的初始化。`LoadingMap::new` 只限制在途数量。

需要区分请求来源时，使用 `try_get_with_source` 或 `try_get_with_source_async`。成功结果分别标记为驻留命中 `Hit`、本次调用回源 `Loaded` 或复用其他调用的结果 `Shared`。返回加载值并不保证已经驻留。`invalidate_all()` 清除物理记录并使已登记的加载失效。等待者收到 `Invalidated`，尚未退出的加载仍占用许可。监听器在解锁后执行，此时可能已有新值。

启用 `lifecycle` 后，`try_with_cache` 让同步和 Tokio 加载共用 TTL、空闲期限 TTI、权重与容量策略。命中续期不超过最初的 TTL。可选的 `admission_width` 控制频率估算表，设为 `None` 时关闭。容量不足时，加载键的估算频率须超过每个候选受害键。拒绝驻留时同轮调用仍收到结果，`cache_stats().unwrap().rejected` 记录次数。主动写入绕过准入，删除和覆盖阻止旧加载回填。可用 `clean_expired` 定期回收，`set_removal_callback` 在解锁后通知。加载期间不持锁，登记和驻留管理使用同步锁。

在共享加载缓存前，可用 `set_expiry` 按键和值选择后续写入或成功加载的硬期限。回调在锁外运行，已有记录不变，空闲续期仍受该期限约束。`Duration::ZERO` 允许同轮共享，但不保留加载结果。`peek` 可查看加载缓存和两种 TTL 映射中的有效值，不续期、不调整淘汰顺序，也不清理过期记录。

配置权重预算并开启准入后，每个宽度至少为 256 列的频率表会额外记录近期被拒的键。短时间内重复被拒的请求足够多时，缓存会清空历史频次，给新热点重新竞争的机会。驻留值、过期时间和容量限制保持不变。宽度 4,096 时额外位图为 512 B。位图可能误判，建议同时检查扫描和热点切换的命中率。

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

## 快照

| 模式 | 捕获和复用成本 |
| --- | --- |
| `Clone`（默认） | 每次生成独立快照。`snapshot_view()` 复制已初始化的分片。 |
| `Cached` | 写入前可反复复用 `shared_snapshot()`，捕获视图时仍会复制分片。 |
| `Cow` | `snapshot_view()` 共享分片。旧视图仍持有某分片时，对该分片的首次写入会复制它。 |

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

捕获时按顺序读取两代目录和分片，写入者可能需要等待。Cow 视图可以在释放锁后借用条目进行遍历，长期持有旧视图会延长旧分片的内存占用。`clear` 和 `drain` 在移除第一条数据前完成所有必要的 Cow 复制。准备期间若 `Clone` 发生 panic，原有数据和版本保持不变。

`shared_snapshot()` 会生成 `Arc<Vec<(K, V)>>`。在 Cached 和 Cow 模式下，缓存命中只需校验版本，无需获取路由锁。`iter()` 返回拥有所有权的条目，同步版返回迭代器，异步版返回向量。`keys()` 和 `values()` 只复制需要的一侧。`advanced` 的 `cow_snapshot()` 也使用已生成的条目向量。写入后可用 `release_stale_snapshot()` 释放映射持有的失效缓存引用，已返回的快照仍然有效。版本用于标识变化，`snapshot_at_version` 只返回匹配的当前版本。

启用 `serde` 后，同步 map 序列化为包含 `shard_count` 和 `entries` 的对象，反序列化时通过 `S::default()` 重建哈希器。`SnapshotView` 和异步 `async_snapshot_serializable().await` 返回的包装类型都序列化为键值对数组。先捕获 Cow 视图再序列化可避免复制键和值。

视图支持借用查询 `get`、`contains`、`keys`、`values`、按顺序返回的 `batch_get` 和惰性 `diff`。查询不获取原表锁，每代至多检查一个分片。`capacity()` 统计持有的表容量，`older.additional_capacity(&newer)` 排除与新视图共享的表。两者均不计键和值内部的堆分配。

用 `latest.retained_stats([&first, &second], |_, value| value.len())` 估算多份旧视图额外占用。统计排除当前视图仍持有的表，按物理表去重，报告表数、条目数、容量及自定义权重。值内部共享的堆内存需要由估算函数自行处理。

## 调整分片数量

调用者指定目标分片数。`rebalance_to(target, RebalanceOptions::default())` 在独占路由锁期间准备新布局。设置 `background = true` 时分批推进，方法仍会等待迁移完成。

3.0 可在当前调用中选择共享路由并等待迁移完成。`RebalanceMode::Shared` 始终分批推进，先恢复并完成已有迁移，再到达目标布局。返回的 `moved_entries` 仅统计本次调用实际搬迁的记录，不计其他工作者和前台提升。Tokio 版本在调用后加 `.await`，取消后可继续推进。`Exclusive` 沿用 `rebalance_to` 的配置。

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

### 手动在线迁移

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

同步迁移期间，如果前台操作先于搬迁任务将旧键移入尚未分配存储的目标表，会在目标分片锁内按当前总长度和分片数预留容量。此举可能提前分配内存，可减少后续批次扩容时的重复复制。时间预算按提交边界检查，分配、用户代码和锁等待都可能造成超时。

同步在线迁移时，普通插入和批量插入在目标表仍有空位、且未被 Cow 视图共享时，只查一次目标表。若键仍在旧代，直接移动原键并写入新值，保持键身份、长度与版本计数。目标表已满或仍被视图引用时走原有复制和扩容流程。

同步共享迁移时，无时间预算的批次每次持有源和目标分片锁最多搬迁 4 个键，有时间预算时最多 16 个键。两种方式都受整批键数上限约束。同步和 Tokio 的限时共享迁移在源表和目标表都没有被快照共享时，可在同一次持锁期间复用可写表，仍在逐键提交之间检查取消和时间预算。

迁移开始后，新写入进入当前代。Linux 同步点读与插入在迁移期间跳过已失效的目录条带。读取先查当前代，未命中时回查上一代。同步点读借用旧分片句柄，在投影结束前保留旧目录读锁。回调应简短且不得重入。普通 `remove`、`remove_borrowed` 和 `batch_remove` 直接从键所在的一代删除，省去搬迁和创建空目标分片的开销。批量读取分组持有目录锁，冷分片可以在组间初始化。

读多写少时可调用 `publish_read_directory()`，在路由锁内发布当前分片引用的不可变副本。点查已发布槽位时跳过目录锁，数据仍实时可见。未初始化槽位按需回查，重新发布可纳入新槽位。切换布局自动失效，或用 `release_read_directory()` 主动释放。Tokio 版这两个方法都需要 `.await`。

可用 `advance_rebalance_shared(&options)` 逐批手动推进。搬迁时持有共享路由，先锁目标，再复核来源，跳过已删除或已搬迁的键。后续调用在独占路由下回收空槽。重复调用直到完成，暂停时先恢复。此模式的耗时包含共享路由下的搬迁，不能当作全局停顿。

后台任务可选 `spawn_rebalance_with_mode(target, options, RebalanceMode::Shared)`，自动扩缩容使用 `AutoScaler::set_rebalance_mode`。默认仍为独占批次。用 `rebalance_timings()` 分开读取路由等待、共享工作和独占时间。共享时间包含等待数据锁，`last_pause_ns` 在共享搬迁时为零。

`advance_rebalance(n)` 按源槽位计数。`advance_rebalance_with_options` 通过 `batch_size` 限制条目数，在安全提交边界检查 `max_pause_ns`。传入 0 关闭时间限制。锁等待、分片复制和用户代码可能使实际耗时超过预算，可用 `rebalance_telemetry()` 查看实测暂停时间和超限次数。进度在批次边界公布，取消或异常展开时也会计入已经完成的搬迁。

### 后台迁移任务

```rust
use starshard::{RebalanceOptions, ShardedHashMap};

let map = ShardedHashMap::<u64, u64>::new(8);
map.insert(1, 10);
let handle = map.spawn_rebalance(32, RebalanceOptions::default()).unwrap();
assert!(handle.join().unwrap().completed);
assert_eq!(map.get(&1), Some(10));
```

`pause_rebalance()` 和 `resume_rebalance()` 控制推进。任务句柄支持 `cancel()` 和 `join()`，丢弃句柄时会请求取消，异步句柄还会中止等待中的任务。两代数据仍然可达，之后可以手动推进或启动新任务。当前版本需要显式指定扩缩容目标。

## 容量淘汰

启用 `lifecycle` 后，可通过 `EvictionConfig` 选择 LRU 或 LFU，通过 `EvictionOptions` 选择 FIFO。全局条目上限 `max_entries` 和按当前路由计算的分片上限 `max_items_per_shard` 互斥，0 是有效上限。两者均可配合权重预算使用。

若小规模热点和连续扫描交替出现，可试用 `EvictionOptions::new(config).with_lru_reuse_window(2048)`。条目第二次被访问后，LRU 排序时将其最近访问时间戳向后推 2,048 个策略事件。再次命中只刷新窗口，较长窗口可能延缓热点切换。默认值 0 保持原有行为。FIFO、LFU、条目上限和权重预算均不受影响。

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

估算函数在锁内执行，应对相同条目状态给出稳定权重。权重预算不包含旧快照和分配器开销。FIFO 替换值时保留插入时间顺序，LRU 和 LFU 使用逻辑访问历史。快照扫描和物理迁移保持原有排名。

- **调度方式**　`try_with_manual_eviction` 要求 `background_enabled = false`，常规修改后仍会执行容量维护。同步手动构造器接受借用数据。支持后台任务的构造器要求数据满足 `'static`。`try_with_eviction` 和 `try_with_eviction_options` 返回启动错误，`with_eviction` 在失败时会 panic。
- **任务管理**　自动维护在最后一个外部 map 句柄释放后停止。异步启动需要已进入启用时间驱动的 Tokio 运行时。`spawn_eviction_task()` 可显式启动支持取消和等待结束的任务，`eviction_worker_status()` 返回其状态。
- **异常恢复**　并发、取消、panic 和调整分片数量都可能留下待处理的维护工作。可检查 `eviction_runtime_stats()`，调用 `enforce_eviction_limits()` 或等后续修改和定时维护处理。`evict(n)` 和 `evict_lru(n)` 的参数是目标剩余条目数，返回实际删除数。
- **回调**　`set_evict_callback` 在释放数据锁和元数据锁后同步执行，允许重新访问 map。回调 panic 会被隔离，同线程嵌套通知会被抑制。`clear_evict_callback` 移除回调。
- **指标**　即使没有配置容量策略，`metrics_snapshot()` 和 `reset_metrics()` 也可读取或重置按元素累计的共享计数器。各计数器独立采样，核对精确总数时应先停止写入。

普通分片映射的容量构造器拒绝旧版 TTL 选项、自定义淘汰谓词，以及相互冲突的数量限制。启用容量策略的映射会在执行副本写入前拒绝该请求。

### 联合使用过期和容量限制

两种 TTL 映射的 `clear` 都会清空计时器和准入历史，按过期或显式移除分类，返回移除的物理记录数。`metadata()` 和加载缓存的 `cache_metadata()` 分开报告表分配、计时器和策略记录布局以及准入统计数组。树节点空位、用户堆载荷和分配器开销需要另测。

`ttl::TtlMap` 和 `ttl::AsyncTtlMap` 接受手动容量选项，每次写入单独指定 TTL。全局限制使用共享策略索引，先锁目标分片，再根据到期和排名按序重取所需分片并复核。大量条目同时到期时仍可能涉及全部分片。先清理到期项，再按策略淘汰。通过 `set_removal_callback` 在锁外接收 `Expired`、`Capacity` 或 `Explicit`，`ttl_stats()` 按原因计数并报告尚未回收的物理占用。每次物理移除推进一次版本。覆盖存活值只计写入，滑动续期保持内容版本，零 TTL 立即回收。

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

## 事务和副本写入

启用 `advanced` 后，可以使用事务更新多个键。事务按索引升序锁定当前代分片，再按相同规则锁定上一代分片。

```rust
use starshard::{ShardedHashMap, Transaction, TransactionResult};

let map = ShardedHashMap::new(4);
let mut txn = Transaction::new();
txn.write("left", 7);
txn.write("right", 7);
assert!(matches!(map.execute_transaction(txn), TransactionResult::Committed(())));
assert!(map.compare_and_swap(&"left", &7, 8).is_success());
```

`Transaction::read` 将键加入事务涉及的范围，不返回读取结果。发生 panic 时，已执行的操作可能已提交。CAS 失败时返回当前值，键缺失时返回拟写入的新值。

同时启用 `async` 和 `advanced` 后，可通过 `try_with_replication` 配置远端副本。副本总数与写入法定数量均包含主节点。复制写入先在本地执行，排队、本地应用和远端分发共用一个超时。不同 map 句柄上的复制写入保持顺序。失败或取消可能保留已经应用的写入。普通读写只访问本地。副本写入需要 Tokio 时间驱动，当前不提供共识协议或法定数量读取。

## 诊断与可选功能

使用锁诊断与自动扩缩容时，请启用 `advanced` 特性。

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

`lock_wait_breakdown()` 按代次、锁类型和读写方向汇总，最多 20 行。无等待迹象、观察到竞争和仅预算耗尽的成功获取分别累计。取消等待及采集器记账耗时单列。计时包含线程调度，不可将嵌套持锁时间直接相加。

锁计时默认关闭。`lock_profiles()` 汇总当前代活动分片，`lock_profile_details()` 按最近两代、锁类型和读写方向统计等待、持有、取消和中毒恢复。Tokio 在仍有协作预算时出现等待才计入竞争。只在预算耗尽时等待的获取单列为 `budget_exhausted`，这类样本也可能包含锁等待。关闭时保留已完成样本，`reset_lock_profiles()` 会清空记录并丢弃此前在途样本。采集有额外成本，内部淘汰与复制锁不在统计范围。

应用周期调用 `AutoScaler::tick`，传入当前内存用量和是否存在单键热点。稳定或缩容时只需采样原子计数，多分片增长候选才扫描负载偏斜。默认只返回建议。调用 `set_enabled(true)` 后才允许启动任务，调用者须保留返回的句柄并等待结束。启动前按新目录估算剩余内存，迁移中的复制仍可能额外占用内存。

- 启用 `lifecycle` 后使用固定分片的 `ttl::TtlMap` 或 `ttl::AsyncTtlMap`。过期条目立即对读取和快照不可见。`get_and_refresh` 支持滑动过期，应用定期调用 `clean_expired(budget)` 回收空间。返回 0 可能只代表本次扫到了空闲分片。判断两次快照内容是否可能不同，需同时考虑版本和捕获时间。
- 启用 `persistence` 后，使用 `persistence::DurableMap::create` 或 `open` 操作可信的本地专用目录。该阻塞式适配器在每次日志同步后确认，键值必须支持稳定的 JSON 往返转换。用 `checkpoint()` 压缩日志。写入结果不确定时应停写、重开并核对序号。若独立保存了该数据流最近确认的序号，`open_at_least(dir, sequence)` 可拒绝完整但较旧的日志。`repair_incomplete_tail_at_least` 会在截断前先检查该下限。序号相同的不同历史无法仅凭序号区分。详见[恢复契约](src/persistence.rs)。
- 同时启用 `persistence`、`async` 和 `advanced` 后，`DurableReplica::recover(store).await` 返回内存主表和本地磁盘副本。只有副本写入接口进入日志，成功需要两端确认。超时时磁盘操作可能仍在进行，应先停写并核对落盘序号。

启用 `serde` 可直接序列化指标快照、锁明细及迁移遥测，进程内时刻不会写出。扩缩容控制器的 `set_copy_bytes_per_entry` 可把每条目估算复制成本计入内存准入。

`DurableMap::commit_batch` 支持多个 `persistence::Change` 共用一次日志同步。中断后可能恢复出一部分完整记录。`set_log_limit` 限制本次打开期间的变更日志字节，必要时自动生成检查点，重开后需重新设置。快照和临时文件另计。

### 增量检查点与自动组提交

`checkpoint_incremental()` 显式切换到格式 2，首次写出非空分片，后续复用未变分片。备份时需停写并复制完整目录，包括清单引用的 `.part` 文件。旧版无法读取格式 2。降级前调用 `checkpoint()` 转回单文件格式 1。自动压缩沿用最近一次成功发布的格式。

`into_group_commit` 以条数和最长收集时间限制每组。队列满时 `submit` 会等待，收到回执后还需 `wait()` 确认。Tokio 调用方可使用 `commit_async`。取消等待不会撤销已提交给写线程的操作。组内任一输入验证失败会拒绝整组，I/O 结果不确定时要重开并核对序号。调用 `finish()` 排空队列并取回映射。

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

## 基准测试

在 [tail_bench](examples/tail_bench.rs) 的 `shared` 或 `exclusive` 后可追加正整数指定重复次数。多轮模式合并前台操作样本计算 P99，报告迁移耗时的中位数并保留逐轮结果。[长稳脚本](scripts/run_release_soak.sh)核对进程退出和资源回收，单独记录 RSS。

[性能验证记录](ROADMAP_VALIDATION.md)列出固定轨迹的 DashMap 对照、Tokio 关闭诊断的开销、加权命中率和低配 Linux 实测。`advanced` 关闭采集时，Tokio 点操作通过共享路由标记判断是否需要采样。开启 TRACE 日志和开启锁采集是两个独立开关。

[独立对照项目](compare/README.md)隔离竞品依赖。工作负载、比较口径和验收目标见[已确认的方案](docs/ROADMAP-2.6-2.9.md)。

在仓库根目录执行以下命令。Criterion 测量批次耗时与吞吐，`migration_access` 单独测量上一代数据的读取和删除。并发基准复用工作线程，还可使用 `concurrent_read_paths`、`concurrent_cached_snapshot`、`snapshot_modes` 和 `shared_snapshot` 等过滤条件。

```bash
cargo bench --locked --bench bench_main -- concurrent_mixed
cargo bench --locked --features async --bench bench_main -- batch_reads
cargo bench --locked --features async --bench bench_main -- batch_mutations
cargo bench --locked --features async --bench bench_main -- migration_access
cargo bench --locked --all-features --bench bench_main -- snapshot_rebuild
cargo bench --locked --all-features --bench bench_main -- global_trim
```

### 可复现的并发压测

前三个示例的参数依次为并发数、每个线程或任务的操作数、键空间大小、分片数、热点百分比和随机种子。先填满键空间，再独立选择键和操作，读取、插入、删除的概率分别为 80%、10%、10%。热点百分比控制直接选择键 0 的概率，其余请求从整个键空间均匀取样。种子可以复现各线程或任务的请求序列，并发执行顺序仍可能变化。

```bash
cargo run --locked --release --example stress_test -- 8 100000 10000 64 0 42
cargo run --locked --release --features async --example stress_test_async -- 8 100000 10000 64 0 42
cargo run --locked --release --example stress_test_mixed -- 16 50000 100 16 90 42
cargo run --locked --release --features advanced --example stress_test_transaction
```

每轮混合压测都校验返回值、实际新增和删除数、最终长度及快照键唯一性。JSON 吞吐包含请求生成和循环内校验。每个线程或任务最多采样 4,096 次调用，延迟包含计时开销。事务示例在调整分片数量期间让不同线程以相反顺序写入成对的键，检查快照能否同时看到一对更新。

### 迁移期间的批量读取

前三个混合压测示例可在种子后追加读取宽度和迁移间隔。宽度 1 保留单键读取。宽度至少为 3 时，每批末尾两个位置分别检查固定命中和固定未命中，写入和删除始终只操作单键。间隔为 0 时关闭迁移。正数 N 表示线程或任务 0 从第 0 次调用开始，每 N 次调用推进一个源槽位，在两个相邻分片数之间往返。收尾阶段在计时外完成未结束的迁移。

```bash
cargo run --locked --release --all-features --example stress_test -- 8 10000 4096 127 0 99 64 40
cargo run --locked --release --all-features --example stress_test_async -- 8 10000 4096 127 0 99 64 40
```

`operations` 和延迟按前台调用统计，`key_operations` 计入全部读取位置和单键写操作，`hits` 对应 `read_probes` 中的命中位置数。吞吐包含循环内的迁移开销。对照条件见[路线图](ROADMAP.md)。

单独测分配时，运行时之后的参数为驻留条目数、迭代数、样本数、快照模式、批宽和分片数。每第四个位置固定未命中。计数阶段单独执行 16 批，`allocation_calls / counter_operations` 为每批分配调用数。

```bash
cargo run --locked --release --features async --example roadmap_ab_bench -- batch-read sync 1024 1024 7 cow 1024 64
cargo run --locked --release --features async --example roadmap_ab_bench -- batch-read async 1024 1024 7 cow 1024 64
```

### 迁移诊断

最后一个参数为暂停预算，单位为纳秒。传入 0 时关闭时间限制，每批最多搬迁 128 条。省略该参数时，压测程序默认使用 50,000 纳秒预算。

```bash
cargo run --locked --release --features async --example roadmap_ab_bench -- migration sync 16384 1 7 cow 0
cargo run --locked --release --features async --example roadmap_ab_bench -- migration async 16384 1 7 cow 0
```

分配和复制计数采用独立轮次。请求分配字节数不能代表内存峰值。建议在空闲机器上使用相同的构建参数和输入，按 A1/B1/B2/A2 顺序交替运行基线和候选版本，先检查基线波动再判断耗时变化。

## 验证

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo test --locked --all-features --doc -- --include-ignored
bash scripts/verify_feature_matrix.sh
cargo doc --locked --all-features --no-deps
```

## 许可证

可任选 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
