use starshard::loading::{LoadError, LoadingMap};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

#[test]
fn overlapping_loads_share_one_value_without_cloning_the_payload() {
    #[derive(Debug)]
    struct Value;
    let map = LoadingMap::<usize, Value, ()>::new(1, 1);
    let gate = Barrier::new(16);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    map.try_get_with(1, || {
                        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        Ok(Value)
                    })
                    .unwrap()
                })
            })
            .collect();
        for handle in handles {
            let value = handle.join().unwrap();
            assert!(Arc::ptr_eq(&value, &map.get(&1).unwrap()));
        }
    });
    assert_eq!(calls.into_inner(), 1);
    assert_eq!(map.in_flight(), 0);
}

#[test]
fn same_shard_loads_are_independent_and_admission_is_bounded() {
    let map = LoadingMap::<usize, usize, ()>::new(1, 2);
    let value = map.try_get_with(1, || {
        let second = map
            .try_get_with(2, || {
                assert_eq!(map.in_flight(), 2);
                assert_eq!(map.try_get_with(3, || unreachable!()), Err(LoadError::Busy));
                Ok(20)
            })
            .unwrap();
        Ok::<_, ()>(*second + 1)
    });
    assert_eq!(value.as_deref(), Ok(&21));
    assert_eq!(map.in_flight(), 0);
    let read_only = LoadingMap::<usize, usize, ()>::new(1, 0);
    assert_eq!(
        read_only.try_get_with(1, || unreachable!()),
        Err(LoadError::Busy)
    );
    read_only.insert(1, 30);
    assert_eq!(
        read_only.try_get_with(1, || unreachable!()).as_deref(),
        Ok(&30)
    );
}

#[test]
fn panic_does_not_cache_or_leak_an_admission_slot() {
    let map = LoadingMap::<usize, usize, ()>::new(1, 1);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = map.try_get_with(1, || panic!("loader panic"));
    }));
    assert!(panic.is_err());
    assert_eq!(map.in_flight(), 0);
    assert_eq!(map.try_get_with(1, || Ok(7)).as_deref(), Ok(&7));
}

#[test]
fn a_late_loader_cannot_overwrite_an_explicit_edit() {
    for remove in [true, false] {
        let map = LoadingMap::<usize, usize, ()>::new(1, 2);
        let (started, ready) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        thread::scope(|scope| {
            let other = &map;
            let leader = scope.spawn(move || {
                other.try_get_with(1, || {
                    started.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(10)
                })
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            if remove {
                assert_eq!(map.remove(&1), None);
                assert_eq!(map.try_get_with(1, || Ok(20)).as_deref(), Ok(&20));
            } else {
                assert_eq!(map.insert(1, 20), None);
            }
            finish.send(()).unwrap();
            assert_eq!(leader.join().unwrap(), Err(LoadError::Invalidated));
        });
        assert_eq!(map.get(&1).as_deref(), Some(&20));
        assert_eq!(map.in_flight(), 0);
    }
}

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use std::future::pending;
    use std::pin::{Pin, pin};
    use std::task::{Context, Waker};

    fn pending_once(future: Pin<&mut impl Future>) {
        assert!(
            future
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }

    #[tokio::test]
    async fn a_thousand_overlapping_misses_share_one_loader_and_one_result() {
        let map = LoadingMap::<usize, usize, ()>::new(1, 1);
        let (release, start) = tokio::sync::oneshot::channel();
        let mut leader = pin!(map.try_get_with_async(1, async { Ok(start.await.unwrap()) }));
        pending_once(leader.as_mut());
        let mut followers = Vec::new();
        for _ in 1..1000 {
            let mut follower = Box::pin(
                map.try_get_with_async(1, async { panic!("a joined initializer was polled") }),
            );
            pending_once(follower.as_mut());
            followers.push(follower);
        }
        assert_eq!(map.in_flight(), 1);
        release.send(9).unwrap();
        let value = leader.await.unwrap();
        for follower in followers {
            assert!(Arc::ptr_eq(&value, &follower.await.unwrap()));
        }
        assert_eq!(map.in_flight(), 0);
        assert_eq!(*value, 9);
    }

    #[tokio::test]
    async fn leader_and_follower_cancellation_have_distinct_effects() {
        let map = LoadingMap::<usize, usize, ()>::new(1, 1);
        let mut leader = Box::pin(map.try_get_with_async(7, pending()));
        pending_once(leader.as_mut());
        assert_eq!(
            map.try_get_with_async(8, async { unreachable!() }).await,
            Err(LoadError::Busy)
        );
        {
            let mut cancelled = pin!(map.try_get_with_async(7, async { unreachable!() }));
            pending_once(cancelled.as_mut());
        }
        assert_eq!(map.in_flight(), 1);
        let mut joined = pin!(map.try_get_with_async(7, async { unreachable!() }));
        pending_once(joined.as_mut());
        drop(leader);
        assert_eq!(joined.await, Err(LoadError::Cancelled));
        assert_eq!(map.in_flight(), 0);
        assert_eq!(
            map.try_get_with_async(7, async { Ok(17) }).await.as_deref(),
            Ok(&17)
        );
    }

    #[tokio::test]
    async fn invalidated_leader_cannot_steal_or_complete_a_new_reservation() {
        let map = LoadingMap::<usize, usize, ()>::new(1, 2);
        let (send, ready) = tokio::sync::oneshot::channel();
        let mut late = pin!(map.try_get_with_async(1, async { Ok(ready.await.unwrap()) }));
        pending_once(late.as_mut());
        let mut waiting = pin!(map.try_get_with_async(1, async { unreachable!() }));
        pending_once(waiting.as_mut());
        map.remove(&1);
        assert_eq!(waiting.await, Err(LoadError::Invalidated));
        let mut new = Box::pin(map.try_get_with_async(1, pending()));
        pending_once(new.as_mut());
        assert_eq!(map.in_flight(), 2);
        send.send(9).unwrap();
        assert_eq!(late.await, Err(LoadError::Invalidated));
        assert_eq!(map.in_flight(), 1);
        assert!(map.get(&1).is_none());
        map.insert(1, 99);
        drop(new);
        assert_eq!(map.get(&1).as_deref(), Some(&99));
        assert_eq!(map.in_flight(), 0);
    }

    #[cfg(any(feature = "advanced", feature = "lifecycle"))]
    #[tokio::test]
    async fn timeout_wakes_followers_and_releases_the_only_permit() {
        let map = LoadingMap::<usize, usize, ()>::new(1, 1);
        let mut leader = Box::pin(map.try_get_with_async(1, pending()));
        pending_once(leader.as_mut());
        let mut joined = pin!(map.try_get_with_async(1, async { unreachable!() }));
        pending_once(joined.as_mut());
        assert!(tokio::time::timeout(Duration::ZERO, leader).await.is_err());
        assert_eq!(joined.await, Err(LoadError::Cancelled));
        assert_eq!(map.in_flight(), 0);
        assert_eq!(map.try_get_with(2, || Ok(23)).as_deref(), Ok(&23));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_and_async_callers_share_one_error_and_can_retry() {
        #[derive(Debug)]
        struct Failure;
        let map = Arc::new(LoadingMap::<usize, usize, Failure>::new(1, 1));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (release, blocked) = mpsc::channel();
        let other = map.clone();
        let leader = thread::spawn(move || {
            other.try_get_with(1, || {
                tx.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                Err(Failure)
            })
        });
        rx.await.unwrap();
        let mut waiter = pin!(map.try_get_with_async(1, async { unreachable!() }));
        pending_once(waiter.as_mut());
        release.send(()).unwrap();
        let Err(LoadError::Loader(first)) = leader.join().unwrap() else {
            panic!("loader error")
        };
        let Err(LoadError::Loader(second)) = waiter.await else {
            panic!("joined error")
        };
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(map.in_flight(), 0);
        assert!(map.get(&1).is_none());
        let resident = map.clone();
        let value =
            tokio::spawn(async move { resident.try_get_with_async(1, async { Ok(42) }).await })
                .await
                .unwrap()
                .unwrap();
        assert!(Arc::ptr_eq(&map.get(&1).unwrap(), &value));
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn dropping_a_pending_leader_never_runs_user_hash_again() {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};

    #[derive(Clone)]
    struct Key(Arc<AtomicUsize>);
    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.0.fetch_add(1, Ordering::Relaxed);
            state.write_u64(42);
        }
    }
    impl PartialEq for Key {
        fn eq(&self, _: &Self) -> bool {
            true
        }
    }
    impl Eq for Key {}
    let calls = Arc::new(AtomicUsize::new(0));
    let map = LoadingMap::<Key, usize, ()>::new(1, 1);
    let mut leader = Box::pin(map.try_get_with_async(Key(calls.clone()), std::future::pending()));
    assert!(
        leader
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let before = calls.load(Ordering::Relaxed);
    drop(leader);
    assert_eq!(calls.load(Ordering::Relaxed), before);
    assert_eq!(map.in_flight(), 0);
}

#[test]
fn plain_invalidation_detaches_residents_and_returns_caller_provenance() {
    use starshard::loading::LoadSource;
    let map = LoadingMap::<usize, usize, ()>::new(4, 2);
    let (_, source) = map.try_get_with_source(1, || Ok(7)).unwrap();
    assert_eq!(source, LoadSource::Loaded);
    let (value, source) = map.try_get_with_source(1, || unreachable!()).unwrap();
    assert_eq!(source, LoadSource::Hit);
    assert_eq!(map.invalidate_all(), 1);
    assert!(map.get(&1).is_none());
    assert_eq!(*value, 7);
    assert_eq!(map.invalidate_all(), 0);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn invalidation_wakes_waiters_without_reusing_a_live_permit() {
    use starshard::loading::LoadSource;
    use std::task::{Context, Waker};
    let map = LoadingMap::<u64, u64, ()>::new(8, 1);
    let mut cx = Context::from_waker(Waker::noop());
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut leader =
        std::pin::pin!(map.try_get_with_source_async(1, async { recv.await.unwrap() }));
    let mut follower = std::pin::pin!(map.try_get_with_source_async(1, async { unreachable!() }));
    assert!(leader.as_mut().poll(&mut cx).is_pending());
    assert!(follower.as_mut().poll(&mut cx).is_pending());
    assert_eq!(map.invalidate_all(), 0);
    assert_eq!(follower.await, Err(LoadError::Invalidated));
    assert_eq!(map.in_flight(), 1);
    assert_eq!(map.try_get_with(1, || Ok(1)), Err(LoadError::Busy));
    map.insert(1, 42);
    send.send(Ok(7)).unwrap();
    assert_eq!(leader.await, Err(LoadError::Invalidated));
    assert_eq!(map.in_flight(), 0);
    assert_eq!(map.get(&1).as_deref(), Some(&42));
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut leader =
        std::pin::pin!(map.try_get_with_source_async(2, async { recv.await.unwrap() }));
    let mut waiter = std::pin::pin!(map.try_get_with_source_async(2, async { unreachable!() }));
    assert!(leader.as_mut().poll(&mut cx).is_pending());
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    send.send(Ok(3)).unwrap();
    let (first, source) = leader.await.unwrap();
    assert_eq!(source, LoadSource::Loaded);
    let (second, source) = waiter.await.unwrap();
    assert_eq!(source, LoadSource::Shared);
    assert!(Arc::ptr_eq(&first, &second));
}
