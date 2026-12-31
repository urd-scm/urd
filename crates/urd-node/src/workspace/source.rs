//! The base of a mounted working copy, read from the daemon's cache of its repository: what
//! the cache holds is read there, what it lacks joins the fetches in flight upstream, as a
//! call of a client does, and is kept. So the working copies of a repository, and its
//! clients, share one cache.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use urd_engine::WorkspaceName;
use urd_env::Env;
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;
use urd_types::id::{ConflictId, ContentId};
use urd_types::tree::Tree;
use urd_vfs::Source;

use super::tokens::{Legacy, UserTokens};
use crate::Shared;
use crate::objects::{authorize_token, fly};
use crate::origin::Origin;

/// What a source of a working copy counted, for a check or a diagnosis.
#[derive(Debug, Default)]
pub struct SourceStats {
    /// The nodes of trees asked.
    pub nodes: AtomicU64,
    /// The contents of files asked.
    pub contents: AtomicU64,
    /// The objects this source asked of the server: those the cache lacked and no fetch
    /// had in flight.
    pub fetched: AtomicU64,
}

/// The workspace a working copy follows, if it follows one, shared by its source and the
/// daemon, which sets it when the working copy moves to another.
pub(crate) type Following = Arc<std::sync::RwLock<Option<WorkspaceName>>>;

/// The base of a working copy, from the daemon's cache of its repository.
pub(crate) struct CacheSource<E: Env> {
    shared: Arc<Shared<E>>,
    origin: Arc<Origin<E>>,
    repo: String,
    /// The tokens of the daemon's user, and the one the working copy's record kept: each
    /// fetch sends the one they give then.
    tokens: (Arc<UserTokens<E>>, Arc<Legacy>),
    /// The namespaces of the regions whose contents the user reads: a content not in the
    /// public namespace is looked for in each.
    regions: Vec<Namespace>,
    /// The workspace the working copy follows, if it follows one: each fetch is made in
    /// it, so that the server reads its bubble, which holds its unlanded work. The daemon
    /// sets it anew when the working copy moves to another.
    workspace: Following,
    stats: Arc<SourceStats>,
    /// The id of the empty tree and its bytes, which a repository needs not hold.
    empty: (Hash, Vec<u8>),
}

impl<E: Env> CacheSource<E> {
    pub(crate) fn new(
        shared: Arc<Shared<E>>,
        origin: Arc<Origin<E>>,
        repo: String,
        tokens: (Arc<UserTokens<E>>, Arc<Legacy>),
        (regions, workspace): (Vec<Namespace>, Following),
    ) -> Self {
        let mut empty = (Hash::from_bytes([0; Hash::LEN]), Vec::new());
        let id = Tree::default().build(|object| empty = (object.hash, object.bytes));
        debug_assert_eq!(id.hash(), empty.0);
        Self {
            shared,
            origin,
            repo,
            tokens,
            regions,
            workspace,
            stats: Arc::new(SourceStats::default()),
            empty,
        }
    }

    pub(crate) fn stats(&self) -> Arc<SourceStats> {
        Arc::clone(&self.stats)
    }

    /// The workspace each fetch is made in now.
    fn workspace(&self) -> Option<WorkspaceName> {
        self.workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The bytes of the object `id` in the namespace `ns`, or `None` if the server lacks
    /// it there.
    async fn object(&self, ns: &Namespace, id: Hash) -> io::Result<Option<Vec<u8>>> {
        let (tokens, legacy) = &self.tokens;
        let token = tokens
            .token(&self.origin.name, legacy)
            .await
            .map_err(io::Error::other)?;
        let held = authorize_token(
            &self.shared,
            &self.origin,
            (token.as_ref(), self.workspace().as_ref()),
            &self.repo,
            ns,
            &[id],
        )
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
        if held.is_some_and(|held| !held.first().copied().unwrap_or(false)) {
            return Ok(None);
        }
        let cache = self
            .origin
            .cache(&self.repo)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(stored) = cache
            .cache
            .get_in(ns, id)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?
        {
            return Ok(Some(stored.bytes));
        }
        let joined = cache.flights.join(ns, &[id]);
        if let Some((number, flown)) = joined.flight {
            self.stats
                .fetched
                .fetch_add(flown.len() as u64, Ordering::Relaxed);
            tokio::spawn(fly(
                Arc::clone(&self.shared),
                Arc::clone(&self.origin),
                Arc::clone(&cache),
                (self.repo.clone(), ns.clone()),
                (token, self.workspace()),
                number,
                flown,
            ));
        }
        let Some((_, wait)) = joined.waits.into_iter().next() else {
            return Ok(None);
        };
        match wait.await {
            Ok(Ok(Some(frame))) => unpack(id, &frame).map(Some),
            Ok(Ok(None)) => Ok(None),
            Ok(Err(failure)) => Err(io::Error::other(failure.error.to_string())),
            Err(_) => Err(io::Error::other("the fetch upstream stopped")),
        }
    }
}

/// The bytes of the object `id` in `frame`, checked by the flight that landed it.
fn unpack(id: Hash, frame: &[u8]) -> io::Result<Vec<u8>> {
    let (frame, _) = urd_types::frame::decode(frame)
        .map_err(|error| io::Error::other(format!("the frame of {id}: {error}")))?;
    frame
        .unpack()
        .map(std::borrow::Cow::into_owned)
        .map_err(|error| io::Error::other(format!("the frame of {id}: {error}")))
}

impl<E: Env> Source for CacheSource<E> {
    async fn tree_node(&self, hash: Hash) -> io::Result<Option<Vec<u8>>> {
        self.stats.nodes.fetch_add(1, Ordering::Relaxed);
        if hash == self.empty.0 {
            return Ok(Some(self.empty.1.clone()));
        }
        self.object(Namespace::PUBLIC, hash).await
    }

    async fn content(&self, id: ContentId) -> io::Result<Option<Vec<u8>>> {
        self.stats.contents.fetch_add(1, Ordering::Relaxed);
        let mut found = self.object(Namespace::PUBLIC, id.hash()).await?;
        for ns in &self.regions {
            if found.is_some() {
                break;
            }
            found = self.object(ns, id.hash()).await?;
        }
        // The workspace keeps it in a file read, which counts toward the bound of the caches.
        if let Some(bytes) = &found {
            let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            self.shared.origins.room.fetched(len);
        }
        Ok(found)
    }

    async fn conflict(&self, id: ConflictId) -> io::Result<Option<Vec<u8>>> {
        // In the namespace of its path, as contents are.
        let mut found = self.object(Namespace::PUBLIC, id.hash()).await?;
        for ns in &self.regions {
            if found.is_some() {
                break;
            }
            found = self.object(ns, id.hash()).await?;
        }
        Ok(found)
    }
}
