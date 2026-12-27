//! cargo run --release --locked --manifest-path compare/Cargo.toml --features storage --bin storage -- starshard 32 64
//! Arguments: starshard|redb, number of groups, fresh u64 keys per group.
//! Optionally append full or incremental for Starshard. Checkpoint before
//! the final group so reopening must also replay a nonempty log.
//! Each timed sample ends after one synchronized group. redb commits an atomic
//! transaction; an interrupted Starshard append may replay a complete prefix.
//! Setup, input generation, verification, closing and reopening are untimed.
//! Set TMPDIR to a local disk for durable I/O measurements. This is a clean
//! reopen test, not a simulated crash or a guarantee about the storage device.

use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
};
use serde_json::json;
use starshard::persistence::{Change, DurableMap};
use std::fs;
use std::time::Instant;

const TABLE: TableDefinition<u64, u64> = TableDefinition::new("data");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let backend = args.next().expect("starshard or redb");
    let groups: usize = args.next().expect("groups").parse()?;
    let width: u64 = args.next().expect("keys per group").parse()?;
    let checkpoint = args.next();
    if let Some(mode) = checkpoint.as_deref() {
        assert!(backend == "starshard" && groups >= 2 && matches!(mode, "full" | "incremental"));
    }
    let mut checkpoint_ns = None;
    let mut reopen_ns = 0;
    assert!(args.next().is_none() && groups > 0 && width > 0);
    let total = width
        .checked_mul(groups as u64)
        .expect("key count overflow");
    let mut samples = Vec::with_capacity(groups);
    let dir = std::env::temp_dir().join(format!("starshard-storage-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        match backend.as_str() {
            "starshard" => {
                let mut map = DurableMap::create(&dir, 64)?;
                for end in (1..=groups as u64).map(|i| i * width) {
                    if end == total
                        && let Some(mode) = checkpoint.as_deref()
                    {
                        let start = Instant::now();
                        if mode == "full" {
                            map.checkpoint()?;
                        } else {
                            let stats = map.checkpoint_incremental()?;
                            assert_eq!(stats.sequence, total - width);
                        }
                        checkpoint_ns = Some(start.elapsed().as_nanos());
                        assert_eq!(map.log_bytes()?, 0);
                    }
                    let input: Vec<_> = (end - width + 1..=end)
                        .map(|k| Change::Insert(k, !k))
                        .collect();
                    let start = Instant::now();
                    let sequence = map.commit_batch(input)?;
                    samples.push(start.elapsed().as_nanos());
                    if sequence != end || map.get(&end)? != Some(!end) {
                        return Err("unexpected committed group".into());
                    }
                }
                drop(map);
                let start = Instant::now();
                let map = DurableMap::<u64, u64>::open_at_least(&dir, total)?;
                reopen_ns = start.elapsed().as_nanos();
                if map.sequence()? != total || map.snapshot()?.1.len() as u64 != total {
                    return Err("unexpected recovered sequence or length".into());
                }
                for k in 1..=total {
                    if map.get(&k)? != Some(!k) {
                        return Err("invalid recovered entry".into());
                    }
                }
            }
            "redb" => {
                let path = dir.join("data.redb");
                let db = Database::create(&path)?;
                let init = db.begin_write()?;
                init.open_table(TABLE)?;
                init.commit()?;
                for end in (1..=groups as u64).map(|i| i * width) {
                    let input: Vec<_> = (end - width + 1..=end).map(|k| (k, !k)).collect();
                    let start = Instant::now();
                    let mut txn = db.begin_write()?;
                    txn.set_durability(Durability::Immediate)?;
                    {
                        let mut table = txn.open_table(TABLE)?;
                        for (key, value) in input {
                            table.insert(key, value)?;
                        }
                    }
                    txn.commit()?;
                    samples.push(start.elapsed().as_nanos());
                    // Sequential unique keys make the last key a shared workload watermark.
                    let table = db.begin_read()?.open_table(TABLE)?;
                    if table.len()? != end
                        || table.last()?.map(|(k, v)| (k.value(), v.value())) != Some((end, !end))
                    {
                        return Err("unexpected committed group".into());
                    }
                }
                drop(db);
                let start = Instant::now();
                let db = Database::open(&path)?;
                reopen_ns = start.elapsed().as_nanos();
                let table = db.begin_read()?.open_table(TABLE)?;
                if table.len()? != total {
                    return Err("unexpected recovered length".into());
                }
                for k in 1..=total {
                    if table.get(k)?.map(|v| v.value()) != Some(!k) {
                        return Err("invalid recovered entry".into());
                    }
                }
            }
            _ => return Err("expected starshard or redb".into()),
        }
        Ok(())
    })();
    fs::remove_dir_all(dir)?;
    result?;
    samples.sort_unstable();
    let elapsed: u128 = samples.iter().sum();
    let percentile = |p: usize| samples[(groups * p).div_ceil(100) - 1];
    println!(
        "{}",
        json!({
            "backend":backend, "groups":groups, "keys_per_group":width,
            "checkpoint":checkpoint,"checkpoint_ns":checkpoint_ns,"reopen_ns":reopen_ns,
            "checkpoint_keys":checkpoint.as_ref().map(|_|total-width),
            "durability":if backend=="redb" {"immediate_transaction"} else {"ordered_group_sync_all"},
            "commit_total_ns":elapsed, "group_p50_ns":percentile(50), "group_p99_ns":percentile(99),
            "writes_per_second":total as f64*1e9/elapsed as f64, "reopened_keys_verified":total
        })
    );
    Ok(())
}
