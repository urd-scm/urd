//! The cluster as `urdd cluster status` shows it: the members its directory records; for
//! each group, the directory first, its leader, its voters and learners, and how far
//! behind its leader each node is, as the leader sees it; and the repositories each server
//! holds alone.
//!
//! The members come from this node's replica of the directory, read linearizably. Each
//! group is told by its leader: by this node's replica if it leads, else by the leader's
//! node over a link (`urd.meta.v1.Meta/Status`); a group whose leader does not answer is
//! told as this node's replica sees it, without lags.

use std::sync::Arc;
use std::time::Duration;

use connectrpc::ConnectError;
use connectrpc::client::CallOptions;
use urd_env::Env;
use urd_raft::directory::DIRECTORY;
use urd_raft::{MetaNode, Roles};

use super::Node;
use crate::meta::{self, Directory};
use crate::pb;

/// How long the status waits for the directory to open, and for each leader to answer.
const WAIT: Duration = Duration::from_secs(5);

/// The cluster of the server whose node of it is `node`, if it serves one, and whose
/// replica of the directory is `directory`.
///
/// # Errors
///
/// `unavailable` if the directory is not open, or can't be read.
pub(crate) async fn status<E: Env>(
    node: Option<&Arc<Node<E>>>,
    directory: &Directory<E>,
) -> Result<pb::ClusterStatusResponse, ConnectError> {
    let meta = directory.wait(WAIT).await?;
    let map = meta
        .fresh_map()
        .await
        .map_err(|error| ConnectError::unavailable(error.to_string()))?;
    let members = map
        .members
        .iter()
        .map(|(&id, member)| pb::ClusterMember {
            node: format!("{id:016x}"),
            address: member.info.addr.clone(),
            roles: names(member.info.roles),
            domain: member.domain.clone(),
            leaving: member.leaving,
            capacity: member.capacity,
            draining: member.draining,
            ..Default::default()
        })
        .collect();
    let mut listed = vec![(DIRECTORY, Vec::new())];
    listed.extend(
        map.groups
            .iter()
            .map(|(&id, record)| (id, record.repo.clone())),
    );
    let mut groups = Vec::with_capacity(listed.len());
    for (id, repository) in listed {
        let mut group = told(node, &meta, id).await;
        group.repository = repository;
        groups.push(group);
    }
    let held = map
        .held
        .iter()
        .map(|(repository, held)| pb::ClusterHeld {
            repository: String::from_utf8_lossy(repository).into_owned(),
            name: String::from_utf8_lossy(&held.name).into_owned(),
            node: format!("{:016x}", held.holder),
            ..Default::default()
        })
        .collect();
    Ok(pb::ClusterStatusResponse {
        epoch: map.epoch,
        members,
        groups,
        held,
        placement: map.placements.keys().next_back().copied().unwrap_or(0),
        moving: map.placements.keys().rev().skip(1).rev().copied().collect(),
        ..Default::default()
    })
}

/// The group `id`, as its leader tells it, or this node's replica if no leader answers.
async fn told<E: Env>(
    node: Option<&Arc<Node<E>>>,
    meta: &MetaNode<E>,
    id: u64,
) -> pb::ClusterGroup {
    let here = meta::statuses(meta, &[id]).into_iter().next();
    let leader_address = here.as_ref().and_then(|status| {
        let leader = &status.leader;
        status
            .nodes
            .iter()
            .find(|n| &n.node == leader && status.node != *leader)
            .map(|n| (n.node.clone(), n.address.clone()))
    });
    let from_leader = match (node, leader_address) {
        (Some(node), Some((leader, address))) => asked(node, &leader, &address, id).await,
        _ => None,
    };
    match from_leader.or(here) {
        Some(status) => group_of(id, &status),
        None => pb::ClusterGroup {
            group: id,
            ..Default::default()
        },
    }
}

/// The status of the group `id` as the node `leader` at `address` tells it, if it answers.
async fn asked<E: Env>(
    node: &Arc<Node<E>>,
    leader: &str,
    address: &str,
    id: u64,
) -> Option<meta::pb::GroupStatus> {
    let expect = u64::from_str_radix(leader, 16)
        .ok()
        .and_then(urd_ca::NodeId::new);
    let (connection, config) = node.connection(address, expect).ok()?;
    let client = meta::pb::MetaClient::new(connection, config);
    let request = meta::pb::StatusRequest {
        groups: vec![id],
        ..Default::default()
    };
    let answer = client
        .status_with_options(request, CallOptions::default().with_timeout(WAIT))
        .await
        .ok()?
        .into_owned();
    answer.groups.into_iter().find(|status| status.group == id)
}

/// The group `id` as `status` tells it.
fn group_of(id: u64, status: &meta::pb::GroupStatus) -> pb::ClusterGroup {
    let leading = !status.leader.is_empty() && status.leader == status.node;
    let lags = if leading {
        status
            .matched
            .iter()
            .filter(|matched| matched.node != status.node)
            .map(|matched| pb::ClusterLag {
                node: matched.node.clone(),
                known: matched.known,
                entries: status.last_index.saturating_sub(matched.index),
                ..Default::default()
            })
            .collect()
    } else {
        Vec::new()
    };
    pb::ClusterGroup {
        group: id,
        leader: status.leader.clone(),
        voters: status.voters.clone(),
        learners: status.learners.clone(),
        lags,
        ..Default::default()
    }
}

/// The names of `roles`, separated by commas, as a certificate writes them: `none` for
/// none.
fn names(roles: Roles) -> String {
    let known = [
        (Roles::API, "api"),
        (Roles::STORE, "store"),
        (Roles::META, "meta"),
        (Roles::CACHE, "cache"),
        (Roles::DERIVE, "derive"),
    ];
    let named: Vec<&str> = known
        .iter()
        .filter(|(role, _)| roles.contains(*role))
        .map(|(_, name)| *name)
        .collect();
    if named.is_empty() {
        "none".to_owned()
    } else {
        named.join(",")
    }
}
