//! The server's replica of its cluster's directory, in `cluster/` beside the cluster's
//! certificates, and the server's entry into the directory.
//!
//! - **A server alone**, which serves no cluster, is a cluster of one: all roles, one
//!   voter, no address, no links. Its first start makes its directory in place; a later
//!   one finds it.
//! - **A meta node of a cluster** runs a replica of the directory over the real links
//!   ([`cluster::RaftLinks`]), at the address it serves its cluster on: the node of the
//!   authority founds the directory, as its one first voter, or finds it, made when it was
//!   a server alone; every other node opens an empty replica, which the directory's
//!   leader fills once the node entered the directory.
//! - **Every other node of a cluster** enters the directory through the authority's node,
//!   at each start (an entry made twice changes nothing), and a node without the role
//!   `meta` runs no replica.
//!
//! A node that left the cluster once refuses to start: its replica of the directory says
//! so, or the authority's node refuses its certificate or its entry. It joins again only
//! under a new number, with an empty data folder.
//!
//! # The repositories a server holds
//!
//! Each repository a server holds, its metadata a group of one in its own folder, is
//! written in the directory (`r/`, with the server's node and the repository's name): at
//! each start, and within a second of its making, its renaming and its purge. The
//! server's registry is what the directory follows: each pass writes what differs between
//! the two, so that a crash between a change of the registry and its writing in the
//! directory is mended at the next pass, or the next start.
//!
//! # Why a crash at any point is safe
//!
//! The directory is a group of the consensus, durable on its own; the entry is a change
//! of the directory that the authority's node makes at most once (it changes nothing when
//! the node is in already), and a crash before its answer leaves it made or not, which the
//! next start's entry settles.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use urd_env::Env;
use urd_meta::MetaError;
use urd_raft::{HeldRepo, Links, Member, MetaNode, NodeInfo, NodeOptions, OnMap, Roles};

use super::ServeError;
use crate::cluster::{self, ClusterError};
use crate::meta::Directory;
use crate::registry::Registry;

/// Where a node stands, for the directory: its failure domain and, for a store node, its
/// capacity.
#[derive(Clone, Debug, Default)]
pub(super) struct Place {
    pub(super) domain: String,
    pub(super) capacity: u64,
}

/// How long a node waits before it tries its entry into the directory again.
const ADMIT_RETRY: Duration = Duration::from_secs(1);

/// How often a server looks whether its repositories changed since it last wrote them in
/// the directory.
const REGISTER_EVERY: Duration = Duration::from_millis(500);

/// How long a server waits for its directory to open before it looks again.
const OPEN_LOOK: Duration = Duration::from_secs(60);

/// What stops the server before its stop: the failure of its directory, or its refusal by
/// the cluster.
#[derive(Debug, Default)]
pub(super) struct Stopping {
    told: Notify,
    why: Mutex<Option<ServeError>>,
}

impl Stopping {
    /// Stops the server, for `why`, unless it is stopping for another reason already.
    pub(super) fn stop(&self, why: ServeError) {
        let mut slot = self.why.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(why);
        }
        drop(slot);
        self.told.notify_one();
    }

    /// Waits until the server is stopped so.
    pub(super) async fn stopped(&self) {
        self.told.notified().await;
    }

    /// Why the server stopped so, if it did.
    pub(super) fn why(&self) -> Option<ServeError> {
        self.why
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Opens the replica of the directory, as [`open`] does, and puts it in `slot`: or says
/// there why there is none, and stops the server through `stopping` if it failed to open
/// or the cluster refused the node.
pub(super) async fn opening<E: Env>(
    (env, at): (E, PathBuf),
    (node, cluster, announced): (u64, Option<Arc<cluster::Node<E>>>, Option<String>),
    (slot, place): (Arc<Directory<E>>, Place),
    stopping: Arc<Stopping>,
) -> Option<MetaNode<E>> {
    match open(env, at, (node, place), cluster, announced).await {
        Ok(Some(meta)) => {
            slot.opened(meta.clone());
            Some(meta)
        }
        Ok(None) => {
            slot.gone("this node has no role meta: it runs no replica");
            None
        }
        Err(error) => {
            slot.gone(error.to_string());
            stopping.stop(error);
            None
        }
    }
}

/// Opens the replica of the directory of the server whose node is `node`, in `at`: alone
/// if `cluster` is none, else as the meta node of its cluster at `announced`, the address
/// the other nodes dial. `None` for a node of a cluster without the role `meta`.
///
/// # Errors
///
/// [`ServeError::Directory`] if the replica fails to open; [`ServeError::Cluster`] if the
/// node left the cluster, holds a directory of its own made before it joined, or has no
/// address the other nodes can dial.
pub(super) async fn open<E: Env>(
    env: E,
    at: PathBuf,
    (node, place): (u64, Place),
    cluster: Option<Arc<cluster::Node<E>>>,
    announced: Option<String>,
) -> Result<Option<MetaNode<E>>, ServeError> {
    let Some(cluster) = cluster else {
        // No other node reaches a server alone.
        let info = NodeInfo::new(String::new(), Roles::ALL);
        return MetaNode::alone(env, &at, node, info)
            .await
            .map(Some)
            .map_err(ServeError::Directory);
    };
    let roles = cluster::raft_roles(cluster.links().roles());
    if !roles.contains(Roles::META) {
        return Ok(None);
    }
    let announced = announced.ok_or_else(|| {
        ServeError::Cluster(ClusterError::Invalid(
            "cluster.listen is an address other nodes can't dial: give it this machine's own \
             address"
                .to_owned(),
        ))
    })?;
    let member = Member::new(NodeInfo::new(announced, roles), place.domain)
        .with_capacity(place.capacity.max(1));
    let founders = if cluster.holds_authority() {
        BTreeMap::from([(node, member.clone())])
    } else {
        BTreeMap::new()
    };
    let following = Arc::downgrade(&cluster);
    let on_map: OnMap = Arc::new(move |map| {
        if let Some(cluster) = following.upgrade() {
            cluster.follow_directory(map);
        }
    });
    let authority = cluster.holds_authority();
    let links: Arc<dyn Links> = Arc::new(cluster::RaftLinks::new(Arc::clone(&cluster)));
    let options = NodeOptions {
        founders,
        on_map: Some(on_map),
        ..NodeOptions::new(node, member, at, Arc::clone(&links))
    };
    let meta = MetaNode::open(env, options)
        .await
        .map_err(ServeError::Directory)?;
    if let Err(refused) = check(&meta, node, authority).await {
        let _ = meta.close().await;
        return Err(refused);
    }
    // The messages of its groups, from the other meta nodes, from now on.
    links.serve(Arc::new(meta.clone()));
    if authority && let Err(error) = cluster.removals_to_directory(&meta).await {
        tracing::warn!(target: "urdd::cluster", "the removals of the folder are not all in the directory yet: {error}");
    }
    Ok(Some(meta))
}

/// Refuses the replica `meta` of the node `node` if the directory it holds says that the
/// node left the cluster, or if it is a directory of the node's own, made when it was a
/// server alone, and the node does not hold the authority: it would lead a cluster apart.
async fn check<E: Env>(meta: &MetaNode<E>, node: u64, authority: bool) -> Result<(), ServeError> {
    let map = meta.map().await.map_err(ServeError::Directory)?;
    let id = urd_ca::NodeId::new(node)
        .ok_or_else(|| ServeError::Cluster(ClusterError::Invalid("node 0".to_owned())))?;
    if map.left(node) {
        return Err(ServeError::Cluster(ClusterError::Left { node: id }));
    }
    if !authority && map.members.len() == 1 && map.members.contains_key(&node) {
        return Err(ServeError::Cluster(ClusterError::Invalid(
            "this folder holds a directory of its own, made when it served alone: it joins a \
             cluster only with an empty data folder"
                .to_owned(),
        )));
    }
    Ok(())
}

/// Enters the node `cluster` in the directory at `announced`, trying again until the
/// authority's node takes it: stops the server through `stopping` if the cluster refuses
/// the node as one that left it.
pub(super) async fn admit_forever<E: Env>(
    cluster: Arc<cluster::Node<E>>,
    (announced, place): (String, Place),
    stopping: Arc<Stopping>,
) {
    loop {
        match cluster
            .admit(&announced, &place.domain, place.capacity)
            .await
        {
            Ok(()) => {
                tracing::info!(target: "urdd::cluster", "this node is in the directory of the cluster");
                return;
            }
            Err(error @ ClusterError::Left { .. }) => {
                tracing::error!(target: "urdd::cluster", "{error}");
                stopping.stop(ServeError::Cluster(error));
                return;
            }
            Err(error) => {
                tracing::warn!(
                    target: "urdd::cluster",
                    "can't enter the directory of the cluster yet, tried again in {} s: {error}",
                    ADMIT_RETRY.as_secs()
                );
                tokio::time::sleep(ADMIT_RETRY).await;
            }
        }
    }
}

/// Writes the repositories of `registry` in the directory `directory`, once it is open,
/// and again each time the registry changes, until the task that runs it is dropped: see
/// the [module documentation](self#the-repositories-a-server-holds).
pub(super) async fn register_forever<E: Env>(
    registry: Arc<Registry>,
    directory: Arc<Directory<E>>,
) {
    let meta = loop {
        match directory.wait(OPEN_LOOK).await {
            Ok(meta) => break meta,
            // Still opening.
            Err(_) if directory.opening() => {}
            // No replica here, or the server stops.
            Err(_) => return,
        }
    };
    let mut written = None;
    loop {
        let version = registry.version();
        if written != Some(version) {
            match register(&registry, &meta).await {
                Ok(()) => written = Some(version),
                Err(error) => tracing::warn!(
                    target: "urdd::cluster",
                    "can't write the repositories in the directory yet: {error}"
                ),
            }
        }
        tokio::time::sleep(REGISTER_EVERY).await;
    }
}

/// Writes in the directory of `meta` what differs from `registry`: each repository held,
/// at its name, and none that is no longer.
async fn register<E: Env>(registry: &Registry, meta: &MetaNode<E>) -> Result<(), MetaError> {
    let map = meta.map().await?;
    let me = meta.node();
    let held: BTreeMap<Vec<u8>, Vec<u8>> = registry
        .held()
        .into_iter()
        .map(|(id, name)| (id.to_string().into_bytes(), name.into_bytes()))
        .collect();
    for (repo, name) in &held {
        let recorded = HeldRepo {
            holder: me,
            name: name.clone(),
        };
        if map.held.get(repo) != Some(&recorded) && !map.repos.contains_key(repo) {
            meta.hold_repo(repo, name).await?;
        }
    }
    for (repo, recorded) in &map.held {
        if recorded.holder == me && !held.contains_key(repo) {
            meta.drop_repo(repo).await?;
        }
    }
    Ok(())
}
