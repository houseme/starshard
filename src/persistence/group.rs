//! A bounded writer thread. Queue admission never means durable success.
use super::*;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Acknowledged only after the entire group has been synced and applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitAck {
    /// This request's unique position in the log.
    pub sequence: u64,
    /// Final sequence sharing its synchronization boundary.
    pub group_end: u64,
}

/// A pending durable acknowledgement. Dropping it never cancels the write.
pub struct CommitReceipt(Receiver<io::Result<CommitAck>>);

fn stopped() -> io::Error {
    io::Error::new(
        ErrorKind::BrokenPipe,
        "writer stopped, reopen and reconcile the durable sequence",
    )
}

impl CommitReceipt {
    /// Block for publication. On an ambiguous error, reconcile before retrying.
    pub fn wait(self) -> io::Result<CommitAck> {
        self.0.recv().map_err(|_| stopped())?
    }

    /// Wait off the Tokio executor. Cancelling only abandons the receipt.
    #[cfg(feature = "async")]
    pub async fn wait_async(self) -> io::Result<CommitAck> {
        tokio::task::spawn_blocking(move || self.wait())
            .await
            .map_err(|_| stopped())?
    }
}

struct Request<K, V> {
    change: Change<K, V>,
    reply: mpsc::Sender<io::Result<CommitAck>>,
}

/// A single durable owner shared by multiple producers. Share by reference
/// or Arc. Dropping drains admitted requests. Use finish to recover the map.
pub struct GroupCommitter<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    sender: Option<SyncSender<Request<K, V>>>,
    worker: Option<JoinHandle<DurableMap<K, V>>>,
}

impl<K, V> GroupCommitter<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    /// Submit one mutation. Blocks for queue space, never for its own sync.
    /// A validation or log-limit failure rejects the entire collected group.
    pub fn submit(&self, change: Change<K, V>) -> io::Result<CommitReceipt> {
        let (reply, rx) = mpsc::channel();
        self.sender
            .as_ref()
            .unwrap()
            .send(Request { change, reply })
            .map_err(|_| stopped())?;
        Ok(CommitReceipt(rx))
    }

    /// Submit and wait without blocking a Tokio executor thread. Dropping
    /// the future does not retract work already given to the blocking pool.
    #[cfg(feature = "async")]
    pub async fn commit_async(&self, change: Change<K, V>) -> io::Result<CommitAck>
    where
        K: 'static,
        V: 'static,
    {
        let sender = self.sender.as_ref().unwrap().clone();
        tokio::task::spawn_blocking(move || {
            let (reply, rx) = mpsc::channel();
            sender
                .send(Request { change, reply })
                .map_err(|_| stopped())?;
            drop(sender);
            CommitReceipt(rx).wait()
        })
        .await
        .map_err(|_| stopped())?
    }

    /// Close admission, flush the final partial group and join the writer.
    pub fn finish(mut self) -> io::Result<DurableMap<K, V>> {
        self.sender.take();
        let map = self.worker.take().unwrap().join().map_err(|_| stopped())?;
        if map.file.is_none() {
            return Err(stopped());
        }
        Ok(map)
    }
}

impl<K, V> Drop for GroupCommitter<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send + Sync,
{
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl<K, V> DurableMap<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
    V: Clone + Send + Sync + Serialize + DeserializeOwned + 'static,
{
    /// Start a bounded writer. Collect at most max_changes mutations per sync,
    /// waiting up to delay from the first dequeue. The queue holds another
    /// max_changes requests. Zero delay groups only already available requests.
    /// A crash may recover a prefix of an unacknowledged group.
    pub fn into_group_commit(
        mut self,
        max_changes: usize,
        delay: Duration,
    ) -> io::Result<GroupCommitter<K, V>> {
        self.check_open()?;
        if max_changes == 0
            || Instant::now().checked_add(delay).is_none()
            || std::alloc::Layout::array::<Request<K, V>>(max_changes).is_err()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid group commit bounds",
            ));
        }
        let (sender, rx) = mpsc::sync_channel::<Request<K, V>>(max_changes);
        let worker = std::thread::Builder::new()
            .name("starshard-group-commit".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let start = Instant::now();
                    let mut changes = vec![first.change];
                    let mut replies = vec![first.reply];
                    while changes.len() < max_changes {
                        let next = if delay.is_zero() {
                            rx.try_recv().ok()
                        } else {
                            let Some(remaining) = delay.checked_sub(start.elapsed()) else {
                                break;
                            };
                            rx.recv_timeout(remaining).ok()
                        };
                        let Some(next) = next else {
                            break;
                        };
                        changes.push(next.change);
                        replies.push(next.reply);
                    }
                    let base = self.sequence;
                    let outcome = self.commit(changes);
                    for (i, reply) in replies.into_iter().enumerate() {
                        let ack = match &outcome {
                            Ok(_) => Ok(CommitAck {
                                sequence: base + i as u64 + 1,
                                group_end: self.sequence,
                            }),
                            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
                        };
                        let _ = reply.send(ack);
                    }
                    if self.file.is_none() {
                        break;
                    }
                }
                self
            })?;
        Ok(GroupCommitter {
            sender: Some(sender),
            worker: Some(worker),
        })
    }
}
