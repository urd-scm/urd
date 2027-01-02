//! The cluster map of the store, as the directory gives it: see [`DirectoryMap`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use tokio::sync::Notify;
use urd_raft::{ClusterMap as Directory, SpaceState};
use urd_replica::digest::Secret;
use urd_replica::{ClusterMap, Map, Member, NodeId};

/// The map of the store nodes as the cluster's directory last gave it to this node: the
/// store nodes of the placement with their capacities and failure domains, the placements
/// before it whose objects are still moving, every member's address, the cluster's secret,
/// and the state of the namespaces. Cheap to clone: clones share one map.
///
/// A meta node feeds it at each pass of its replica of the directory; another node, from
/// the reads of the directory it makes through the meta nodes (see [`super::follow`]).
#[derive(Clone)]
pub struct DirectoryMap {
    inner: Arc<Inner>,
}

struct Inner {
    state: RwLock<State>,
    /// The revision of the directory last applied.
    revision: AtomicU64,
    /// Told to those that wait for the map to take the directory again.
    changed: Notify,
}

/// What the map holds of the directory.
struct State {
    map: Arc<Map>,
    addresses: BTreeMap<u64, String>,
    /// The addresses of the meta nodes, which serve the directory.
    metas: Vec<String>,
    secret: Option<[u8; 32]>,
    spaces: Arc<BTreeMap<Vec<u8>, SpaceState>>,
    moved: BTreeMap<u64, u64>,
}

impl Default for DirectoryMap {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for DirectoryMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryMap")
            .field("epochs", &self.current().epochs())
            .finish_non_exhaustive()
    }
}

impl DirectoryMap {
    /// A map that knows no directory yet: no store node.
    pub fn new() -> Self {
        let empty = Map::new(0, Vec::new()).unwrap_or_else(|_| unreachable!("no node is twice"));
        Self {
            inner: Arc::new(Inner {
                state: RwLock::new(State {
                    map: Arc::new(empty),
                    addresses: BTreeMap::new(),
                    metas: Vec::new(),
                    secret: None,
                    spaces: Arc::default(),
                    moved: BTreeMap::new(),
                }),
                revision: AtomicU64::new(0),
                changed: Notify::new(),
            }),
        }
    }

    /// Takes the directory as `directory` holds it, unless it is older than the one taken.
    pub fn apply(&self, directory: &Directory) {
        if directory.revision < self.inner.revision.load(Ordering::SeqCst) {
            return;
        }
        let map = store_map(directory);
        let addresses = directory
            .members
            .iter()
            .filter(|(_, member)| !member.leaving)
            .map(|(&id, member)| (id, member.info.addr.clone()))
            .collect();
        let metas = directory
            .members
            .values()
            .filter(|member| !member.leaving && member.info.roles.contains(urd_raft::Roles::META))
            .filter(|member| !member.info.addr.is_empty())
            .map(|member| member.info.addr.clone())
            .collect();
        {
            let mut state = self
                .inner
                .state
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if *state.map != map {
                tracing::info!(
                    target: "urdd::store",
                    epoch = map.epoch,
                    stores = map.stores().count(),
                    moving = map.before.len(),
                    "the placement of the store nodes changed"
                );
                state.map = Arc::new(map);
            }
            state.addresses = addresses;
            state.metas = metas;
            state.secret = directory.secret;
            if *state.spaces != directory.spaces {
                state.spaces = Arc::new(directory.spaces.clone());
            }
            state.moved.clone_from(&directory.moved);
        }
        self.inner
            .revision
            .fetch_max(directory.revision, Ordering::SeqCst);
        self.inner.changed.notify_waiters();
    }

    /// The address of the node `node` in the cluster, if a member.
    pub fn address(&self, node: NodeId) -> Option<String> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        state
            .addresses
            .get(&node.get())
            .filter(|a| !a.is_empty())
            .cloned()
    }

    /// The addresses of the meta nodes, as the directory last gave them.
    pub fn metas(&self) -> Vec<String> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        state.metas.clone()
    }

    /// The cluster's secret, once the directory has it.
    pub fn secret(&self) -> Option<Secret> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        state.secret.map(Secret::from_bytes)
    }

    /// The state of each namespace the directory records.
    pub fn spaces(&self) -> Arc<BTreeMap<Vec<u8>, SpaceState>> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&state.spaces)
    }

    /// The last placement the node `node` recorded it moved what it holds to.
    pub fn moved(&self, node: NodeId) -> Option<u64> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        state.moved.get(&node.get()).copied()
    }

    /// Waits until the map takes the directory again, or `within` passes.
    pub async fn changed(&self, within: std::time::Duration) {
        let _ = tokio::time::timeout(within, self.inner.changed.notified()).await;
    }
}

impl ClusterMap for DirectoryMap {
    fn current(&self) -> Arc<Map> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&state.map)
    }
}

/// The store's map of `directory`: its last placement, with those before it.
fn store_map(directory: &Directory) -> Map {
    let map_of = |epoch: u64, placed: &[urd_raft::Placed]| {
        let members = placed
            .iter()
            .filter_map(|p| {
                let node = NodeId::new(p.node)?;
                // A node that names no failure domain is a domain of its own.
                let domain = if p.domain.is_empty() {
                    node.to_string()
                } else {
                    p.domain.clone()
                };
                Some(Member::store(node, p.capacity, domain))
            })
            .collect();
        Map::new(epoch, members).unwrap_or_else(|_| {
            Map::new(epoch, Vec::new()).unwrap_or_else(|_| unreachable!("no node is twice"))
        })
    };
    let mut maps: Vec<Map> = directory
        .placements
        .iter()
        .map(|(&epoch, placed)| map_of(epoch, placed))
        .collect();
    let Some(last) = maps.pop() else {
        return map_of(0, &[]);
    };
    last.with_before(maps)
}
