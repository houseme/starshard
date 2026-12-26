//! Single-writer, blocking persistence for JSON-round-trippable keys and values.
//!
//! Use a dedicated existing directory on a local filesystem with file locks,
//! atomic same-directory rename and durable file synchronization. Keep the
//! directory and all its files private to this adapter. The advisory lock
//! remains held across checkpoints. Use a blocking worker in an async service.
//!
//! Format 1 has a snapshot followed by ordered mutations in the same file.
//! Each compact JSON frame ends with a tab, 16 hex digits of FNV-1a and LF.
//! The checksum detects accidental damage. Use trusted files and stable Serde
//! schemas, including key equality, across application upgrades. Treat stored
//! values as immutable. Interior mutations via shared handles bypass the log.
//!
//! The write order is log append, `sync_all`, in-memory publication, then
//! acknowledgment. A failed or interrupted write may replay on reopen. Reads
//! and writes fail closed after ambiguous I/O or a panic during publication.
//! A checkpoint synchronizes a replacement file before atomic rename, then
//! synchronizes the directory on Unix. On other platforms there is no portable
//! directory sync, so creation and checkpointing require a filesystem providing
//! durable rename for power-loss recovery. Use [`DurableMap::open_at_least`]
//! with an independently stored sequence to reject intact but stale logs.
//!
//! Replica sequence numbers belong to the application. Start a new replica at
//! zero or transfer a checkpoint at a known sequence. Resume with the next
//! sequence, and reconcile ambiguous acknowledgments before sending more.
//! This local log does not coordinate primary writes or provide consensus.

use crate::{MAX_SHARDS, ShardedHashMap, SnapshotMode, SnapshotView};
use ::serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::{self, File};
use std::hash::Hash;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const FORMAT: u32 = 1;
const DATA: &str = "starshard.log";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint<E> {
    format: u32,
    sequence: u64,
    shard_count: usize,
    entries: E,
}

#[derive(Serialize, Deserialize)]
enum Change<K, V> {
    Insert(K, V),
    Remove(K),
    Clear,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<K, V> {
    sequence: u64,
    change: Change<K, V>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.contains(&b'\n') {
        return Err(invalid("embedded line break in a JSON frame"));
    }
    let hash = checksum(&bytes);
    writeln!(bytes, "\t{hash:016x}")?;
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    let Some((json, suffix)) = frame.split_last_chunk::<18>() else {
        return Err(invalid("invalid frame length"));
    };
    if suffix[0] != b'\t' || suffix[17] != b'\n' {
        return Err(invalid("incomplete frame"));
    }
    let hash = std::str::from_utf8(&suffix[1..17])
        .ok()
        .and_then(|s| u64::from_str_radix(s, 16).ok());
    if hash != Some(checksum(json)) {
        return Err(invalid("frame checksum mismatch"));
    }
    serde_json::from_slice(json).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

struct DirectoryLock(File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // A concurrent process spawn can temporarily inherit the open file
        // description. Release our lease explicitly before closing our handle.
        let _ = self.0.unlock();
    }
}

fn lock_directory(directory: &Path) -> io::Result<(PathBuf, DirectoryLock)> {
    let directory = directory.canonicalize()?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("starshard.lock"))?;
    lock.try_lock()?;
    Ok((directory, DirectoryLock(lock)))
}

/// A map whose mutations are serialized through an exclusive durable writer.
///
/// All writes require `&mut self`. Snapshots share immutable Cow storage. The
/// sequence counts logged operations, including a remove of an absent key.
/// It is independent of the map's in-memory snapshot version.
///
/// ```no_run
/// use starshard::persistence::DurableMap;
/// # fn main() -> std::io::Result<()> {
/// let mut store = DurableMap::<String, u64>::create("existing-directory", 16)?;
/// store.insert("jobs".into(), 42)?;
/// store.checkpoint()?;
/// drop(store);
/// let reopened = DurableMap::<String, u64>::open_at_least("existing-directory", 1)?;
/// assert_eq!(reopened.sequence()?, 1);
/// # Ok(()) }
/// ```
pub struct DurableMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    map: ShardedHashMap<K, V>,
    sequence: u64,
    directory: PathBuf,
    file: Option<File>,
    _lock: DirectoryLock,
}

impl<K, V> DurableMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned,
    V: Clone + Send + Sync + Serialize + DeserializeOwned,
{
    /// Create a new store in an existing directory. Never overwrite an existing log.
    pub fn create(directory: impl AsRef<Path>, shards: usize) -> io::Result<Self> {
        Self::create_from(directory.as_ref(), shards, Vec::new())
    }

    /// Import Starshard 2.5's synchronous Serde JSON snapshot into a new
    /// directory at sequence zero. The caller must separately retain any
    /// external replication watermark. Duplicate keys are rejected.
    pub fn import_json(directory: impl AsRef<Path>, reader: impl Read) -> io::Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Legacy<K, V> {
            shard_count: usize,
            entries: Vec<(K, V)>,
        }
        let legacy: Legacy<K, V> = serde_json::from_reader(reader)?;
        Self::create_from(directory.as_ref(), legacy.shard_count, legacy.entries)
    }

    fn restore(shards: usize, entries: Vec<(K, V)>) -> io::Result<ShardedHashMap<K, V>> {
        if shards > MAX_SHARDS {
            return Err(invalid("shard count exceeds the supported limit"));
        }
        let map = ShardedHashMap::with_snapshot_mode(shards, SnapshotMode::Cow);
        for (key, value) in entries {
            if map.insert(key, value).is_some() {
                return Err(invalid("duplicate checkpoint key"));
            }
        }
        Ok(map)
    }

    fn create_from(directory: &Path, shards: usize, entries: Vec<(K, V)>) -> io::Result<Self> {
        let (directory, lock) = lock_directory(directory)?;
        let map = Self::restore(shards, entries)?;
        let file = Self::write_snapshot(&directory.join(DATA), 0, &map)?;
        sync_directory(&directory)?;
        Ok(Self {
            map,
            sequence: 0,
            directory,
            file: Some(file),
            _lock: lock,
        })
    }

    /// Open and validate the full file before returning the recovered map.
    /// Unknown formats, partial tails, corrupt frames and sequence gaps fail closed.
    /// For detection of missing complete frames, see [`Self::open_at_least`].
    pub fn open(directory: impl AsRef<Path>) -> io::Result<Self> {
        Self::recover(directory.as_ref(), false, 0)
    }

    /// Open only if the recovered sequence reaches the given watermark.
    ///
    /// Keep the last acknowledged [`Self::sequence`] independently for this
    /// stream. A shorter valid log returns [`ErrorKind::InvalidData`]. A newer
    /// log is accepted because an interrupted write may already be durable.
    /// Sequence alone cannot detect divergent histories at the same position.
    pub fn open_at_least(directory: impl AsRef<Path>, minimum_sequence: u64) -> io::Result<Self> {
        Self::recover(directory.as_ref(), false, minimum_sequence)
    }

    /// Explicitly discard an unterminated final mutation after validating the
    /// snapshot and all preceding records. Back up the file first. A damaged
    /// acknowledged tail is indistinguishable from an interrupted append.
    /// Complete frames with invalid checksums are never silently discarded.
    pub fn repair_incomplete_tail(directory: impl AsRef<Path>) -> io::Result<Self> {
        Self::recover(directory.as_ref(), true, 0)
    }

    /// Like [`Self::repair_incomplete_tail`], but refuse to truncate if the
    /// complete prefix falls below the [`Self::open_at_least`] watermark.
    pub fn repair_incomplete_tail_at_least(
        directory: impl AsRef<Path>,
        minimum_sequence: u64,
    ) -> io::Result<Self> {
        Self::recover(directory.as_ref(), true, minimum_sequence)
    }

    fn recover(directory: &Path, repair: bool, minimum_sequence: u64) -> io::Result<Self> {
        let (directory, lock) = lock_directory(directory)?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .open(directory.join(DATA))?;
        let mut reader = BufReader::new(&file);
        let mut frame = Vec::new();
        let mut valid_len = reader.read_until(b'\n', &mut frame)? as u64;
        let snapshot: Checkpoint<Vec<(K, V)>> = decode(&frame)?;
        // Release the serialized checkpoint before allocating the live table.
        drop(frame);
        if snapshot.format != FORMAT || snapshot.shard_count == 0 {
            return Err(invalid("unsupported or invalid checkpoint"));
        }
        let map = Self::restore(snapshot.shard_count, snapshot.entries)?;
        let mut sequence = snapshot.sequence;
        let mut frame = Vec::new();
        let truncate = loop {
            frame.clear();
            let read = reader.read_until(b'\n', &mut frame)?;
            if read == 0 {
                break false;
            }
            if repair && !frame.ends_with(b"\n") {
                break true;
            }
            let record: Record<K, V> = decode(&frame)?;
            if sequence.checked_add(1) != Some(record.sequence) {
                return Err(invalid("log sequence discontinuity"));
            }
            Self::apply(&map, record.change);
            sequence = record.sequence;
            valid_len += read as u64;
        };
        if sequence < minimum_sequence {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "recovered sequence {sequence} is below required watermark {minimum_sequence}"
                ),
            ));
        }
        if truncate {
            file.set_len(valid_len)?;
        }
        // An unacknowledged but complete append can still be in the page cache.
        file.sync_all()?;
        // Also resolve a checkpoint that renamed but failed directory sync.
        sync_directory(&directory)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            map,
            sequence,
            directory,
            file: Some(file),
            _lock: lock,
        })
    }

    fn check_open(&self) -> io::Result<()> {
        if self.file.is_none() {
            return Err(io::Error::other(
                "ambiguous write, drop and reopen the store",
            ));
        }
        Ok(())
    }

    /// Return the last committed local sequence, starting at zero.
    pub fn sequence(&self) -> io::Result<u64> {
        self.check_open()?;
        Ok(self.sequence)
    }

    /// Read a cloned value from the recovered state.
    pub fn get(&self, key: &K) -> io::Result<Option<V>> {
        self.check_open()?;
        Ok(self.map.get(key))
    }

    /// Obtain a consistent log watermark and immutable view together.
    pub fn snapshot(&self) -> io::Result<(u64, SnapshotView<K, V>)> {
        Ok((self.sequence()?, self.map.snapshot_view()))
    }

    /// Durably insert or replace a value and return the previous value.
    pub fn insert(&mut self, key: K, value: V) -> io::Result<Option<V>> {
        self.commit(Change::Insert(key, value))
    }

    /// Durably remove a key, returning the previous value.
    pub fn remove(&mut self, key: &K) -> io::Result<Option<V>> {
        self.commit(Change::Remove(key.clone()))
    }

    /// Durably clear the map in a single log record.
    pub fn clear(&mut self) -> io::Result<()> {
        self.commit(Change::Clear).map(|_| ())
    }

    /// Apply exactly the next externally numbered mutation. Reject stale or
    /// skipped sequence numbers before writing. Do not interleave other local
    /// writes when consuming a replica stream.
    #[cfg(feature = "advanced")]
    pub fn apply_replica(
        &mut self,
        sequence: u64,
        operation: crate::ReplicationOp<K, V>,
    ) -> io::Result<()> {
        if self.sequence()?.checked_add(1) != Some(sequence) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected the next replica sequence",
            ));
        }
        let change = match operation {
            crate::ReplicationOp::Insert { key, value } => Change::Insert(key, value),
            crate::ReplicationOp::Remove { key } => Change::Remove(key),
            crate::ReplicationOp::Clear => Change::Clear,
        };
        self.commit(change).map(|_| ())
    }

    fn apply(map: &ShardedHashMap<K, V>, change: Change<K, V>) -> Option<V> {
        match change {
            Change::Insert(key, value) => map.insert(key, value),
            Change::Remove(key) => map.remove(&key),
            Change::Clear => {
                map.clear();
                None
            }
        }
    }

    fn commit(&mut self, change: Change<K, V>) -> io::Result<Option<V>> {
        let sequence = self
            .sequence()?
            .checked_add(1)
            .ok_or_else(|| io::Error::other("log sequence exhausted"))?;
        let record = Record { sequence, change };
        let bytes = encode(&record)?;
        // Reject payloads such as non-finite floats encoded by JSON as null.
        let _: Record<K, V> = decode(&bytes)?;
        // Only reinstall the file after publication. On I/O failure or unwind,
        // no further operation can use an ambiguous offset or stale map.
        let mut file = self.file.take().expect("store checked above");
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("ambiguous append, reopen the store: {error}"),
                )
            })?;
        let result = Self::apply(&self.map, record.change);
        self.sequence = sequence;
        self.file = Some(file);
        Ok(result)
    }

    fn write_snapshot(path: &Path, sequence: u64, map: &ShardedHashMap<K, V>) -> io::Result<File> {
        let bytes = encode(&Checkpoint {
            format: FORMAT,
            sequence,
            shard_count: map.shard_count(),
            entries: map.snapshot_view(),
        })?;
        // Never replace a recoverable log with an unreadable checkpoint.
        let _: Checkpoint<Vec<(K, V)>> = decode(&bytes)?;
        let mut file = File::create_new(path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(file)
    }

    /// Compact the log into a synchronized checkpoint in the same directory.
    /// Before rename the old log is authoritative. After rename the complete
    /// replacement is authoritative. An interrupted staging file is ignored.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.check_open()?;
        let staging = self.directory.join("starshard.new");
        // Staging belongs exclusively to this store. Unlink any abandoned
        // staging name before creating the next replacement.
        match fs::remove_file(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let file = Self::write_snapshot(&staging, self.sequence, &self.map)?;
        fs::rename(staging, self.directory.join(DATA))?;
        self.file = None;
        sync_directory(&self.directory).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("checkpoint renamed, reopen the store: {error}"),
            )
        })?;
        self.file = Some(file);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_lease_unlocks_even_if_a_descriptor_was_inherited() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("starshard-lease-{}", std::process::id()));
        fs::create_dir(&path)?;
        let (_, lease) = lock_directory(&path)?;
        let inherited = lease.0.try_clone()?;
        assert!(lock_directory(&path).is_err());
        drop(lease);
        let (_, next) = lock_directory(&path)?;
        drop(inherited);
        assert!(lock_directory(&path).is_err());
        drop(next);
        fs::remove_dir_all(&path)
    }
}
