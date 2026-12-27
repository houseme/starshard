use starshard::{ShardedHashMap, SnapshotMode};

#[derive(Debug)]
struct NoCopy(usize);
impl Clone for NoCopy {
    fn clone(&self) -> Self {
        panic!("value copied")
    }
}

#[test]
fn projections_and_in_place_batches_preserve_order_without_cloning_values() {
    let map = ShardedHashMap::new(5);
    for i in 0..32 {
        map.insert(i, NoCopy(i));
    }
    for scale in [false, true] {
        if scale {
            map.start_rebalance_online(9).unwrap();
        }
        let keys = [0, 5, 999, 0];
        assert_eq!(
            map.batch_read_with(&keys, |v| v.0),
            [Some(0), Some(5), None, Some(0)]
        );
        assert_eq!(
            map.batch_update_with(&keys, |v| {
                v.0 += 1;
                v.0
            }),
            [Some(1), Some(6), None, Some(2)]
        );
        map.batch_update_with(&keys, |v| v.0 -= 1);
    }
    assert_eq!(map.initialized_shards(), 0);
}

#[test]
fn mixed_batches_keep_the_old_cow_cut() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.insert(1, 10);
    let old = map.snapshot_view();
    assert_eq!(
        map.batch_update_with(&[1, 1, 2], |v| {
            *v += 1;
            *v
        }),
        [Some(11), Some(12), None]
    );
    assert_eq!(old.get(&1), Some(&10));
    assert_eq!(map.get(&1), Some(12));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_borrowed_batches_read_both_generations() {
    let map = starshard::AsyncShardedHashMap::new(1);
    map.insert(1, NoCopy(1)).await;
    map.start_rebalance_online(8).await.unwrap();
    map.insert(2, NoCopy(2)).await;
    let keys = [1, 2, 0, 1];
    assert_eq!(
        map.batch_update_with(&keys, |v| {
            v.0 += 1;
            v.0
        })
        .await,
        [Some(2), Some(3), None, Some(3)]
    );
    assert_eq!(
        map.batch_read_with(&keys, |v| v.0).await,
        [Some(3), Some(3), None, Some(3)]
    );
}

#[test]
fn string_keys_accept_borrowed_slices_in_both_layouts() {
    let map = ShardedHashMap::new(4);
    map.insert("a".to_owned(), NoCopy(1));
    for (start, end) in [(1, 3), (3, 5)] {
        let keys = ["a", "b", "a"];
        assert_eq!(
            map.batch_read_borrowed(&keys, |v| v.0),
            [Some(start), None, Some(start)]
        );
        assert_eq!(
            map.batch_update_borrowed(&keys, |v| {
                v.0 += 1;
                v.0
            }),
            [Some(start + 1), None, Some(end)]
        );
        map.start_rebalance_online(7).unwrap();
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn borrowed_async_string_projection_and_edits_preserve_duplicates() {
    let map = starshard::AsyncShardedHashMap::new(3);
    map.insert("key".to_owned(), NoCopy(0)).await;
    let keys = ["key", "miss", "key"];
    assert_eq!(
        map.batch_update_borrowed(&keys, |v| {
            v.0 += 1;
            v.0
        })
        .await,
        [Some(1), None, Some(2)]
    );
    map.start_rebalance_online(1).await.unwrap();
    assert_eq!(
        map.batch_read_borrowed(&keys, |v| v.0).await,
        [Some(2), None, Some(2)]
    );
}

#[test]
fn grouped_reads_and_in_place_hits_reuse_the_route_hash() {
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Clone)]
    struct Counted(String, Arc<AtomicUsize>);
    impl PartialEq for Counted {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Counted {}
    impl Hash for Counted {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.hash(state)
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let keys: Vec<_> = (0..256)
        .map(|i| Counted(format!("{i:0256}"), calls.clone()))
        .collect();
    for shards in [7, 513] {
        let map = ShardedHashMap::new(shards);
        map.batch_insert(keys.iter().cloned().zip(0..keys.len()));
        calls.store(0, Ordering::Relaxed);
        assert!(
            map.batch_get(&keys)
                .into_iter()
                .eq((0..keys.len()).map(Some))
        );
        assert_eq!(calls.swap(0, Ordering::Relaxed), keys.len());
        assert!(
            map.batch_update_with(&keys, |v| {
                *v += 1;
                *v
            })
            .into_iter()
            .eq((1..=keys.len()).map(Some))
        );
        assert_eq!(calls.load(Ordering::Relaxed), keys.len());
    }
}

#[test]
fn grouped_edits_publish_every_callback_even_on_unwind() {
    let map = ShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.insert(1, 0);
    let before = map.snapshot_view();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        map.batch_update_with(&[1, 2, 1, 1], |v| {
            *v += 1;
            assert_ne!(*v, 2, "injected edit panic");
        })
    }));
    assert!(failed.is_err());
    let after = map.snapshot_view();
    assert_eq!(after.version(), before.version() + 2);
    assert_eq!(before.get(&1), Some(&0));
    assert_eq!(after.get(&1), Some(&2));
    assert_eq!(
        map.batch_update_with(&[2, 3], |_| panic!("miss")),
        [None, None]
    );
    assert_eq!(map.snapshot_view().version(), after.version());
    assert_eq!(after.additional_capacity(&map.snapshot_view()), 0);
}

#[test]
fn sparse_directory_can_initialize_a_cold_slot_during_a_dense_batch() {
    use std::hash::BuildHasher;
    let map = ShardedHashMap::new(4);
    let cold = (1_usize..100)
        .find(|k| {
            rustc_hash::FxBuildHasher.hash_one(k) % 4
                != rustc_hash::FxBuildHasher.hash_one(0_usize) % 4
        })
        .unwrap();
    map.insert(0, 1);
    let (started, ready) = std::sync::mpsc::sync_channel(0);
    let (release, wait) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let reader = &map;
        let worker = scope.spawn(move || {
            let first = std::cell::Cell::new(true);
            reader.batch_read_with(&[0; 16], |v| {
                if first.replace(false) {
                    started.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                }
                *v
            })
        });
        ready.recv().unwrap();
        let inserted = map.try_insert(cold, 2);
        release.send(()).unwrap();
        assert_eq!(inserted, Ok(None));
        assert_eq!(worker.join().unwrap(), [Some(1); 16]);
    });
}
