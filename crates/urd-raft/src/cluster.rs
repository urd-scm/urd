//! A meta node of a cluster: [`MetaNode`]. It replicates the directory (see
//! [`crate::directory`]) and every group the directory lists, and moves the memberships of
//! the groups it leads toward what the directory says.
//!
//! # The node's folder
//!
//! ```text
//! <dir>/directory/        the directory's replica: a store with its group (raft/)
//! <dir>/groups/<group>/   each group's replica (group id in 16 hex digits)
//! <dir>/left/<group>      an empty file for each group whose replica this node deleted
//! ```
//!
//! # Applying the directory
//!
//! Every [`NodeOptions::tick`], the node reads the directory as its replica applied it, and:
//!
//! 1. **opens the replica of each group listed** that it does not run yet, if it is an
//!    active meta member or the group holds it, and it never deleted its replica: as one
//!    of its first voters if the directory names it so (it then writes the group's first
//!    entry, the same on every first voter), else empty, for the leader to fill;
//! 2. **deletes the replica of each group removed** (its tombstone applied), and of each
//!    group it is out of for good once it is leaving: whose record, written after it was
//!    marked leaving, does not hold it (see [`crate::directory`]);
//! 3. **for each group it leads**, the directory included, makes one step of its
//!    membership toward the directory's, and once there, reports it to the directory, once
//!    an entry of its own term is applied. It reads the directory for this through its
//!    leader (a linearizable read), not from its replica, which may lag: a leader whose
//!    target is stale would add back to its group a node that left.
//!
//! # Membership changes
//!
//! A group's target is the directory's: its voters are the first five active meta members
//! by failure domain then by joining order, its learners the other active meta members
//! (see [`ClusterMap::voters`]). The directory keeps a leaving member as a learner until no
//! group holds it, and every group's record says so, written after it was marked leaving:
//! a node leaves the directory last. The leader of a group makes one change at a time,
//! each through openraft's joint consensus, each conditional on the membership it read
//! (openraft's `LastMembershipLogId` precondition), in this order:
//!
//! 1. finish a joint membership left by a leader that stopped mid-change;
//! 2. wait while the last membership is not committed;
//! 3. add a missing member as a learner;
//! 4. give a member its new address;
//! 5. replace the voters: the target's voters that are caught up (within
//!    [`NodeOptions::catch_up`] entries of the leader's log), keeping as many old voters as
//!    target voters still catching up, so that a group never has fewer voters while a new
//!    one catches up: a voter that leaves as its replacement joins keeps its vote until
//!    the replacement is caught up; voters that leave become learners;
//! 6. remove a learner that is no longer a member.
//!
//! A node that joins is so added as a learner to the directory, then to each group, and
//! promoted once caught up; a node that leaves is demoted, then removed, group by group,
//! the directory last, then forgotten.
//!
//! # Why a crash at any point is safe
//!
//! - The target of every membership is in the directory, and a step is made from the
//!   group's membership as it is: after a crash of any node, the leader of each group, old
//!   or new, finds the membership where the change left it (joint, or not yet committed),
//!   and goes on from there. openraft keeps a change whole: a joint membership is left only
//!   by a new membership committed by the joint quorum.
//! - A report to the directory is a transaction conditional on the epoch: a stale one fails
//!   and is made again.
//! - A replica is opened only for a group listed, and deleted only once the directory
//!   says it is removed, or once a record of the group written after this node was marked
//!   leaving no longer holds it: a directory replica that went back to an older state
//!   after a power cut says neither of a group it should keep.
//! - A replica deleted never comes back. Before it deletes one, the node marks the group
//!   in `left/`, durably (the file, then its folder synced), and it never opens a replica
//!   of a group marked: a directory replica that went back after a power cut may list the
//!   group as holding the node again, and a replica opened anew would be empty, a voter of
//!   the group's first membership, or of the stale one of a candidate whose log misses the
//!   change that removed the node: it would grant that candidate its vote, which its old
//!   log would have refused, and the candidate could win without entries committed.
//!   A crash before the mark leaves the replica whole, and the next pass marks it; a crash
//!   after it, in the middle of the deletion, leaves a part, which the next opening
//!   deletes: it reads the marks once, deletes what is left of the replica of each group
//!   marked, and keeps the marks in memory from then on, adding each new one once it is
//!   durable. No group wants a replica of a node marked again: a leaving node is never
//!   added to a group, and once forgotten it never joins again under its id (see
//!   [`crate::directory`]).
//! - A replica's folder, and each folder above it up to the node's, is made durable in its
//!   parent before the replica opens: a power cut cannot take away a replica that voted,
//!   which would come back empty and vote again in a term it voted in.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openraft::{ChangeMembers, Precondition};
use urd_env::{EntryKind, Env, Fs as _, OpenOptions};
use urd_meta::{KeyRange, MetaBackend as _, MetaError, Outcome, Txn};

use crate::clock;
use crate::directory::{ClusterMap, DIRECTORY, Member};
use crate::group::{ClusterLinks, GroupOptions, GroupStatus, RaftMeta, Start, internal, lock};
use crate::links::{GroupId, Inbound, Links, NoLinks, Peer, Reply};
use crate::node::NodeInfo;
use crate::serve::WriteError;
use crate::wire;

/// How long a membership change may take before the pass gives up on it: the next pass
/// finds the membership where it got to.
const CHANGE_WAIT: Duration = Duration::from_secs(10);

/// How long a change of the directory asked by a caller may take.
const DIRECTORY_WAIT: Duration = Duration::from_secs(60);

/// The folder of the marks of the groups a node left, in its folder.
const LEFT_DIR: &str = "left";

/// How a meta node runs.
#[derive(Clone)]
pub struct NodeOptions {
    /// The node's id.
    pub node: u64,
    /// What the directory says of it: its address, roles and failure domain.
    pub member: Member,
    /// The node's folder.
    pub dir: PathBuf,
    /// Its links to the other nodes.
    pub links: Arc<dyn Links>,
    /// The first members of a new cluster, this node among them; empty for a node that
    /// joins one.
    pub founders: BTreeMap<u64, Member>,
    /// The options of every group: timers, snapshots, their sending. Its node, address,
    /// start and links are the node's.
    pub group: GroupOptions,
    /// How often the node applies the directory.
    pub tick: Duration,
    /// How many entries behind its leader a learner may be and be promoted to voter.
    pub catch_up: u64,
    /// Told the directory as this node's replica applied it, at each pass: for a caller
    /// that follows it, such as the list of nodes removed that its links refuse.
    pub on_map: Option<OnMap>,
}

/// What a node tells of the directory at each pass: see [`NodeOptions::on_map`].
pub type OnMap = Arc<dyn Fn(&ClusterMap) + Send + Sync>;

impl fmt::Debug for NodeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeOptions")
            .field("node", &self.node)
            .field("member", &self.member)
            .field("dir", &self.dir)
            .field("founders", &self.founders)
            .finish_non_exhaustive()
    }
}

impl NodeOptions {
    /// The options of the node `node`, as `member`, in `dir`, over `links`: a node that
    /// joins a cluster, applying the directory every 100 ms, promoted within 100 entries.
    pub fn new(node: u64, member: Member, dir: PathBuf, links: Arc<dyn Links>) -> Self {
        Self {
            node,
            member,
            dir,
            links,
            founders: BTreeMap::new(),
            group: GroupOptions::new(node),
            tick: Duration::from_millis(100),
            catch_up: 100,
            on_map: None,
        }
    }
}

/// A meta node of a cluster: see the [module documentation](self). Cheap to clone: clones
/// share one node. It answers the messages of its groups as an [`Inbound`]: serve it on
/// its links.
pub struct MetaNode<E: Env> {
    inner: Arc<NodeInner<E>>,
}

impl<E: Env> Clone for MetaNode<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<E: Env> fmt::Debug for MetaNode<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaNode")
            .field("node", &self.inner.options.node)
            .finish_non_exhaustive()
    }
}

struct NodeInner<E: Env> {
    env: E,
    options: NodeOptions,
    directory: RaftMeta<E>,
    groups: Mutex<BTreeMap<GroupId, RaftMeta<E>>>,
    /// The groups whose replica this node deleted: the marks of `left/`, read once at the
    /// opening, each new one added once durable.
    left: Mutex<BTreeSet<GroupId>>,
    /// The groups whose replica is deleted whole, or that the directory removed and this
    /// node has no replica of: never looked at again, as no replica of either is opened.
    settled: Mutex<BTreeSet<GroupId>>,
    /// One pass at a time.
    pass: tokio::sync::Mutex<()>,
    stopped: AtomicBool,
}

impl<E: Env> MetaNode<E> {
    /// Opens the node in `options.dir`, making its folder if new, and starts applying the
    /// directory. A founder of a new cluster writes the directory's first entry, the
    /// founders' first voters; a node that joins waits for the directory's leader to add
    /// it, once a member added it to the directory ([`MetaNode::join`]).
    ///
    /// Spawns tasks with `tokio::spawn`: call it inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// If the directory's replica fails to open.
    pub async fn open(env: E, options: NodeOptions) -> Result<Self, MetaError> {
        let founders = ClusterMap {
            members: options.founders.clone(),
            ..ClusterMap::default()
        };
        let first: BTreeMap<u64, NodeInfo> = founders
            .voters()
            .into_iter()
            .filter_map(|id| Some((id, founders.info(id)?.clone())))
            .collect();
        let start = if first.contains_key(&options.node) {
            Start::Members(first)
        } else {
            Start::Join
        };
        let group_options = group_options(&options, DIRECTORY, start);
        let dir = options.dir.join("directory");
        make_dir_durably(&env, &options.dir, &dir).await?;
        let left = read_left(&env, &options.dir).await?;
        delete_leftovers(&env, &options.dir, &left).await?;
        let directory = RaftMeta::open(env.clone(), &dir, group_options).await?;
        let node = Self {
            inner: Arc::new(NodeInner {
                env,
                options,
                directory,
                groups: Mutex::new(BTreeMap::new()),
                settled: Mutex::new(left.clone()),
                left: Mutex::new(left),
                pass: tokio::sync::Mutex::new(()),
                stopped: AtomicBool::new(false),
            }),
        };
        clock::spawn(node.clone().apply_forever());
        Ok(node)
    }

    /// Opens the node `node` of a cluster of one, as a server alone is, with `info` as its
    /// address and roles, in `dir`: the first opening makes its directory there, with the
    /// node as its one voter and one member; a later one finds it. It applies the
    /// directory every second.
    ///
    /// # Errors
    ///
    /// As [`MetaNode::open`].
    pub async fn alone(env: E, dir: &Path, node: u64, info: NodeInfo) -> Result<Self, MetaError> {
        let member = Member::new(info, "");
        let options = NodeOptions {
            founders: BTreeMap::from([(node, member.clone())]),
            tick: Duration::from_secs(1),
            ..NodeOptions::new(node, member, dir.to_path_buf(), Arc::new(NoLinks))
        };
        Self::open(env, options).await
    }

    /// The node's id.
    pub fn node(&self) -> u64 {
        self.inner.options.node
    }

    /// The directory's replica on this node.
    pub fn directory(&self) -> &RaftMeta<E> {
        &self.inner.directory
    }

    /// This node's replica of `group`, if it runs one.
    pub fn group(&self, group: GroupId) -> Option<RaftMeta<E>> {
        if group == DIRECTORY {
            return Some(self.inner.directory.clone());
        }
        lock(&self.inner.groups).get(&group).cloned()
    }

    /// The replicas this node runs, the directory's excluded.
    pub fn groups(&self) -> Vec<(GroupId, RaftMeta<E>)> {
        let groups = lock(&self.inner.groups);
        groups
            .iter()
            .map(|(&id, group)| (id, group.clone()))
            .collect()
    }

    /// The directory as this node's replica applied it: it may miss changes made
    /// elsewhere.
    ///
    /// # Errors
    ///
    /// If the replica fails, or holds what the directory does not write.
    pub async fn map(&self) -> Result<ClusterMap, MetaError> {
        let read = self
            .inner
            .directory
            .scan(KeyRange::all(), usize::MAX)
            .await?;
        ClusterMap::decode(read.revision, &read.value).map_err(disk)
    }

    /// The directory with every change answered before this was called.
    ///
    /// # Errors
    ///
    /// If the group has no leader to ask, or the replica fails.
    pub async fn fresh_map(&self) -> Result<ClusterMap, MetaError> {
        let read = self
            .inner
            .directory
            .scan_linearizable(KeyRange::all(), usize::MAX)
            .await?;
        ClusterMap::decode(read.revision, &read.value).map_err(disk)
    }

    /// Adds `node` to the cluster as `member`, or gives a member its new address: the
    /// directory's leader then adds it to the directory, and the leader of each group to
    /// the group.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time, the cluster has no member yet, or
    /// `node` left it: a node that left never joins again under its id.
    pub async fn join(&self, node: u64, member: Member) -> Result<(), MetaError> {
        let map = self.change(|map| map.join(node, &member)).await?;
        if map.left(node) {
            Err(left_error(node))
        } else if map.members.contains_key(&node) {
            Ok(())
        } else {
            Err(internal("the cluster has no member to join yet"))
        }
    }

    /// Removes `node` from the cluster: written in the directory's list of nodes removed,
    /// with the serials `serials` of its certificates, so that every node refuses it, and
    /// marked leaving, so that the leaders of the groups remove it, the directory's last,
    /// and the directory then forgets it. It never joins again under its id.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn remove_node(
        &self,
        node: u64,
        serials: BTreeSet<Vec<u8>>,
    ) -> Result<(), MetaError> {
        self.change(|map| map.remove_node(node, &serials))
            .await
            .map(drop)
    }

    /// Records `repo`, named `name`, as a repository this node holds, its metadata a group
    /// of one here: see [`crate::directory`].
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn hold_repo(&self, repo: &[u8], name: &[u8]) -> Result<(), MetaError> {
        let node = self.node();
        self.change(|map| map.hold_repo(repo, node, name))
            .await
            .map(drop)
    }

    /// Forgets `repo`, a repository a server held, once it is purged.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn drop_repo(&self, repo: &[u8]) -> Result<(), MetaError> {
        self.change(|map| map.drop_repo(repo)).await.map(drop)
    }

    /// Marks the store node `node` draining: out of the placement, so that what it holds
    /// moves to the new owners before it is removed.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn drain(&self, node: u64) -> Result<ClusterMap, MetaError> {
        self.change(|map| map.drain(node)).await
    }

    /// Records that the store node `node` moved what it holds to the placement of `epoch`.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn moved(&self, node: u64, epoch: u64) -> Result<(), MetaError> {
        self.change(|map| map.moved(node, epoch)).await.map(drop)
    }

    /// Records the namespace `space` (the repository, then the namespace) as `state`.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn space(
        &self,
        space: &[u8],
        state: crate::directory::SpaceState,
    ) -> Result<(), MetaError> {
        self.change(|map| map.space(space, state)).await.map(drop)
    }

    /// Marks `node` as leaving: the leaders of the groups remove it, the directory's last,
    /// and the directory then forgets it.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn leave(&self, node: u64) -> Result<(), MetaError> {
        self.change(|map| map.leave(node)).await.map(drop)
    }

    /// The group of `repo`, made in the directory if it has none: every meta node then
    /// makes its replica.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time, or the cluster has no member yet.
    pub async fn make_group(&self, repo: &[u8]) -> Result<GroupId, MetaError> {
        let map = self
            .change(|map| map.make_group(repo).and_then(|(_, txn)| txn))
            .await?;
        map.repos
            .get(repo)
            .copied()
            .ok_or_else(|| internal("the cluster has no meta member to hold the group yet"))
    }

    /// Removes the group of `repo`, when the repository is purged: every node then deletes
    /// its replica.
    ///
    /// # Errors
    ///
    /// If the directory could not be changed in time.
    pub async fn remove_group(&self, repo: &[u8]) -> Result<(), MetaError> {
        self.change(|map| map.remove_group(repo)).await.map(drop)
    }

    /// Makes the change that `make` builds from the directory as it is, again until it
    /// builds none: each change is conditional on the epoch it read, so one made from a
    /// stale state fails and is made again. Returns the directory as last read.
    async fn change(
        &self,
        make: impl Fn(&ClusterMap) -> Option<Txn>,
    ) -> Result<ClusterMap, MetaError> {
        let deadline = tokio::time::Instant::now() + DIRECTORY_WAIT;
        loop {
            let map = match self.fresh_map().await {
                Ok(map) => map,
                Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
                Err(_) => {
                    tokio::time::sleep(self.inner.options.tick).await;
                    continue;
                }
            };
            let Some(txn) = make(&map) else {
                return Ok(map);
            };
            let written = self.inner.directory.write(txn).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(written.err().map_or_else(
                    || internal("the directory kept changing"),
                    WriteError::into_meta,
                ));
            }
            if !matches!(written, Ok(Outcome::Committed { .. })) {
                tokio::time::sleep(self.inner.options.tick).await;
            }
        }
    }

    /// Stops applying the directory, and closes every replica.
    ///
    /// # Errors
    ///
    /// The first error of a replica's close.
    pub async fn close(&self) -> Result<(), MetaError> {
        self.inner.stopped.store(true, Ordering::SeqCst);
        let _pass = self.inner.pass.lock().await;
        let groups = std::mem::take(&mut *lock(&self.inner.groups));
        let mut answer = Ok(());
        for group in groups.into_values() {
            answer = answer.and(group.close().await);
        }
        answer.and(self.inner.directory.close().await)
    }

    /// Applies the directory every tick, until closed.
    async fn apply_forever(self) {
        while !self.inner.stopped.load(Ordering::SeqCst) {
            {
                let _pass = self.inner.pass.lock().await;
                if self.inner.stopped.load(Ordering::SeqCst) {
                    return;
                }
                // A pass that fails is made again at the next tick.
                let _ = self.apply().await;
            }
            tokio::time::sleep(self.inner.options.tick).await;
        }
    }

    /// One pass: see the [module documentation](self).
    async fn apply(&self) -> Result<(), MetaError> {
        let map = self.map().await?;
        if let Some(told) = &self.inner.options.on_map {
            told(&map);
        }
        let directory = self.inner.directory.status();
        if directory.leading
            && let Some(txn) = map.found(&self.inner.options.founders)
        {
            let _ = self.inner.directory.write(txn).await;
            return Ok(());
        }
        if directory.leading
            && let Some(txn) = self.leader_step(&map)
        {
            let _ = self.inner.directory.write(txn).await;
            return Ok(());
        }
        // A member whose address, roles, failure domain or capacity changed since it
        // joined: the directory learns them, and the leaders of the groups then write them
        // in their memberships.
        let me = &self.inner.options.member;
        if let Some(known) = map.members.get(&self.node())
            && !known.leaving
            && let Some(txn) = map.join(self.node(), me)
        {
            let _ = self.inner.directory.write(txn).await;
        }
        self.open_listed(&map).await?;
        self.delete_removed(&map).await?;
        self.lead(&directory).await
    }

    /// What the directory's leader writes of the store nodes, one change at a pass: the
    /// cluster's secret if it has none (a directory made before it), the placement if the
    /// members changed it and it was not written with them (likewise), and the deletion of
    /// the placements every store node moved away from.
    fn leader_step(&self, map: &ClusterMap) -> Option<Txn> {
        if map.secret.is_none() {
            let mut secret = [0; crate::directory::SECRET_LEN];
            // No secret without randomness: the next pass tries again.
            if self.inner.env.fill_random(&mut secret).is_ok() {
                return map.make_secret(secret);
            }
        }
        map.place().or_else(|| map.retire())
    }

    /// The pass's last step: one step of the membership of each group this node leads,
    /// the directory included, toward the directory as it is, read through its leader.
    /// This node's replica may lag the directory, or have gone back after a power cut: a
    /// target read from it could add back to a group a node that left, whose replica is
    /// gone, or that the directory forgot since.
    async fn lead(&self, directory: &GroupStatus) -> Result<(), MetaError> {
        let leading: Vec<(GroupId, RaftMeta<E>)> = self
            .groups()
            .into_iter()
            .filter(|(_, group)| {
                let status = group.status();
                status.leading && !status.stopped
            })
            .collect();
        if !directory.leading && leading.is_empty() {
            return Ok(());
        }
        let map = self.fresh_map().await?;
        if directory.leading {
            self.lead_directory(&map, directory).await;
        }
        for (id, group) in leading {
            let status = group.status();
            if status.leading && !status.stopped {
                self.lead_group(&map, id, &group, &status).await;
            }
        }
        Ok(())
    }

    /// Opens the replica of each group listed that this node should run and does not, and
    /// never one of a group it left.
    async fn open_listed(&self, map: &ClusterMap) -> Result<(), MetaError> {
        let me = self.node();
        let Some(member) = map.members.get(&me) else {
            return Ok(());
        };
        for (&id, record) in &map.groups {
            let running = lock(&self.inner.groups).contains_key(&id);
            let wanted = !member.leaving || record.holds(me);
            let left = lock(&self.inner.left).contains(&id);
            if running || !wanted || map.removed.contains(&id) || left {
                continue;
            }
            let start = if record.first.contains_key(&me) {
                Start::Members(record.first.clone())
            } else {
                Start::Join
            };
            let options = group_options(&self.inner.options, id, start);
            let dir = self.group_dir(id);
            make_dir_durably(&self.inner.env, &self.inner.options.dir, &dir).await?;
            let group = RaftMeta::open(self.inner.env.clone(), &dir, options).await?;
            lock(&self.inner.groups).insert(id, group);
        }
        Ok(())
    }

    /// Deletes the replica of each group removed, and, on a leaving node, of each group it
    /// is out of for good ([`ClusterMap::out_of`]), each marked first as left. A group
    /// whose replica is deleted whole, or removed and found with no replica here, is not
    /// looked at again.
    async fn delete_removed(&self, map: &ClusterMap) -> Result<(), MetaError> {
        let me = self.node();
        let mut doomed: BTreeSet<GroupId> = map.removed.clone();
        doomed.extend(map.groups.keys().filter(|&&id| map.out_of(id, me)));
        for id in doomed {
            if lock(&self.inner.settled).contains(&id) {
                continue;
            }
            let dir = self.group_dir(id);
            let closing = lock(&self.inner.groups).remove(&id);
            if let Some(group) = closing {
                let _ = group.close().await;
            }
            // A replica this node never had, or whose deletion is done: nothing to mark.
            let fs = self.inner.env.fs().clone();
            let at = dir.clone();
            let present = self
                .inner
                .env
                .blocking(move || match fs.metadata(&at) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                    found => found.map(|_| true),
                })
                .await
                .map_err(disk)?;
            if !present {
                if map.removed.contains(&id) {
                    lock(&self.inner.settled).insert(id);
                }
                continue;
            }
            if !lock(&self.inner.left).contains(&id) {
                self.mark_left(id).await?;
            }
            let fs = self.inner.env.fs().clone();
            self.inner
                .env
                .blocking(move || remove_tree(&fs, &dir))
                .await
                .map_err(disk)?;
            lock(&self.inner.settled).insert(id);
        }
        Ok(())
    }

    /// The folder of the marks of the groups this node left.
    fn left_dir(&self) -> PathBuf {
        self.inner.options.dir.join(LEFT_DIR)
    }

    /// Marks `group` as left, durably, before its replica is deleted: see the
    /// [module documentation](self).
    async fn mark_left(&self, group: GroupId) -> Result<(), MetaError> {
        let dir = self.left_dir();
        make_dir_durably(&self.inner.env, &self.inner.options.dir, &dir).await?;
        let fs = self.inner.env.fs().clone();
        self.inner
            .env
            .blocking(move || {
                drop(fs.open(&dir.join(format!("{group:016x}")), &OpenOptions::create())?);
                fs.sync_dir(&dir)
            })
            .await
            .map_err(disk)?;
        lock(&self.inner.left).insert(group);
        Ok(())
    }

    fn group_dir(&self, group: GroupId) -> PathBuf {
        group_dir_in(&self.inner.options.dir, group)
    }

    /// One step of the directory's own membership, led by this node: leaving members stay
    /// in it, as learners, until they are out of every group for good, and are then
    /// forgotten. A member forgotten has no revision to tell its marks by: it would never
    /// delete the replicas left.
    async fn lead_directory(&self, map: &ClusterMap, status: &GroupStatus) {
        let voters = map.voters();
        let mut wanted: BTreeSet<u64> = voters.union(&map.learners()).copied().collect();
        let held = |id: &u64| map.groups.values().any(|record| record.holds(*id));
        // Kept, never added: a member that is no meta node is in no membership.
        let unsettled = |id: &u64| {
            status.membership.get_node(id).is_some()
                && map.groups.keys().any(|&group| !map.out_of(group, *id))
        };
        let lingering = map
            .members
            .iter()
            .filter(|(id, member)| member.leaving && (held(id) || unsettled(id)));
        wanted.extend(lingering.map(|(&id, _)| id));
        let target = Target {
            voters: &voters,
            wanted: &wanted,
            map,
        };
        if self.step(&self.inner.directory, status, &target).await {
            return;
        }
        let gone = map.members.iter().filter(|(id, member)| {
            member.leaving && !wanted.contains(id) && status.membership.get_node(id).is_none()
        });
        let gone: Vec<u64> = gone.map(|(&id, _)| id).collect();
        if let Some(txn) = gone.first().and_then(|&id| map.forget(id)) {
            let _ = self.inner.directory.write(txn).await;
        }
    }

    /// One step of the membership of `group`, led by this node, or once it is the
    /// directory's, its report to the directory.
    async fn lead_group(
        &self,
        map: &ClusterMap,
        id: GroupId,
        group: &RaftMeta<E>,
        status: &GroupStatus,
    ) {
        if !map.groups.contains_key(&id) {
            return;
        }
        let voters = map.voters();
        let wanted: BTreeSet<u64> = voters.union(&map.learners()).copied().collect();
        let target = Target {
            voters: &voters,
            wanted: &wanted,
            map,
        };
        if self.step(group, status, &target).await {
            return;
        }
        // A membership in the log of an older leader, which this one's lacks, may still
        // commit until an entry of this leader's term does: a report before could say a
        // node is out that such a membership holds.
        let term = status
            .applied
            .as_ref()
            .map(|applied| applied.leader_id.term);
        if term != Some(status.term) {
            return;
        }
        let current = status.voters();
        let learners: BTreeSet<u64> = status
            .membership
            .nodes()
            .map(|(&node, _)| node)
            .filter(|node| !current.contains(node))
            .collect();
        if let Some(txn) = map.report(id, &current, &learners) {
            let _ = self.inner.directory.write(txn).await;
        }
    }

    /// Makes one change of the membership of `group` toward `target`, if one is due; says
    /// whether one was (or one is under way). See the [module documentation](self).
    async fn step(&self, group: &RaftMeta<E>, status: &GroupStatus, target: &Target<'_>) -> bool {
        let Some(change) = next_change(status, target, self.inner.options.catch_up) else {
            return false;
        };
        let preconditions = [Precondition::LastMembershipLogId {
            last_membership_log_id: status.membership_log_id,
        }];
        let raft = &group.inner.raft;
        let (changes, retain) = match change {
            Change::Wait => return true,
            Change::Members(changes, retain) => (changes, retain),
        };
        let asked = raft.change_membership_if(changes, retain, preconditions);
        // The change goes on if this gives up: the next pass finds where it got to.
        let _ = tokio::time::timeout(CHANGE_WAIT, asked).await;
        true
    }
}

/// What a group's membership should be.
struct Target<'a> {
    /// Its voters.
    voters: &'a BTreeSet<u64>,
    /// Every node it should hold: its voters and its learners.
    wanted: &'a BTreeSet<u64>,
    /// Where the nodes' addresses come from.
    map: &'a ClusterMap,
}

/// The next change of a membership.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    /// One is under way: wait for it.
    Wait,
    /// This change, keeping the voters removed as learners if `true`.
    Members(ChangeMembers<u64, NodeInfo>, bool),
}

/// The next change of the membership in `status` toward `target`, if any: see the
/// [module documentation](self) for the order.
fn next_change(status: &GroupStatus, target: &Target<'_>, catch_up: u64) -> Option<Change> {
    if status.joint() {
        let configs = status.membership.get_joint_config();
        let last = configs.last().cloned().unwrap_or_default();
        return Some(Change::Members(ChangeMembers::ReplaceAllVoters(last), true));
    }
    if status.membership_log_id != status.committed_membership_log_id {
        return Some(Change::Wait);
    }
    let nodes: BTreeMap<u64, NodeInfo> = status
        .membership
        .nodes()
        .map(|(&id, info)| (id, info.clone()))
        .collect();
    for &id in target.wanted {
        let Some(info) = target.map.info(id) else {
            continue;
        };
        if !nodes.contains_key(&id) {
            let add = BTreeMap::from([(id, info.clone())]);
            return Some(Change::Members(ChangeMembers::AddNodes(add), false));
        }
        if nodes.get(&id) != Some(info) {
            let set = BTreeMap::from([(id, info.clone())]);
            return Some(Change::Members(ChangeMembers::SetNodes(set), false));
        }
    }
    if let Some(voters) = next_voters(status, target, &nodes, catch_up) {
        return Some(Change::Members(
            ChangeMembers::ReplaceAllVoters(voters),
            true,
        ));
    }
    let current = status.voters();
    let unwanted = nodes
        .keys()
        .find(|id| !target.wanted.contains(id) && !current.contains(id));
    unwanted.map(|&id| {
        let remove = BTreeSet::from([id]);
        Change::Members(ChangeMembers::RemoveNodes(remove), false)
    })
}

/// The voters that should replace the current ones, if they differ: the target's that are
/// caught up, and as many of the current ones outside the target, still members of the
/// cluster (leaving or not), as target voters still catching up: those still wanted first.
///
/// A node replaced, one joining as another leaves, so keeps its vote until its replacement
/// is caught up: the group never counts on fewer voters meanwhile. A node forgotten by the
/// directory is kept no more.
fn next_voters(
    status: &GroupStatus,
    target: &Target<'_>,
    nodes: &BTreeMap<u64, NodeInfo>,
    catch_up: u64,
) -> Option<BTreeSet<u64>> {
    let current = status.voters();
    let last = status.last_log_index.unwrap_or(0);
    let caught_up = |id: &u64| {
        *id == status.node
            || current.contains(id)
            || status
                .matched
                .get(id)
                .copied()
                .flatten()
                .is_some_and(|matched| matched.index + catch_up >= last)
    };
    let mut next: BTreeSet<u64> = target
        .voters
        .iter()
        .filter(|id| nodes.contains_key(id) && caught_up(id))
        .copied()
        .collect();
    let waiting = target.voters.len() - next.len();
    let outside = |id: &&u64| !target.voters.contains(id) && target.map.members.contains_key(id);
    let (wanted, leaving): (Vec<u64>, Vec<u64>) = current
        .iter()
        .filter(outside)
        .partition(|id| target.wanted.contains(id));
    next.extend(wanted.into_iter().chain(leaving).take(waiting));
    (!next.is_empty() && next != current).then_some(next)
}

/// The options of this node's replica of `group`.
fn group_options(options: &NodeOptions, group: GroupId, start: Start) -> GroupOptions {
    GroupOptions {
        node: options.node,
        info: options.member.info.clone(),
        start,
        cluster: Some(ClusterLinks {
            links: options.links.clone(),
            group,
        }),
        ..options.group.clone()
    }
}

impl<E: Env> Inbound for MetaNode<E> {
    /// Hands a message to the replica of its group; a group this node does not run (yet)
    /// answers so, and its sender tries again.
    fn handle(&self, from: Peer, group: GroupId, request: Vec<u8>) -> Reply {
        let replica = self.group(group);
        Box::pin(async move {
            Ok(match replica {
                Some(replica) => replica.handle(from, &request).await,
                None => wire::encode_reply(&wire::Reply::Failed(format!(
                    "no replica of group {group} here"
                ))),
            })
        })
    }
}

fn disk(error: io::Error) -> MetaError {
    MetaError::Io(Arc::new(error))
}

/// The refusal of a node that left the cluster, which never joins again under its id.
fn left_error(node: u64) -> MetaError {
    internal(format!(
        "node {node:016x} left the cluster: it joins again only under a new id, with an empty \
         folder"
    ))
}

/// The groups the node whose folder is `dir` left, as its marks in `left/` say.
async fn read_left<E: Env>(env: &E, dir: &Path) -> Result<BTreeSet<GroupId>, MetaError> {
    let (fs, dir) = (env.fs().clone(), dir.join(LEFT_DIR));
    let entries = env
        .blocking(move || match fs.read_dir(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            listed => listed,
        })
        .await
        .map_err(disk)?;
    Ok(entries
        .iter()
        .filter_map(|entry| u64::from_str_radix(entry.name.to_str()?, 16).ok())
        .collect())
}

/// Deletes what is left of the replica of each group of `left`, in the folder `dir` of a
/// node: a deletion a crash cut short after its mark.
async fn delete_leftovers<E: Env>(
    env: &E,
    dir: &Path,
    left: &BTreeSet<GroupId>,
) -> Result<(), MetaError> {
    let fs = env.fs().clone();
    let dirs: Vec<PathBuf> = left.iter().map(|&id| group_dir_in(dir, id)).collect();
    env.blocking(move || dirs.iter().try_for_each(|dir| remove_tree(&fs, dir)))
        .await
        .map_err(disk)
}

/// The folder of the replica of `group` in the folder `dir` of a node.
fn group_dir_in(dir: &Path, group: GroupId) -> PathBuf {
    dir.join("groups").join(format!("{group:016x}"))
}

/// Makes `dir`, a folder under `root`, with its missing parents, and syncs the parent of
/// each folder from `root` down to it: each is durable in its parent once this returns.
async fn make_dir_durably<E: Env>(env: &E, root: &Path, dir: &Path) -> Result<(), MetaError> {
    let (fs, root, dir) = (env.fs().clone(), root.to_path_buf(), dir.to_path_buf());
    env.blocking(move || {
        fs.create_dir_all(&dir)?;
        let below = dir
            .ancestors()
            .skip(1)
            .take_while(|at| at.starts_with(&root));
        let above = root.parent().filter(|at| !at.as_os_str().is_empty());
        for parent in below.chain(above) {
            fs.sync_dir(parent)?;
        }
        Ok(())
    })
    .await
    .map_err(disk)
}

/// Removes the tree at `path`, if there is one.
fn remove_tree<F: urd_env::Fs>(fs: &F, path: &Path) -> io::Result<()> {
    let metadata = match fs.metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.kind == EntryKind::Dir {
        for entry in fs.read_dir(path)? {
            remove_tree(fs, &path.join(&entry.name))?;
        }
        fs.remove_dir(path)?;
        if let Some(parent) = path.parent() {
            fs.sync_dir(parent)?;
        }
        Ok(())
    } else {
        fs.remove_file(path)
    }
}
