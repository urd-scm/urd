//! Where a node reads the registry and writes it: its own replica of the directory, on a
//! meta node and on a server alone; or the meta nodes', through `urd.meta.v1.Meta`, on
//! every other node.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use urd_env::Env;
use urd_meta::{Entry, Key, KeyRange, MetaBackend as _, MetaError, Outcome, Read, Txn};
use urd_raft::directory::{ClusterMap, REGISTRY, map_range};
use urd_raft::{MetaNode, WriteError};

use crate::meta::RemoteMeta;

/// A future of a source, boxed: a source is held as a trait object.
pub(crate) type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The entries of the registry, as a read gives them.
pub(crate) type Entries = Read<Vec<(Key, Entry)>>;

/// Where a node reads the registry and writes it.
pub(crate) trait Source: Send + Sync + 'static {
    /// The registry as this node can read it at once: it may miss changes answered
    /// elsewhere, but never goes back.
    fn stale(&self) -> Boxed<'_, Result<Entries, MetaError>>;

    /// The revision of the directory, read linearizably: every change answered before
    /// this was called is in it, and a read of [`Source::stale`] after sees it.
    fn revision(&self) -> Boxed<'_, Result<u64, MetaError>>;

    /// Waits until the node applied something of the directory it had not when last
    /// asked, or `wait` passed.
    fn next(&self, wait: Duration) -> Boxed<'_, ()>;

    /// Writes `txn` in the directory.
    fn write(&self, txn: Txn) -> Boxed<'_, Result<Outcome, WriteError>>;

    /// The members of the cluster but this node, each with its cluster address, as this
    /// node knows them.
    fn members(&self) -> Boxed<'_, Result<Vec<(u64, String)>, MetaError>>;

    /// Whether this node leads the directory now, as far as it knows.
    fn leads(&self) -> bool;
}

/// The keys of the registry.
pub(crate) fn registry_range() -> KeyRange {
    KeyRange::prefix(REGISTRY)
}

/// The registry, as this node's own replica of the directory holds it.
pub(crate) struct Local<E: Env> {
    meta: MetaNode<E>,
    /// The index of the last entry of the directory the node had applied when last
    /// asked.
    seen: AtomicU64,
}

impl<E: Env> Local<E> {
    /// The registry of the directory `meta`.
    pub(crate) fn new(meta: MetaNode<E>) -> Arc<Self> {
        Arc::new(Self {
            meta,
            seen: AtomicU64::new(0),
        })
    }
}

impl<E: Env> Source for Local<E> {
    fn stale(&self) -> Boxed<'_, Result<Entries, MetaError>> {
        Box::pin(async move {
            let stale = self
                .meta
                .directory()
                .scan_stale(registry_range(), usize::MAX)
                .await?;
            Ok(stale.read)
        })
    }

    fn revision(&self) -> Boxed<'_, Result<u64, MetaError>> {
        Box::pin(async move {
            let read = self
                .meta
                .directory()
                .scan_linearizable(KeyRange::prefix(super::stored::IMPORTED), 1)
                .await?;
            Ok(read.revision)
        })
    }

    fn next(&self, wait: Duration) -> Boxed<'_, ()> {
        Box::pin(async move {
            let seen = match self.seen.load(Ordering::Acquire) {
                0 => None,
                index => Some(index),
            };
            match self.meta.directory().applied_after(seen, wait).await {
                Ok(Some(index)) => {
                    self.seen.fetch_max(index, Ordering::AcqRel);
                }
                Ok(None) => {}
                // Closed: the server stops; the caller's next read says so.
                Err(_) => tokio::time::sleep(wait).await,
            }
        })
    }

    fn write(&self, txn: Txn) -> Boxed<'_, Result<Outcome, WriteError>> {
        Box::pin(self.meta.directory().write(txn))
    }

    fn members(&self) -> Boxed<'_, Result<Vec<(u64, String)>, MetaError>> {
        Box::pin(async move {
            let map = self.meta.map().await?;
            Ok(others(&map, self.meta.node()))
        })
    }

    fn leads(&self) -> bool {
        self.meta
            .directory()
            .leader()
            .is_some_and(|(leader, _)| leader == self.meta.node())
    }
}

/// The members of `map` but `me`, each with its cluster address.
fn others(map: &ClusterMap, me: u64) -> Vec<(u64, String)> {
    map.members
        .iter()
        .filter(|(node, _)| **node != me)
        .map(|(node, member)| (*node, member.info.addr.clone()))
        .collect()
}

/// The registry, as the meta nodes hold it, through `urd.meta.v1.Meta`: for a node that
/// runs no replica of the directory.
pub(crate) struct Remote<E: Env> {
    meta: RemoteMeta<E>,
    node: u64,
}

/// How often a node without a replica looks whether the directory moved.
const REMOTE_LOOK: Duration = Duration::from_millis(100);

impl<E: Env> Remote<E> {
    /// The registry of the directory `meta` reaches, for the node `node`.
    pub(crate) fn new(meta: RemoteMeta<E>, node: u64) -> Arc<Self> {
        Arc::new(Self { meta, node })
    }
}

impl<E: Env> Source for Remote<E> {
    fn stale(&self) -> Boxed<'_, Result<Entries, MetaError>> {
        Box::pin(self.meta.scan(registry_range(), usize::MAX))
    }

    fn revision(&self) -> Boxed<'_, Result<u64, MetaError>> {
        Box::pin(async move {
            let read = self.meta.get(super::stored::IMPORTED).await?;
            Ok(read.revision)
        })
    }

    fn next(&self, wait: Duration) -> Boxed<'_, ()> {
        Box::pin(tokio::time::sleep(wait.min(REMOTE_LOOK)))
    }

    fn write(&self, txn: Txn) -> Boxed<'_, Result<Outcome, WriteError>> {
        Box::pin(async move {
            self.meta.txn(txn).await.map_err(|error| {
                if error.not_applied() {
                    WriteError::NotApplied(error)
                } else {
                    WriteError::Unknown(error)
                }
            })
        })
    }

    fn members(&self) -> Boxed<'_, Result<Vec<(u64, String)>, MetaError>> {
        Box::pin(async move {
            let read = self.meta.scan(map_range(), usize::MAX).await?;
            let map = ClusterMap::decode(read.revision, &read.value)
                .map_err(|error| MetaError::Corrupt(error.to_string()))?;
            Ok(others(&map, self.node))
        })
    }

    fn leads(&self) -> bool {
        false
    }
}
