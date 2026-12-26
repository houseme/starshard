#![cfg(feature = "lifecycle")]

use rustc_hash::FxBuildHasher;
use starshard::{CapacityPolicy, EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

#[derive(Clone, PartialEq, Eq)]
struct Collision(usize);

impl Hash for Collision {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u8(0);
    }
}

#[test]
fn count_and_shard_trims_dispatch_in_policy_order_even_after_a_callback_panic() {
    // All entries share one data shard and one metadata collision bucket.
    // Touching keys in reverse puts the last scanned entries first for LRU.
    const KEEP: usize = 128;
    const BURST: usize = 13;
    for policy in [
        CapacityPolicy::Fifo,
        CapacityPolicy::Lfu,
        CapacityPolicy::Lru,
    ] {
        for by_shard in [false, true] {
            let config = EvictionConfig {
                max_entries: (!by_shard).then_some(KEEP),
                max_items_per_shard: by_shard.then_some(KEEP),
                background_enabled: false,
                ..Default::default()
            };
            let map = ShardedHashMap::try_with_manual_eviction(
                7,
                FxBuildHasher,
                SnapshotMode::Cow,
                EvictionOptions::new(config).with_policy(policy),
            )
            .unwrap();
            let entries = |k| (Collision(k), k);
            map.batch_insert((0..KEEP).map(entries));
            for key in (0..KEEP).rev() {
                assert_eq!(map.get(&Collision(key)), Some(key));
            }
            let old = map.snapshot_view();
            let callbacks = Arc::new(Mutex::new(Vec::new()));
            let output = callbacks.clone();
            map.set_evict_callback(move |k, v| {
                let mut events = output.lock().unwrap();
                events.push((k.0, *v));
                let first = events.len() == 1;
                drop(events);
                assert!(!first, "injected callback failure");
            });
            assert_eq!(map.batch_insert((KEEP..KEEP + BURST).map(entries)), BURST);
            assert_eq!(map.enforce_eviction_limits(), 0);
            let expected: Vec<_> = (0..BURST)
                .map(|i| {
                    let key = match policy {
                        CapacityPolicy::Fifo => i,
                        CapacityPolicy::Lru => KEEP - 1 - i,
                        CapacityPolicy::Lfu => KEEP + i,
                    };
                    (key, key)
                })
                .collect();
            assert_eq!(*callbacks.lock().unwrap(), expected);
            assert_eq!(map.len(), KEEP);
            assert_eq!(old.len(), KEEP);
            assert_eq!(map.eviction_runtime_stats().callback_panics, 1);
            assert_eq!(map.metrics_snapshot().evictions as usize, BURST);
            for (key, _) in expected {
                assert!(!map.contains(&Collision(key)));
            }
        }
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelling_a_large_trim_before_commit_retries_without_duplicate_callbacks() {
    use starshard::AsyncShardedHashMap;
    use std::task::{Context, Waker};
    let config = EvictionConfig {
        max_entries: Some(2048),
        background_enabled: false,
        ..Default::default()
    };
    let map = AsyncShardedHashMap::with_eviction(1, config);
    map.batch_insert((0..2048).map(|k| (k, k))).await;
    let callbacks = Arc::new(Mutex::new(Vec::new()));
    let output = callbacks.clone();
    map.set_evict_callback(move |key, _| output.lock().unwrap().push(*key));

    // Planning takes a Tokio read permit per candidate. Exhaust a fresh
    // cooperative budget, then cancel before the first removal.
    tokio::task::yield_now().await;
    {
        let mut trim = std::pin::pin!(map.evict(1792));
        assert!(
            trim.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    assert!(callbacks.lock().unwrap().is_empty());
    assert_eq!(map.len().await, 2048);
    assert!(map.eviction_runtime_stats().dirty);
    assert_eq!(map.evict(1792).await, 256);
    assert_eq!(map.evict(1792).await, 0);
    assert_eq!(*callbacks.lock().unwrap(), (0..256).collect::<Vec<_>>());
    assert!(!map.eviction_runtime_stats().pending);
    assert_eq!(map.eviction_runtime_stats().tracked_entries, 1792);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn zero_weight_prefix_cannot_short_circuit_a_combined_limit() {
    let options = || {
        EvictionOptions::new(EvictionConfig {
            max_entries: Some(120),
            background_enabled: false,
            ..Default::default()
        })
        .with_policy(CapacityPolicy::Fifo)
        .with_memory_budget(20, |_: &usize, &weight| weight)
    };
    let map =
        ShardedHashMap::try_with_manual_eviction(1, FxBuildHasher, SnapshotMode::Cow, options())
            .unwrap();
    let other = starshard::AsyncShardedHashMap::try_with_manual_eviction(
        1,
        FxBuildHasher,
        SnapshotMode::Cow,
        options(),
    )
    .unwrap();
    // A count-only trim would stop after eight entries, all of weight zero.
    let entries = || (0..128).map(|k| (k, usize::from(k >= 100)));
    map.batch_insert(entries());
    other.batch_insert(entries()).await;
    for stats in [map.eviction_runtime_stats(), other.eviction_runtime_stats()] {
        assert_eq!(stats.tracked_entries, 20);
        assert_eq!(stats.estimated_weight, 20);
        assert!(!stats.pending);
    }
    let keys: Vec<_> = (0..128).collect();
    let expected: Vec<_> = keys.iter().map(|&k| (k >= 108).then_some(1)).collect();
    assert_eq!(map.batch_get(&keys), expected);
    assert_eq!(other.batch_get(&keys).await, expected);
}

#[test]
fn a_weighted_trim_accounts_for_more_than_one_machine_word_across_generations() {
    let map = ShardedHashMap::try_with_manual_eviction(
        1,
        FxBuildHasher,
        SnapshotMode::Cow,
        EvictionOptions::new(EvictionConfig {
            max_entries: Some(8),
            background_enabled: false,
            ..EvictionConfig::default()
        })
        .with_policy(CapacityPolicy::Fifo)
        .with_memory_budget(usize::MAX, |_: &usize, weight: &usize| *weight),
    )
    .unwrap();
    map.batch_insert([(0, 0), (1, usize::MAX)]);
    let old = map.snapshot_view();
    map.start_rebalance_online(3).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    map.set_evict_callback(move |key, _| observed.lock().unwrap().push(*key));
    map.batch_insert([(2, usize::MAX), (3, usize::MAX)]);
    assert_eq!(*events.lock().unwrap(), [0, 1, 2]);
    assert_eq!(old.len(), 2);
    assert_eq!(map.enforce_eviction_limits(), 0);
    assert_eq!(
        map.batch_get(&[0, 1, 2, 3]),
        [None, None, None, Some(usize::MAX)]
    );
    let stats = map.eviction_runtime_stats();
    assert_eq!(stats.estimated_weight, usize::MAX);
    assert!(!stats.pending && !stats.dirty && !stats.weight_overflow);
}
