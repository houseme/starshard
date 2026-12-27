#![cfg(feature = "persistence")]

use starshard::persistence::DurableMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Store = DurableMap<u64, String>;

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "starshard-persistence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn log(&self) -> PathBuf {
        self.0.join("starshard.log")
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn lock_survives_checkpoint_and_mutations_replay_in_order() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 7)?;
    assert!(Store::open(&dir.0).is_err());
    assert_eq!(store.insert(1, "old".into())?, None);
    let (seq, old) = store.snapshot()?;
    assert_eq!(seq, 1);
    assert_eq!(store.insert(1, "new".into())?, Some("old".into()));
    store.insert(2, "two".into())?;
    store.checkpoint()?;
    assert!(Store::open(&dir.0).is_err());
    assert_eq!(fs::read_to_string(dir.log())?.lines().count(), 1);
    assert_eq!(store.remove(&2)?, Some("two".into()));
    assert_eq!(store.remove(&2)?, None);
    drop(store);
    assert!(Store::create(&dir.0, 4).is_err());
    let mut store = Store::open(&dir.0)?;
    let (seq, current) = store.snapshot()?;
    assert_eq!(seq, 5);
    assert_eq!(current.shard_count(), 7);
    assert_eq!(current.len(), 1);
    assert_eq!(store.get(&1)?, Some("new".into()));
    assert_eq!(store.get(&2)?, None);
    assert_eq!(old.iter().next().unwrap().1, "old");
    store.clear()?;
    store.insert(3, "a\tb\nc".into())?;
    drop(store);
    let store = Store::open(&dir.0)?;
    assert_eq!(store.sequence()?, 7);
    assert_eq!(store.get(&1)?, None);
    assert_eq!(store.get(&3)?, Some("a\tb\nc".into()));
    Ok(())
}

#[test]
fn process_exit_skips_drop_and_preserves_the_acknowledged_prefix() -> io::Result<()> {
    const CHILD: &str = "STARSHARD_PERSISTENCE_TEST_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let mut store = Store::open(dir)?;
        store.insert(3, "three".into())?;
        store.checkpoint()?;
        use starshard::persistence::Change::Insert;
        assert_eq!(
            store.commit_batch([Insert(4, "four".into()), Insert(5, "five".into())])?,
            3
        );
        std::process::exit(0);
    }
    let dir = Directory::new();
    drop(Store::create(&dir.0, 3)?);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "process_exit_skips_drop_and_preserves_the_acknowledged_prefix",
        ])
        .env(CHILD, &dir.0)
        .status()?;
    assert!(status.success());
    let store = Store::open_at_least(&dir.0, 3)?;
    assert_eq!(store.sequence()?, 3);
    assert_eq!(store.get(&3)?, Some("three".into()));
    assert_eq!(store.get(&4)?, Some("four".into()));
    assert_eq!(store.get(&5)?, Some("five".into()));
    Ok(())
}

#[test]
fn failed_staging_leaves_the_old_log_writable_and_authoritative() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 2)?;
    store.insert(0, "a".into())?;
    let temp = dir.0.join("starshard.new");
    fs::create_dir(&temp)?;
    assert!(store.checkpoint().is_err());
    store.insert(1, "b".into())?;
    drop(store);
    fs::remove_dir(&temp)?;
    fs::write(&temp, "interrupted checkpoint")?;
    let mut store = Store::open(&dir.0)?;
    assert_eq!(store.sequence()?, 2);
    assert_eq!(store.get(&1)?, Some("b".into()));
    store.checkpoint()?;
    assert!(!temp.exists());
    Ok(())
}

#[test]
fn truncation_requires_explicit_repair_and_complete_corruption_fails_closed() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 1)?;
    store.insert(1, "good".into())?;
    drop(store);
    let valid = fs::read(dir.log())?;
    File::options()
        .append(true)
        .open(dir.log())?
        .write_all(b"{\"seq")?;
    assert!(Store::open(&dir.0).is_err());
    assert!(fs::metadata(dir.log())?.len() > valid.len() as u64);
    let mut store = Store::repair_incomplete_tail(&dir.0)?;
    assert_eq!(fs::read(dir.log())?, valid);
    store.insert(2, "after repair".into())?;
    drop(store);
    assert_eq!(Store::open(&dir.0)?.sequence()?, 2);
    let mut bad = fs::read(dir.log())?;
    let index = bad.windows(4).position(|s| s == b"good").unwrap();
    bad[index] = b'f';
    fs::write(dir.log(), &bad)?;
    assert!(Store::open(&dir.0).is_err());
    assert!(Store::repair_incomplete_tail(&dir.0).is_err());
    assert_eq!(fs::read(dir.log())?, bad);
    fs::write(dir.log(), b"partial snapshot")?;
    assert!(Store::repair_incomplete_tail(&dir.0).is_err());
    Ok(())
}

#[test]
fn valid_checksums_do_not_hide_missing_or_repeated_records() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 2)?;
    store.insert(1, "one".into())?;
    store.insert(2, "two".into())?;
    drop(store);
    let data = fs::read_to_string(dir.log())?;
    let lines: Vec<_> = data.split_inclusive('\n').collect();
    for invalid in [
        [lines[0], lines[2], lines[1]],
        [lines[0], lines[1], lines[1]],
    ] {
        fs::write(dir.log(), invalid.concat())?;
        assert!(matches!(Store::open(&dir.0), Err(e) if e.kind() == ErrorKind::InvalidData));
        assert!(Store::repair_incomplete_tail(&dir.0).is_err());
    }
    Ok(())
}

#[test]
fn an_independent_watermark_rejects_an_intact_but_stale_log() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 2)?;
    store.insert(1, "one".into())?;
    store.checkpoint()?;
    let checkpoint = fs::read(dir.log())?;
    store.insert(2, "two".into())?;
    let prefix = fs::read(dir.log())?;
    store.remove(&1)?;
    let acknowledged = store.sequence()?;
    let full = fs::read(dir.log())?;
    drop(store);

    for older in [checkpoint, prefix] {
        fs::write(dir.log(), &older)?;
        // All checksums and sequence numbers in the surviving prefix are valid.
        assert!(Store::open(&dir.0)?.sequence()? < acknowledged);
        assert!(matches!(
            Store::open_at_least(&dir.0, acknowledged),
            Err(e) if e.kind() == ErrorKind::InvalidData
        ));
        assert_eq!(fs::read(dir.log())?, older);
    }

    fs::write(dir.log(), full)?;
    let mut store = Store::open_at_least(&dir.0, acknowledged)?;
    assert_eq!(store.get(&1)?, None);
    store.insert(3, "three".into())?;
    drop(store);
    assert_eq!(
        Store::open_at_least(&dir.0, acknowledged)?.sequence()?,
        acknowledged + 1
    );
    Ok(())
}

#[test]
fn repair_checks_the_watermark_before_truncating() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 1)?;
    store.insert(1, "one".into())?;
    let valid = fs::read(dir.log())?;
    store.insert(2, "two".into())?;
    drop(store);
    let mut torn = fs::read(dir.log())?;
    torn.pop();
    fs::write(dir.log(), &torn)?;
    assert!(matches!(
        Store::repair_incomplete_tail_at_least(&dir.0, 2),
        Err(e) if e.kind() == ErrorKind::InvalidData
    ));
    assert_eq!(fs::read(dir.log())?, torn);
    let repaired = Store::repair_incomplete_tail_at_least(&dir.0, 1)?;
    assert_eq!(repaired.sequence()?, 1);
    assert_eq!(fs::read(dir.log())?, valid);
    Ok(())
}

#[test]
fn imports_legacy_sync_json_and_rejects_ambiguous_keys() -> io::Result<()> {
    let dir = Directory::new();
    let duplicate = br#"{"shard_count":3,"entries":[[9,"x"],[9,"y"]]}"#;
    assert!(Store::import_json(&dir.0, &duplicate[..]).is_err());
    assert!(!dir.log().exists());
    // The pre-versioned 2.5.0 synchronous Serde representation.
    let fixture = br#"{"shard_count":3,"entries":[[9,"x"],[2,"two"]]}"#;
    let mut store = Store::import_json(&dir.0, &fixture[..])?;
    assert_eq!(store.sequence()?, 0);
    assert_eq!(store.snapshot()?.1.shard_count(), 3);
    store.remove(&9)?;
    drop(store);
    let store = Store::open(&dir.0)?;
    assert_eq!(store.sequence()?, 1);
    assert_eq!(store.get(&9)?, None);
    assert_eq!(store.get(&2)?, Some("two".into()));
    Ok(())
}

#[test]
fn non_round_trippable_write_does_not_advance_the_log() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = DurableMap::<u64, f64>::create(&dir.0, 2)?;
    assert!(store.insert(1, f64::NAN).is_err());
    assert_eq!(store.sequence()?, 0);
    store.insert(1, 2.0)?;
    drop(store);
    let recovered = DurableMap::<u64, f64>::open(&dir.0)?;
    assert_eq!(recovered.get(&1)?, Some(2.0));
    Ok(())
}

#[test]
fn frozen_format_one_reopens_and_unknown_format_is_rejected() -> io::Result<()> {
    let dir = Directory::new();
    // Literal frames keep this test independent of the current writer.
    let current = concat!(
        r#"{"format":1,"sequence":7,"shard_count":4,"entries":[[1,"one"]]}"#,
        "\tcc89086db1f65884\n"
    );
    fs::write(dir.log(), current)?;
    let store = Store::open(&dir.0)?;
    assert_eq!(store.sequence()?, 7);
    assert_eq!(store.get(&1)?, Some("one".into()));
    drop(store);
    let future = concat!(
        r#"{"format":2,"sequence":7,"shard_count":4,"entries":[[1,"one"]]}"#,
        "\t99b8651be204afc5\n"
    );
    fs::write(dir.log(), future)?;
    let error = Store::open(&dir.0).err().expect("unrecognized format");
    assert!(error.to_string().contains("unsupported"));
    assert_eq!(fs::read_to_string(dir.log())?, future);
    Ok(())
}

#[test]
fn reordered_checkpoint_fields_round_trip_but_repeated_keys_or_fields_fail() -> io::Result<()> {
    let dir = Directory::new();
    let reordered = concat!(
        r#"{"entries":[[1,"one"]],"shard_count":4,"sequence":7,"format":1}"#,
        "\t94fa434fa0d10dac\n"
    );
    fs::write(dir.log(), reordered)?;
    let mut store = Store::open_at_least(&dir.0, 7)?;
    assert_eq!(store.get(&1)?.as_deref(), Some("one"));
    store.checkpoint()?;
    drop(store);
    assert_eq!(Store::open(&dir.0)?.get(&1)?.as_deref(), Some("one"));
    for malformed in [
        concat!(
            r#"{"format":1,"sequence":7,"shard_count":4,"entries":[[1,"one"],[1,"two"]]}"#,
            "\t022d667c18245071\n"
        ),
        concat!(
            r#"{"format":1,"sequence":7,"shard_count":4,"entries":[],"entries":[]}"#,
            "\t7c1340606a35cc9f\n"
        ),
    ] {
        fs::write(dir.log(), malformed)?;
        let error = Store::repair_incomplete_tail(&dir.0).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(!error.to_string().contains("checksum"));
        assert_eq!(fs::read_to_string(dir.log())?, malformed);
    }
    Ok(())
}

#[test]
fn unreadable_checkpoint_never_replaces_the_valid_log() -> io::Result<()> {
    static INVALID: AtomicBool = AtomicBool::new(false);
    #[derive(Clone, serde::Deserialize)]
    struct Number(u64);
    impl serde::Serialize for Number {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            if INVALID.swap(false, Ordering::Relaxed) {
                s.serialize_str("not a number")
            } else {
                s.serialize_u64(self.0)
            }
        }
    }
    let dir = Directory::new();
    INVALID.store(true, Ordering::Relaxed);
    let legacy = br#"{"shard_count":4,"entries":[[0,5]]}"#;
    assert!(DurableMap::<u64, Number>::import_json(&dir.0, &legacy[..]).is_err());
    assert!(!dir.log().exists(), "failed import must allow retry");
    let mut store = DurableMap::<u64, Number>::create(&dir.0, 4)?;
    store.insert(0, Number(5))?;
    let before = fs::read(dir.log())?;
    INVALID.store(true, Ordering::Relaxed);
    assert_eq!(
        store.checkpoint().unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(dir.log())?, before);
    store.insert(1, Number(7))?;
    drop(store);
    let store = DurableMap::<u64, Number>::open(&dir.0)?;
    assert_eq!(store.get(&0)?.unwrap().0, 5);
    assert_eq!(store.get(&1)?.unwrap().0, 7);
    Ok(())
}

#[test]
fn publication_panic_requires_reopening_and_replays_synced_mutation() -> io::Result<()> {
    static ARMED: AtomicBool = AtomicBool::new(false);
    #[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Key(u64);
    impl std::hash::Hash for Key {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            assert!(!ARMED.swap(false, Ordering::Relaxed), "publication fault");
            self.0.hash(state);
        }
    }
    type Map = DurableMap<Key, u64>;
    let dir = Directory::new();
    let mut store = Map::create(&dir.0, 1)?;
    ARMED.store(true, Ordering::Relaxed);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.insert(Key(1), 42)))
            .is_err()
    );
    assert!(store.sequence().is_err());
    assert!(store.snapshot().is_err());
    assert!(store.remove(&Key(1)).is_err());
    assert!(store.checkpoint().is_err());
    drop(store);
    let store = Map::open(&dir.0)?;
    assert_eq!(store.sequence()?, 1);
    assert_eq!(store.get(&Key(1))?, Some(42));

    // Once publication begins, even the unvisited suffix has been synced.
    let mut store = store;
    ARMED.store(true, Ordering::Relaxed);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            use starshard::persistence::Change::Insert;
            store.commit_batch([Insert(Key(2), 20), Insert(Key(3), 30)])
        }))
        .is_err()
    );
    assert!(store.log_bytes().is_err());
    assert!(store.commit_batch([]).is_err());
    drop(store);
    let store = Map::open_at_least(&dir.0, 3)?;
    assert_eq!(store.get(&Key(2))?, Some(20));
    assert_eq!(store.get(&Key(3))?, Some(30));
    Ok(())
}

#[cfg(feature = "advanced")]
#[test]
fn replica_rejects_duplicate_and_skipped_sequences_even_after_reopening() -> io::Result<()> {
    use starshard::ReplicationOp;
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 1)?;
    store.apply_replica(
        1,
        ReplicationOp::Insert {
            key: 1,
            value: "a".into(),
        },
    )?;
    store.checkpoint()?;
    drop(store);
    let mut store = Store::open(&dir.0)?;
    for invalid in [0, 1, 3] {
        assert!(store.apply_replica(invalid, ReplicationOp::Clear).is_err());
    }
    assert_eq!(store.get(&1)?, Some("a".into()));
    store.apply_replica(2, ReplicationOp::Remove { key: 1 })?;
    store.apply_replica(3, ReplicationOp::Clear)?;
    drop(store);
    let store = Store::open(&dir.0)?;
    assert_eq!(store.sequence()?, 3);
    assert!(store.snapshot()?.1.is_empty());
    Ok(())
}

#[cfg(all(feature = "async", feature = "advanced"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_replica_restarts_at_the_durable_sequence() {
    use starshard::{DurableReplica, Replica, ReplicationOp};

    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 7).unwrap();
    store.insert(0, "seed".into()).unwrap();
    let (primary, disk) = DurableReplica::recover(store).await.unwrap();
    assert_eq!(primary.get(&0).await.as_deref(), Some("seed"));
    let other = primary.clone();
    let (first, second) = tokio::join!(
        primary.insert_replicated(1, "one".into()),
        other.insert_replicated(2, "two".into())
    );
    assert_eq!((first, second), (Ok(None), Ok(None)));
    let (sequence, retained) = disk.snapshot().await.unwrap();
    assert_eq!((sequence, retained.len()), (3, 3));
    assert!(disk.replicate(ReplicationOp::Clear).await.is_err());
    for wrong in [sequence, sequence + 2] {
        assert!(
            disk.replicate_ordered(wrong, ReplicationOp::Clear)
                .await
                .is_err()
        );
    }
    disk.checkpoint().await.unwrap();
    assert_eq!(
        other.remove_replicated(&0).await.unwrap().as_deref(),
        Some("seed")
    );
    primary.insert(99, "primary only".into()).await;
    assert_eq!(disk.fetch_state().await.unwrap().len(), 2);
    drop((other, primary, disk));

    let reopened = Store::open(&dir.0).unwrap();
    assert_eq!(reopened.sequence().unwrap(), 4);
    let (primary, disk) = DurableReplica::recover(reopened).await.unwrap();
    assert_eq!(primary.shard_count(), 7);
    assert_eq!(
        primary.batch_get(&[0, 1, 2, 99]).await,
        [None, Some("one".into()), Some("two".into()), None]
    );
    assert_eq!(
        primary
            .insert_replicated(1, "updated".into())
            .await
            .unwrap()
            .as_deref(),
        Some("one")
    );
    let (seq, cut) = disk.snapshot().await.unwrap();
    assert_eq!(seq, 5);
    assert!(cut.iter().any(|(k, v)| *k == 1 && v == "updated"));
    assert!(retained.iter().any(|(k, v)| *k == 1 && v == "one"));
}

#[cfg(all(feature = "async", feature = "advanced"))]
#[tokio::test]
async fn replica_restores_every_checkpoint_batch_and_the_following_log() {
    use starshard::{DurableReplica, ShardedHashMap};

    let dir = Directory::new();
    let source = ShardedHashMap::new(17);
    source.batch_insert((0..1025_u64).map(|key| (key, key * 3)));
    let snapshot = serde_json::to_vec(&source).unwrap();
    let mut store = DurableMap::<u64, u64>::import_json(&dir.0, snapshot.as_slice()).unwrap();
    store.insert(42, 7).unwrap();
    drop(store);

    let reopened = DurableMap::<u64, u64>::open_at_least(&dir.0, 1).unwrap();
    let (primary, disk) = DurableReplica::recover(reopened).await.unwrap();
    assert_eq!(primary.len().await, 1025);
    for key in 0..1025 {
        assert_eq!(
            primary.get(&key).await,
            Some(if key == 42 { 7 } else { key * 3 })
        );
    }
    assert_eq!(primary.remove_replicated(&42).await.unwrap(), Some(7));
    assert_eq!(disk.snapshot().await.unwrap().0, 2);
}

#[cfg(all(feature = "async", feature = "advanced"))]
#[tokio::test]
async fn dropped_replication_request_cannot_overtake_a_disk_write() {
    use starshard::{DurableReplica, Replica, ReplicationOp};
    use std::task::{Context, Waker};

    let dir = Directory::new();
    let store = Store::create(&dir.0, 2).unwrap();
    let (_primary, disk) = DurableReplica::recover(store).await.unwrap();
    let mut pending = disk.replicate_ordered(
        1,
        ReplicationOp::Insert {
            key: 1,
            value: "first".into(),
        },
    );
    let _ = pending
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    drop(pending);
    disk.replicate_ordered(2, ReplicationOp::Remove { key: 1 })
        .await
        .unwrap();
    let (seq, cut) = disk.snapshot().await.unwrap();
    assert_eq!(seq, 2);
    assert!(cut.is_empty());
}

#[test]
fn group_commit_uses_ordered_format_one_frames_and_keeps_views() -> io::Result<()> {
    use starshard::persistence::Change::*;
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 3)?;
    let header = fs::metadata(dir.log())?.len();
    assert_eq!(store.commit_batch([])?, 0);
    assert_eq!(store.log_bytes()?, 0);
    store.insert(1, "old".into())?;
    let (_, old) = store.snapshot()?;
    let sequence = store.commit_batch([
        Insert(1, "new".into()),
        Remove(1),
        Remove(1),
        Insert(2, "discard".into()),
        Clear,
        Insert(3, "end".into()),
    ])?;
    assert_eq!(sequence, 7);
    assert_eq!(store.get(&3)?.as_deref(), Some("end"));
    assert_eq!(old.iter().next().unwrap().1, "old");
    let log_bytes = store.log_bytes()?;
    assert_eq!(fs::metadata(dir.log())?.len(), header + log_bytes);
    let log = fs::read_to_string(dir.log())?;
    assert_eq!(log.lines().count(), 8);
    drop(store);
    let store = Store::open_at_least(&dir.0, sequence)?;
    assert_eq!(store.log_bytes()?, log_bytes);
    assert_eq!(store.snapshot()?.1.len(), 1);
    assert_eq!(store.get(&3)?.as_deref(), Some("end"));
    drop(store);

    // Losing the final record simulates an interrupted, unacknowledged group.
    let mut prefix = log.lines().take(7).collect::<Vec<_>>().join("\n");
    prefix.push_str("\n{");
    fs::write(dir.log(), &prefix)?;
    assert!(Store::repair_incomplete_tail_at_least(&dir.0, 7).is_err());
    assert_eq!(fs::read_to_string(dir.log())?, prefix);
    let store = Store::repair_incomplete_tail_at_least(&dir.0, 6)?;
    assert_eq!(store.sequence()?, 6);
    assert!(store.snapshot()?.1.is_empty());
    Ok(())
}

#[test]
fn invalid_group_is_rejected_before_any_append_or_compaction() -> io::Result<()> {
    use starshard::persistence::Change::Insert;
    let dir = Directory::new();
    let mut store = DurableMap::<u64, f64>::create(&dir.0, 1)?;
    store.insert(1, 1.)?;
    store.set_log_limit(Some(store.log_bytes()? * 3))?;
    let original = fs::read(dir.log())?;
    assert!(
        store
            .commit_batch([Insert(2, 2.), Insert(3, f64::NAN)])
            .is_err()
    );
    assert_eq!(store.sequence()?, 1);
    assert_eq!(store.get(&2)?, None);
    assert_eq!(fs::read(dir.log())?, original);
    assert_eq!(store.commit_batch([Insert(2, 2.)])?, 2);
    Ok(())
}

#[test]
fn automatic_compaction_runs_before_append_and_never_splits_a_group() -> io::Result<()> {
    use starshard::persistence::Change::Insert;
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 2)?;
    store.insert(1, "a".into())?;
    let limit = store.log_bytes()?;
    store.set_log_limit(Some(limit))?;
    let before = fs::read(dir.log())?;
    let error = store
        .commit_batch([Insert(2, "b".into()), Insert(3, "c".into())])
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(fs::read(dir.log())?, before);
    let staging = dir.0.join("starshard.new");
    fs::create_dir(&staging)?;
    assert!(store.insert(2, "b".into()).is_err());
    assert_eq!(store.sequence()?, 1);
    assert_eq!(store.get(&2)?, None);
    assert_eq!(fs::read(dir.log())?, before);
    fs::remove_dir(staging)?;
    store.insert(2, "b".into())?;
    assert_eq!(store.sequence()?, 2);
    assert_eq!(store.log_bytes()?, limit);
    assert_eq!(fs::read_to_string(dir.log())?.lines().count(), 2);
    drop(store);
    let mut store = Store::open(&dir.0)?;
    assert_eq!(store.log_bytes()?, limit);
    store.set_log_limit(Some(0))?;
    assert_eq!(store.log_bytes()?, 0);
    assert!(store.clear().is_err());
    store.set_log_limit(None)?;
    store.insert(3, "c".into())?;
    drop(store);
    let store = Store::open_at_least(&dir.0, 3)?;
    assert_eq!(store.snapshot()?.1.len(), 3);
    Ok(())
}

#[test]
fn checkpoint_spans_many_buffers_and_replay_starts_at_first_mutation() -> io::Result<()> {
    use starshard::persistence::Change::{Insert, Remove};
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 11)?;
    let payload = "a\t\n嵌套\\\"".repeat(3000);
    store.commit_batch((0..32).map(|key| Insert(key, payload.clone())))?;
    store.checkpoint()?;
    assert_eq!(store.log_bytes()?, 0);
    let bytes = fs::read(dir.log())?;
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
    assert_eq!(
        store.commit_batch([Remove(1), Insert(2, "replacement".into())])?,
        34
    );
    drop(store);
    let store = Store::open_at_least(&dir.0, 34)?;
    assert_eq!(store.snapshot()?.1.len(), 31);
    assert_eq!(store.get(&0)?.unwrap(), payload);
    assert!(store.get(&1)?.is_none());
    assert_eq!(store.get(&2)?.as_deref(), Some("replacement"));
    drop(store);
    let mut damaged = bytes;
    damaged[17000] ^= 1;
    fs::write(dir.log(), damaged)?;
    assert!(matches!(Store::open(&dir.0), Err(e) if e.kind()==ErrorKind::InvalidData));
    Ok(())
}

#[test]
fn incremental_rewrites_only_touched_tables_and_preserves_the_wal() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 8)?;
    store
        .commit_batch((0..256).map(|k| starshard::persistence::Change::Insert(k, k.to_string())))?;
    let base = store.checkpoint_incremental()?;
    assert_eq!((base.written, base.reused), (8, 0));
    let old = store.snapshot()?.1;
    store.insert(1, "updated".into())?;
    let delta = store.checkpoint_incremental()?;
    assert_eq!((delta.written, delta.reused), (1, 7));
    assert_eq!(old.get(&1).unwrap(), "1");
    store.remove(&15)?;
    drop(store);
    let mut store = Store::open_at_least(&dir.0, 258)?;
    assert_eq!(store.get(&1)?.as_deref(), Some("updated"));
    assert!(store.get(&15)?.is_none());
    let delta = store.checkpoint_incremental()?;
    assert_eq!((delta.written, delta.reused), (1, 7));
    store.checkpoint()?;
    assert!(fs::read_to_string(dir.log())?.starts_with("{\"format\":1,"));
    drop(store);
    let mut restored = Store::open(&dir.0)?;
    restored.clear()?;
    assert_eq!(restored.checkpoint_incremental()?.written, 0);
    drop(restored);
    assert_eq!(Store::open_at_least(&dir.0, 259)?.snapshot()?.1.len(), 0);
    Ok(())
}

#[test]
fn failed_incremental_publication_leaves_readable_history_and_corruption_fails_closed()
-> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 4)?;
    store.insert(1, "base".into())?;
    store.checkpoint_incremental()?;
    store.insert(1, "wal".into())?;
    let before = fs::read(dir.log())?;
    fs::create_dir(dir.0.join("starshard.new"))?;
    assert!(store.checkpoint_incremental().is_err());
    assert_eq!(fs::read(dir.log())?, before);
    drop(store);
    let reopened = Store::open(&dir.0)?;
    assert_eq!(reopened.get(&1)?.as_deref(), Some("wal"));
    drop(reopened);
    let path = fs::read_dir(&dir.0)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|s| s == "part"))
        .unwrap();
    fs::write(&path, b"truncated")?;
    assert!(Store::open(&dir.0).is_err());
    assert!(Store::repair_incomplete_tail(&dir.0).is_err());
    assert_eq!(fs::read(dir.log())?, before);
    Ok(())
}

#[test]
fn automatic_group_commit_acknowledges_exact_sequences_and_drains_on_finish() -> io::Result<()> {
    use starshard::persistence::Change;
    let dir = Directory::new();
    let store = Store::create(&dir.0, 8)?;
    let writer = store.into_group_commit(8, std::time::Duration::from_millis(40))?;
    let tickets = (0..8)
        .map(|i| writer.submit(Change::Insert(i, i.to_string())))
        .collect::<io::Result<Vec<_>>>()?;
    for (i, ticket) in tickets.into_iter().enumerate() {
        let ack = ticket.wait()?;
        assert_eq!(ack.sequence, i as u64 + 1);
        assert_eq!(ack.group_end, 8);
    }
    let last = writer.submit(Change::Remove(2))?;
    let store = writer.finish()?;
    assert_eq!(last.wait()?.sequence, 9);
    assert_eq!(store.sequence()?, 9);
    drop(store);
    let reopened = Store::open_at_least(&dir.0, 9)?;
    assert!(reopened.get(&2)?.is_none());
    assert_eq!(reopened.get(&1)?.as_deref(), Some("1"));
    Ok(())
}

#[test]
fn automatic_compaction_preserves_incremental_mode_across_reopen() -> io::Result<()> {
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 8)?;
    store.insert(1, "a".into())?;
    let limit = store.log_bytes()?;
    store.checkpoint_incremental()?;
    store.insert(2, "b".into())?;
    drop(store);
    let mut store = Store::open(&dir.0)?;
    store.set_log_limit(Some(limit))?;
    store.insert(3, "c".into())?;
    drop(store);
    assert!(fs::read_to_string(dir.log())?.starts_with("{\"format\":2,"));
    let store = Store::open_at_least(&dir.0, 3)?;
    assert_eq!(store.snapshot()?.1.len(), 3);
    Ok(())
}

#[test]
fn group_rejection_retains_sequence_and_allows_a_later_batch() -> io::Result<()> {
    use starshard::persistence::Change;
    let dir = Directory::new();
    let mut store = Store::create(&dir.0, 2)?;
    store.insert(1, "one".into())?;
    store.set_log_limit(Some(store.log_bytes()?))?;
    let writer = store.into_group_commit(2, std::time::Duration::from_millis(50))?;
    let first = writer.submit(Change::Insert(2, "two".into()))?;
    let second = writer.submit(Change::Insert(3, "three".repeat(100)))?;
    assert_eq!(first.wait().unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(second.wait().unwrap_err().kind(), ErrorKind::InvalidInput);
    let ticket = writer.submit(Change::Remove(1))?;
    let store = writer.finish()?;
    assert_eq!(ticket.wait()?.sequence, 2);
    assert!(store.snapshot()?.1.is_empty());
    Ok(())
}

#[cfg(feature = "async")]
#[tokio::test]
async fn concurrent_submitters_receive_distinct_recoverable_sequences() -> io::Result<()> {
    use starshard::persistence::Change;
    use std::sync::Arc;
    let dir = Directory::new();
    let writer = Arc::new(
        Store::create(&dir.0, 8)?.into_group_commit(16, std::time::Duration::from_millis(2))?,
    );
    let mut workers = Vec::new();
    for key in 0..64 {
        let writer = writer.clone();
        workers.push(tokio::spawn(async move {
            writer
                .commit_async(Change::Insert(key, key.to_string()))
                .await
        }));
    }
    let mut seq = Vec::new();
    for worker in workers {
        let ack = worker.await.unwrap()?;
        assert!(ack.sequence <= ack.group_end);
        seq.push(ack.sequence);
    }
    seq.sort_unstable();
    assert!(seq.into_iter().eq(1..=64));
    let last = writer.submit(Change::Remove(0))?;
    let store = Arc::into_inner(writer).unwrap().finish()?;
    assert_eq!(last.wait_async().await?.sequence, 65);
    drop(store);
    assert_eq!(Store::open_at_least(&dir.0, 65)?.snapshot()?.1.len(), 63);
    Ok(())
}
