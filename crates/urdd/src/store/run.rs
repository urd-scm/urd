//! What a node of a cluster runs for the store: its reads of the directory if it runs no
//! replica of it, its store node if it has the role `store`, and the objects of its
//! repositories on the store nodes if it serves them replicated. See the [module](super).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use tokio::task::JoinHandle;
use urd_ca::Role;
use urd_env::Env;
use urd_local::Options;
use urd_meta::{KeyRange, MetaBackend as _};
use urd_raft::SpaceState;
use urd_raft::directory::DIRECTORY;
use urd_replica::{
    ClusterMap as _, Entropy, NodeId, ReplicatedObjects, RepoKey, Space, SpaceLog, StoreNode,
    StoreService, hand_off_every,
};
use urd_store::{BubbleId, Namespace, RegionId, StoreError};

use super::LinkTransport;
use super::ObjectsOn;
use crate::cluster::{Node, Record};
use crate::config::Config;
use crate::meta::RemoteMeta;

/// How often a node without a replica of the directory reads it again.
const FOLLOW_EVERY: Duration = Duration::from_millis(500);

/// The most keys of the directory a read takes.
const DIRECTORY_KEYS: usize = 1 << 20;

/// How often a store node hands its hints back.
const HAND_OFF_EVERY: Duration = Duration::from_secs(1);

/// How often a store node looks whether it has something to move, or namespaces to apply,
/// when the directory did not change.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// How often a store node applies the namespaces of the directory when they did not
/// change in its view.
const SPACES_EVERY: Duration = Duration::from_secs(30);

/// How long a store node waits after the placement changes before it moves what it
/// holds: longer than the other nodes take to learn of the change, and than a write placed
/// on the old placement takes to land.
const MOVE_GRACE: Duration = Duration::from_secs(10);

/// How long a call of a move waits for its answer.
const MOVE_CALL: Duration = Duration::from_secs(30);

/// The folder of a store node, in its data folder.
pub(crate) const STORE_DIR: &str = "store";

/// The settings of the objects of repositories on the store nodes: `R` = 3, `W` = 2.
pub(crate) fn replicated_config() -> urd_replica::Config {
    urd_replica::Config::default()
}

/// What a node runs for the store, until [`StoreRun::stop`].
pub(crate) struct StoreRun<E: Env> {
    cluster: Arc<Node<E>>,
    tasks: Vec<JoinHandle<()>>,
    /// The store node, once open.
    store: Arc<Mutex<Option<StoreNode<E>>>>,
}

impl<E: Env> StoreRun<E> {
    /// Starts what `cluster`, the node of the data folder `dir`, runs for the store.
    pub(crate) fn start(env: E, dir: &Path, cluster: &Arc<Node<E>>, config: &Config) -> Self {
        let roles = cluster.links().roles();
        let mut tasks = Vec::new();
        if !roles.contains(Role::Meta) {
            tasks.push(tokio::spawn(follow(Arc::clone(cluster))));
        }
        let store = Arc::new(Mutex::new(None));
        if roles.contains(Role::Store) {
            let at = dir.join(STORE_DIR);
            let (cluster, store) = (Arc::clone(cluster), Arc::clone(&store));
            let every = config.objects.rounds_every;
            tasks.push(tokio::spawn(serve(env, at, cluster, store, every)));
        }
        Self {
            cluster: Arc::clone(cluster),
            tasks,
            store,
        }
    }

    /// Stops it: its tasks cut, its store node closed once it serves no call.
    pub(crate) async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        self.cluster.store().close();
        let store = self
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(store) = store {
            store.close().await;
        }
    }
}

/// Where the objects of each repository of `cluster` are, if it serves them replicated.
pub(crate) fn objects_on<E: Env>(
    cluster: Option<&Arc<Node<E>>>,
    config: &Config,
) -> Option<ObjectsOn<E>> {
    let cluster = cluster?;
    if !config.objects.replicated || !cluster.links().roles().contains(Role::Api) {
        return None;
    }
    Some(objects_of(cluster))
}

/// The objects of each repository of `cluster` on the store nodes of the directory's map,
/// reached over its links, each change of a namespace recorded in the directory first.
pub fn objects_of<E: Env>(cluster: &Arc<Node<E>>) -> ObjectsOn<E> {
    let map = cluster.store_map().clone();
    let transport = LinkTransport::new(Arc::clone(cluster), map.clone());
    let recording = Arc::clone(cluster);
    let log: SpaceLog = Arc::new(move |repo, space, state| {
        let cluster = Arc::clone(&recording);
        Box::pin(async move {
            let state = match state {
                urd_replica::SpaceState::Live => SpaceState::Live,
                urd_replica::SpaceState::Trashed => SpaceState::Trashed,
                urd_replica::SpaceState::Removed => SpaceState::Removed,
            };
            cluster
                .record(Record::Space(space_key(&repo, &space), state))
                .await
                .map_err(StoreError::failed)
        })
    });
    Arc::new(move |id| {
        ReplicatedObjects::new(
            RepoKey::from_bytes(id),
            transport.clone(),
            map.clone(),
            replicated_config(),
        )
        .with_space_log(log.clone())
    })
}

/// The key of `space` of `repo` in the directory: the repository's 16 bytes, then `b` and a
/// bubble's 16 bytes, or `r` and a region's name.
pub fn space_key(repo: &RepoKey, space: &Space) -> Vec<u8> {
    let mut key = repo.as_bytes().to_vec();
    match space {
        Space::Bubble(bubble) => {
            key.push(b'b');
            key.extend_from_slice(bubble.as_bytes());
        }
        Space::Region(region) => {
            key.push(b'r');
            key.extend_from_slice(region.as_str().as_bytes());
        }
    }
    key
}

/// The repository and namespace of `key`, as [`space_key`] writes them.
fn space_of(key: &[u8]) -> Option<(RepoKey, Space)> {
    let (repo, rest) = key.split_at_checked(RepoKey::LEN)?;
    let repo = RepoKey::from_bytes(repo.try_into().ok()?);
    match rest.split_first()? {
        (b'b', bubble) => Some((
            repo,
            Space::Bubble(BubbleId::from_bytes(bubble.try_into().ok()?)),
        )),
        (b'r', name) => Some((
            repo,
            Space::Region(RegionId::new(std::str::from_utf8(name).ok()?).ok()?),
        )),
        _ => None,
    }
}

/// Reads the directory through the meta nodes twice a second, and hands it to
/// `cluster` as a meta node hands its replica's: for a node that runs none.
pub async fn follow<E: Env>(cluster: Arc<Node<E>>) {
    let reader = Reader::default();
    loop {
        match reader.read(&cluster, false).await {
            Ok(map) => cluster.follow_directory(&map),
            Err(error) => {
                tracing::debug!(target: "urdd::store", "can't read the directory: {error}");
            }
        }
        tokio::time::sleep(FOLLOW_EVERY).await;
    }
}

/// What reads the cluster's directory: this node's replica if it runs one, else a client
/// of the meta nodes, made at the first read.
struct Reader<E: Env> {
    remote: tokio::sync::Mutex<Option<RemoteMeta<E>>>,
}

impl<E: Env> Default for Reader<E> {
    fn default() -> Self {
        Self {
            remote: tokio::sync::Mutex::new(None),
        }
    }
}

impl<E: Env> Reader<E> {
    /// The directory, as this node's replica or a meta node holds it; with every change
    /// answered before the read if `fresh`.
    async fn read(
        &self,
        cluster: &Arc<Node<E>>,
        fresh: bool,
    ) -> Result<urd_raft::ClusterMap, String> {
        if let Some(replica) = cluster.directory().get() {
            let map = if fresh {
                replica.fresh_map().await
            } else {
                replica.map().await
            };
            return map.map_err(|error| error.to_string());
        }
        let mut remote = self.remote.lock().await;
        if remote.is_none() {
            let mut seeds = cluster.store_map().metas();
            seeds.push(cluster.authority_address().to_owned());
            let made = RemoteMeta::connect(Arc::clone(cluster), &seeds, DIRECTORY).await;
            *remote = Some(made.map_err(|error| error.to_string())?);
        }
        let directory = remote
            .as_ref()
            .unwrap_or_else(|| unreachable!("made above"));
        let read = async {
            if fresh {
                // A read at the leader: the scan after it sees at least its revision.
                directory.get(b"").await?;
            }
            directory.scan(KeyRange::all(), DIRECTORY_KEYS).await
        };
        match read.await {
            Ok(read) => urd_raft::ClusterMap::decode(read.revision, &read.value)
                .map_err(|error| format!("the directory does not read: {error}")),
            Err(error) => {
                // The client is made again at the next read, from the meta nodes known then.
                *remote = None;
                Err(error.to_string())
            }
        }
    }
}

/// Runs the store node of `cluster` in `at`: once the directory gives the cluster's secret,
/// opens it, serves it, and runs its handoffs, rounds, scrubber, moves and namespaces.
async fn serve<E: Env>(
    env: E,
    at: PathBuf,
    cluster: Arc<Node<E>>,
    slot: Arc<Mutex<Option<StoreNode<E>>>>,
    rounds_every: Duration,
) {
    let map = cluster.store_map().clone();
    let secret = loop {
        if let Some(secret) = map.secret() {
            break secret;
        }
        map.changed(FOLLOW_EVERY).await;
    };
    let Some(id) = NodeId::new(cluster.id().get()) else {
        return;
    };
    let transport = LinkTransport::new(Arc::clone(&cluster), map.clone());
    let store = loop {
        match StoreNode::open(env.clone(), id, &at, Options::default()).await {
            Ok(store) => break store,
            Err(error) => {
                tracing::error!(target: "urdd::store", "the store node does not open: {error}");
                tokio::time::sleep(LOOK_EVERY).await;
            }
        }
    };
    let entropy = Entropy {
        every: rounds_every,
        ..Entropy::new(secret)
    };
    let store = store.with_entropy(map.clone(), transport.clone(), entropy);
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(store.clone());
    cluster.store().open(StoreService::new(store.clone()));
    tracing::info!(target: "urdd::store", node = %id, "serving the store");
    tokio::join!(
        hand_off_every(store.clone(), transport.clone(), HAND_OFF_EVERY),
        store.clone().run_entropy(),
        moves(&cluster, &store, &transport),
        spaces(&cluster, &store),
    );
}

/// Moves what `store` holds to its new owners each time the placement keeps maps before it
/// that the node was in, and records each move done in the directory.
async fn moves<E: Env>(cluster: &Node<E>, store: &StoreNode<E>, transport: &LinkTransport<E>) {
    let map = cluster.store_map();
    let me = store.id();
    // The last placement this node moved to and recorded, which the directory may not give
    // back yet.
    let mut done = None;
    // The placement seen last, and when it was first seen.
    let mut seen: Option<(u64, Instant)> = None;
    loop {
        let now = map.current();
        if seen.is_none_or(|(epoch, _)| epoch != now.epoch) {
            seen = Some((now.epoch, Instant::now()));
        }
        let waited = seen.is_some_and(|(_, at)| at.elapsed() >= MOVE_GRACE);
        let was_in = now.before.iter().any(|m| m.stores().any(|s| s.node == me));
        let recorded = map.moved(me).max(done);
        if !waited && was_in {
            tokio::time::sleep(MOVE_GRACE).await;
            continue;
        }
        if was_in && recorded.is_none_or(|at| at < now.epoch) {
            let config = replicated_config();
            match store
                .move_to(&now, transport, (config.replicas, MOVE_CALL))
                .await
            {
                Ok(moved) => {
                    tracing::info!(
                        target: "urdd::store",
                        epoch = moved.epoch,
                        looked = moved.looked,
                        objects = moved.objects,
                        records = moved.records,
                        disagreements = moved.disagreements,
                        "moved what this node holds to the new owners"
                    );
                    match cluster.record(Record::Moved(moved.epoch)).await {
                        Ok(()) => done = Some(moved.epoch),
                        Err(error) => {
                            tracing::warn!(target: "urdd::store", "can't record the move yet: {error}");
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "urdd::store", "the move stopped, and is made again: {error}");
                    // A failed move waits before it is made again, whatever the directory does.
                    tokio::time::sleep(LOOK_EVERY).await;
                }
            }
        }
        map.changed(LOOK_EVERY).await;
    }
}

/// Applies to `store` the state of each namespace the directory records, each time it
/// changes, and every [`SPACES_EVERY`]: a node that missed a drop drops, and a bubble made
/// while it was away is made.
///
/// Each change is recorded in the directory before it is sent to the store nodes, so a
/// read of the directory made after a read of what the node holds sees every change the
/// node holds, and maybe newer ones: never an older state that would undo one. The node's
/// own view of the directory may lag, so the pass reads it afresh.
async fn spaces<E: Env>(cluster: &Arc<Node<E>>, store: &StoreNode<E>) {
    let (map, reader) = (cluster.store_map(), Reader::default());
    let mut applied: Option<(Spaces, Instant)> = None;
    loop {
        let seen = map.spaces();
        let due = applied
            .as_ref()
            .is_none_or(|(last, at)| !Arc::ptr_eq(last, &seen) || at.elapsed() >= SPACES_EVERY);
        if due && !seen.is_empty() {
            match apply_spaces(cluster, &reader, store).await {
                Ok(()) => applied = Some((seen, Instant::now())),
                Err(error) => {
                    tracing::warn!(target: "urdd::store", "the namespaces are not all applied yet: {error}");
                }
            }
        }
        map.changed(LOOK_EVERY).await;
    }
}

/// The state of each namespace the directory records, by its key.
type Spaces = Arc<BTreeMap<Vec<u8>, SpaceState>>;

/// What a store node holds of a repository's namespaces.
struct Held {
    live: Vec<Namespace>,
    trash: Vec<BubbleId>,
    regions: Vec<RegionId>,
}

/// Applies to `store` the state of each namespace the directory records, read after what
/// the node holds.
async fn apply_spaces<E: Env>(
    cluster: &Arc<Node<E>>,
    reader: &Reader<E>,
    store: &StoreNode<E>,
) -> Result<(), StoreError> {
    let repos: BTreeSet<RepoKey> = cluster
        .store_map()
        .spaces()
        .keys()
        .filter_map(|key| space_of(key).map(|(repo, _)| repo))
        .collect();
    let mut held: BTreeMap<RepoKey, Held> = BTreeMap::new();
    for repo in repos {
        let now = Held {
            live: store.namespaces(&repo).await?,
            trash: store.bubbles_in_trash(&repo).await?,
            regions: store.regions_held(&repo).await?,
        };
        held.insert(repo, now);
    }
    let directory = reader
        .read(cluster, true)
        .await
        .map_err(StoreError::failed)?;
    for (key, &state) in &directory.spaces {
        let Some((repo, space)) = space_of(key) else {
            continue;
        };
        let Some(now) = held.get(&repo) else {
            // A repository the node learned of after it read what it holds: at the next pass.
            continue;
        };
        match (space, state) {
            (Space::Bubble(bubble), state) => {
                let live = now.live.contains(&Namespace::Bubble(bubble));
                let trashed = now.trash.contains(&bubble);
                match state {
                    SpaceState::Live if trashed => {
                        store.restore_bubble(&repo, &bubble).await?;
                    }
                    SpaceState::Live if !live => store.make_bubble(&repo, &bubble).await?,
                    SpaceState::Trashed if live => store.drop_bubbles(&repo, &[bubble]).await?,
                    SpaceState::Removed if live || trashed => {
                        if live {
                            store.drop_bubbles(&repo, &[bubble]).await?;
                        }
                        store.remove_bubbles(&repo, &[bubble]).await?;
                    }
                    _ => {}
                }
            }
            (Space::Region(region), SpaceState::Removed) if now.regions.contains(&region) => {
                store.drop_region(&repo, &region).await?;
            }
            _ => {}
        }
    }
    Ok(())
}
