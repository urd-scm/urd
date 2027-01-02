//! The directory of a server alone, opened by a command when no server holds its data
//! folder: as its one voter, under the folder's lock, the folder's files imported first if
//! they were not, written through, then closed. A node of a cluster is never opened so: a
//! change there needs its cluster, through a running node.
//!
//! Opened, it is as a server's start leaves it: the folder's files imported if they were
//! not, what a cut left in `repos/` settled, and the purges begun finished.
//!
//! # Why a crash at any point is safe
//!
//! The command writes through the directory as a server does, each change one
//! transaction of its log ([`crate::copies`]); the import, the settling of what a cut left
//! in the folder and the purges are a start's, idempotent ([`crate::copies::import`],
//! [`crate::holding`], [`crate::lifecycle`]). The folder's lock keeps a server from
//! starting meanwhile.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::{Env, LockOf};
use urd_raft::{MetaNode, NodeInfo, Roles};

use crate::copies::{COPY_LEASE, Copies, Local, import};
use crate::folder::{self, FolderError};
use crate::registry::Registry;
use crate::roster::Roster;

/// The directory of a server alone, opened by a command, and the copies of its registry.
pub(crate) struct Alone<E: Env> {
    meta: MetaNode<E>,
    copies: Arc<Copies>,
    env: E,
    dir: PathBuf,
    _lock: LockOf<E>,
}

/// Why the directory of a folder was not opened.
#[derive(Debug)]
pub(crate) enum AloneError {
    /// The folder is a node of a cluster.
    InCluster,
    /// The folder can't be read.
    Folder(FolderError),
    /// The directory failed, or its import.
    Directory(String),
}

impl std::fmt::Display for AloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InCluster => f.write_str(
                "this data folder is a node of a cluster, whose registry is the cluster's: \
                 run the command while its server runs, or on another running node",
            ),
            Self::Folder(error) => error.fmt(f),
            Self::Directory(why) => write!(f, "the folder's directory: {why}"),
        }
    }
}

impl std::error::Error for AloneError {}

impl From<FolderError> for AloneError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

impl<E: Env> Alone<E> {
    /// Opens the directory of the data folder `dir`, whose lock `lock` is held: see the
    /// [module documentation](self).
    ///
    /// # Errors
    ///
    /// [`AloneError::InCluster`] for a node of a cluster; [`AloneError::Folder`] if the
    /// folder can't be read; [`AloneError::Directory`] if the directory fails to open, or
    /// the import fails.
    pub(crate) async fn open(env: &E, dir: &Path, lock: LockOf<E>) -> Result<Self, AloneError> {
        if in_cluster(env, dir).await? {
            return Err(AloneError::InCluster);
        }
        let node = folder::node(env, dir).await?;
        let files = import::read(env, dir).await?;
        let at = dir.join(urd_ca::store::CLUSTER_DIR);
        let info = NodeInfo::new(String::new(), Roles::ALL);
        let meta = MetaNode::alone(env.clone(), &at, node, info)
            .await
            .map_err(|error| AloneError::Directory(error.to_string()))?;
        let registry = Arc::new(Registry::default());
        let roster = Roster::new(Arc::clone(&registry));
        let copies = Copies::new(registry, roster, None, node, COPY_LEASE);
        copies.attach(Local::new(meta.clone()));
        let opened = Self {
            meta,
            copies,
            env: env.clone(),
            dir: dir.to_path_buf(),
            _lock: lock,
        };
        let ready = async {
            import::import(env, dir, &opened.copies, files)
                .await
                .map_err(|error| AloneError::Directory(error.to_string()))?;
            crate::holding::settle(env, dir, &opened.copies)
                .await
                .map_err(AloneError::Folder)?;
            crate::holding::finish_purges(env, dir, &opened.copies)
                .await
                .map_err(|error| AloneError::Directory(error.to_string()))
        };
        if let Err(error) = ready.await {
            let _ = opened.close().await;
            return Err(error);
        }
        Ok(opened)
    }

    /// The copies of the registry, current.
    pub(crate) fn copies(&self) -> &Arc<Copies> {
        &self.copies
    }

    /// The environment.
    pub(crate) fn env(&self) -> &E {
        &self.env
    }

    /// The data folder.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Closes the directory, then frees the folder.
    ///
    /// # Errors
    ///
    /// [`AloneError::Directory`] if the directory fails to close.
    pub(crate) async fn close(self) -> Result<(), AloneError> {
        self.copies.detach("the directory is closed");
        self.meta
            .close()
            .await
            .map_err(|error| AloneError::Directory(error.to_string()))
    }
}

/// Whether the data folder `dir` is a node of a cluster: it holds a node's certificate,
/// made by `urdd cluster init` or a join. A folder told to serve a cluster it has not
/// made or joined yet is not one.
///
/// # Errors
///
/// [`FolderError`] if its node's file does not read.
pub(crate) async fn in_cluster<E: Env>(env: &E, dir: &Path) -> Result<bool, FolderError> {
    let node = urd_ca::store::Files::new(env.clone(), dir)
        .node()
        .await
        .map_err(|error| FolderError::Invalid {
            file: dir.join(urd_ca::store::CLUSTER_DIR),
            why: error.to_string(),
        })?;
    Ok(node.is_some())
}
