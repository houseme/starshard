#![cfg(feature = "serde")]

use serde_json::to_value;
use starshard::ShardedHashMap;

#[test]
fn snapshots_of_metrics_export_without_user_keys_or_process_local_timestamps() {
    let map = ShardedHashMap::new(1);
    #[cfg(feature = "advanced")]
    map.enable_profiling(true);
    map.insert("not-a-metric-label", 12);
    let stats = to_value(map.shard_stats()).unwrap();
    assert_eq!(stats["max_load"], 1);
    #[cfg(feature = "lifecycle")]
    {
        let ops = to_value(map.metrics_snapshot()).unwrap();
        assert_eq!(ops["total_inserts"], 1);
        assert!(ops.get("last_evict_time").is_none());
        let policy = to_value(map.eviction_runtime_stats()).unwrap();
        assert!(policy.get("last_evict_time").is_none());
        assert_eq!(to_value(map.memory_stats()).unwrap()["shards_allocated"], 1);
        assert_eq!(to_value(map.per_shard_load()).unwrap()[0]["entry_count"], 1);
    }
    #[cfg(feature = "advanced")]
    {
        let locks = to_value(map.lock_profile_details()).unwrap();
        assert!(!locks.as_array().unwrap().is_empty());
        assert!(!locks.to_string().contains("not-a-metric-label"));
        let waits = to_value(map.lock_wait_breakdown()).unwrap();
        assert!(!waits.to_string().contains("not-a-metric-label"));
        assert!(waits.as_array().unwrap().len() <= 20);
        assert_eq!(to_value(map.lock_profiles()).unwrap()[0]["writes"], 1);
    }
    map.start_rebalance_online(3).unwrap();
    let batch = map.advance_rebalance_with_options(&Default::default());
    let report = to_value(map.rebalance_telemetry()).unwrap();
    assert_eq!(
        report["last_pause_ns"],
        to_value(batch).unwrap()["elapsed_ns"]
    );
    assert_eq!(report["complete"], true);
}
