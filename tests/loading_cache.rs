#![cfg(feature = "lifecycle")]
use starshard::{
    EvictionConfig, EvictionOptions,
    loading::{CacheConfig, LoadingMap},
    ttl::RemovalCause,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

type Cache = LoadingMap<u64, usize, ()>;
fn config() -> CacheConfig<u64, usize> {
    CacheConfig {
        capacity: EvictionOptions::new(EvictionConfig {
            max_entries: Some(2),
            background_enabled: false,
            ..Default::default()
        })
        .with_memory_budget(6, |_, v: &Arc<usize>| **v),
        ttl: Duration::from_secs(10),
        time_to_idle: Some(Duration::from_secs(4)),
        admission_width: None,
    }
}

#[test]
fn idle_extension_never_crosses_hard_ttl_and_eviction_notifies_after_unlock() {
    let now = Instant::now();
    let clock = Arc::new(AtomicU64::new(0));
    let ticks = clock.clone();
    let cache = Arc::new(
        Cache::try_with_cache_and_clock(8, 2, config(), move || {
            now + Duration::from_secs(ticks.load(Ordering::SeqCst))
        })
        .unwrap(),
    );
    let observed = Arc::new(Mutex::new(Vec::new()));
    let sink = observed.clone();
    let weak = Arc::downgrade(&cache);
    cache
        .set_removal_callback(move |k, _, reason| {
            sink.lock().unwrap().push((*k, reason));
            let cache = weak.upgrade().unwrap();
            assert!(cache.cache_stats().unwrap().entries <= 2);
            cache.remove(&999);
        })
        .unwrap();
    assert_eq!(cache.try_get_with(1, || Ok(3)).as_deref(), Ok(&3));
    for tick in [3, 6, 9] {
        clock.store(tick, Ordering::SeqCst);
        assert_eq!(cache.try_get_with(1, || unreachable!()).as_deref(), Ok(&3));
    }
    clock.store(10, Ordering::SeqCst);
    assert_eq!(cache.try_get_with(1, || Ok(4)).as_deref(), Ok(&4));
    cache.insert(2, 3);
    clock.store(14, Ordering::SeqCst);
    cache.clean_expired(20);
    assert_eq!(
        *observed.lock().unwrap(),
        [
            (1, RemovalCause::Expired),
            (1, RemovalCause::Capacity),
            (2, RemovalCause::Expired)
        ]
    );
    assert_eq!(cache.in_flight(), 0);
}

#[test]
fn scan_results_are_shared_but_cold_loads_need_not_displace_residents() {
    let mut cfg = config();
    cfg.admission_width = Some(1024);
    let cache = Cache::try_with_cache(8, 2, cfg).unwrap();
    for key in [1, 2] {
        cache.insert(key, 3);
        for _ in 0..10 {
            assert!(cache.get(&key).is_some());
        }
    }
    for i in 3..50 {
        assert_eq!(cache.try_get_with(i, || Ok(2)).as_deref(), Ok(&2));
    }
    assert!(cache.get(&1).is_some() && cache.get(&2).is_some());
    assert_eq!(cache.cache_stats().unwrap().rejected, 47);
    for _ in 0..18 {
        cache.try_get_with(3, || Ok(2)).unwrap();
    }
    assert_eq!(cache.get(&3).as_deref(), Some(&2));
    cache.insert(55, 2);
    assert_eq!(cache.get(&55).as_deref(), Some(&2));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn async_and_sync_loads_share_residency_and_invalidation() {
    use std::task::{Context, Waker};
    let cache = Cache::try_with_cache(4, 2, config()).unwrap();
    let mut old = Box::pin(cache.try_get_with_async(1, std::future::pending()));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(old.as_mut().poll(&mut cx).is_pending());
    let mut follower = std::pin::pin!(cache.try_get_with_async(1, async { unreachable!() }));
    assert!(follower.as_mut().poll(&mut cx).is_pending());
    cache.insert(1, 2);
    assert_eq!(
        follower.await,
        Err(starshard::loading::LoadError::Invalidated)
    );
    drop(old);
    assert_eq!(cache.try_get_with(1, || unreachable!()).as_deref(), Ok(&2));
    let from_async = cache.try_get_with_async(2, async { Ok(3) }).await.unwrap();
    assert!(Arc::ptr_eq(&from_async, &cache.get(&2).unwrap()));
    assert_eq!(cache.in_flight(), 0);
}

#[test]
fn resident_lookups_hash_once_with_admission_and_idle_expiry() {
    use std::hash::{Hash, Hasher};
    #[derive(Clone)]
    struct Key(Arc<AtomicU64>);
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }
    impl Eq for Key {}
    impl Hash for Key {
        fn hash<H: Hasher>(&self, h: &mut H) {
            self.0.fetch_add(1, Ordering::Relaxed);
            h.write_u64(1);
        }
    }
    for idle in [None, Some(Duration::from_secs(3))] {
        let key = Key(Arc::default());
        let cache = LoadingMap::<Key, u64, ()>::try_with_cache(
            4,
            2,
            CacheConfig {
                capacity: EvictionOptions::new(EvictionConfig {
                    max_entries: Some(8),
                    background_enabled: false,
                    ..Default::default()
                }),
                ttl: Duration::from_secs(60),
                time_to_idle: idle,
                admission_width: Some(64),
            },
        )
        .unwrap();
        assert_eq!(
            cache.try_get_with(key.clone(), || Ok(42)).as_deref(),
            Ok(&42)
        );
        assert_eq!(key.0.swap(0, Ordering::Relaxed), 1);
        cache.insert(key.clone(), 42);
        assert_eq!(key.0.swap(0, Ordering::Relaxed), 1);
        for _ in 0..64 {
            assert_eq!(cache.get(&key).as_deref(), Some(&42));
        }
        assert_eq!(key.0.load(Ordering::Relaxed), 64);
    }
}

#[test]
fn weighted_admission_recovers_after_disjoint_hot_sets_and_resists_scans() {
    let mut cfg = config();
    cfg.capacity = EvictionOptions::new(EvictionConfig {
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(120, |key, _| if key % 8 == 7 { 8 } else { 1 });
    cfg.admission_width = Some(1024);
    let now = Instant::now();
    let cache = Cache::try_with_cache_and_clock(4, 2, cfg, move || now).unwrap();
    let replay = |base| {
        let mut loads = 0;
        for key in base..base + 64 {
            let value = cache
                .try_get_with(key, || {
                    loads += 1;
                    Ok(key as usize)
                })
                .unwrap();
            assert_eq!(*value, key as usize);
        }
        assert!(cache.cache_stats().unwrap().estimated_weight <= 120);
        loads
    };
    assert_eq!(replay(0), 64);
    for _ in 0..20 {
        assert_eq!(replay(0), 0);
    }
    for i in 1..=4 {
        assert_eq!(replay(i * 64), 64);
    }
    assert_eq!(replay(0), 0, "a one-pass scan displaced hot keys");
    for base in [512, 1024, 0] {
        for _ in 0..6 {
            replay(base);
        }
        assert_eq!(replay(base), 0, "old frequencies blocked the new hot set");
        assert_eq!(cache.cache_stats().unwrap().estimated_weight, 120);
    }
    assert_eq!(cache.in_flight(), 0);
}

#[test]
fn expiry_is_chosen_per_write_and_peek_never_renews_idle_time() {
    let now = Instant::now();
    let tick = Arc::new(AtomicU64::new(0));
    let clock = tick.clone();
    let mut cache = Cache::try_with_cache_and_clock(4, 2, config(), move || {
        now + Duration::from_secs(clock.load(Ordering::Relaxed))
    })
    .unwrap();
    cache
        .set_expiry(|k, v| Duration::from_secs(k * *v as u64))
        .unwrap();
    cache.insert(1, 2);
    cache.try_get_with(4, || Ok(2)).unwrap();
    tick.store(2, Ordering::Relaxed);
    assert_eq!(cache.peek(&1), None);
    assert_eq!(cache.peek(&4).as_deref(), Some(&2));
    assert_eq!(cache.cache_stats().unwrap().expired, 0);
    tick.store(4, Ordering::Relaxed);
    assert_eq!(cache.peek(&4), None);
    assert_eq!(cache.get(&4), None);
    cache.insert(1, 3);
    tick.store(6, Ordering::Relaxed);
    assert_eq!(cache.get(&1).as_deref(), Some(&3));
    tick.store(7, Ordering::Relaxed);
    assert_eq!(cache.peek(&1), None);
    assert_eq!(cache.try_get_with(0, || Ok(1)).as_deref(), Ok(&1));
    assert_eq!(cache.peek(&0), None);
    assert!(Cache::new(1, 1).set_expiry(|_, _| Duration::ZERO).is_err());
}

#[cfg(feature = "async")]
#[tokio::test]
async fn expiry_panic_releases_the_leader_and_wakes_followers() {
    use starshard::loading::LoadError;
    use std::task::{Context, Waker};
    let mut cache = Cache::try_with_cache(2, 1, config()).unwrap();
    cache
        .set_expiry(|_, v| {
            if *v == 5 {
                panic!("invalid lifetime")
            } else {
                Duration::from_secs(1)
            }
        })
        .unwrap();
    let cache = Arc::new(cache);
    let (send, wait) = tokio::sync::oneshot::channel();
    let other = cache.clone();
    let start = std::sync::Arc::new(tokio::sync::Notify::new());
    let started = start.clone();
    let leader = tokio::spawn(async move {
        other
            .try_get_with_async(1, async {
                started.notify_one();
                wait.await.unwrap()
            })
            .await
    });
    start.notified().await;
    let mut follower = std::pin::pin!(cache.try_get_with_async(1, async { unreachable!() }));
    assert!(
        follower
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    send.send(Ok(5)).unwrap();
    assert!(leader.await.unwrap_err().is_panic());
    assert_eq!(follower.await, Err(LoadError::Cancelled));
    assert_eq!(cache.in_flight(), 0);
    assert_eq!(
        cache
            .try_get_with_async(1, async { Ok(2) })
            .await
            .as_deref(),
        Ok(&2)
    );
}

#[test]
fn concurrent_expiry_reclaims_each_old_value_once_and_coalesces_reload() {
    let now = Instant::now();
    let tick = Arc::new(AtomicU64::new(0));
    let clock = tick.clone();
    let mut cache = Cache::try_with_cache_and_clock(8, 2, config(), move || {
        now + Duration::from_secs(clock.load(Ordering::Relaxed))
    })
    .unwrap();
    cache
        .set_expiry(|key, _| Duration::from_secs(*key))
        .unwrap();
    cache.insert(1, 2);
    cache.insert(3, 2);
    tick.store(1, Ordering::Relaxed);
    let loads = AtomicU64::new(0);
    let start = std::sync::Barrier::new(9);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                start.wait();
                assert_eq!(
                    cache
                        .try_get_with(1, || {
                            loads.fetch_add(1, Ordering::Relaxed);
                            Ok(3)
                        })
                        .as_deref(),
                    Ok(&3)
                );
                assert_eq!(cache.peek(&3).as_deref(), Some(&2));
            });
        }
        start.wait();
        cache.clean_expired(16);
    });
    let stats = cache.cache_stats().unwrap();
    assert_eq!(
        (stats.expired, stats.entries, stats.estimated_weight),
        (1, 2, 5)
    );
    assert_eq!(loads.load(Ordering::Relaxed), 1);
    assert_eq!(cache.in_flight(), 0);
}

#[test]
fn superseded_loader_cannot_publish_after_expiry_selection() {
    use starshard::loading::LoadError;
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let mut cache = Cache::try_with_cache(4, 1, config()).unwrap();
    let (ready, resume) = (entered.clone(), release.clone());
    cache
        .set_expiry(move |_, value| {
            if *value == 1 {
                ready.wait();
                resume.wait();
            }
            Duration::from_secs(60)
        })
        .unwrap();
    std::thread::scope(|scope| {
        let leader = scope.spawn(|| cache.try_get_with(1, || Ok(1)));
        entered.wait();
        cache.insert(1, 2);
        release.wait();
        assert_eq!(leader.join().unwrap(), Err(LoadError::Invalidated));
    });
    assert_eq!(cache.peek(&1).as_deref(), Some(&2));
    assert_eq!(cache.in_flight(), 0);
}

#[test]
fn invalidate_all_resets_indexes_and_notifies_after_releasing_flight_stripes() {
    let now = Instant::now();
    let time = Arc::new(AtomicU64::new(0));
    let ticks = time.clone();
    let mut cfg = config();
    cfg.admission_width = Some(1024);
    let mut map = Cache::try_with_cache_and_clock(4, 2, cfg, move || {
        now + Duration::from_secs(ticks.load(Ordering::Relaxed))
    })
    .unwrap();
    map.set_expiry(|k, _| Duration::from_secs(*k)).unwrap();
    let map = Arc::new(map);
    map.insert(1, 2);
    map.insert(3, 3);
    let before = map.cache_metadata().unwrap();
    assert_eq!(before.entries, 2);
    assert_eq!(before.sketch_bytes, 4096 + 128);
    assert!(
        before.table_bytes > 0 && before.policy_record_bytes > 0 && before.timer_record_bytes > 0
    );
    let weak = Arc::downgrade(&map);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    map.set_removal_callback(move |k, _, cause| {
        sink.lock().unwrap().push((*k, cause));
        if *k == 1 {
            weak.upgrade().unwrap().insert(5, 1);
        }
    })
    .unwrap();
    time.store(1, Ordering::Relaxed);
    assert_eq!(map.invalidate_all(), 2);
    let stats = map.cache_stats().unwrap();
    assert_eq!(
        (
            stats.expired,
            stats.removed,
            stats.entries,
            stats.estimated_weight
        ),
        (1, 1, 1, 1)
    );
    let recorded = seen.lock().unwrap();
    assert!(recorded.contains(&(1, RemovalCause::Expired)));
    assert!(recorded.contains(&(3, RemovalCause::Explicit)));
    drop(recorded);
    assert_eq!(map.invalidate_all(), 1);
    let after = map.cache_metadata().unwrap();
    assert_eq!(
        (
            after.entries,
            after.timer_record_bytes,
            after.policy_record_bytes
        ),
        (0, 0, 0)
    );
    assert_eq!(after.sketch_bytes, before.sketch_bytes);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn old_cache_loader_cannot_repopulate_after_bulk_invalidation() {
    use std::task::{Context, Waker};
    let map = Cache::try_with_cache(4, 2, config()).unwrap();
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut pending = std::pin::pin!(map.try_get_with_async(2, async { recv.await.unwrap() }));
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    map.insert(1, 1);
    assert_eq!(map.invalidate_all(), 1);
    assert_eq!(map.try_get_with(2, || Ok(4)).as_deref(), Ok(&4));
    send.send(Ok(2)).unwrap();
    assert_eq!(
        pending.await,
        Err(starshard::loading::LoadError::Invalidated)
    );
    assert_eq!(map.peek(&2).as_deref(), Some(&4));
    assert_eq!(map.in_flight(), 0);
}
