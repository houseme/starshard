//! An ordered disk follower. Acknowledgement follows the log sync.

use crate::{
    AsyncShardedHashMap, QuorumConfig, Replica, ReplicaError, ReplicationOp, SnapshotView,
    persistence::DurableMap,
};
use ::serde::{Serialize, de::DeserializeOwned};
use std::{hash::Hash, io, sync::Arc};
use tokio::sync::Mutex;

/// A local disk-backed follower for one replication stream.
///
/// Use [`Self::recover`] to create a primary with this follower and a strict
/// two-member quorum. Only `insert_replicated` and `remove_replicated` enter
/// this log. Direct edits of the primary remain local and are lost on recovery.
/// A timeout may leave a write on disk. An already submitted blocking I/O
/// operation keeps the follower lock until completion, so subsequent writes
/// cannot overtake it. A missing sequence stops replication to this follower.
/// After an ambiguous result, quiesce writers and reconcile against the disk
/// watermark before resuming. There is no failover or leader election.
pub struct DurableReplica<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    store: Arc<Mutex<DurableMap<K, V>>>,
}

impl<K, V> DurableReplica<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
    V: Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
{
    /// Start a fresh in-memory primary at the store's last durable sequence.
    /// The returned handle can checkpoint the follower without stopping reads.
    /// If the stream has an independent watermark, open the store with
    /// [`DurableMap::open_at_least`] before passing it here.
    pub async fn recover(
        store: DurableMap<K, V>,
    ) -> Result<(AsyncShardedHashMap<K, V>, Arc<Self>), ReplicaError> {
        let follower = Arc::new(Self {
            store: Arc::new(Mutex::new(store)),
        });
        let (sequence, view) = follower.snapshot().await?;
        let primary = AsyncShardedHashMap::try_with_replication(
            view.shard_count(),
            vec![follower.clone()],
            QuorumConfig::strict(2),
        )?;
        // batch_insert materializes its input. Limit temporary clones during
        // recovery, before the primary is visible to other tasks.
        const BATCH: usize = 256;
        let mut entries = view.iter().map(|(k, v)| (k.clone(), v.clone()));
        for _ in (0..view.len()).step_by(BATCH) {
            primary.batch_insert(entries.by_ref().take(BATCH)).await;
        }
        *primary.replication_state.order.lock().await = sequence;
        Ok((primary, follower))
    }

    async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut DurableMap<K, V>) -> io::Result<R> + Send + 'static,
    ) -> Result<R, ReplicaError> {
        // Acquire before enqueueing. A cancelled waiter cannot leave a queued
        // operation holding a place behind a newer sequence.
        let mut store = self.store.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || f(&mut store))
            .await
            .map_err(|_| ReplicaError::ConnectionFailed)?
            .map_err(|e| ReplicaError::Rejected(e.to_string()))
    }

    /// Read the durable watermark and immutable state from the same cut.
    pub async fn snapshot(&self) -> Result<(u64, SnapshotView<K, V>), ReplicaError> {
        self.blocking(|store| store.snapshot()).await
    }

    /// Synchronize and compact the log behind all previously submitted writes.
    pub async fn checkpoint(&self) -> Result<(), ReplicaError> {
        self.blocking(DurableMap::checkpoint).await
    }
}

#[async_trait::async_trait]
impl<K, V> Replica<K, V> for DurableReplica<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
    V: Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
{
    async fn replicate(&self, _: ReplicationOp<K, V>) -> Result<(), ReplicaError> {
        Err(ReplicaError::Rejected(
            "durable replication requires a sequence".into(),
        ))
    }

    async fn replicate_ordered(
        &self,
        sequence: u64,
        op: ReplicationOp<K, V>,
    ) -> Result<(), ReplicaError> {
        self.blocking(move |store| store.apply_replica(sequence, op))
            .await
    }

    async fn fetch_state(&self) -> Result<Vec<(K, V)>, ReplicaError> {
        let (_, view) = self.snapshot().await?;
        Ok(view.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
}
