//! A repository's metadata as the state of a replicated group: its transactions agreed on
//! in a log, then applied, in the log's order, to the repository's store.
//!
//! The consensus is Raft, as `openraft` implements it. Each repository is a group of its
//! own; a server alone is a group of one voter, which elects itself and commits an entry
//! once its own log holds it. [`RaftMeta`] is the store of such a group, a
//! [`MetaBackend`](urd_meta::MetaBackend): a transaction is an entry of the log, and its
//! answer is the outcome that applying the entry gave, exactly what a plain store answers.
//!
//! # A cluster
//!
//! In a cluster, each group has up to five voters among the `meta` nodes, and the others
//! as learners; a [`MetaNode`] runs a node's replicas:
//!
//! - its **links** ([`Links`]): one link to each other node, which carries the messages of
//!   every group, each with its group's id, and tells who is at the other end (see the
//!   module [`links`]); messages are bytes (the crate's module `wire`), and snapshots go in
//!   chunks, resumable, a bounded number in flight (the module [`transfer`]);
//! - the **directory** ([`directory`]), the group 0, which every meta node replicates: the
//!   cluster map, with the members and their failure domains, and the list of groups;
//! - the **memberships**, which the leader of each group moves toward the directory's, one
//!   change at a time, through joint consensus (see the module [`cluster`]);
//! - the **reads and writes** of a replica that does not lead, which go to the leader:
//!   linearizable reads by the leader's lease or a read index, writes forwarded once (the
//!   module [`serve`]).
//!
//! A leader is told apart by its term and its node, as openraft does by default: a term
//! may see two leaders, whose entries each carry their node, and the greater one wins
//! the votes of the smaller's. One leader per term and node holds as long as no replica's
//! vote goes back, which the votes' durability ensures.
//!
//! A server alone is a cluster of one ([`MetaNode::alone`]): its directory names it as the
//! one member and voter. Its repositories' groups stay groups of one.
//!
//! # The nodes' addresses
//!
//! A membership names each node with its address and roles ([`NodeInfo`]). A group made
//! before nodes had addresses names its voter with none: its log and its snapshots still
//! read (the module `codec`), and an opening alone with a known address writes it into
//! the membership, once, as an entry of the log, moving no data (see [`RaftMeta::open`]).
//!
//! # On the disk
//!
//! In the store's directory (`meta/` in a repository):
//!
//! | Path | What |
//! |------|------|
//! | `meta.redb` | the store, a [`LocalMeta`](urd_meta::LocalMeta): the state machine. Beside its entries, its table `group` records the last entry applied and the last membership |
//! | `raft/log.redb` | the log, in a `redb` file of its own: entries, the vote, the last entries committed and purged, and the node (see [`LogStore`]) |
//! | `raft/snapshot` | the last snapshot: the whole state at one entry (see the [`snapshot`] module) |
//! | `raft/log.redb.new`, `raft/snapshot.new` | what a crash left of a log or a snapshot being made: removed by the next attempt |
//!
//! A store with no `raft/log.redb` has no group: it is converted in place by its first
//! opening as a group, moving no data (see [`RaftMeta::open`]). A version that knows no
//! group opens the store of a group as a plain store, ignoring `raft/` and the table
//! `group`; it must not write it, or the store would leave its log behind.
//!
//! # The order of durable writes
//!
//! For each transaction:
//!
//! 1. the objects written before it are synced, by the hook of the store above
//!    ([`RaftMeta::set_before_flush`]);
//! 2. its entry is written to the log, in a durable commit shared by the entries appended
//!    together, and only then said durable to openraft;
//! 3. openraft commits it: in a group of one, as soon as its log holds it;
//! 4. it is applied to the store, held back without a sync, **in the same commit as the
//!    store's record of the last entry applied and the membership**;
//! 5. it is answered.
//!
//! The store becomes durable when a snapshot pictures it and when it closes; the log is
//! purged only up to a snapshot, so up to what the store holds durably.
//!
//! # Why a crash anywhere is safe
//!
//! - **Before the entry is durable** (1, 2): it was not answered; it may be lost, whole.
//! - **Between the entry and its apply** (3, 4): it is in the log, after the store's record;
//!   the next opening elects the voter again, which commits what its log holds and applies
//!   it. It was not answered, and is applied once.
//! - **Between the apply and the answer, or after** (4, 5): the store's commit may be lost,
//!   and its record with it, never one without the other. Every entry after the durable
//!   record is still in the log (purged only up to a durable snapshot), and is applied again
//!   from there: each answered transaction is in the state exactly once, with the revision
//!   and the versions it was answered with, as applying is deterministic.
//! - **During a snapshot**: it is written under another name, synced, then renamed into
//!   place; the log is purged only after it returned. An install puts the file in place,
//!   then replaces the store in one durable commit; a crash between makes the next opening
//!   install it again, as the snapshot is ahead of the store.
//! - **During a conversion**: the log is made under another name and renamed into place
//!   once synced. Before that rename is durable, the store has no group and holds what it
//!   held; after, the group has an empty log, and its first opening writes the membership,
//!   once.
//! - **During the writing of a node's address**: it is an entry of the log, as a
//!   transaction is. Before it is durable, the membership names the node with no address,
//!   and the next opening writes it again; after, the membership has it, and nothing is
//!   written again.
//! - **During a membership change, or a change of the directory**: see the modules
//!   [`cluster`] and [`directory`]; each is an entry of a log, and its resumption is read
//!   from the logs and the directory, not from memory.
//!
//! # A failed write
//!
//! A write of the log that fails stops the log in the failing call, before openraft hears
//! of it; openraft then stops too. The entry may or may not be durable: its transaction
//! fails, and nothing written after it reaches the disk. The group's barrier
//! ([`RaftMeta::barrier`]), which writes nothing, fails from then on, as it does once the
//! store stopped or the consensus did: a caller that holds answers back for barriers, as
//! the server does, then gives none until the group is opened again, and the next opening
//! finds the log as the failed write left it.
//!
//! # The runtime
//!
//! openraft runs on tokio's tasks, timers and channels, which the environment of `urd-env`
//! uses as they are and its simulation drives, with its randomness (the election timeouts)
//! drawn from a seed that the environment gives ([`Runtime`]): in the simulation, the same
//! seed runs a group the same way. Its watch channels, its metrics among them, wake their
//! waiters in the order they came, not in the order tokio's would draw at random (the
//! module `watch`). A read that waits for an entry to be applied does not wait on the
//! metrics: one task waits there, and wakes the reads in the order they came.

mod applied;
#[cfg(feature = "bugs")]
mod bug;
#[cfg(feature = "sim")]
pub mod check;
mod clock;
pub mod cluster;
mod codec;
pub mod directory;
mod group;
pub mod links;
mod log;
mod machine;
mod network;
mod node;
pub mod serve;
#[cfg(feature = "sim")]
pub mod sim;
pub mod snapshot;
pub mod transfer;
mod types;
mod watch;
mod wire;

#[cfg(feature = "bugs")]
pub use bug::Bug;
pub use clock::{Instant, Skew};
pub use cluster::{MetaNode, NodeOptions, OnMap};
pub use directory::{ClusterMap, GroupRecord, HeldRepo, Member, Placed, SpaceState};
pub use group::{
    ClusterLinks, GROUP_DIR, GroupOptions, GroupStatus, LEASE_MARGIN, RaftMeta, Start, Timing,
};
pub use links::{GroupId, Inbound, LinkError, Links, NoLinks, Peer};
pub use log::{BeforeFlush, LogStore};
pub use machine::{GroupSnapshot, StateMachine};
pub use network::{PeerLink, Peers, SnapshotSending};
pub use node::{NodeInfo, Roles};
pub use serve::{Stale, WriteError};
pub use types::{
    Entry, GroupTypes, LeaderId, LogId, Membership, Request, Response, Runtime, SnapshotMeta,
    StoredMembership, Vote,
};
