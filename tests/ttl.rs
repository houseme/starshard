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
