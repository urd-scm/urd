//! The server's copies of the registry, started once its directory opened: their source,
//! the import of the folder's files at the first start with this version, the settling of
//! what a cut left in `repos/`, and the tasks that keep them current.
//!
//! - **A server alone, and a meta node of a cluster**, read the registry from their own
//!   replica of the directory.
//! - **Every other node of a cluster** reads it from the meta nodes, through
//!   `urd.meta.v1.Meta` (see [`crate::meta`]), starting with the authority's node.
//!
//! Only a server alone and the node of a cluster's authority import their files: the
//! authority's node founds the directory, or found it when it served alone. Another node
//! joins with an empty folder; a `users/` or a `revoked` of its own is logged, and left.
//!
//! # Why a crash at any point is safe
//!
//! The import and the settling are idempotent, and each is done before any call is
//! answered from the copies, which are opened to calls only then: see
//! [`crate::copies::import`] and [`crate::holding`].

use std::path::Path;
use std::sync::Arc;

use tokio::task::JoinHandle;
use urd_engine::RepoApi;
use urd_env::Env;
use urd_raft::MetaNode;

use super::ServeError;
use crate::cluster;
use crate::copies::{Copies, Local, Remote, import};
use crate::folder::FolderError;
use crate::meta::RemoteMeta;
use crate::repos::Repos;

/// Starts the copies `copies` of the server of the data folder `dir`, from its replica of
/// the directory `meta`, or through the meta nodes of its cluster `cluster` if it runs
/// none; imports the folder's files `files` first if it should; settles `repos/`. Gives
/// the tasks that keep the copies current, and that hold the repositories of `repos`,
/// which the stop ends.
///
/// # Errors
///
/// [`ServeError::Directory`] if the directory can't be reached or the import fails;
/// [`ServeError::Folder`] if the folder can't be settled.
pub(super) async fn start<E: Env, A: RepoApi + 'static>(
    (env, dir): (&E, &Path),
    copies: &Arc<Copies>,
    (meta, cluster): (Option<&MetaNode<E>>, Option<&Arc<cluster::Node<E>>>),
    files: Option<import::Files>,
    repos: &Arc<Repos<E, A>>,
) -> Result<Vec<JoinHandle<()>>, ServeError> {
    let founds = cluster.is_none_or(|node| node.holds_authority());
    match (meta, cluster) {
        (Some(meta), _) => copies.attach(Local::new(meta.clone())),
        (None, Some(node)) => {
            let seeds = [node.authority_address().to_owned()];
            let remote = RemoteMeta::connect(Arc::clone(node), &seeds, 0)
                .await
                .map_err(ServeError::Directory)?;
            copies.attach(Remote::new(remote, copies.node()));
        }
        (None, None) => {
            return Err(ServeError::Folder(FolderError::Invalid {
                file: dir.join(urd_ca::store::CLUSTER_DIR),
                why: "a server alone with no directory".to_owned(),
            }));
        }
    }
    if let Some(node) = cluster {
        node.keep_copies(copies);
    }
    if founds {
        import::import(env, dir, copies, files)
            .await
            .map_err(|error| directory_failed(dir, &error.to_string()))?;
    } else if let Some(files) = files {
        let (repos, users, revoked) = files.counts();
        if repos + users + revoked > 0 {
            tracing::warn!(
                target: "urdd::copies",
                repos,
                users,
                revoked,
                "this node's folder holds a registry of its own, which a node that joined a \
                 cluster does not import: the cluster's is the one served"
            );
        }
    }
    copies
        .build()
        .await
        .map_err(|error| directory_failed(dir, &error.to_string()))?;
    crate::holding::settle(env, dir, copies).await?;
    copies.open_to_calls();
    let (name, revision) = (copies.node(), copies.revision());
    let (held, users) = (copies.held_here().len(), copies.roster().names().len());
    tracing::info!(
        target: "urdd::copies",
        node = %format!("{name:x}"),
        revision,
        held,
        users,
        "the registry is copied"
    );
    let clock = env.clone();
    Ok(vec![
        tokio::spawn(Arc::clone(copies).follow()),
        tokio::spawn(Arc::clone(copies).keep_current()),
        tokio::spawn(Arc::clone(copies).prune(move || crate::users::seconds(&clock))),
        tokio::spawn(Arc::clone(repos).hold()),
    ])
}

/// The failure of the directory of the data folder `dir`, for `why`.
fn directory_failed(dir: &Path, why: &str) -> ServeError {
    ServeError::Folder(FolderError::Invalid {
        file: dir.join(urd_ca::store::CLUSTER_DIR),
        why: format!("the registry: {why}"),
    })
}
