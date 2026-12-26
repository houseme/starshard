use starshard::{ShardedHashMap, SnapshotChange, SnapshotMode};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
struct Identity(u64);

impl Hasher for Identity {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(31).wrapping_add(u64::from(b));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

type Routed = BuildHasherDefault<Identity>;

#[test]
fn sparse_dual_generation_lookups_survive_drain_and_map_drop() {
    for mode in [SnapshotMode::Clone, SnapshotMode::Cached, SnapshotMode::Cow] {
        let map =
            ShardedHashMap::with_shards_and_hasher_and_snapshot_mode(4099, Routed::default(), mode);
        assert!(map.snapshot_view().get(&3).is_none());
        map.batch_insert([(0u64, 0), (13, 1), (4098, 2)]);
        let original = map.snapshot_view();
        map.start_rebalance_online(11).unwrap();
        map.advance_rebalance(1);
        map.insert(24, 3); // Shares active slot with a previous-only key.
        let migrating = map.snapshot_view();
        map.advance_rebalance(4099);
        let finished = map.snapshot_view();
        map.clear();
        drop(map);
        assert_eq!(migrating.shard_count(), 11);
        assert_eq!(
            migrating.batch_get(&[4098, 24, 13, 2, 13, 0]),
            [Some(&2), Some(&3), Some(&1), None, Some(&1), Some(&0)]
        );
        assert!(migrating.contains(&13));
        assert!(!migrating.contains(&2));
        assert_eq!(
            original.diff(&migrating).collect::<Vec<_>>(),
            [SnapshotChange::Added {
                key: &24,
                value: &3
            }]
        );
        assert_eq!(migrating.diff(&finished).count(), 0);
        assert_eq!(
            finished.diff(&original).collect::<Vec<_>>(),
            [SnapshotChange::Removed {
                key: &24,
                value: &3
            }]
        );
    }
}

#[test]
fn borrowed_keys_and_diff_use_each_views_hasher_even_at_equal_versions() {
    let old =
        ShardedHashMap::with_shards_and_hasher(31, std::collections::hash_map::RandomState::new());
    let new =
        ShardedHashMap::with_shards_and_hasher(31, std::collections::hash_map::RandomState::new());
    for map in [&old, &new] {
        map.insert("shared".to_string(), 42);
    }
    old.insert("job".to_string(), 1);
    new.insert("job".to_string(), 2);
    let a = old.snapshot_view();
    let b = new.snapshot_view();
    assert_eq!(a.version(), b.version());
    assert_eq!(a.get("job"), Some(&1));
    assert_eq!(
        b.batch_get(["job", "missing", "shared"]),
        [Some(&2), None, Some(&42)]
    );
    assert!(b.contains("shared"));
    assert_eq!(
        b.keys().zip(b.values()).collect::<Vec<_>>(),
        b.iter().collect::<Vec<_>>()
    );
    assert_eq!(
        a.diff(&b).collect::<Vec<_>>(),
        [SnapshotChange::Updated {
            key: &"job".to_string(),
            before: &1,
            after: &2
        }]
    );
}

#[derive(Clone)]
struct Key(u64, Arc<AtomicBool>);
impl Hash for Key {
    fn hash<H: Hasher>(&self, hash: &mut H) {
        assert!(
            !self.1.load(Ordering::Relaxed),
            "shared shard was traversed"
        );
        hash.write_u64(self.0);
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Key {}

#[test]
fn cow_diff_skips_unchanged_shards_while_changes_are_borrowed() {
    let map = ShardedHashMap::with_shards_and_hasher_and_snapshot_mode(
        3,
        Routed::default(),
        SnapshotMode::Cow,
    );
    let blocked = Arc::new(AtomicBool::new(false));
    let touched = Key(2, Arc::default());
    map.insert(Key(1, blocked.clone()), 10);
    map.insert(touched.clone(), 20);
    let old = map.snapshot_view();
    map.insert(touched.clone(), 21);
    let new = map.snapshot_view();
    blocked.store(true, Ordering::Relaxed);
    assert_eq!(old.diff(&old.clone()).count(), 0);
    let mut changes = old.diff(&new);
    let Some(SnapshotChange::Updated { key, before, after }) = changes.next() else {
        panic!()
    };
    assert_eq!(key.0, 2);
    assert!(std::ptr::eq(before, old.get(&touched).unwrap()));
    assert!(std::ptr::eq(after, new.get(&touched).unwrap()));
    assert!(changes.next().is_none());
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_views_support_synchronous_queries_across_shrink_and_replacement() {
    let map = starshard::AsyncShardedHashMap::with_shards_and_hasher_and_snapshot_mode(
        17,
        Routed::default(),
        SnapshotMode::Cow,
    );
    map.batch_insert((0..1024u64).map(|k| (k, k))).await;
    let before = map.snapshot_view().await;
    map.start_rebalance_online(3).await.unwrap();
    map.advance_rebalance(4).await;
    let mid = map.snapshot_view().await;
    assert_eq!(before.diff(&mid).count(), 0);
    map.remove(&10).await;
    map.insert(100, 99).await;
    map.insert(1050, 77).await;
    let latest = map.snapshot_view().await;
    drop(map);
    assert_eq!(
        mid.batch_get(&[100, 10, 1050]),
        [Some(&100), Some(&10), None]
    );
    let changes: Vec<_> = mid.diff(&latest).collect();
    assert_eq!(changes.len(), 3);
    assert!(changes.contains(&SnapshotChange::Added {
        key: &1050,
        value: &77
    }));
    assert!(changes.contains(&SnapshotChange::Updated {
        key: &100,
        before: &100,
        after: &99
    }));
    assert!(changes.contains(&SnapshotChange::Removed {
        key: &10,
        value: &10
    }));
}

#[test]
fn retained_capacity_and_diff_follow_the_shard_when_it_becomes_previous() {
    let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    map.batch_insert((0..128).map(|k| (k, k)));
    let view = map.snapshot_view();
    assert!(view.capacity() >= 128);
    assert_eq!(view.additional_capacity(&view.clone()), 0);
    map.start_rebalance_online(7).unwrap();
    let moving = map.snapshot_view();
    assert_eq!(view.additional_capacity(&moving), 0);
    assert_eq!(moving.additional_capacity(&view), 0);
    assert_eq!(moving.diff(&view).count(), 0);
    map.advance_rebalance(3);
    let current = map.snapshot_view();
    assert_eq!(view.additional_capacity(&current), view.capacity());
    assert_eq!(view.diff(&current).count(), 0);
}

#[test]
fn retained_cost_counts_each_physical_table_only_once() {
    let map = starshard::ShardedHashMap::with_snapshot_mode(1, starshard::SnapshotMode::Cow);
    map.insert(1, String::from("first"));
    let a = map.snapshot_view();
    let b = map.snapshot_view();
    map.insert(1, String::from("second"));
    let c = map.snapshot_view();
    map.start_rebalance_online(8).unwrap();
    let during = map.snapshot_view();
    let cost = during.retained_stats([&a, &b, &c, &a], |_, v| v.len());
    assert_eq!(
        (cost.tables, cost.entries, cost.estimated_weight),
        (1, 1, 5)
    );
    assert_eq!(cost.capacity, a.capacity());
    map.advance_rebalance(1);
    let latest = map.snapshot_view();
    let cost = latest.retained_stats([&a, &b, &c, &during], |_, v| v.len());
    assert_eq!(
        (cost.tables, cost.entries, cost.estimated_weight),
        (2, 2, 11)
    );
    assert_eq!(latest.retained_stats([&latest], |_, _| panic!()).tables, 0);
}
