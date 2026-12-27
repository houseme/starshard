#![cfg(feature = "lifecycle")]

use starshard::ttl::{DeadlineOverflow, TtlMap};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_millis(10);

fn clock() -> (impl Fn() -> Instant, impl Fn(u64)) {
    let epoch = Instant::now();
    let ticks = Arc::new(AtomicU64::new(0));
    let time = ticks.clone();
    (
        move || epoch + Duration::from_millis(time.load(Ordering::Acquire)),
        move |ms| ticks.store(ms, Ordering::Release),
    )
}

#[test]
fn expiry_is_exclusive_and_snapshots_keep_their_cut() {
    let (now, advance) = clock();
    let map = TtlMap::with_clock(1, now);
    assert_eq!(map.insert(1, "old", TTL), Ok(None));
    advance(9);
    let before = map.snapshot();
    assert_eq!(map.get(&1), Some("old"));
    advance(10);
    assert_eq!(map.get(&1), None);
    assert_eq!(map.refresh(&1, TTL), Ok(false));
    let expired = map.snapshot();
    assert_eq!(before.entries, [(1, "old")]);
    assert!(expired.entries.is_empty());
    assert_eq!(before.version, expired.version);
    assert!(expired.captured_at > before.captured_at);
    assert_eq!(map.insert(1, "fresh", TTL), Ok(None));
    assert_eq!(map.clean_expired(100), 0);
    assert_eq!(map.get(&1), Some("fresh"));
    assert!(map.snapshot().version > before.version);
    assert_eq!(
        map.insert(1, "immediate", Duration::ZERO),
        Ok(Some("fresh"))
    );
    assert_eq!(map.remove(&1), None);
}

#[test]
fn rejected_deadlines_never_change_the_existing_value_or_version() {
    let map = TtlMap::new(0);
    let ttl = Duration::from_secs(600);
    map.insert(1, 42, ttl).unwrap();
    let version = map.snapshot().version;
    assert_eq!(map.insert(1, 0, Duration::MAX), Err(DeadlineOverflow));
    assert_eq!(
        map.get_and_refresh(&1, Duration::MAX),
        Err(DeadlineOverflow)
    );
    assert_eq!(map.snapshot().version, version);
    assert_eq!(map.remove(&1), Some(42));
}

#[test]
fn cleanup_makes_bounded_progress_across_cold_shards_and_equal_deadlines() {
    let (now, advance) = clock();
    let map = TtlMap::with_clock(7, now);
    for key in 0..32 {
        map.insert(key, key, TTL).unwrap();
    }
    advance(5);
    assert_eq!(map.get_and_refresh(&0, TTL), Ok(Some(0)));
    assert_eq!(map.refresh(&1, TTL), Ok(true));
    advance(10);
    assert_eq!(map.clean_expired(0), 0);
    let mut removed = 0;
    for _ in 0..32 * 7 {
        let count = map.clean_expired(1);
        assert!(count <= 1);
        removed += count;
    }
    assert_eq!(removed, 30);
    assert_eq!(map.get(&0), Some(0));
    assert_eq!(map.get(&1), Some(1));
    advance(15);
    assert_eq!(map.clean_expired(16), 2);
    assert!(map.snapshot().entries.is_empty());
}

#[test]
fn concurrent_cleanup_never_deletes_a_live_reinsertion() {
    let (now, advance) = clock();
    let map = TtlMap::with_clock(3, now);
    for key in 0..512 {
        map.insert(key, 1, TTL).unwrap();
    }
    advance(10);
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..512 {
                map.clean_expired(3);
            }
        });
        start.wait();
        for key in 0..512 {
            assert_eq!(map.insert(key, 2, TTL), Ok(None));
        }
    });
    let snapshot = map.snapshot();
    assert_eq!(snapshot.entries.len(), 512);
    assert!(snapshot.entries.iter().all(|(_, v)| *v == 2));
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_sliding_refresh_and_clock_only_expiration() {
    let (now, advance) = clock();
    let map = starshard::ttl::AsyncTtlMap::with_clock(1, now);
    assert_eq!(map.insert(1, 42, TTL).await, Ok(None));
    advance(9);
    assert_eq!(map.get_and_refresh(&1, TTL).await, Ok(Some(42)));
    advance(10);
    assert_eq!(map.clean_expired(1).await, 0);
    assert_eq!(map.get(&1).await, Some(42));
    let before = map.snapshot().await;
    advance(19);
    assert_eq!(map.refresh(&1, TTL).await, Ok(false));
    assert_eq!(map.get(&1).await, None);
    assert!(map.snapshot().await.entries.is_empty());
    assert_eq!(before.entries, [(1, 42)]);
    assert_eq!(map.insert(1, 7, Duration::MAX).await, Err(DeadlineOverflow));
    assert_eq!(map.clean_expired(1).await, 1);
    assert_eq!(map.insert(1, 7, Duration::ZERO).await, Ok(None));
    assert_eq!(map.remove(&1).await, None);
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokio_cleanup_races_with_reinsertions() {
    let (now, advance) = clock();
    let map = starshard::ttl::AsyncTtlMap::with_clock(3, now);
    for k in 0..512 {
        map.insert(k, 1, TTL).await.unwrap();
    }
    advance(10);
    let worker = map.clone();
    let task = tokio::spawn(async move {
        for _ in 0..512 {
            worker.clean_expired(3).await;
        }
    });
    for k in 0..512 {
        assert_eq!(map.insert(k, 2, TTL).await, Ok(None));
    }
    task.await.unwrap();
    let snapshot = map.snapshot().await;
    assert_eq!(snapshot.entries.len(), 512);
    assert!(snapshot.entries.iter().all(|(_, v)| *v == 2));
}

#[test]
fn a_panicking_sliding_read_does_not_extend_expiry() {
    struct Fault;

    impl Clone for Fault {
        fn clone(&self) -> Self {
            panic!("injected clone failure")
        }
    }

    let (now, advance) = clock();
    let map = TtlMap::with_clock(1, now);
    map.insert(1, Fault, TTL).unwrap();
    advance(5);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| map.get_and_refresh(&1, TTL)))
            .is_err()
    );
    advance(10);
    assert!(map.get(&1).is_none());
    assert_eq!(map.snapshot().version, 1);
    assert_eq!(map.clean_expired(1), 1);
}

#[test]
fn cleanup_charges_empty_slots_without_reading_the_clock() {
    let reads = Arc::new(AtomicU64::new(0));
    let observed = reads.clone();
    let now = Instant::now();
    let map = TtlMap::with_clock(128, move || {
        observed.fetch_add(1, Ordering::Relaxed);
        now
    });
    assert_eq!(map.clean_expired(128), 0);
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    map.insert(1, 42, Duration::ZERO).unwrap();
    assert_eq!(map.clean_expired(128), 1);
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn cleanup_preserves_the_timer_if_removal_hashing_panics() {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::AtomicBool;

    #[derive(Clone)]
    struct Key(Arc<AtomicBool>);
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }
    impl Eq for Key {}
    impl Hash for Key {
        fn hash<H: Hasher>(&self, state: &mut H) {
            assert!(
                !self.0.swap(false, Ordering::Relaxed),
                "injected hash panic"
            );
            state.write_u8(0);
        }
    }

    let map = TtlMap::new(1);
    let fail = Arc::new(AtomicBool::new(false));
    map.insert(Key(fail.clone()), 1, Duration::ZERO).unwrap();
    fail.store(true, Ordering::Relaxed);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| map.clean_expired(1))).is_err()
    );
    assert_eq!(map.snapshot().version, 1);
    assert_eq!(map.clean_expired(1), 1);
    assert_eq!(map.snapshot().version, 2);
}

fn limits() -> starshard::EvictionOptions<u64, usize> {
    starshard::EvictionOptions::new(starshard::EvictionConfig {
        max_entries: Some(2),
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(6, |_, value| *value)
}

#[test]
fn expiration_precedes_capacity_and_removal_is_reported_once_outside_locks() {
    use starshard::ttl::RemovalCause::*;
    let (now, advance) = clock();
    let map = TtlMap::try_with_clock_and_eviction(7, now, limits()).unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    let reader = map.clone();
    map.set_removal_callback(move |k, v, why| {
        reader.snapshot();
        sink.lock().unwrap().push((*k, *v, why));
    });
    map.insert(1, 3, TTL * 3).unwrap();
    map.insert(2, 3, TTL).unwrap();
    advance(10);
    map.insert(3, 3, TTL).unwrap();
    assert_eq!(map.snapshot().version, 4);
    assert_eq!(map.get_and_refresh(&1, TTL * 4), Ok(Some(3)));
    assert_eq!(map.snapshot().version, 4);
    map.insert(4, 3, TTL).unwrap();
    assert_eq!(map.remove(&1), Some(3));
    advance(20);
    assert_eq!(map.remove(&4), None);
    assert_eq!(map.clean_expired(50), 0);
    assert_eq!(map.snapshot().version, 8);
    let stats = map.ttl_stats();
    assert_eq!((stats.expired, stats.evicted, stats.removed), (2, 1, 1));
    assert_eq!((stats.entries, stats.estimated_weight), (0, 0));
    assert_eq!(
        *events.lock().unwrap(),
        [
            (2, 3, Expired),
            (3, 3, Capacity),
            (1, 3, Explicit),
            (4, 3, Expired)
        ]
    );
    map.clear_removal_callback();
}

#[test]
fn weighted_replacement_and_sliding_expiry_keep_one_timer() {
    let (now, advance) = clock();
    let map = TtlMap::try_with_clock_and_eviction(2, now, limits()).unwrap();
    map.insert(1, 2, TTL).unwrap();
    map.insert(2, 3, TTL).unwrap();
    assert_eq!(map.insert(1, 4, TTL), Ok(Some(2)));
    assert_eq!(map.get(&2), None);
    assert_eq!(map.ttl_stats().estimated_weight, 4);
    advance(9);
    assert_eq!(map.refresh(&1, TTL), Ok(true));
    advance(10);
    assert_eq!(map.clean_expired(100), 0);
    assert_eq!(map.get(&1), Some(4));
    map.set_removal_callback(|_, _, _| panic!("listener"));
    advance(19);
    assert_eq!(map.get(&1), None);
    assert_eq!(map.ttl_stats().callback_panics, 1);
    assert_eq!(map.insert(1, 2, Duration::ZERO), Ok(None));
    assert_eq!(map.ttl_stats().estimated_weight, 0);
    assert_eq!(map.ttl_stats().expired, 2);
    assert_eq!(map.insert(1, 2, TTL), Ok(None));
    assert_eq!(map.refresh(&1, Duration::ZERO), Ok(true));
    assert_eq!(map.ttl_stats().expired, 3);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn bounded_tokio_expiry_and_weight_survive_reinsertion() {
    let (now, advance) = clock();
    let map = starshard::ttl::AsyncTtlMap::try_with_clock_and_eviction(4, now, limits()).unwrap();
    map.insert(1, 6, TTL).await.unwrap();
    advance(10);
    assert_eq!(map.insert(1, 4, TTL).await, Ok(None));
    assert_eq!(map.get_and_refresh(&1, TTL * 2).await, Ok(Some(4)));
    map.insert(2, 4, TTL).await.unwrap();
    assert_eq!(map.remove(&1).await, None);
    assert_eq!(map.remove(&2).await, Some(4));
    let stats = map.ttl_stats().await;
    assert_eq!(
        (stats.expired, stats.evicted, stats.removed, stats.entries),
        (1, 1, 1, 0)
    );
    assert_eq!(map.snapshot().await.version, 6);
}

#[test]
fn bounded_ttl_uses_the_selected_policy_and_checks_limits_after_expiry() {
    use starshard::{CapacityPolicy, EvictionConfig, EvictionOptions};
    for policy in [
        CapacityPolicy::Lru,
        CapacityPolicy::Lfu,
        CapacityPolicy::Fifo,
    ] {
        let (now, _) = clock();
        let opts = EvictionOptions::new(EvictionConfig {
            max_items_per_shard: Some(2),
            background_enabled: false,
            ..Default::default()
        })
        .with_policy(policy);
        let cache = TtlMap::try_with_clock_and_eviction(1, now, opts).unwrap();
        cache.insert(1, 10, TTL).unwrap();
        cache.insert(2, 20, TTL).unwrap();
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.insert(2, 21, TTL), Ok(Some(20)));
        assert_eq!(cache.insert(3, 30, TTL), Ok(None));
        let victim = if policy == CapacityPolicy::Lfu { 3 } else { 1 };
        assert_eq!(cache.get(&victim), None);
        assert_eq!(cache.ttl_stats().entries, 2);
        assert_eq!(cache.ttl_stats().evicted, 1);
    }
}

#[test]
fn ordinary_ttl_reports_superseded_expirations_and_only_live_deletes() {
    let (now, advance) = clock();
    let map = TtlMap::with_clock(1, now);
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    map.set_removal_callback(move |_, v, reason| sink.lock().unwrap().push((*v, reason)));
    map.insert(1, 1, TTL).unwrap();
    advance(11);
    map.insert(1, 2, TTL).unwrap();
    map.insert(1, 3, TTL).unwrap();
    assert_eq!(map.remove(&1), Some(3));
    use starshard::ttl::RemovalCause::*;
    assert_eq!(*events.lock().unwrap(), [(1, Expired), (3, Explicit)]);
}

#[test]
fn concurrent_weighted_inserts_and_refreshes_keep_both_indexes_consistent() {
    let (now, _) = clock();
    let options = starshard::EvictionOptions::new(starshard::EvictionConfig {
        max_items_per_shard: Some(5),
        background_enabled: false,
        ..Default::default()
    })
    .with_memory_budget(70, |_: &usize, v: &usize| *v);
    let map = TtlMap::try_with_clock_and_eviction(7, now, options).unwrap();
    std::thread::scope(|scope| {
        for lane in 0..6 {
            let map = &map;
            scope.spawn(move || {
                for i in 0..1500 {
                    let k = (lane * 19 + i * 13) % 80;
                    map.insert(k, (k + i) % 18, TTL).unwrap();
                    if i % 3 == 0 {
                        map.remove(&(k / 2));
                    }
                    if i % 4 == 0 {
                        map.get_and_refresh(&k, TTL).unwrap();
                    }
                }
            });
        }
    });
    let snapshot = map.snapshot();
    let stats = map.ttl_stats();
    let mut loads = [0; 7];
    for (k, _) in &snapshot.entries {
        use std::hash::BuildHasher;
        loads[(rustc_hash::FxBuildHasher.hash_one(k) % 7) as usize] += 1;
    }
    assert!(loads.into_iter().all(|n| n <= 5));
    assert!(stats.estimated_weight <= 70);
    assert_eq!(snapshot.entries.len(), stats.entries);
    assert_eq!(
        stats.estimated_weight,
        snapshot
            .entries
            .iter()
            .map(|(_, v)| *v as u128)
            .sum::<u128>()
    );
}

#[test]
fn equal_deadlines_preserve_each_maps_version_and_rank_contract() {
    let (now, _) = clock();
    let instant = now();
    let plain = TtlMap::with_clock(1, move || instant);
    plain.insert(1, 1, TTL).unwrap();
    assert!(plain.refresh(&1, TTL).unwrap());
    assert_eq!(plain.snapshot().version, 2);
    let bounded = TtlMap::try_with_clock_and_eviction(2, now, limits()).unwrap();
    bounded.insert(1, 1, TTL).unwrap();
    bounded.insert(2, 2, TTL).unwrap();
    assert_eq!(bounded.get_and_refresh(&1, TTL), Ok(Some(1)));
    assert_eq!(bounded.snapshot().version, 2);
    bounded.insert(3, 3, TTL).unwrap();
    assert_eq!(bounded.get(&2), None);
    assert_eq!(bounded.ttl_stats().estimated_weight, 4);
}

#[test]
fn ttl_uses_one_route_hash_and_keeps_the_original_key_on_replacement() {
    use std::hash::{Hash, Hasher};
    #[derive(Clone)]
    struct Key(u64, Arc<AtomicU64>);
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Key {}
    impl Hash for Key {
        fn hash<H: Hasher>(&self, h: &mut H) {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.hash(h);
        }
    }
    for bounded in [false, true] {
        let (now, advance) = clock();
        let map = if bounded {
            TtlMap::try_with_clock_and_eviction(
                64,
                now,
                starshard::EvictionOptions::new(starshard::EvictionConfig {
                    max_entries: Some(128),
                    background_enabled: false,
                    ..Default::default()
                }),
            )
            .unwrap()
        } else {
            TtlMap::with_clock(64, now)
        };
        let stored = Key(123, Arc::default());
        let query = Key(123, Arc::default());
        assert_eq!(map.insert(stored.clone(), 1, TTL), Ok(None));
        assert_eq!(stored.1.load(Ordering::Relaxed), 1);
        advance(1);
        assert_eq!(map.insert(query.clone(), 2, TTL), Ok(Some(1)));
        assert_eq!(query.1.swap(0, Ordering::Relaxed), 1);
        advance(10);
        assert_eq!(map.get(&query), Some(2));
        assert_eq!(query.1.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(&map.snapshot().entries[0].0.1, &stored.1));
        advance(11);
        assert_eq!(map.get(&query), None);
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn peek_does_not_promote_a_victim_or_expire_a_physical_record() {
    use starshard::{EvictionConfig, EvictionOptions, ttl::AsyncTtlMap};
    let (now, advance) = clock();
    let map = AsyncTtlMap::try_with_clock_and_eviction(
        8,
        now,
        EvictionOptions::new(EvictionConfig {
            max_entries: Some(2),
            background_enabled: false,
            ..Default::default()
        }),
    )
    .unwrap();
    map.insert(1, 1, TTL).await.unwrap();
    map.insert(2, 2, TTL).await.unwrap();
    assert_eq!(map.peek(&1).await, Some(1));
    map.insert(3, 3, TTL).await.unwrap();
    assert_eq!(map.peek(&1).await, None);
    advance(10);
    assert_eq!(map.peek(&3).await, None);
    assert_eq!(map.ttl_stats().await.expired, 0);
    assert_eq!(map.get(&3).await, None);
    assert_eq!(map.ttl_stats().await.expired, 1);
}

#[test]
fn repeated_lru_hit_respects_intervening_hits_and_writes_across_buckets() {
    use starshard::{EvictionConfig, EvictionOptions};
    let (now, _) = clock();
    let map = TtlMap::try_with_clock_and_eviction(
        7,
        now,
        EvictionOptions::new(EvictionConfig {
            max_entries: Some(2),
            background_enabled: false,
            ..Default::default()
        }),
    )
    .unwrap();
    map.insert(1, 1, TTL).unwrap();
    map.insert(2, 2, TTL).unwrap();
    for k in [1, 1, 2, 2, 1, 1] {
        assert_eq!(map.get(&k), Some(k));
    }
    map.insert(3, 3, TTL).unwrap();
    assert_eq!(map.peek(&2), None);
    assert_eq!(map.get(&1), Some(1));
    map.insert(3, 33, TTL).unwrap();
    assert_eq!(map.get(&1), Some(1));
    map.insert(4, 4, TTL).unwrap();
    assert_eq!(map.peek(&3), None);
    assert_eq!(map.peek(&1), Some(1));
    assert_eq!(map.ttl_stats().evicted, 2);
}

#[test]
fn mixed_weighted_lru_matches_an_ordered_model_across_renewals_and_clears() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    use starshard::{EvictionConfig, EvictionOptions};
    for shards in [1, 7, 64] {
        let (now, advance) = clock();
        let map = TtlMap::try_with_clock_and_eviction(
            shards,
            now,
            EvictionOptions::new(EvictionConfig {
                max_entries: Some(7),
                background_enabled: false,
                ..Default::default()
            })
            .with_memory_budget(19, |_: &u64, v: &usize| *v),
        )
        .unwrap();
        let mut model: Vec<(u64, usize, u64)> = Vec::new();
        let mut rng = StdRng::seed_from_u64(748);
        let mut tick = 0;
        for step in 0..10000 {
            if step % 11 == 0 {
                tick += 1;
                advance(tick);
            }
            model.retain(|&(_, _, deadline)| deadline > tick);
            let k = rng.random_range(0..13);
            let ttl = rng.random_range(1..8);
            let duration = Duration::from_millis(ttl);
            let pos = model.iter().position(|entry| entry.0 == k);
            let old = pos.map(|i| model[i].1);
            match rng.random_range(0..100) {
                0..=44 => {
                    let weight = rng.random_range(0..10);
                    assert_eq!(map.insert(k, weight, duration), Ok(old));
                    if let Some(i) = pos {
                        model.remove(i);
                    }
                    model.push((k, weight, tick + ttl));
                    while model.len() > 7 || model.iter().map(|x| x.1).sum::<usize>() > 19 {
                        model.remove(0);
                    }
                }
                45..=59 => {
                    assert_eq!(map.get(&k), old);
                    if let Some(i) = pos {
                        let entry = model.remove(i);
                        model.push(entry);
                    }
                }
                60..=69 => {
                    assert_eq!(map.refresh(&k, duration), Ok(pos.is_some()));
                    if let Some(i) = pos {
                        model[i].2 = tick + ttl;
                    }
                }
                70..=79 => {
                    assert_eq!(map.get_and_refresh(&k, duration), Ok(old));
                    if let Some(i) = pos {
                        let mut entry = model.remove(i);
                        entry.2 = tick + ttl;
                        model.push(entry);
                    }
                }
                80..=89 => {
                    assert_eq!(map.remove(&k), old);
                    if let Some(i) = pos {
                        model.remove(i);
                    }
                }
                90..=94 => {
                    map.clean_expired(3);
                }
                95 => {
                    map.clear();
                    model.clear();
                }
                _ => assert_eq!(map.peek(&k), old),
            }
            let mut actual = map.snapshot().entries;
            let mut expected = model.iter().map(|&(k, v, _)| (k, v)).collect::<Vec<_>>();
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected, "shards={shards} step={step}");
            assert!(map.ttl_stats().estimated_weight <= 19);
        }
    }
}
