//! One experiment per process. Allocation passes are single-threaded. The in-process
//! allocator counts requested layouts, not RSS or allocator size classes.
//! residency_probe cache <budget in 64-byte units> <requests> <seed> <on|off>
//! residency_probe concurrent <budget in 64-byte units> <epochs> <workers> <on|off>
//! residency_probe cow <entries> <retained views> <bytes per value>
#[path = "diagnostics/allocations.rs"]
mod allocations;
use rand::{RngExt, SeedableRng, rngs::StdRng};
use serde_json::json;
use starshard::{
    EvictionConfig, EvictionOptions, ShardedHashMap, SnapshotMode,
    loading::{CacheConfig, LoadingMap},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn cache(cap: usize, n: usize, seed: u64, enabled: bool) {
    assert!((2..=usize::MAX / 64).contains(&cap) && n > 0);
    let mut rng = StdRng::seed_from_u64(seed);
    let keys: Vec<_> = (0..n)
        .map(|i| {
            if rng.random_ratio(9, 10) {
                rng.random_range(0..cap / 2) + usize::from(i >= n / 2) * cap
            } else {
                rng.random_range(0..8 * cap)
            }
        })
        .collect();
    let now = Instant::now();
    let mut loaded = 0u64;
    let mut requested = 0u64;
    let mut misses = 0;
    allocations::begin();
    let map = LoadingMap::<usize, Box<[u8]>, ()>::try_with_cache_and_clock(
        1,
        1,
        CacheConfig {
            capacity: EvictionOptions::new(EvictionConfig {
                background_enabled: false,
                ..Default::default()
            })
            .with_memory_budget(64 * cap, |_, v: &Arc<Box<[u8]>>| v.len()),
            ttl: Duration::from_secs(60),
            time_to_idle: None,
            admission_width: enabled.then_some(cap * 4),
        },
        move || now,
    )
    .unwrap();
    for &k in &keys {
        let size = if k % 8 == 7 { 512 } else { 64 };
        requested += size as u64;
        let v = map
            .try_get_with(k, || {
                misses += 1;
                loaded += size as u64;
                Ok(vec![k as u8; size].into_boxed_slice())
            })
            .unwrap();
        assert_eq!((v.len(), v[0]), (size, k as u8));
    }
    let ([calls, bytes, _], net, peak) = allocations::finish_memory();
    let stats = map.cache_stats().unwrap();
    assert_eq!(
        stats.entries + stats.evicted as usize + stats.rejected as usize,
        misses
    );
    assert!(stats.estimated_weight <= (64 * cap) as u128);
    let metadata = map.cache_metadata().unwrap();
    assert_eq!(metadata.entries, stats.entries);
    let overhead = net - stats.estimated_weight as i64;
    assert!(overhead >= 0 && stats.entries != 0);
    allocations::begin();
    drop(map);
    let [_, _, release_calls] = allocations::finish();
    assert!(release_calls >= stats.entries as u64);
    println!(
        "{}",
        json!({"mode":"cache","admission":enabled,"seed":seed,"requests":n,
        "misses":misses,"requested_payload":requested,"loaded_payload":loaded,
        "entries":stats.entries,"resident_payload":stats.estimated_weight,
        "overhead_per_entry":overhead as f64/stats.entries as f64,
        "hash_table":metadata.table_bytes,"timers":metadata.timer_record_bytes,
        "policy":metadata.policy_record_bytes,"sketch":metadata.sketch_bytes,
        "release_calls":release_calls,"alloc_calls":calls,"requested_bytes":bytes,"net_bytes":net,"peak_bytes":peak,
        "rejected":stats.rejected,"evicted":stats.evicted})
    );
}

// All workers see one logical time per epoch. The same deterministic
// request streams are replayed with and without frequency admission.
fn concurrent(cap: usize, epochs: usize, workers: usize, enabled: bool) {
    use starshard::loading::LoadSource;
    use std::sync::{
        Barrier,
        atomic::{AtomicU64, Ordering},
    };
    assert!((4..=1 << 20).contains(&cap) && (1..=64).contains(&workers) && epochs > 0);
    let now = Instant::now();
    let tick = Arc::new(AtomicU64::new(0));
    let clock = tick.clone();
    let ttl = |key: usize| 1 + (key % 4) as u64;
    let mut map = LoadingMap::<usize, (u64, Box<[u8]>), ()>::try_with_cache_and_clock(
        16,
        workers,
        CacheConfig {
            capacity: EvictionOptions::new(EvictionConfig {
                background_enabled: false,
                ..Default::default()
            })
            .with_memory_budget(cap * 64, |_, v: &Arc<(u64, Box<[u8]>)>| v.1.len()),
            ttl: Duration::from_secs(4),
            time_to_idle: None,
            admission_width: enabled.then_some(cap * 4),
        },
        move || now + Duration::from_secs(clock.load(Ordering::Relaxed)),
    )
    .unwrap();
    map.set_expiry(move |k, _| Duration::from_secs(ttl(*k)))
        .unwrap();
    let mut totals = [0u64; 6];
    for epoch in 0..epochs as u64 {
        tick.store(epoch, Ordering::Relaxed);
        let gate = Barrier::new(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|id| {
                    let (map, gate) = (&map, &gate);
                    scope.spawn(move || {
                        let mut local = [0u64; 6];
                        let mut rng = StdRng::seed_from_u64(epoch.wrapping_mul(64) + id as u64);
                        gate.wait();
                        for i in 0..2048 {
                            let k = if i % 10 == 0 {
                                rng.random_range(0..cap * 8)
                            } else {
                                (epoch as usize / 4 % 2) * cap + rng.random_range(0..cap / 2)
                            };
                            let size = if k % 8 == 7 { 512 } else { 64 };
                            let (value, source) = map
                                .try_get_with_source(k, || {
                                    Ok((epoch, vec![k as u8; size].into_boxed_slice()))
                                })
                                .unwrap();
                            assert!(value.0 <= epoch && epoch - value.0 < ttl(k));
                            assert_eq!((value.1.len(), value.1[0]), (size, k as u8));
                            let pos = match source {
                                LoadSource::Hit => 0,
                                LoadSource::Loaded => 1,
                                LoadSource::Shared => 2,
                            };
                            local[pos] += 1;
                            local[pos + 3] += size as u64;
                        }
                        local
                    })
                })
                .collect();
            for h in handles {
                for (total, part) in totals.iter_mut().zip(h.join().unwrap()) {
                    *total += part;
                }
            }
        });
        assert_eq!(map.in_flight(), 0);
        assert!(map.cache_stats().unwrap().estimated_weight <= (64 * cap) as u128);
    }
    let [hits, loads, joins, hit_bytes, load_bytes, join_bytes] = totals;
    let stats = map.cache_stats().unwrap();
    assert_eq!(hits + loads + joins, epochs as u64 * workers as u64 * 2048);
    assert_eq!(
        loads,
        stats.entries as u64 + stats.evicted + stats.rejected + stats.expired
    );
    assert_eq!(map.invalidate_all(), stats.entries);
    assert_eq!(map.cache_stats().unwrap().estimated_weight, 0);
    println!(
        "{}",
        json!({"mode":"concurrent","admission":enabled,"workers":workers,"epochs":epochs,
        "hits":hits,"loads":loads,"joins":joins,"hit_bytes":hit_bytes,"load_bytes":load_bytes,
        "join_bytes":join_bytes,"resident":stats.entries,"evicted":stats.evicted,
        "expired":stats.expired,"rejected":stats.rejected})
    );
}

fn cow(n: usize, retained: usize, size: usize) {
    assert!(n > 0 && size > 0);
    let map = ShardedHashMap::with_snapshot_mode(32, SnapshotMode::Cow);
    map.batch_insert((0..n).map(|k| (k, vec![k as u8; size].into_boxed_slice())));
    let mut views = Vec::with_capacity(retained);
    allocations::begin();
    for i in 0..retained {
        views.push(map.snapshot_view());
        map.insert(0, vec![(i + 1) as u8; size].into_boxed_slice());
    }
    let ([_, write_bytes, _], write_net, write_peak) = allocations::finish_memory();
    allocations::begin();
    map.start_rebalance_online(64).unwrap();
    while !map.advance_rebalance_shared(&Default::default()).complete {}
    let ([_, migration_bytes, _], migration_net, migration_peak) = allocations::finish_memory();
    let cut = map.snapshot_view();
    let stats = cut.retained_stats(&views, |_, v| v.len());
    for (i, view) in views.iter().enumerate() {
        assert_eq!(view.get(&0).unwrap()[0], i as u8);
        assert_eq!(view.len(), n);
    }
    assert_eq!(cut.get(&0).unwrap()[0], retained as u8);
    assert_eq!(cut.len(), n);
    allocations::begin();
    drop(views);
    let (_, release_net, _) = allocations::finish_memory();
    println!(
        "{}",
        json!({"mode":"cow","entries":n,"retained":retained,"size":size,
        "logical_write_bytes":retained*size,"write_requested":write_bytes,"write_net":write_net,
        "write_peak":write_peak,"migration_requested":migration_bytes,"migration_net":migration_net,
        "migration_peak":migration_peak,"retained_payload":stats.estimated_weight,"release_net":release_net})
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    let mut num = || args.next().unwrap().parse().unwrap();
    let (a, b, c) = (num(), num(), num());
    match mode.as_str() {
        "cow" => cow(a, b, c),
        "cache" | "concurrent" => {
            let enabled = match args.next().as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => panic!("on or off"),
            };
            if mode == "cache" {
                cache(a, b, c as u64, enabled)
            } else {
                concurrent(a, b, c, enabled)
            }
        }
        _ => panic!("expected cache, concurrent or cow"),
    }
    assert!(args.next().is_none());
}
