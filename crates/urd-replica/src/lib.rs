//! Objects and set-once records kept on several store nodes.
//!
//! On a single server every object lives once, in the repository's local store. A cluster
//! keeps each object on `R = 3` store nodes, in distinct failure domains, and answers a write
//! once `W = 2` of them have it durably, so that the loss of any one node loses nothing
//! acknowledged. Objects are immutable and named by their hash, and records are set once: two
//! copies never disagree about the bytes behind a key, only about whether they have them. So
//! replication needs no consensus.
//!
//! This crate holds the parts:
//!
//! - [`StoreNode`] ([`node`]): a store node's engine, the local store a server keeps
//!   (`urd-local`), one for each repository, with the hints it keeps for other nodes and
//!   their handoff;
//! - the store service, `urd.store.v1.Store` ([`message`], [`StoreService`]): what a caller
//!   asks a store node, answered once durable;
//! - [`Transport`] ([`transport`]): how a caller reaches store nodes, and the
//!   [`Switchboard`], which carries calls within one process for the tests and the
//!   simulation;
//! - placement ([`place`]): rendezvous hashing of each key over the store nodes of a
//!   [`ClusterMap`] ([`map`]), weighted by capacity, across failure domains;
//! - [`ReplicatedObjects`] ([`replicated`]): an [`ObjectBackend`](urd_store::ObjectBackend)
//!   over the owners of each key, with quorum writes, hinted handoff, hedged reads, read
//!   repair, and records durable in their order.
//!
//! # What "durable" means, for each write
//!
//! | Write | Durable once | Why nothing acknowledged is lost |
//! |---|---|---|
//! | an object, on a node ([`StoreNode::put`]) | its segment is synced | the node answers after the sync |
//! | records, on a node ([`StoreNode::set_records`]) | their transactions are committed durably | in order, each after the one before; provisional or committed ([`held`]) |
//! | a hint, on a node | the objects, then the hint, durable | the hint is written after what it names |
//! | an object, through [`ReplicatedObjects`] | `W` nodes answered it durable | each copy survives any crash; `W − 1` nodes may be lost |
//! | records, through [`ReplicatedObjects`] | each run provisional on `W` owners, then committed on `W`, in order | a run is committed once the one before is; a later writer reads `R − W + 1` owners first |
//! | a handoff ([`StoreNode::hand_off`]) | the owner answered it durable, then the hint is deleted | a crash between leaves the hint, handed again |
//!
//! The module documentation of [`node`] and [`replicated`] gives each step and each crash
//! point.

/// Whether the deliberate bug `$bug` is on, for the field `$field` that holds the bug of a
/// value: always `false` without the feature `bugs`.
#[cfg(feature = "bugs")]
macro_rules! planted {
    ($field:expr, $bug:ident) => {
        $field == Some($crate::Bug::$bug)
    };
}

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
macro_rules! planted {
    ($field:expr, $bug:ident) => {
        false
    };
}

mod bucket;
pub mod digest;
pub mod entropy;
pub mod held;
mod hints;
mod latency;
pub mod map;
pub mod message;
pub mod moving;
pub mod node;
pub mod place;
mod quorum;
mod read;
mod records;
pub mod replicated;
mod repo;
mod round;
mod scrub;
pub mod service;
mod sets;
pub mod spaces;
pub mod transport;
mod write;

pub use entropy::{Entropy, Metrics, Round};
pub use held::{Held, OtherProvisional, other_provisional};
pub use hints::{Handoff, hand_off_every};
pub use map::{ClusterMap, FixedMap, Map, MapError, Member, NodeId, Role};
pub use message::{Request, Response};
pub use moving::Moved;
pub use node::StoreNode;
pub use place::{Key, Placed, Placement};
pub use replicated::{Config, ReplicatedObjects, Written};
pub use repo::{InvalidRepoKey, RepoKey};
pub use scrub::Scrubbed;
pub use service::StoreService;
pub use spaces::{Space, SpaceLog, SpaceState};
pub use transport::{BoardTransport, Cut, Line, Switchboard, Transport, Unreachable, serve};

/// A deliberate bug, for the tests that check that the simulation and the crash trials catch
/// it (feature `bugs`, for tests only).
#[cfg(feature = "bugs")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// A write of an object answers once one copy is durable, not `W`.
    AckAtOne,
    /// A write of an object answers once its first owner has it durably, and goes to the
    /// other owners only later, as to slow owners: a record set after it may be durable on
    /// `W` nodes before its object is.
    PutAnswersEarly,
    /// A handoff deletes its hints before the owner answered, and whatever it answered.
    HintDroppedEarly,
    /// A read answers a copy without hashing it.
    Unverified,
    /// Each run of a call of `set_records` is committed as soon as it is provisional on `W`
    /// owners, not once the run before it is committed.
    RunsAtOnce,
    /// A write that stores an object, or sets a record, leaves the digests as they were.
    DigestNotUpdated,
    /// A pull hands the frames it took to the store without checking their hashes.
    PullUnverified,
    /// A round compares, and pulls into, namespaces that are not live on both nodes.
    Resurrects,
    /// The scrubber counts a damaged copy, and leaves it served and in the digests.
    ScrubKeepsDamaged,
    /// A read asks the owners of the map alone, never those of the maps before it whose
    /// keys are still moving.
    OldOwnersForgotten,
}
