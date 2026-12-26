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
    assert_eq!(rows.len(), 16);
    for group in rows.as_chunks::<4>().0 {
        for row in group {
            assert_eq!(row["trace_hash"], group[0]["trace_hash"]);
            assert_eq!(
                row["hits"].as_u64().unwrap() + row["misses"].as_u64().unwrap(),
                2048
            );
        }
    }
}
