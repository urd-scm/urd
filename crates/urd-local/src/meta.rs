//! The metadata store of a repository: a plain store, or the state of a group.

use urd_env::Env;
use urd_meta::{Entry, Key, KeyRange, LocalMeta, MetaBackend, MetaError, Outcome, Read, Txn};
use urd_raft::RaftMeta;

/// The metadata store of a repository: a [`LocalMeta`] that it writes itself, or one that a
/// group of one voter writes from its log ([`RaftMeta`]).
#[derive(Clone)]
pub(crate) enum Meta<E: Env> {
    Plain(LocalMeta<E>),
    Group(RaftMeta<E>),
}

impl<E: Env> Meta<E> {
    /// Whether it is a group.
    pub(crate) fn is_group(&self) -> bool {
        matches!(self, Self::Group(_))
    }

    /// Whether its opening converted a plain store to a group.
    pub(crate) fn converted(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Group(group) => group.converted(),
        }
    }

    /// What its store's committer was asked and did.
    pub(crate) fn activity(&self) -> urd_meta::Activity {
        match self {
            Self::Plain(meta) => meta.activity(),
            Self::Group(group) => group.activity(),
        }
    }

    /// Makes durable every transaction answered before: a plain store's barrier; a group's
    /// transactions are durable once answered.
    pub(crate) async fn barrier(&self) -> Result<(), MetaError> {
        match self {
            Self::Plain(meta) => meta.barrier().await,
            Self::Group(group) => group.barrier().await,
        }
    }

    /// Closes the store.
    pub(crate) async fn close(&self) -> Result<(), MetaError> {
        match self {
            Self::Plain(meta) => meta.close().await,
            Self::Group(group) => group.close().await,
        }
    }

    /// Makes sure that nothing held back, nor anything more, becomes durable.
    pub(crate) fn abandon(&self) {
        match self {
            Self::Plain(meta) => meta.abandon(),
            Self::Group(group) => group.abandon(),
        }
    }
}

impl<E: Env> MetaBackend for Meta<E> {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        // Submitted now, whichever the store, as the trait promises: each store submits
        // when its own `txn` is called.
        let (plain, group) = match self {
            Self::Plain(meta) => (Some(meta.txn(txn)), None),
            Self::Group(group) => (None, Some(group.txn(txn))),
        };
        async move {
            if let Some(answer) = plain {
                answer.await
            } else if let Some(answer) = group {
                answer.await
            } else {
                Err(MetaError::Internal("no store".to_owned()))
            }
        }
    }

    async fn get(&self, key: &[u8]) -> Result<Read<Option<Entry>>, MetaError> {
        match self {
            Self::Plain(meta) => meta.get(key).await,
            Self::Group(group) => group.get(key).await,
        }
    }

    async fn get_many(&self, keys: Vec<Key>) -> Result<Read<Vec<Option<Entry>>>, MetaError> {
        match self {
            Self::Plain(meta) => meta.get_many(keys).await,
            Self::Group(group) => group.get_many(keys).await,
        }
    }

    async fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        match self {
            Self::Plain(meta) => meta.scan(range, limit).await,
            Self::Group(group) => group.scan(range, limit).await,
        }
    }
}
