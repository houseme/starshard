use serde_json::Value;
use std::process::Command;

fn run(executable: &str, args: &str) -> Vec<Value> {
    let output = Command::new(executable)
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn concurrent_backends_replay_the_same_operations() {
    let exe = env!("CARGO_BIN_EXE_starshard-compare");
    let args = "all 2 1000 128 80 burst clone 64 short 42 8";
    let rows = run(exe, args);
    assert_eq!(rows.len(), 6);
    for row in &rows {
        assert_eq!(row["map_defaults"], cfg!(feature = "map-defaults"));
        assert_eq!(row["worker_cpus"], serde_json::json!([]));
        assert_eq!(row["trace_hash"], rows[0]["trace_hash"]);
        assert_eq!(row["operations"], 2000);
        assert_eq!(row["writes"], 400);
        assert_eq!(row["latency_samples"], row["operations"]);
        assert!(row["p50_ns"].as_u64().unwrap() <= row["p99_ns"].as_u64().unwrap());
    }
    let repeated = run(exe, "std 1 2000 128 80 burst project 64 short 42 8");
    assert_eq!(repeated[0]["trace_hash"], rows[0]["trace_hash"]);
}

#[test]
fn pinning_is_explicit_and_preserves_the_trace() {
    let exe = env!("CARGO_BIN_EXE_starshard-compare");
    let args = "starshard 1 1000 128 95 hot project 8 integer 42 8";
    let output = Command::new(exe)
        .args(args.split_whitespace())
        .arg("pin")
        .output()
        .unwrap();
    #[cfg(target_os = "linux")]
    {
        use rustix::thread::{CpuSet, sched_getaffinity};
        let set = sched_getaffinity(None).unwrap();
        let first = (0..CpuSet::MAX_CPU).find(|&i| set.is_set(i)).unwrap();
        assert!(output.status.success());
        let row: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(row["worker_cpus"], serde_json::json!([first]));
        assert_eq!(row["trace_hash"], run(exe, args)[0]["trace_hash"]);
    }
    #[cfg(not(target_os = "linux"))]
    assert!(!output.status.success());
}

#[test]
fn retained_views_survive_multiple_laps() {
    let rows = run(env!("CARGO_BIN_EXE_snapshot"), "all 17 7 64 4 8 42");
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row["release_samples"], 56);
    }
    let published = run(env!("CARGO_BIN_EXE_snapshot"), "evmap 17 7 64 4 0 42");
    assert_eq!(published[0]["retention_supported"], false);
    assert_eq!(published[0]["release_samples"], 64);
}

#[cfg(feature = "storage")]
#[test]
fn both_durability_contracts_reopen_every_committed_group() {
    for backend in ["starshard", "redb"] {
        let rows = run(env!("CARGO_BIN_EXE_storage"), &format!("{backend} 3 16"));
        assert_eq!(rows[0]["backend"], backend);
        assert_eq!(rows[0]["reopened_keys_verified"], 48);
    }
}

#[cfg(feature = "cache")]
#[test]
fn all_caches_replay_the_same_cold_trace() {
    let rows = run(env!("CARGO_BIN_EXE_cache"), "all 2048 64 42 32");
    assert_eq!(rows.len(), 24);
    for group in rows.as_chunks::<6>().0 {
        for row in group {
            assert_eq!(row["trace_hash"], group[0]["trace_hash"]);
            assert_eq!(
                row["hits"].as_u64().unwrap() + row["misses"].as_u64().unwrap(),
                2048
            );
        }
    }
}

#[cfg(feature = "cache")]
#[test]
fn weighted_caches_match_request_bytes_and_report_resident_weight() {
    let rows = run(env!("CARGO_BIN_EXE_cache"), "all 4096 128 42 32 weighted");
    assert_eq!(rows.len(), 24);
    for group in rows.as_chunks::<6>().0 {
        let requested = group[0]["requested_weight"].as_u64().unwrap();
        assert!(requested > 4096);
        for row in group {
            assert_eq!(row["trace_hash"], group[0]["trace_hash"]);
            assert_eq!(row["requested_weight"], requested);
            if matches!(row["backend"].as_str(), Some("moka" | "quick_cache")) {
                assert!(row["admitted"].is_null() && row["evicted"].is_null());
            } else {
                let admitted = row["admitted"].as_u64().unwrap();
                assert_eq!(
                    admitted + row["rejected"].as_u64().unwrap(),
                    row["misses"].as_u64().unwrap()
                );
                assert_eq!(
                    admitted,
                    row["resident"].as_u64().unwrap() + row["evicted"].as_u64().unwrap()
                );
            }
            let hit = row["hit_weight"].as_u64().unwrap();
            assert!(hit >= row["hits"].as_u64().unwrap() && hit <= requested);
            let used = row["resident_weight"].as_u64().unwrap();
            assert!(used >= row["resident"].as_u64().unwrap());
            assert_eq!(row["overshoot_after_drain"], used.saturating_sub(128));
            if row["backend"] != "moka" {
                assert!(used <= 128);
            }
        }
    }
}

#[cfg(feature = "storage")]
#[test]
fn both_checkpoint_formats_reopen_with_a_final_log_group() {
    for mode in ["full", "incremental"] {
        let result = run(
            env!("CARGO_BIN_EXE_storage"),
            &format!("starshard 3 16 {mode}"),
        );
        let row = &result[0];
        assert_eq!(row["checkpoint"], mode);
        assert_eq!(row["checkpoint_keys"], 32);
        assert_eq!(row["reopened_keys_verified"], 48);
    }
}

#[test]
fn publishers_retain_old_layouts_until_the_last_reader_releases() {
    for backend in ["rwlock", "arc-swap"] {
        let rows = run(
            env!("CARGO_BIN_EXE_directory"),
            &format!("{backend} 3 17 50 1000"),
        );
        assert_eq!(rows[0]["retired"], true);
        assert_eq!(rows[0]["publications"], 50);
    }
}
