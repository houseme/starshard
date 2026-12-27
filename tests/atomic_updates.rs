//! Low-copy conditional operations must not promote keys just to modify them.
use starshard::{ShardedHashMap, SnapshotMode};
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Debug, PartialEq, Eq, Hash)]
struct Unique(String);

impl Clone for Unique {
    fn clone(&self) -> Self {
        panic!("unexpected key or value clone")
    }
}

impl std::borrow::Borrow<str> for Unique {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[test]
fn borrowed_update_and_remove_do_not_clone_or_materialize_shards() {
    let map = ShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    map.insert(Unique("job".into()), Unique("one".into()));
    let view = map.snapshot_view();
    assert!(map.update_with("absent", |_| panic!()).is_none());
    assert!(map.remove_if("job", |_, _| false).is_none());
    assert_eq!(view.version(), map.snapshot_view().version());
    drop(view);
    map.start_rebalance_online(7).unwrap();
    let result = map.update_with("job", |v| {
        v.0.push('!');
        v.0.len()
    });
    assert_eq!(result, Some(4));
    assert_eq!(map.len(), 1);
    assert_eq!(map.initialized_shards(), 0);
    let (key, value) = map
        .remove_if("job", |k, v| k.0 == "job" && v.0 == "one!")
        .unwrap();
    assert_eq!((key.0.as_str(), value.0.as_str()), ("job", "one!"));
    assert!(map.remove_if("job", |_, _| panic!()).is_none());
    assert!(map.is_empty());
    assert_eq!(map.initialized_shards(), 0);
    assert_eq!(map.advance_rebalance(3), 3);
}

#[test]
fn callback_panic_publishes_partial_mutation_but_predicate_panic_changes_nothing() {
    for mode in [SnapshotMode::Clone, SnapshotMode::Cached, SnapshotMode::Cow] {
        let map = ShardedHashMap::with_snapshot_mode(2, mode);
        map.insert(0, 7);
        let old = map.snapshot_view();
        let cached = map.shared_snapshot();
        assert!(
            catch_unwind(AssertUnwindSafe(|| map.update_with(&0, |v| {
                *v = 9;
                panic!("after mutation")
            })))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(
                || map.remove_if(&0, |_, _| panic!("rejected"))
            ))
            .is_err()
        );
        assert_eq!(map.snapshot_view().version(), old.version() + 1);
        assert_eq!(map.len(), 1);
        assert_eq!(old.iter().next(), Some((&0, &7)));
        assert_eq!(&*cached, &[(0, 7)]);
        assert_eq!(&*map.shared_snapshot(), &[(0, 9)]);
    }
}

#[test]
fn same_key_writers_do_not_repeat_callbacks_or_lose_increments() {
    let map = ShardedHashMap::new(3);
    map.insert(4, 0);
    map.start_rebalance_online(11).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..256 {
                    assert_eq!(map.update_with(&4, |v| *v += 1), Some(()));
                }
            });
        }
        map.advance_rebalance(3);
    });
    assert_eq!(map.remove_if(&4, |_, v| *v == 1024), Some((4, 1024)));
}

#[cfg(feature = "lifecycle")]
#[test]
fn policy_repair_reweighs_a_panicking_update() {
    let options = starshard::EvictionOptions::new(starshard::EvictionConfig {
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(4, |_: &String, weight: &usize| *weight);
    let map = ShardedHashMap::try_with_manual_eviction(
        2,
        rustc_hash::FxBuildHasher,
        SnapshotMode::Cow,
        options,
    )
    .unwrap();
    map.insert(String::from("job"), 1);
    assert_eq!(
        map.update_with("job", |v| {
            *v += 1;
            *v
        }),
        Some(2)
    );
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 2);
    assert!(map.update_with("absent", |_| panic!()).is_none());
    let m = map.metrics_snapshot();
    assert_eq!((m.hits, m.misses, m.total_inserts), (1, 1, 2));
    assert!(
        catch_unwind(AssertUnwindSafe(|| map.update_with("job", |v| {
            *v = 5;
            panic!("over budget")
        })))
        .is_err()
    );
    assert!(map.eviction_runtime_stats().dirty);
    assert_eq!(map.enforce_eviction_limits(), 1);
    assert!(map.is_empty());
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 0);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_borrowed_edits_preserve_cow_and_previous_shards() {
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    map.insert(Unique("job".into()), Unique("old".into())).await;
    let view = map.snapshot_view().await;
    assert!(map.remove_if("job", |_, _| false).await.is_none());
    assert_eq!(view.version(), map.snapshot_view().await.version());
    drop(view);
    map.start_rebalance_online(7).await.unwrap();
    assert!(map.update_with("missing", |_| panic!()).await.is_none());
    let mut count = 0;
    let result = map
        .update_with("job", |v| {
            count += 1;
            std::mem::replace(&mut v.0, "new".into())
        })
        .await;
    assert_eq!(result.as_deref(), Some("old"));
    assert_eq!(count, 1);
    let (key, value) = map.remove_if("job", |_, v| v.0 == "new").await.unwrap();
    assert_eq!((key.0.as_str(), value.0.as_str()), ("job", "new"));
    assert_eq!(map.initialized_shards().await, 0);
    assert!(map.is_empty().await);
    #[cfg(feature = "lifecycle")]
    {
        let metrics = map.metrics_snapshot();
        assert_eq!(
            (metrics.hits, metrics.misses, metrics.total_removes),
            (1, 1, 1)
        );
    }
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_panic_and_concurrent_writers_preserve_versions() {
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(3, SnapshotMode::Cow);
    map.insert(0, 0).await;
    let old = map.snapshot_view().await;
    let cached = map.shared_snapshot().await;
    let worker = map.clone();
    let failed = tokio::spawn(async move {
        worker
            .update_with(&0, |v| {
                *v += 1;
                panic!("after mutation")
            })
            .await;
    });
    assert!(failed.await.unwrap_err().is_panic());
    let mut workers = Vec::new();
    for _ in 0..4 {
        let map = map.clone();
        workers.push(tokio::spawn(async move {
            for _ in 0..128 {
                map.update_with(&0, |v| *v += 1).await.unwrap();
            }
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
    assert_eq!(map.snapshot_view().await.version(), old.version() + 513);
    assert_eq!(old.iter().next(), Some((&0, &0)));
    assert_eq!(&*cached, &[(0, 0)]);
    assert_eq!(&*map.shared_snapshot().await, &[(0, 513)]);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelling_waiters_neither_invokes_callbacks_nor_detaches_the_view() {
    use std::task::{Context, Waker};
    let map = starshard::AsyncShardedHashMap::with_snapshot_mode(1, SnapshotMode::Cow);
    map.insert("job", 1).await;
    let view = map.snapshot_view().await;
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let reader = map.clone();
    let held = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(reader.read_with("job", |_| {
            entered.send(()).unwrap();
            paused
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }))
    });
    ready.await.unwrap();
    {
        let mut cx = Context::from_waker(Waker::noop());
        let mut update = std::pin::pin!(map.update_with("job", |_| panic!("cancelled update")));
        assert!(update.as_mut().poll(&mut cx).is_pending());
        let mut remove = std::pin::pin!(map.remove_if("job", |_, _| panic!("cancelled removal")));
        assert!(remove.as_mut().poll(&mut cx).is_pending());
    }
    resume.send(()).unwrap();
    assert!(held.await.unwrap().is_some());
    assert_eq!(map.snapshot_view().await.version(), view.version());
    assert_eq!(map.remove_if("job", |_, _| true).await, Some(("job", 1)));
}

#[cfg(all(feature = "async", feature = "lifecycle"))]
#[tokio::test]
async fn async_update_reweighs_the_stored_value_before_enforcing_limits() {
    let options = starshard::EvictionOptions::new(starshard::EvictionConfig {
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(4, |_: &String, v: &Vec<u8>| v.len());
    let map = starshard::AsyncShardedHashMap::try_with_manual_eviction(
        2,
        rustc_hash::FxBuildHasher,
        SnapshotMode::Cow,
        options,
    )
    .unwrap();
    map.insert(String::from("job"), vec![1, 2]).await;
    let view = map.snapshot_view().await;
    map.start_rebalance_online(5).await.unwrap();
    assert_eq!(
        map.update_with("job", |v| {
            v.extend([3, 4, 5]);
            v.len()
        })
        .await,
        Some(5)
    );
    assert_eq!(map.metrics_snapshot().evictions, 1);
    assert_eq!(map.eviction_runtime_stats().estimated_weight, 0);
    assert!(map.is_empty().await);
    assert_eq!(view.iter().next().unwrap().1, &[1, 2]);
}
