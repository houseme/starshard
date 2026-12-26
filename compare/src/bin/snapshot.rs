//! Compare snapshot acquisition, lookup, and the corresponding publication work.

use arc_swap::ArcSwap;
use rand::{RngExt, SeedableRng, rngs::StdRng};
use rustc_hash::FxBuildHasher;
use serde_json::json;
use starshard::{ShardedHashMap, SnapshotMode};
use std::collections::{HashMap, VecDeque};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

struct Config {
    entries: usize,
    shards: usize,
    steps: usize,
    probes: usize,
    retained: usize,
    seed: u64,
}

fn summarize(mut ns: Vec<u64>) -> serde_json::Value {
    ns.sort_unstable();
    let quantile = |q: usize| ns[(ns.len() * q).div_ceil(100) - 1];
    json!({"sum_ns": ns.iter().sum::<u64>(), "p50_ns":quantile(50), "p99_ns":quantile(99)})
}

// Step n overwrites key n % entries. Its old value is always n and its
// new value is n + entries, including on a second lap through the keys.
fn measure<V>(
    backend: &str,
    c: &Config,
    mut update: impl FnMut(usize, usize) -> usize,
    capture: impl Fn() -> V,
    get: impl Fn(&V, usize) -> usize,
) {
    let mut rng = StdRng::seed_from_u64(c.seed);
    let mut views = VecDeque::new();
    let mut publish = Vec::with_capacity(c.steps);
    let mut acquire = Vec::with_capacity(c.steps);
    let mut batch = Vec::with_capacity(c.steps);
    let mut release = Vec::with_capacity(c.steps);
    let mut probes = Vec::with_capacity(c.probes);
    let expected =
        |key: usize, step: usize| key + step.saturating_sub(key).div_ceil(c.entries) * c.entries;
    for step in 0..c.steps {
        let start = Instant::now();
        let old = update(step % c.entries, step + c.entries);
        publish.push(start.elapsed().as_nanos() as u64);
        assert_eq!(old, step);

        let start = Instant::now();
        let view = capture();
        acquire.push(start.elapsed().as_nanos() as u64);
        assert_eq!(get(&view, step % c.entries), step + c.entries);
        probes.clear();
        for _ in 0..c.probes {
            let key = rng.random_range(0..c.entries);
            probes.push((key, expected(key, step + 1)));
        }
        let start = Instant::now();
        for &(key, value) in &probes {
            assert_eq!(get(&view, black_box(key)), value);
        }
        batch.push(start.elapsed().as_nanos() as u64);
        views.push_back((step + 1, view));
        if views.len() > c.retained {
            let (version, old) = views.pop_front().unwrap();
            assert_eq!(
                get(&old, step % c.entries),
                expected(step % c.entries, version)
            );
            let start = Instant::now();
            drop(old);
            release.push(start.elapsed().as_nanos() as u64);
        }
    }
    for (version, view) in views {
        for key in 0..c.entries {
            assert_eq!(get(&view, key), expected(key, version));
        }
    }
    println!(
        "{}",
        json!({
            "backend": backend, "entries":c.entries, "shards":matches!(backend,"starshard"|"published").then_some(c.shards),
            "hasher":if backend == "evmap" { "RandomState" } else { "FxBuildHasher" },
            "retention_supported":backend != "evmap",
            "steps":c.steps, "probes_per_cut":c.probes, "retained":c.retained, "seed":c.seed,
            "write_and_publish":summarize(publish), "acquire":summarize(acquire),
            "lookup_batch":summarize(batch), "release_samples":release.len(),
            "release":(!release.is_empty()).then(|| summarize(release)),
        })
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let backend = args.next().unwrap_or_else(|| "all".to_owned());
    let mut number = |n: usize| {
        args.next()
            .map_or(n, |s| s.parse().expect("unsigned integer"))
    };
    let c = Config {
        entries: number(10000),
        shards: number(64),
        steps: number(500),
        probes: number(128),
        retained: number(8),
        seed: number(42) as u64,
    };
    assert!(args.next().is_none() && c.entries > 0 && c.steps > 0 && c.probes > 0);
    assert!((1..=starshard::MAX_SHARDS).contains(&c.shards));
    assert!(c.steps.checked_add(c.entries).is_some());
    let entries = || (0..c.entries).map(|key| (key, key));
    let backends: &[&str] = if backend == "all" {
        &["starshard", "published", "arc-swap"]
    } else {
        &[backend.as_str()]
    };
    for &backend in backends {
        match backend {
            "evmap" => {
                // A live read guard can block publish. Release it before the
                // next update and keep this separate from retained snapshots.
                assert_eq!(c.retained, 0, "evmap requires retained=0");
                let (mut writer, reader) = evmap::new();
                for (key, value) in entries() {
                    writer.update(key, value);
                }
                writer.publish();
                measure(
                    backend,
                    &c,
                    |k, v| {
                        let old = *reader.get_one(&k).unwrap();
                        writer.update(k, v).publish();
                        old
                    },
                    || reader.enter().unwrap(),
                    |view, k| *view.get_one(&k).unwrap(),
                );
            }
            "starshard" | "published" => {
                let map = ShardedHashMap::with_snapshot_mode(c.shards, SnapshotMode::Cow);
                assert_eq!(map.batch_insert(entries()), c.entries);
                if backend == "starshard" {
                    measure(
                        backend,
                        &c,
                        |k, v| map.insert(k, v).unwrap(),
                        || map.snapshot_view(),
                        |view, k| *view.get(&k).unwrap(),
                    );
                } else {
                    let published = ArcSwap::from_pointee(map.snapshot_view());
                    measure(
                        backend,
                        &c,
                        |k, v| {
                            let old = map.insert(k, v).unwrap();
                            published.store(Arc::new(map.snapshot_view()));
                            old
                        },
                        || published.load_full(),
                        |view, k| *view.get(&k).unwrap(),
                    );
                }
            }
            "arc-swap" => {
                let mut table = HashMap::with_hasher(FxBuildHasher);
                table.extend(entries());
                let published = ArcSwap::from_pointee(table);
                measure(
                    backend,
                    &c,
                    |k, v| {
                        let mut table = (**published.load()).clone();
                        let old = table.insert(k, v).unwrap();
                        published.store(Arc::new(table));
                        old
                    },
                    || published.load_full(),
                    |view, k| view[&k],
                );
            }
            _ => panic!("expected all, starshard, published, arc-swap or evmap"),
        }
    }
}
