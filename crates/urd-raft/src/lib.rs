//! A repository's metadata as the state of a replicated group: its transactions agreed on
//! in a log, then applied, in the log's order, to the repository's store.
//!
//! The consensus is Raft, as `openraft` implements it. Each repository is a group of its
//! own; a server alone is a group of one voter, which elects itself and commits an entry
//! once its own log holds it. [`RaftMeta`] is the store of such a group, a
//! [`MetaBackend`](urd_meta::MetaBackend): a transaction is an entry of the log, and its
//! answer is the outcome that applying the entry gave, exactly what a plain store answers.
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
//! seed runs a group the same way. A read that waits for an entry to be applied does not
//! wait on openraft's metrics, a watch channel of tokio that wakes its waiters in an order
//! no seed fixes: one task waits there, and wakes the reads in the order they came.

mod applied;
mod codec;
mod group;
mod log;
mod machine;
mod network;
pub mod snapshot;
mod types;

pub use group::{GROUP_DIR, GroupOptions, RaftMeta};
pub use log::{BeforeFlush, LogStore};
pub use machine::{GroupSnapshot, StateMachine};
pub use network::NoPeers;
pub use types::{
    Entry, GroupTypes, LeaderId, LogId, Membership, Request, Response, Runtime, SnapshotMeta,
    StoredMembership, Vote,
};
