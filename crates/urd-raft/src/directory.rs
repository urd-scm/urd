//! The directory: the group 0 of a cluster, which every meta node replicates. It holds the
//! cluster map and the list of the groups.
//!
//! # What it holds
//!
//! Its state is a store as a repository's is, whose keys are:
//!
//! ```text
//! c/epoch          the epoch (u64): each change of the directory raises it
//! c/m/<id>         a member (id as 8 bytes, big-endian): node ‖ failure domain (bytes)
//!                  ‖ joined (u64: the epoch it joined at) ‖ leaving (1)
//! c/f/<id>         a member forgotten (kept for ever: a node that left never joins again
//!                  under its id)
//! c/r/<id>         a node removed: every certificate that names it is refused, and these
//!                  serials with them (u32 ‖ { serial (bytes) }); kept for ever
//! c/next           the next group id (u64)
//! g/<group>        a group: repository (bytes) ‖ first voters (u32 ‖ { id (u64) ‖ node })
//!                  ‖ voters (u32 ‖ { id (u64) }) ‖ learners (u32 ‖ { id (u64) })
//! r/<repository>   the group of a repository (u64); or, for a repository whose metadata
//!                  is a group of one on the server that holds it: 0 (u64) ‖ that server's
//!                  node (u64) ‖ the repository's name (bytes)
//! x/<group>        a group removed (kept for ever, so that a replica is deleted only
//!                  once the directory says so)
//! a/...            the registry of the servers: their repositories, users and revoked
//!                  tokens, which the servers write and read; no part of the map
//! ```
//!
//! where `node := address (bytes) ‖ roles (1)` as in the log.
//!
//! The registry's keys sort before every key of the map, which is read from `c/` on
//! ([`map_range`]): the map's reads, made at each pass of every node, never read the
//! registry, however large it grows, and a change of the registry raises no epoch.
//!
//! # Nodes removed
//!
//! A node removed from the cluster is written in `c/r/`, in the same change that marks it
//! leaving: every node reads the list as its replica applies the directory, and refuses
//! the node's links from then on, whatever certificate it shows. A node that holds the
//! cluster's authority keeps its own list on its disk too, which its joins and renewals
//! read.
//!
//! # Repositories held by a server
//!
//! A server's repositories keep their metadata as groups of one on the server, in their
//! own folders: the directory records each (`r/`, with no group) as it is made, renamed and
//! purged, so that the cluster knows them and their names. No meta node runs a replica of
//! such a repository's group.
//!
//! Every change is one transaction, conditional on the epoch it read and raising it: the
//! directory changes one step at a time, each made from the state it read, and a step made
//! from a stale state fails and is made again from the new one.
//!
//! # The voters
//!
//! Every group, the directory included, has as voters the first [`MAX_VOTERS`] active meta
//! nodes: the first node of each failure domain, by the order they joined in, then the
//! second of each, and so on; the other active meta nodes are its learners. A group keeps
//! its data on at most five voters, spread over as many failure domains as there are.
//!
//! A node that left, and that the directory then forgot, never joins again under its id:
//! it deleted its replicas as it left, and one opened again would be empty, or hold only a
//! part of the log again, while the logs of stale candidates (a node that was down, or cut
//! off, all along) still count it as a voter. It would grant them the votes its old log
//! refused, and one could win without entries that were committed. A machine that comes
//! back joins under a new id, with an empty folder.
//!
//! # A leaving member's replicas
//!
//! A group's record holds its membership as its leader last reported it, and a leader
//! reports only once the group is at its target: the record lags the membership. A node
//! added and then promoted without a report between them is a voter before any record
//! holds it; marked leaving before the report, it finds a record that does not hold it,
//! and that says nothing of whether it is still a voter. Had it deleted its replica then,
//! the group would count a voter with no log, kept down by its mark: it would take one
//! failure fewer, as if a disk were lost.
//!
//! So a leaving node deletes its replica of a group only once it is out of it for good
//! ([`ClusterMap::out_of`]): the group's record does not hold it, and was written after the
//! change that marked it leaving. Each side's revision is its entry's version, the revision
//! of the change that last wrote it, and a leaving member is not written again. Such a
//! record was reported by a leader at its target, from the directory read at the epoch of
//! the report, where the node is leaving: the membership it reports, committed, holds the
//! node neither as a voter nor as a learner. No leader adds a leaving node back, and a
//! leader reports only once an entry of its own term is applied, after which no membership
//! left in the log of an older leader can commit (see [`crate::cluster`]). The leader of a
//! group whose record does not change writes it again for this ([`ClusterMap::report`]),
//! and the directory keeps a leaving member in its own membership until every record is
//! so.
//!
//! A learner's replica deleted early would do no harm: no quorum counts a learner's vote
//! or log. The rule waits for a learner too: from the record alone, a node cannot tell
//! whether a promotion it has not applied yet made it a voter.
//!
//! The revisions are the entries' versions, which every directory keeps: a directory
//! written before the rule reads as it is, and a record older than a leaving mark is
//! written again by its leader. While the meta nodes are upgraded one by one, a node of the
//! older code keeps the older rule, and a leader of the older code does not write again a
//! record that does not change: a leaving node of the newer code waits for a leader of the
//! newer code. A directory led by the older code may forget it first: its replicas then
//! stay on its disk, which serves no cluster again (a node forgotten never joins again
//! under its id).
//!
//! # Why a crash at any point is safe
//!
//! - A change is a transaction of the directory's log: applied whole or not at all.
//! - A group is made in the directory before any replica of it exists: its first voters are
//!   written there, fixed, and every replica that starts as one of them writes the same
//!   first entry. A crash before the directory's entry is durable leaves no group; after,
//!   each meta node makes its replica when it applies the entry (see
//!   [`crate::cluster`]).
//! - A group is removed by writing its tombstone `x/<group>`: replicas are deleted only
//!   once a node applied it. A node whose directory went back to an older state after a
//!   power cut sees no tombstone it did not have then, and deletes nothing it should keep.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Bound;

use urd_meta::{Cond, Entry, Key, KeyRange, Txn, Write};

use crate::codec::{self, Reader};
use crate::links::GroupId;
use crate::node::{NodeInfo, Roles};

/// The id of the directory's own group.
pub const DIRECTORY: GroupId = 0;

/// The most voters of a group.
pub const MAX_VOTERS: usize = 5;

const EPOCH: &[u8] = b"c/epoch";
const MEMBER: &[u8] = b"c/m/";
const NEXT: &[u8] = b"c/next";
const GROUP: &[u8] = b"g/";
const REPO: &[u8] = b"r/";
const REMOVED: &[u8] = b"x/";
const FORGOTTEN: &[u8] = b"c/f/";
const REVOKED: &[u8] = b"c/r/";

/// The prefix of the registry's keys: those the servers write for their repositories,
/// users and revoked tokens, no part of the map.
pub const REGISTRY: &[u8] = b"a/";

/// The keys the map is read from: every key of the directory from `c/` on, which leaves
/// out the registry's ([`REGISTRY`]), sorted before them.
pub fn map_range() -> KeyRange {
    KeyRange::new(Bound::Included(b"c/".to_vec()), Bound::Unbounded)
}

/// A member of a cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Its address and roles.
    pub info: NodeInfo,
    /// Its failure domain: nodes that may fail together, as the machines of a rack.
    pub domain: String,
    /// The epoch it joined at: the order of the members.
    pub joined: u64,
    /// Whether it is leaving: removed from every group, then from the directory, then
    /// forgotten.
    pub leaving: bool,
    /// The revision of the directory's change that last wrote it, as its entry says; 0 in
    /// a member not read from a directory. A leaving member is not written again until it
    /// is forgotten: in one, it is the change that marked it leaving.
    pub written: u64,
}

impl Member {
    /// A member that joins, with `info`, in the failure domain `domain`.
    pub fn new(info: NodeInfo, domain: impl Into<String>) -> Self {
        Self {
            info,
            domain: domain.into(),
            joined: 0,
            leaving: false,
            written: 0,
        }
    }

    fn is_active_meta(&self) -> bool {
        !self.leaving && self.info.roles.contains(Roles::META)
    }
}

/// A group, as the directory records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupRecord {
    /// The repository whose metadata it holds.
    pub repo: Vec<u8>,
    /// Its first voters: fixed, the membership every first replica writes.
    pub first: BTreeMap<u64, NodeInfo>,
    /// Its voters, as its leader last reported them.
    pub voters: BTreeSet<u64>,
    /// Its learners, as its leader last reported them.
    pub learners: BTreeSet<u64>,
    /// The revision of the directory's change that last wrote it, as its entry says: the
    /// change that made the group, or its leader's last report; 0 in a record not read from
    /// a directory.
    pub written: u64,
}

impl GroupRecord {
    /// Whether the group holds `node`, as a voter or a learner.
    pub fn holds(&self, node: u64) -> bool {
        self.voters.contains(&node) || self.learners.contains(&node)
    }
}

/// A repository whose metadata is a group of one on the server that holds it, as the
/// directory records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRepo {
    /// The node of the server that holds it.
    pub holder: u64,
    /// Its name.
    pub name: Vec<u8>,
}

/// The directory's state, as read from a replica.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterMap {
    /// The epoch; 0 before the first change.
    pub epoch: u64,
    /// The version of the epoch's key, for the condition of the next change.
    pub(crate) epoch_version: Option<u64>,
    /// The members, by node id.
    pub members: BTreeMap<u64, Member>,
    /// The groups, by id.
    pub groups: BTreeMap<GroupId, GroupRecord>,
    /// The group of each repository.
    pub repos: BTreeMap<Vec<u8>, GroupId>,
    /// The groups removed.
    pub removed: BTreeSet<GroupId>,
    /// The members forgotten: they never join again under their id.
    pub forgotten: BTreeSet<u64>,
    /// The nodes removed, each with the serials of the certificates revoked with it: every
    /// certificate that names such a node is refused.
    pub revoked: BTreeMap<u64, BTreeSet<Vec<u8>>>,
    /// The repositories held by a server, each a group of one there, by repository.
    pub held: BTreeMap<Vec<u8>, HeldRepo>,
    /// The next group id.
    pub next_group: GroupId,
    /// The revision of the replica the map was read from.
    pub revision: u64,
}

impl Default for ClusterMap {
    /// The directory before its first change: no member, no group.
    fn default() -> Self {
        Self {
            epoch: 0,
            epoch_version: None,
            members: BTreeMap::new(),
            groups: BTreeMap::new(),
            repos: BTreeMap::new(),
            removed: BTreeSet::new(),
            forgotten: BTreeSet::new(),
            revoked: BTreeMap::new(),
            held: BTreeMap::new(),
            next_group: DIRECTORY + 1,
            revision: 0,
        }
    }
}

impl ClusterMap {
    /// Reads the map from the entries of a directory's store, at `revision`.
    ///
    /// # Errors
    ///
    /// If an entry is not as the directory writes it.
    pub fn decode(revision: u64, entries: &[(Key, Entry)]) -> io::Result<Self> {
        let mut map = Self {
            revision,
            ..Self::default()
        };
        for (key, entry) in entries {
            map.decode_entry(key, entry)?;
        }
        Ok(map)
    }

    fn decode_entry(&mut self, key: &[u8], entry: &Entry) -> io::Result<()> {
        let value = &entry.value;
        if key == EPOCH {
            self.epoch = u64_of(value)?;
            self.epoch_version = Some(entry.version);
        } else if key == NEXT {
            self.next_group = u64_of(value)?;
        } else if let Some(id) = key.strip_prefix(MEMBER) {
            let member = decode_member(value)?;
            let written = entry.version;
            self.members
                .insert(id_of(id)?, Member { written, ..member });
        } else if let Some(id) = key.strip_prefix(GROUP) {
            let record = decode_group(value)?;
            let written = entry.version;
            self.groups
                .insert(id_of(id)?, GroupRecord { written, ..record });
        } else if let Some(repo) = key.strip_prefix(REPO) {
            match decode_repo(value)? {
                Ok(group) => self.repos.insert(repo.to_vec(), group).map(drop),
                Err(held) => self.held.insert(repo.to_vec(), held).map(drop),
            };
        } else if let Some(id) = key.strip_prefix(REMOVED) {
            self.removed.insert(id_of(id)?);
        } else if let Some(id) = key.strip_prefix(FORGOTTEN) {
            self.forgotten.insert(id_of(id)?);
        } else if let Some(id) = key.strip_prefix(REVOKED) {
            self.revoked.insert(id_of(id)?, decode_serials(value)?);
        } else if key.starts_with(REGISTRY) {
            // The servers' registry: read by them, not by the map.
        } else {
            return Err(codec::corrupt("a key the directory does not write"));
        }
        Ok(())
    }

    /// The active meta members, in the order that ranks them for the votes: the first of
    /// each failure domain by the order they joined in, then the second of each, and so on.
    pub fn ranked(&self) -> Vec<u64> {
        let mut by_domain: BTreeMap<&str, Vec<(u64, u64)>> = BTreeMap::new();
        for (&id, member) in &self.members {
            if member.is_active_meta() {
                let domain = by_domain.entry(member.domain.as_str()).or_default();
                domain.push((member.joined, id));
            }
        }
        let mut ranked: Vec<(usize, u64, u64)> = Vec::new();
        for members in by_domain.values_mut() {
            members.sort_unstable();
            let ranks = members.iter().enumerate();
            ranked.extend(ranks.map(|(rank, &(joined, id))| (rank, joined, id)));
        }
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, _, id)| id).collect()
    }

    /// The voters every group should have: the first [`MAX_VOTERS`] of
    /// [`ClusterMap::ranked`].
    pub fn voters(&self) -> BTreeSet<u64> {
        self.ranked().into_iter().take(MAX_VOTERS).collect()
    }

    /// The learners every group should have: the other active meta members.
    pub fn learners(&self) -> BTreeSet<u64> {
        self.ranked().into_iter().skip(MAX_VOTERS).collect()
    }

    /// The address and roles of `node`, if a member.
    pub fn info(&self, node: u64) -> Option<&NodeInfo> {
        self.members.get(&node).map(|member| &member.info)
    }

    /// The condition of a change made from this state, and the write that raises the
    /// epoch.
    fn step(&self) -> (Cond, Write) {
        let condition = match self.epoch_version {
            Some(version) => Cond::VersionEq(EPOCH.to_vec(), version),
            None => Cond::Absent(EPOCH.to_vec()),
        };
        let raise = Write::Put(EPOCH.to_vec(), (self.epoch + 1).to_le_bytes().to_vec());
        (condition, raise)
    }

    /// The change that adds `member` as `node`, joining at the next epoch: `None` if it is
    /// a member already, with the same address and roles, if it was forgotten or removed (a
    /// node that left never joins again under its id), or if the cluster has no member yet
    /// (its founders come first).
    pub fn join(&self, node: u64, member: &Member) -> Option<Txn> {
        if self.members.is_empty() || self.left(node) {
            return None;
        }
        if let Some(known) = self.members.get(&node)
            && (known.info == member.info || known.leaving)
        {
            return None;
        }
        let joined = self
            .members
            .get(&node)
            .map_or(self.epoch + 1, |known| known.joined);
        let member = Member {
            joined,
            leaving: false,
            ..member.clone()
        };
        let (condition, raise) = self.step();
        let put = Write::Put(member_key(node), encode_member(&member));
        Some(Txn::new(vec![condition], vec![raise, put]))
    }

    /// The change that marks `node` as leaving: `None` if it is not a member, or leaving
    /// already.
    pub fn leave(&self, node: u64) -> Option<Txn> {
        let member = self.members.get(&node).filter(|member| !member.leaving)?;
        let leaving = Member {
            leaving: true,
            ..member.clone()
        };
        let (condition, raise) = self.step();
        let put = Write::Put(member_key(node), encode_member(&leaving));
        Some(Txn::new(vec![condition], vec![raise, put]))
    }

    /// The change that forgets `node`, a member that left every group and the directory,
    /// for ever.
    pub fn forget(&self, node: u64) -> Option<Txn> {
        self.members.get(&node).filter(|member| member.leaving)?;
        let (condition, raise) = self.step();
        let writes = vec![
            raise,
            Write::Delete(member_key(node)),
            Write::Put(forgotten_key(node), vec![1]),
        ];
        Some(Txn::new(vec![condition], writes))
    }

    /// The group of `repo`, and the change that makes it if it has none, with the voters
    /// of [`ClusterMap::voters`] as its first voters: `None` while the cluster has no
    /// voter, before its founders are written.
    pub fn make_group(&self, repo: &[u8]) -> Option<(GroupId, Option<Txn>)> {
        if let Some(&group) = self.repos.get(repo) {
            return Some((group, None));
        }
        if self.voters().is_empty() {
            return None;
        }
        let group = self.next_group;
        let first: BTreeMap<u64, NodeInfo> = self
            .voters()
            .into_iter()
            .filter_map(|id| Some((id, self.info(id)?.clone())))
            .collect();
        let record = GroupRecord {
            repo: repo.to_vec(),
            voters: first.keys().copied().collect(),
            learners: BTreeSet::new(),
            first,
            written: 0,
        };
        let (condition, raise) = self.step();
        let writes = vec![
            raise,
            Write::Put(NEXT.to_vec(), (group + 1).to_le_bytes().to_vec()),
            Write::Put(group_key(group), encode_group(&record)),
            Write::Put(repo_key(repo), group.to_le_bytes().to_vec()),
        ];
        Some((group, Some(Txn::new(vec![condition], writes))))
    }

    /// The change that removes the group of `repo`: `None` if it has none.
    pub fn remove_group(&self, repo: &[u8]) -> Option<Txn> {
        let &group = self.repos.get(repo)?;
        let (condition, raise) = self.step();
        let writes = vec![
            raise,
            Write::Delete(repo_key(repo)),
            Write::Delete(group_key(group)),
            Write::Put(removed_key(group), vec![1]),
        ];
        Some(Txn::new(vec![condition], writes))
    }

    /// The change that records the voters and learners of `group`, as its leader reports
    /// them: `None` if the directory has them already, and the record was written after
    /// every leaving member they do not hold was marked leaving (see [`Self::out_of`]); or
    /// if the directory no longer lists the group.
    pub fn report(
        &self,
        group: GroupId,
        voters: &BTreeSet<u64>,
        learners: &BTreeSet<u64>,
    ) -> Option<Txn> {
        let record = self.groups.get(&group)?;
        let unsettled = self.members.iter().any(|(id, member)| {
            member.leaving
                && !voters.contains(id)
                && !learners.contains(id)
                && record.written <= member.written
        });
        if &record.voters == voters && &record.learners == learners && !unsettled {
            return None;
        }
        let record = GroupRecord {
            voters: voters.clone(),
            learners: learners.clone(),
            ..record.clone()
        };
        let (condition, raise) = self.step();
        let put = Write::Put(group_key(group), encode_group(&record));
        Some(Txn::new(vec![condition], vec![raise, put]))
    }

    /// Whether `node` left the cluster once: forgotten, or removed. It never joins again
    /// under its id.
    pub fn left(&self, node: u64) -> bool {
        self.forgotten.contains(&node) || self.revoked.contains_key(&node)
    }

    /// Whether `node`, a leaving member, is out of `group` for good: the group's record,
    /// written after the node was marked leaving, does not hold it. See
    /// [the module documentation](self) for why an older record does not tell.
    pub fn out_of(&self, group: GroupId, node: u64) -> bool {
        let (Some(member), Some(record)) = (self.members.get(&node), self.groups.get(&group))
        else {
            return false;
        };
        member.leaving && !record.holds(node) && record.written > member.written
    }

    /// The change that removes `node` from the cluster: written in the list of nodes
    /// removed with the serials `serials` of its certificates, and marked leaving if it is a
    /// member, so that the leaders remove it from every group, the directory last, and the
    /// directory then forgets it. `None` if it is removed already with these serials, and
    /// leaving or no member.
    pub fn remove_node(&self, node: u64, serials: &BTreeSet<Vec<u8>>) -> Option<Txn> {
        let known = self.revoked.get(&node);
        let mut all = known.cloned().unwrap_or_default();
        all.extend(serials.iter().cloned());
        let member = self.members.get(&node).filter(|member| !member.leaving);
        if known == Some(&all) && member.is_none() {
            return None;
        }
        let (condition, raise) = self.step();
        let mut writes = vec![raise, Write::Put(revoked_key(node), encode_serials(&all))];
        if let Some(member) = member {
            let leaving = Member {
                leaving: true,
                ..member.clone()
            };
            writes.push(Write::Put(member_key(node), encode_member(&leaving)));
        }
        Some(Txn::new(vec![condition], writes))
    }

    /// The change that records `repo`, named `name`, as held by the server of `holder`, a
    /// group of one there: `None` if the directory has it so, or gives it a group of the
    /// cluster.
    pub fn hold_repo(&self, repo: &[u8], holder: u64, name: &[u8]) -> Option<Txn> {
        let held = HeldRepo {
            holder,
            name: name.to_vec(),
        };
        if self.repos.contains_key(repo) || self.held.get(repo) == Some(&held) {
            return None;
        }
        let (condition, raise) = self.step();
        let put = Write::Put(repo_key(repo), encode_held(&held));
        Some(Txn::new(vec![condition], vec![raise, put]))
    }

    /// The change that forgets `repo`, held by a server, once purged: `None` if the
    /// directory does not record it as held.
    pub fn drop_repo(&self, repo: &[u8]) -> Option<Txn> {
        self.held.get(repo)?;
        let (condition, raise) = self.step();
        Some(Txn::new(
            vec![condition],
            vec![raise, Write::Delete(repo_key(repo))],
        ))
    }

    /// The change that writes the founders of a new cluster, each joining in the order of
    /// its id: `None` once the directory has a member.
    pub fn found(&self, founders: &BTreeMap<u64, Member>) -> Option<Txn> {
        if !self.members.is_empty() || founders.is_empty() {
            return None;
        }
        let (condition, raise) = self.step();
        let mut writes = vec![raise];
        for (joined, (&id, member)) in (1..).zip(founders) {
            let member = Member {
                joined,
                leaving: false,
                ..member.clone()
            };
            writes.push(Write::Put(member_key(id), encode_member(&member)));
        }
        Some(Txn::new(vec![condition], writes))
    }
}

fn member_key(node: u64) -> Key {
    [MEMBER, &node.to_be_bytes()].concat()
}

fn group_key(group: GroupId) -> Key {
    [GROUP, &group.to_be_bytes()].concat()
}

fn repo_key(repo: &[u8]) -> Key {
    [REPO, repo].concat()
}

fn removed_key(group: GroupId) -> Key {
    [REMOVED, &group.to_be_bytes()].concat()
}

fn forgotten_key(node: u64) -> Key {
    [FORGOTTEN, &node.to_be_bytes()].concat()
}

fn revoked_key(node: u64) -> Key {
    [REVOKED, &node.to_be_bytes()].concat()
}

/// The value of `r/<repository>`: its group, or, if it has none, the server that holds it.
fn decode_repo(bytes: &[u8]) -> io::Result<Result<GroupId, HeldRepo>> {
    if bytes.len() == 8 {
        return u64_of(bytes).map(Ok);
    }
    let mut reader = Reader::new(bytes);
    if reader.u64()? != 0 {
        return Err(codec::corrupt("a repository with a group and a holder"));
    }
    let holder = reader.u64()?;
    let name = reader.bytes()?;
    reader.end()?;
    Ok(Err(HeldRepo { holder, name }))
}

fn encode_held(held: &HeldRepo) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&held.holder.to_le_bytes());
    codec::put_bytes(&mut out, &held.name);
    out
}

fn encode_serials(serials: &BTreeSet<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    codec::put_count(&mut out, serials.len());
    for serial in serials {
        codec::put_bytes(&mut out, serial);
    }
    out
}

fn decode_serials(bytes: &[u8]) -> io::Result<BTreeSet<Vec<u8>>> {
    let mut reader = Reader::new(bytes);
    let count = reader.u32()?;
    let serials = (0..count)
        .map(|_| reader.bytes())
        .collect::<io::Result<_>>()?;
    reader.end()?;
    Ok(serials)
}

fn id_of(bytes: &[u8]) -> io::Result<u64> {
    let bytes: [u8; 8] = bytes
        .try_into()
        .map_err(|_| codec::corrupt("an id that is not 8 bytes"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn u64_of(bytes: &[u8]) -> io::Result<u64> {
    let bytes: [u8; 8] = bytes
        .try_into()
        .map_err(|_| codec::corrupt("a number that is not 8 bytes"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn encode_member(member: &Member) -> Vec<u8> {
    let mut out = Vec::new();
    codec::put_node(&mut out, &member.info);
    codec::put_bytes(&mut out, member.domain.as_bytes());
    out.extend_from_slice(&member.joined.to_le_bytes());
    out.push(u8::from(member.leaving));
    out
}

fn decode_member(bytes: &[u8]) -> io::Result<Member> {
    let mut reader = Reader::new(bytes);
    let info = codec::node(&mut reader)?;
    let domain = String::from_utf8(reader.bytes()?)
        .map_err(|_| codec::corrupt("a failure domain that is not UTF-8"))?;
    let joined = reader.u64()?;
    let leaving = match reader.u8()? {
        0 => false,
        1 => true,
        _ => return Err(codec::corrupt("a member's state")),
    };
    reader.end()?;
    Ok(Member {
        info,
        domain,
        joined,
        leaving,
        written: 0,
    })
}

fn put_ids(out: &mut Vec<u8>, ids: &BTreeSet<u64>) {
    codec::put_count(out, ids.len());
    for id in ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
}

fn ids(reader: &mut Reader<'_>) -> io::Result<BTreeSet<u64>> {
    let count = reader.u32()?;
    (0..count).map(|_| reader.u64()).collect()
}

fn encode_group(record: &GroupRecord) -> Vec<u8> {
    let mut out = Vec::new();
    codec::put_bytes(&mut out, &record.repo);
    codec::put_count(&mut out, record.first.len());
    for (id, info) in &record.first {
        out.extend_from_slice(&id.to_le_bytes());
        codec::put_node(&mut out, info);
    }
    put_ids(&mut out, &record.voters);
    put_ids(&mut out, &record.learners);
    out
}

fn decode_group(bytes: &[u8]) -> io::Result<GroupRecord> {
    let mut reader = Reader::new(bytes);
    let repo = reader.bytes()?;
    let count = reader.u32()?;
    let mut first = BTreeMap::new();
    for _ in 0..count {
        let id = reader.u64()?;
        first.insert(id, codec::node(&mut reader)?);
    }
    let voters = ids(&mut reader)?;
    let learners = ids(&mut reader)?;
    reader.end()?;
    Ok(GroupRecord {
        repo,
        first,
        voters,
        learners,
        written: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(domain: &str) -> Member {
        Member::new(NodeInfo::new("n", Roles::META), domain)
    }

    fn map_of(members: &[(u64, &str, u64)]) -> ClusterMap {
        let mut map = ClusterMap::default();
        for &(id, domain, joined) in members {
            let member = Member {
                joined,
                ..member(domain)
            };
            map.members.insert(id, member);
        }
        map
    }

    #[test]
    fn voters_are_spread_over_failure_domains_then_by_joining_order() {
        let map = map_of(&[
            (1, "a", 1),
            (2, "a", 2),
            (3, "a", 3),
            (4, "b", 4),
            (5, "c", 5),
            (6, "a", 6),
            (7, "b", 7),
        ]);
        assert_eq!(map.ranked(), vec![1, 4, 5, 2, 7, 3, 6]);
        assert_eq!(map.voters(), BTreeSet::from([1, 2, 4, 5, 7]));
        assert_eq!(map.learners(), BTreeSet::from([3, 6]));
    }

    #[test]
    fn leaving_members_and_nodes_without_the_meta_role_have_no_vote() {
        let mut map = map_of(&[(1, "a", 1), (2, "a", 2), (3, "b", 3)]);
        map.members.get_mut(&2).unwrap().leaving = true;
        map.members.get_mut(&3).unwrap().info.roles = Roles::STORE;
        assert_eq!(map.ranked(), vec![1]);
    }

    #[test]
    fn nothing_but_the_founders_is_written_before_the_cluster_has_a_member() {
        let empty = ClusterMap::default();
        assert!(empty.make_group(b"repo").is_none());
        assert!(empty.join(7, &member("a")).is_none());
        let founders = BTreeMap::from([(1, member("a")), (2, member("b"))]);
        assert!(empty.found(&founders).is_some());
        let founded = map_of(&[(1, "a", 1), (2, "b", 2)]);
        assert!(founded.found(&founders).is_none());
        let (group, txn) = founded.make_group(b"repo").unwrap();
        assert_eq!(group, founded.next_group);
        assert!(txn.is_some());
    }

    #[test]
    fn members_and_groups_read_back_as_written() {
        let original = Member {
            joined: 9,
            leaving: true,
            ..Member::new(NodeInfo::new("10.0.0.1:7700", Roles::ALL), "rack 2")
        };
        assert_eq!(decode_member(&encode_member(&original)).unwrap(), original);
        let record = GroupRecord {
            repo: b"repo".to_vec(),
            first: BTreeMap::from([(1, NodeInfo::new("a", Roles::META))]),
            voters: BTreeSet::from([1, 2]),
            learners: BTreeSet::from([3]),
            written: 0,
        };
        assert_eq!(decode_group(&encode_group(&record)).unwrap(), record);
    }

    /// Applies `txn`'s puts and deletes to `entries`, as a store would, at the revision
    /// after the last (every change writes the epoch), and reads the map.
    fn applied(entries: &mut BTreeMap<Key, Entry>, txn: &Txn) -> ClusterMap {
        let version = entries
            .values()
            .map(|entry| entry.version)
            .max()
            .unwrap_or(0)
            + 1;
        for write in &txn.writes {
            match write {
                Write::Put(key, value) => {
                    let value = value.clone();
                    drop(entries.insert(key.clone(), Entry { value, version }));
                }
                Write::Delete(key) => drop(entries.remove(key)),
                Write::Append { .. } => unreachable!("the directory appends nothing"),
            }
        }
        let read: Vec<(Key, Entry)> = entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect();
        ClusterMap::decode(version, &read).unwrap()
    }

    /// A node promoted in a group, then marked leaving before the group's leader reported
    /// it: the record, which does not hold it, is older than its mark, and it is not out of
    /// the group until the leader writes the record again, even unchanged.
    #[test]
    fn a_leaving_node_is_out_of_a_group_only_by_a_record_written_after_its_mark() {
        let mut entries = BTreeMap::new();
        let founders = BTreeMap::from([(1, member("a")), (2, member("b"))]);
        let map = applied(
            &mut entries,
            &ClusterMap::default().found(&founders).unwrap(),
        );
        let (group, txn) = map.make_group(b"repo").unwrap();
        let map = applied(&mut entries, &txn.unwrap());
        let map = applied(&mut entries, &map.join(3, &member("c")).unwrap());
        let map = applied(&mut entries, &map.leave(3).unwrap());
        assert!(!map.groups[&group].holds(3));
        assert!(!map.out_of(group, 3), "out by a record older than its mark");
        let (voters, learners) = (BTreeSet::from([1, 2]), BTreeSet::new());
        let again = map.report(group, &voters, &learners);
        let map = applied(&mut entries, &again.expect("the record written again"));
        assert!(map.out_of(group, 3));
        assert!(!map.out_of(group, 1), "a member that is not leaving");
        assert!(map.report(group, &voters, &learners).is_none());
        let held = BTreeSet::from([3]);
        let map = applied(&mut entries, &map.report(group, &voters, &held).unwrap());
        assert!(!map.out_of(group, 3), "a record that holds it");
    }

    #[test]
    fn a_node_removed_is_refused_at_its_join_with_its_serials_kept() {
        let mut entries = BTreeMap::new();
        let founders = BTreeMap::from([(1, member("a")), (2, member("b"))]);
        let map = applied(
            &mut entries,
            &ClusterMap::default().found(&founders).unwrap(),
        );
        let serials = BTreeSet::from([vec![1, 2, 3]]);
        let map = applied(&mut entries, &map.remove_node(2, &serials).unwrap());
        assert!(map.members[&2].leaving);
        assert_eq!(map.revoked[&2], serials);
        assert!(map.left(2));
        assert!(map.remove_node(2, &serials).is_none(), "removed twice");
        assert!(
            map.join(2, &member("b")).is_none(),
            "a node removed joined again"
        );
        let more = BTreeSet::from([vec![4]]);
        let map = applied(&mut entries, &map.remove_node(2, &more).unwrap());
        assert_eq!(map.revoked[&2], BTreeSet::from([vec![1, 2, 3], vec![4]]));
        // A node the cluster never had is refused from the first.
        let map = applied(&mut entries, &map.remove_node(9, &more).unwrap());
        assert!(map.join(9, &member("c")).is_none());
        assert!(!map.members.contains_key(&9));
    }

    #[test]
    fn the_entries_of_the_registry_are_no_part_of_the_map() {
        let mut entries = BTreeMap::new();
        let founders = BTreeMap::from([(1, member("a"))]);
        let map = applied(
            &mut entries,
            &ClusterMap::default().found(&founders).unwrap(),
        );
        let put = |key: &[u8]| Write::Put(key.to_vec(), b"whatever the servers write".to_vec());
        let registry = Txn::new(
            Vec::new(),
            vec![put(b"a/u/ada"), put(b"a/n/web"), put(b"a/")],
        );
        let read = applied(&mut entries, &registry);
        assert_eq!(
            ClusterMap {
                revision: map.revision,
                ..read
            },
            map
        );
        let range = map_range();
        for key in [
            &b"c/epoch"[..],
            b"c/m/1",
            b"g/1",
            b"r/id",
            b"x/1",
            b"c/next",
        ] {
            assert!(range.contains(key), "{key:?}");
        }
        for key in [&b"a/"[..], b"a/u/ada", b"a/n/\xff\xff"] {
            assert!(!range.contains(key), "{key:?}");
            assert!(KeyRange::prefix(REGISTRY).contains(key), "{key:?}");
        }
    }

    #[test]
    fn a_repository_held_by_a_server_is_recorded_renamed_and_dropped() {
        let mut entries = BTreeMap::new();
        let founders = BTreeMap::from([(1, member("a"))]);
        let map = applied(
            &mut entries,
            &ClusterMap::default().found(&founders).unwrap(),
        );
        let map = applied(&mut entries, &map.hold_repo(b"id", 1, b"one").unwrap());
        let held = HeldRepo {
            holder: 1,
            name: b"one".to_vec(),
        };
        assert_eq!(map.held.get(b"id".as_slice()), Some(&held));
        assert!(map.repos.is_empty() && map.groups.is_empty());
        assert!(map.hold_repo(b"id", 1, b"one").is_none());
        let map = applied(&mut entries, &map.hold_repo(b"id", 1, b"two").unwrap());
        assert_eq!(map.held[b"id".as_slice()].name, b"two");
        let map = applied(&mut entries, &map.drop_repo(b"id").unwrap());
        assert!(map.held.is_empty());
        assert!(map.drop_repo(b"id").is_none());
        // A repository with a group of the cluster is not recorded as held.
        let (_, made) = map.make_group(b"other").unwrap();
        let map = applied(&mut entries, &made.unwrap());
        assert!(map.hold_repo(b"other", 1, b"other").is_none());
    }
}
