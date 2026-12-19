# Starshard 2.x 与 1.x 使用差异说明

## 1. 适用范围

- 1.x 系列：`1.0.0` ~ `1.2.x`
- 2.x 系列：`2.0.0` ~ `2.5.x`

本文聚焦**使用层面**差异与迁移建议，不展开内部重构细节。

## 2. 一句话总结

- 基础 KV API 大多保持兼容。
- 主要变化是：
  - `2.0.0` 的分片安全构造策略升级，
  - `2.1+` 新增可选重平衡 API，
  - `2.2+` 新增可选快照模式。

## 3. 核心差异总览

| 维度 | 1.x | 2.x |
|---|---|---|
| 分片数量安全 | 超大 `shard_count` 可能带来内存风险 | 默认 `MAX_SHARDS` 保护，并提供严格构造器 |
| 构造器策略 | 以直接构造为主 | 兼容构造 + capped 构造 + strict 构造 |
| 动态重平衡 | 不支持 | `rebalance_to`、`start_rebalance_online`、`advance_rebalance` |
| 快照策略 | 传统路径 | `SnapshotMode::{Clone, Cached, Cow}` |
| 升级改造量 | - | 默认使用场景改造量低，可渐进启用新能力 |

## 4. 使用差异详解

### 4.1 构造器与分片安全（`2.0.0`）

2.x 的实质变化：

- 兼容构造器继续可用，但对超大请求会进行保护性钳制。
- 新增 capped 构造器：
  - `with_shards_and_hasher_capped(...)`
- 新增 strict 构造器（超限返回 `ShardCountError`）：
  - `try_with_shards_and_hasher(...)`
  - `try_with_shards_and_hasher_capped(...)`

建议在“外部输入/用户配置”场景使用 strict：

```rust
use starshard::ShardedHashMap;
use rustc_hash::FxBuildHasher;

let map = ShardedHashMap::<String, i32>::try_with_shards_and_hasher_capped(
    4096,
    FxBuildHasher,
    8192,
)?;
```

迁移提示：
- 如果 1.x 时依赖“超大 shard_count 一定原样生效”，升级后务必复核该路径。

### 4.2 动态重平衡 API（`2.1+`）

1.x 不支持动态重平衡。

2.1+ 新增：
- 停顿式：
  - `rebalance_to(new_shard_count, options)`
- 在线渐进式：
  - `start_rebalance_online(new_shard_count)`
  - `advance_rebalance(batch_shards)`
  - `rebalance_status()`

```rust
use starshard::{RebalanceOptions, ShardedHashMap};

let m: ShardedHashMap<String, i32> = ShardedHashMap::new(8);
m.rebalance_to(32, RebalanceOptions::default())?;
```

### 4.3 快照模式选型（`2.2+`）

2.2+ 将快照策略显式化：
- `SnapshotMode::Clone`（默认）
- `SnapshotMode::Cached`
- `SnapshotMode::Cow`

并新增模式构造器：
- `with_snapshot_mode(...)`
- `with_shards_and_hasher_and_snapshot_mode(...)`
- `with_shards_and_hasher_capped_and_snapshot_mode(...)`

```rust
use starshard::{ShardedHashMap, SnapshotMode};

let map: ShardedHashMap<String, i32> =
    ShardedHashMap::with_snapshot_mode(64, SnapshotMode::Cached);
```

### 4.4 性能相关可见变化

- `batch_insert` / `batch_remove` / `batch_get` 在 2.0 做了分组路径优化。
- async `compute_if_present` 路径在 2.0 做了行为对齐，减少不必要 remove+reinsert。

这些变化通常对调用方透明。

### 4.5 从 2.3.x 升级到 2.4.0

原有 CRUD 和 Entry 签名继续保留，新增 `shared_snapshot()`、`get_borrowed`、`contains_borrowed`、`remove_borrowed` 与 `read_with`。

- `versioned_snapshot()` 和 `snapshot_at_version()` 使用已提交数据的 epoch。无写入时重复快照版本相同，应直接查询返回的版本，不再加一。Map 不保留历史版本，epoch 也不是操作计数器。
- `Cached` 与 `Cow` 共用惰性的全 map 缓存。有效命中绕过 routing，重建使用独立构建锁和有序分片读锁。普通读取可继续，但受锁公平性约束；写入和拓扑切换仍可能等待。使用共享句柄可避免复制拥有所有权的输出。
- 事务使用有序分片锁进行悲观协调，不是 MVCC；快照和迁移修复确保新旧两代中的逻辑键保持一致。
- 复制的 `replica_count` 和 `write_quorum` 包含 primary：两个远端副本加一个 primary 应使用 `QuorumConfig::strict(3)` 或 `majority(3)`。需要处理配置错误时优先使用 `try_with_replication`；`with_replication` 遇到无效拓扑或配置会 panic。
- 复制操作对排队、本地修改和远端 fanout 使用统一截止时间。成功表示达到 quorum，剩余复制任务受跟踪和超时约束，后续复制写入等待其清理完成。错误或取消不会回滚已应用的本地或远端写入。读取仍是本地读取，未提供共识或 read quorum。配置复制功能时，Tokio runtime 需要启用 time driver。
- `lock_profiles()` 在真实采样实现前返回空结果。TTL/淘汰配置及独立指标类型不会自动启用后台调度器。

升级后应验证实际使用的 feature 组合，并重新测量业务延迟、吞吐和内存。分配与哈希次数减少不代表所有负载的吞吐或 p99 都会改善。

### 4.6 从 2.4.0 升级到 2.4.1

本补丁保留现有公开 API 签名和错误枚举变体。它修复提升条目时用户 Hash/Clone 失败导致的数据丢失窗口，将长度和缓存的 unwind 安全结算扩展到单键及事务修改，并在分发前完成全部副本操作复制。异步内存统计包含两代分片，迁移状态也改为一致捕获。

事务中的用户代码发生 panic 时，不会回滚此前已执行的操作。复制准备失败会保留已应用的本地写入，返回 `QuorumFailed`，且不会分发部分远端操作。这些是明确的恢复边界，不是对重入回调、双重 panic 或非协作任务的无条件保证。

本版本也刷新了依赖，包括 Tokio 1.54.1。现有边界保持不变：没有自动 TTL/淘汰调度器、真实锁耗时采样、强制迁移时间预算，也不提供共识或 quorum 读取。业务吞吐/p99 和真实副本故障行为仍需部署环境验证。

### 4.7 从 2.4.2 升级到 2.5.0

现有调用方式、默认特性和序列化格式保持兼容。2.4.2 已支持容量淘汰、分片级 Cow 视图和指定目标的后台迁移。2.5.0 主要调整迁移开销和异常恢复。

- 未命中的删除和条件更新不会创建空分片。在线迁移期间普通删除直接作用于键所在的分片。若监控依赖已初始化槽位数，升级后该数值可能降低。
- 批量读取保留输入顺序和重复位置，跨键一致性读取应使用快照。迁移时目录锁按组释放，冷分片初始化可能需要等待当前组完成。
- `clear` 和 `drain` 在开始移除条目前完成全部 Cow 复制。准备时发生复制异常不会清除已有条目。事务中已执行的写入仍可能在后续操作发生 panic 时保留。

## 5. Feature Flag 提醒

从早期 1.x 升级时，建议重新确认 `Cargo.toml` 的 feature 组合：

```toml
[dependencies]
starshard = { version = "2.5.0", features = ["full"] }
```

## 6. 迁移清单

1. 升级依赖到 2.x（建议 `2.5.x`）。
2. 检查构造入口：
   - 外部输入参数 -> 用 `try_with_*`
   - 内部固定参数 -> 继续兼容构造器即可
3. 仅在需要运行时分片迁移时接入 rebalance API。
4. 快照高频场景评估 `SnapshotMode::Cached` / `Cow`。
5. 执行验证：
   - `cargo test --all-features`
   - 结合业务负载做延迟/吞吐/内存压测

## 7. 兼容性结论

- 对仅使用基础 KV 能力的 1.x 用户，升级到 2.x 通常低风险。
- 对依赖极大分片数或复杂快照/迁移行为的系统，建议做显式迁移验证。
