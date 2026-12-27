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
//!
//! [`DurableMap::commit_batch`] groups ordered writes behind one log sync.
//! It preserves the format-1 record boundaries. A crash can leave a replayable
//! prefix of an unacknowledged group. It does not provide atomic transactions.

use crate::{MAX_SHARDS, ShardedHashMap, SnapshotMode, SnapshotView};
use ::serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor},
};
use std::fs::{self, File};
use std::hash::Hash;
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod group;
mod incremental;
pub use group::{CommitAck, CommitReceipt, GroupCommitter};
pub use incremental::CheckpointStats;

const FORMAT: u32 = 1;
const DATA: &str = "starshard.log";

/// One ordered operation in a [`DurableMap::commit_batch`] group.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Change<K, V> {
    /// Insert or replace a value.
    Insert(K, V),
    /// Remove a key, consuming a sequence even on a miss.
    Remove(K),
    /// Remove every entry.
    Clear,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<C> {
    sequence: u64,
    change: C,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;

fn checksum(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

fn validate_json<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<()> {
    if bytes.contains(&b'\n') {
        return Err(invalid("embedded line break in a JSON frame"));
    }
    serde_json::from_slice::<T>(bytes)
        .map(drop)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

fn decode<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    let Some((json, suffix)) = frame.split_last_chunk::<18>() else {
        return Err(invalid("invalid frame length"));
    };
    verify_suffix(suffix, checksum(FNV_OFFSET, json))?;
    serde_json::from_slice(json).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

fn verify_suffix(suffix: &[u8; 18], expected: u64) -> io::Result<()> {
    if suffix[0] != b'\t' || suffix[17] != b'\n' {
        return Err(invalid("incomplete frame"));
    }
    let hash = std::str::from_utf8(&suffix[1..17])
        .ok()
        .and_then(|s| u64::from_str_radix(s, 16).ok());
    if hash != Some(expected) {
        return Err(invalid("frame checksum mismatch"));
    }
    Ok(())
}

// Serde seeds let us insert each decoded pair directly into the destination.
// An old JSON producer may emit entries before shard_count. Only that case
// needs to stage the decoded pairs until the layout becomes known.
struct Rows<'a, K, V>(&'a ShardedHashMap<K, V>, Option<(usize, &'a mut bool)>)
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync;

impl<'de, K, V> DeserializeSeed<'de> for Rows<'_, K, V>
where
    K: Eq + Hash + Clone + Send + Sync + DeserializeOwned,
    V: Clone + Send + Sync + DeserializeOwned,
{
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de, K, V> Visitor<'de> for Rows<'_, K, V>
where
    K: Eq + Hash + Clone + Send + Sync + DeserializeOwned,
    V: Clone + Send + Sync + DeserializeOwned,
{
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("checkpoint entries")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut rows: A) -> Result<(), A::Error> {
        while let Some((key, value)) = rows.next_element()? {
            if let Some((slot, matches)) = self.1.as_mut() {
                // Restoring with a different hash layout is safe, but the old
                // physical files can no longer be reused as shard snapshots.
                use std::hash::BuildHasher;
                **matches &= (rustc_hash::FxBuildHasher.hash_one(&key)
                    % self.0.shard_count() as u64) as usize
                    == *slot;
            }
            if self.0.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate checkpoint key"));
            }
        }
        Ok(())
    }
}

struct Checkpoint<K, V>(std::marker::PhantomData<(K, V)>);

impl<'de, K, V> Visitor<'de> for Checkpoint<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned,
    V: Clone + Send + Sync + Serialize + DeserializeOwned,
{
    type Value = (ShardedHashMap<K, V>, u64);
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("format-1 checkpoint")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
        let mut format = None;
        let mut sequence = None;
        let mut shards = None;
        let mut map = None;
        let mut pending = None;
        while let Some(field) = fields.next_key::<String>()? {
            match field.as_str() {
                "format" if format.is_none() => format = Some(fields.next_value::<u32>()?),
                "sequence" if sequence.is_none() => sequence = Some(fields.next_value()?),
                "shard_count" if shards.is_none() => shards = Some(fields.next_value::<usize>()?),
                "entries" if map.is_none() && pending.is_none() => {
                    if let Some(count) = shards {
                        let table =
                            DurableMap::restore(count, Vec::new()).map_err(A::Error::custom)?;
                        fields.next_value_seed(Rows(&table, None))?;
                        map = Some(table);
                    } else {
                        pending = Some(fields.next_value()?);
                    }
                }
                _ => return Err(A::Error::custom("unknown or repeated checkpoint field")),
            }
        }
        let (Some(FORMAT), Some(seq), Some(count @ 1..)) = (format, sequence, shards) else {
            return Err(A::Error::custom("unsupported or invalid checkpoint"));
        };
        let map = match (map, pending) {
            (Some(map), None) => map,
            (None, Some(entries)) => {
                DurableMap::restore(count, entries).map_err(A::Error::custom)?
            }
            _ => return Err(A::Error::missing_field("entries")),
        };
        Ok((map, seq))
    }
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
    log_bytes: u64,
    log_limit: Option<u64>,
    directory: PathBuf,
    file: Option<File>,
    parts: incremental::Parts<K, V>,
    incremental: bool,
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
        let path = directory.join(DATA);
        let file = File::create_new(&path)?;
        if let Err(error) = Self::write_snapshot(&file, 0, &map) {
            // Streaming serialization can fail after writing a partial frame.
            // Only remove a file this call created, never a pre-existing log.
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error);
        }
        sync_directory(&directory)?;
        Ok(Self {
            map,
            sequence: 0,
            parts: Default::default(),
            incremental: false,
            log_bytes: 0,
            log_limit: None,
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

    fn verify_frame(reader: &mut BufReader<&File>) -> io::Result<(u64, u64)> {
        // Verify before invoking user Deserialize or Hash. Bounded buffered
        // passes trade sequential reads for O(largest entry) decode scratch.
        let len = reader.skip_until(b'\n')? as u64;
        let json_len = len
            .checked_sub(18)
            .ok_or_else(|| invalid("invalid checkpoint length"))?;
        reader.rewind()?;
        let mut json = reader.by_ref().take(json_len);
        let mut hash = FNV_OFFSET;
        while json.limit() > 0 {
            let chunk = json.fill_buf()?;
            if chunk.is_empty() {
                return Err(invalid("short checkpoint"));
            }
            hash = checksum(hash, chunk);
            let consumed = chunk.len();
            json.consume(consumed);
        }
        let mut suffix = [0; 18];
        reader.read_exact(&mut suffix)?;
        verify_suffix(&suffix, hash)?;
        reader.rewind()?;
        Ok((len, hash))
    }

    fn read_snapshot(
        reader: &mut BufReader<&File>,
    ) -> io::Result<(ShardedHashMap<K, V>, u64, u64)> {
        let (len, _) = Self::verify_frame(reader)?;
        let json_len = len - 18;
        let mut decoder = serde_json::Deserializer::from_reader(reader.by_ref().take(json_len));
        let (map, sequence) = decoder
            .deserialize_map(Checkpoint(std::marker::PhantomData))
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        decoder
            .end()
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        reader.seek_relative(18)?;
        Ok((map, sequence, len))
    }

    fn recover(directory: &Path, repair: bool, minimum_sequence: u64) -> io::Result<Self> {
        let (directory, lock) = lock_directory(directory)?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .open(directory.join(DATA))?;
        let mut reader = BufReader::new(&file);
        let mut parts = incremental::Parts::default();
        let incremental = reader.fill_buf()?.starts_with(b"{\"format\":2,");
        let (map, mut sequence, checkpoint_len) = if incremental {
            Self::read_incremental(&directory, &mut reader, &mut parts)?
        } else {
            Self::read_snapshot(&mut reader)?
        };
        let mut valid_len = checkpoint_len;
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
            let record: Record<Change<K, V>> = decode(&frame)?;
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
            log_bytes: valid_len - checkpoint_len,
            parts,
            incremental,
            log_limit: None,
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

    /// Encoded mutation bytes since the last checkpoint, excluding the snapshot.
    pub fn log_bytes(&self) -> io::Result<u64> {
        self.check_open()?;
        Ok(self.log_bytes)
    }

    /// Bound the mutation log for this handle. Reopening starts without a limit.
    ///
    /// Compact immediately if needed and before appending a group that would
    /// exceed the limit. A group larger than the limit is rejected before
    /// touching disk. Checkpoint and staging space are additional. Automatic
    /// compaction preserves the last successfully published checkpoint format.
    pub fn set_log_limit(&mut self, bytes: Option<u64>) -> io::Result<()> {
        self.check_open()?;
        if bytes.is_some_and(|n| self.log_bytes > n) {
            self.compact()?;
        }
        self.log_limit = bytes;
        Ok(())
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
        self.commit([Change::Insert(key, value)])
    }

    /// Durably remove a key, returning the previous value.
    pub fn remove(&mut self, key: &K) -> io::Result<Option<V>> {
        self.commit([Change::Remove(key.clone())])
    }

    /// Durably clear the map in a single log record.
    pub fn clear(&mut self) -> io::Result<()> {
        self.commit([Change::Clear]).map(|_| ())
    }

    /// Commit an ordered group with one append and one log synchronization.
    ///
    /// Returns the final sequence. An empty group performs no I/O. Input and
    /// encoding must fit in memory. Validation failure commits nothing. After
    /// an ambiguous append or publication panic, reopen and inspect the
    /// sequence before retrying. A complete prefix can survive interruption.
    ///
    /// ```no_run
    /// use starshard::persistence::{Change, DurableMap};
    /// # fn main() -> std::io::Result<()> {
    /// let mut map = DurableMap::create("existing-directory", 8)?;
    /// let seq = map.commit_batch([Change::Insert(1, 10), Change::Remove(2)])?;
    /// assert_eq!(seq, 2);
    /// # Ok(()) }
    /// ```
    pub fn commit_batch(
        &mut self,
        changes: impl IntoIterator<Item = Change<K, V>>,
    ) -> io::Result<u64> {
        self.commit(changes.into_iter().collect::<Vec<_>>())?;
        Ok(self.sequence)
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
        self.commit([change]).map(|_| ())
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

    fn commit(
        &mut self,
        changes: impl AsRef<[Change<K, V>]> + IntoIterator<Item = Change<K, V>>,
    ) -> io::Result<Option<V>> {
        let mut sequence = self.sequence()?;
        let mut bytes = Vec::new();
        for change in changes.as_ref() {
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("log sequence exhausted"))?;
            let start = bytes.len();
            serde_json::to_writer(&mut bytes, &Record { sequence, change })?;
            let frame = &bytes[start..];
            validate_json::<Record<Change<K, V>>>(frame)?;
            let hash = checksum(FNV_OFFSET, frame);
            writeln!(bytes, "\t{hash:016x}")?;
            if self.log_limit.is_some_and(|n| bytes.len() as u64 > n) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "write group exceeds log limit",
                ));
            }
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        let added = bytes.len() as u64;
        if self
            .log_limit
            .is_some_and(|limit| self.log_bytes > limit - added)
        {
            self.compact()?;
        }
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
        let mut result = None;
        for change in changes {
            result = Self::apply(&self.map, change);
        }
        self.sequence = sequence;
        self.log_bytes += added;
        self.file = Some(file);
        Ok(result)
    }

    fn write_snapshot(file: &File, sequence: u64, map: &ShardedHashMap<K, V>) -> io::Result<()> {
        // Keep format 1 byte-compatible. Validate one pair at a time, without
        // retaining a second copy of the entire map or serialized checkpoint.
        let prefix = format!(
            "{{\"format\":{FORMAT},\"sequence\":{sequence},\"shard_count\":{},\"entries\":[",
            map.shard_count()
        );
        Self::write_rows(file, prefix.as_bytes(), b"]}", map.snapshot_view().iter()).map(drop)
    }

    fn write_rows<'a>(
        file: &File,
        prefix: &[u8],
        suffix: &[u8],
        rows: impl Iterator<Item = (&'a K, &'a V)>,
    ) -> io::Result<u64>
    where
        K: 'a,
        V: 'a,
    {
        let mut out = BufWriter::new(file);
        let mut hash = checksum(FNV_OFFSET, prefix);
        out.write_all(prefix)?;
        let mut buf = Vec::new();
        for (i, pair) in rows.enumerate() {
            buf.clear();
            if i != 0 {
                buf.push(b',');
            }
            let offset = buf.len();
            serde_json::to_writer(&mut buf, &pair)?;
            validate_json::<(K, V)>(&buf[offset..])?;
            hash = checksum(hash, &buf);
            out.write_all(&buf)?;
        }
        out.write_all(suffix)?;
        hash = checksum(hash, suffix);
        writeln!(out, "\t{hash:016x}")?;
        out.flush()?;
        file.sync_all()?;
        Ok(hash)
    }

    fn compact(&mut self) -> io::Result<()> {
        if self.incremental {
            self.checkpoint_incremental().map(drop)
        } else {
            self.checkpoint()
        }
    }

    /// Compact the log into a synchronized checkpoint in the same directory.
    /// Before rename the old log is authoritative. After rename the complete
    /// replacement is authoritative. An interrupted staging file is ignored.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.check_open()?;
        let file = self.staging_file()?;
        Self::write_snapshot(&file, self.sequence, &self.map)?;
        self.publish_checkpoint(file, Default::default())?;
        self.incremental = false;
        Ok(())
    }

    fn staging_file(&self) -> io::Result<File> {
        let staging = self.directory.join("starshard.new");
        // Staging belongs exclusively to this store. Unlink any abandoned
        // staging name before creating the next replacement.
        match fs::remove_file(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        File::create_new(staging)
    }

    fn publish_checkpoint(
        &mut self,
        file: File,
        parts: incremental::Parts<K, V>,
    ) -> io::Result<()> {
        fs::rename(
            self.directory.join("starshard.new"),
            self.directory.join(DATA),
        )?;
        self.file = None;
        sync_directory(&self.directory).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("checkpoint renamed, reopen the store: {error}"),
            )
        })?;
        self.file = Some(file);
        self.log_bytes = 0;
        self.retire_parts(parts);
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
