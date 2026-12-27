//! Format 2 replaces only the first frame of the log. The remaining WAL
//! uses format 1 records. Each immutable part contains one checked JSON array.
use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

/// Work performed by one incremental checkpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CheckpointStats {
    /// Last sequence represented by this checkpoint.
    pub sequence: u64,
    /// Nonempty shards serialized to new files.
    pub written: usize,
    /// Nonempty shards referenced without reserialization.
    pub reused: usize,
    /// Bytes written to part files, excluding the manifest.
    pub part_bytes: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Part {
    slot: usize,
    id: u64,
    bytes: u64,
    checksum: u64,
}

impl Part {
    fn path(self, dir: &Path) -> PathBuf {
        dir.join(format!("starshard-{}-{}.part", self.slot, self.id))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    sequence: u64,
    shard_count: usize,
    parts: Vec<Part>,
}

// A weak pointer never forces a Cow value copy. Arc::make_mut dissociates it
// on the first edit, even if there are no externally retained snapshots.
type Table<K, V> = crate::core::types::ShardTable<K, V, rustc_hash::FxBuildHasher>;
pub(super) type Parts<K, V> = BTreeMap<usize, (Part, Weak<Table<K, V>>)>;

struct Staged(Vec<PathBuf>);
impl Drop for Staged {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

impl<K, V> DurableMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned,
    V: Clone + Send + Sync + Serialize + DeserializeOwned,
{
    /// Publish an incremental checkpoint. The first call writes each nonempty
    /// shard. Later calls reuse unchanged shard files, even after reopening.
    /// Back up the whole directory while quiescent. Older readers reject
    /// format 2. Call checkpoint() to return to the single-file format.
    pub fn checkpoint_incremental(&mut self) -> io::Result<CheckpointStats> {
        self.check_open()?;
        let mut file = self.staging_file()?;
        let mut created = Staged(Vec::new());
        let view = self.map.snapshot_view();
        let mut next = Parts::new();
        let mut stats = CheckpointStats {
            sequence: self.sequence,
            ..Default::default()
        };
        for (&slot, table) in view.tables() {
            let weak = Arc::downgrade(table);
            if let Some((part, prior)) = self.parts.get(&slot)
                && Weak::ptr_eq(&weak, prior)
            {
                if fs::metadata(part.path(&self.directory))?.len() != part.bytes {
                    return Err(invalid("stored part length mismatch"));
                }
                next.insert(slot, (*part, weak));
                stats.reused += 1;
                continue;
            }
            let mut part = Part {
                slot,
                id: self.sequence,
                bytes: 0,
                checksum: 0,
            };
            let segment = loop {
                let path = part.path(&self.directory);
                match File::create_new(&path) {
                    Ok(f) => {
                        created.0.push(path);
                        break f;
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        part.id = part
                            .id
                            .checked_add(1)
                            .ok_or_else(|| invalid("part ID exhausted"))?;
                    }
                    Err(e) => return Err(e),
                }
            };
            part.checksum = Self::write_rows(&segment, b"[", b"]", table.iter())?;
            part.bytes = segment.metadata()?.len();
            stats.part_bytes += part.bytes;
            stats.written += 1;
            next.insert(slot, (part, weak));
        }
        // Persist all new names before a manifest can reference them.
        if stats.written > 0 {
            sync_directory(&self.directory)?;
        }
        let manifest = Manifest {
            format: 2,
            sequence: self.sequence,
            shard_count: view.shard_count(),
            parts: next.values().map(|(part, _)| *part).collect(),
        };
        let bytes = serde_json::to_vec(&manifest)?;
        file.write_all(&bytes)?;
        writeln!(file, "\t{:016x}", checksum(FNV_OFFSET, &bytes))?;
        file.sync_all()?;
        let result = self.publish_checkpoint(file, next);
        // After rename an ambiguous directory sync must retain both sets.
        if result.is_ok() || self.file.is_none() {
            created.0.clear();
        }
        result?;
        self.incremental = true;
        Ok(stats)
    }

    pub(super) fn retire_parts(&mut self, next: Parts<K, V>) {
        let previous = std::mem::replace(&mut self.parts, next);
        for (slot, (part, _)) in previous {
            if !self.parts.get(&slot).is_some_and(|(p, _)| p.id == part.id) {
                // Unreferenced files after interruption are harmless.
                let _ = fs::remove_file(part.path(&self.directory));
            }
        }
    }

    pub(super) fn read_incremental(
        dir: &Path,
        reader: &mut BufReader<&File>,
        parts: &mut Parts<K, V>,
    ) -> io::Result<(ShardedHashMap<K, V>, u64, u64)> {
        let mut frame = Vec::new();
        let len = reader
            .by_ref()
            .take(64 * 1024 * 1024)
            .read_until(b'\n', &mut frame)? as u64;
        let manifest: Manifest =
            decode(&frame).map_err(|_| invalid("unsupported or invalid incremental manifest"))?;
        if manifest.format != 2
            || !(1..=MAX_SHARDS).contains(&manifest.shard_count)
            || manifest.parts.len() > manifest.shard_count
        {
            return Err(invalid("invalid incremental layout"));
        }
        let map = Self::restore(manifest.shard_count, Vec::new())?;
        let mut same_layout = true;
        for part in manifest.parts {
            if part.slot >= manifest.shard_count || parts.contains_key(&part.slot) {
                return Err(invalid("invalid or duplicate part slot"));
            }
            let file = File::open(part.path(dir))?;
            let mut input = BufReader::new(&file);
            let (size, hash) = Self::verify_frame(&mut input)?;
            if size != part.bytes || file.metadata()?.len() != size || hash != part.checksum {
                return Err(invalid("incremental part does not match manifest"));
            }
            let mut decoder = serde_json::Deserializer::from_reader(input.take(size - 18));
            let before = map.len();
            Rows(&map, Some((part.slot, &mut same_layout)))
                .deserialize(&mut decoder)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
            decoder
                .end()
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
            if map.len() == before {
                return Err(invalid("empty incremental part"));
            }
            parts.insert(part.slot, (part, Weak::new()));
        }
        if same_layout {
            for (&slot, table) in map.snapshot_view().tables() {
                parts.get_mut(&slot).expect("validated part slot").1 = Arc::downgrade(table);
            }
        }
        Ok((map, manifest.sequence, len))
    }
}
