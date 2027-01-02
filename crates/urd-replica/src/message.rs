//! The messages of the store service, `urd.store.v1.Store`: what a caller asks a store node,
//! and what it answers.
//!
//! Each request names one repository by its key. Objects travel in frames
//! ([`urd_types::frame`]), as a store node keeps them, so that a node sends what it holds
//! without reading it, and the caller checks it. A write is answered once durable on the
//! node, never before.

use std::sync::Arc;

use urd_store::{BubbleId, Namespace, Put, RegionId, SetOnce, StoreError};
use urd_types::Hash;

use crate::RepoKey;
use crate::digest::{Node, Short};
use crate::entropy::Metrics;
use crate::held::Held;
use crate::map::NodeId;

/// A set two store nodes compare in a round of anti-entropy (see [`crate::entropy`]): the
/// objects of a namespace of a repository, or its records.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Set {
    /// The objects of a namespace.
    Objects(Namespace),
    /// The records of a namespace: those whose keys start with the prefix of a region's
    /// ([`urd_store::region_records_prefix`]) or a bubble's
    /// ([`urd_store::bubble_records_prefix`]) records; the public namespace's are all the
    /// others.
    Records(Namespace),
}

impl Set {
    /// Its namespace.
    pub fn namespace(&self) -> &Namespace {
        match self {
            Self::Objects(ns) | Self::Records(ns) => ns,
        }
    }
}

/// A set a node holds live, with the root of its tree for the node that asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetRoot {
    /// The repository.
    pub repo: RepoKey,
    /// The set.
    pub set: Set,
    /// The digest of what the node holds of it that the asker owns too.
    pub root: Short,
}

/// What a node holds in leaves of a set, as a [`Request::Ids`] asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listing {
    /// For each leaf asked, in order, the ids of the objects, in order.
    Objects(Vec<Vec<Hash>>),
    /// For each leaf asked, in order, the records: each key with the hash of its value
    /// ([`crate::digest::value_hash`]), in the order of the keys.
    Records(Vec<Vec<(Vec<u8>, Hash)>>),
}

/// What a [`Request::Pull`] asks a node to take from another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// Objects, by their ids.
    Objects(Vec<Hash>),
    /// Records, by their keys, each with the hash of the value to take.
    Records(Vec<(Vec<u8>, Hash)>),
}

/// What a pull did, as a node answers a [`Request::Pull`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pulled {
    /// The objects or records it now holds durably, among those asked.
    pub kept: u64,
    /// The bytes of the frames it kept.
    pub bytes: u64,
    /// Those the other node sent damaged, or not as asked: not kept.
    pub refused: u64,
    /// Objects of a type this version does not know, whole and named by their ids, as a
    /// node of a newer version sends them: not damage, and not kept.
    pub foreign: u64,
    /// Those it did not get: the other node lacked them, did not answer, or the namespace
    /// is not live on either side.
    pub missed: u64,
    /// Records the node holds with another value: left as they are.
    pub disagreements: u64,
    /// The bytes of the messages of the pull, beyond the frames of the objects.
    pub exchanged: u64,
}

impl std::ops::AddAssign for Pulled {
    fn add_assign(&mut self, other: Self) {
        self.kept += other.kept;
        self.bytes += other.bytes;
        self.refused += other.refused;
        self.foreign += other.foreign;
        self.missed += other.missed;
        self.disagreements += other.disagreements;
        self.exchanged += other.exchanged;
    }
}

/// What a caller asks a store node.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Request {
    /// Keeps each object of `frames` in the namespace `ns` of `repo`, each frame checked
    /// against its id by hashing its object before anything is kept. With `hint`, the node
    /// keeps them for that node, one of their owners that could not take them, and hands them
    /// back to it once it answers (see [`crate::node`]). Answered with
    /// [`Response::Put`], once each object is durable.
    Put {
        /// The repository.
        repo: RepoKey,
        /// The namespace.
        ns: Namespace,
        /// The frames, each of one object: shared, as a writer sends the same frame to each
        /// owner.
        frames: Vec<Arc<[u8]>>,
        /// The owner the node keeps them for, if it is not one.
        hint: Option<NodeId>,
    },
    /// The frame of each object `ids` in the namespace `ns` of `repo`, as the node keeps it:
    /// `Get` of one id is `GetMany` of one. Answered with [`Response::Frames`].
    Get {
        /// The repository.
        repo: RepoKey,
        /// The namespace.
        ns: Namespace,
        /// The ids of the objects.
        ids: Vec<Hash>,
    },
    /// Whether the node holds each object `ids` in the namespace `ns` of `repo`: `Has` of one
    /// id is `HasMany` of one. Answered with [`Response::Held`].
    Has {
        /// The repository.
        repo: RepoKey,
        /// The namespace.
        ns: Namespace,
        /// The ids of the objects.
        ids: Vec<Hash>,
    },
    /// Sets each record once, in the order given, provisional or committed (see
    /// [`crate::held`]): many in each transaction, each transaction committed durably after
    /// the one before, so that a record is durable only with every record before it.
    /// Records go to their owners alone, never with a hint (see
    /// [Records](crate::replicated#records)). Answered with [`Response::Set`], once durable.
    SetRecords {
        /// The repository.
        repo: RepoKey,
        /// The records, `(key, value)`.
        records: Vec<(Vec<u8>, Vec<u8>)>,
        /// Whether they are set provisional: the first step of a write.
        provisional: bool,
    },
    /// The value of each record `keys`, with whether it is provisional. Answered with
    /// [`Response::Records`].
    GetRecords {
        /// The repository.
        repo: RepoKey,
        /// The keys.
        keys: Vec<Vec<u8>>,
    },
    /// Drops the namespace of a region, whole: its objects and its records. Answered with
    /// [`Response::Done`].
    DropRegion {
        /// The repository.
        repo: RepoKey,
        /// The region.
        region: RegionId,
    },
    /// The regions whose namespaces hold something on the node. Answered with
    /// [`Response::Regions`].
    RegionsHeld {
        /// The repository.
        repo: RepoKey,
    },
    /// Makes ready the store of a bubble. Answered with [`Response::Done`].
    MakeBubble {
        /// The repository.
        repo: RepoKey,
        /// The bubble.
        bubble: BubbleId,
    },
    /// Opens ahead the stores of bubbles. Answered with [`Response::Done`].
    OpenBubbles {
        /// The repository.
        repo: RepoKey,
        /// The bubbles.
        bubbles: Vec<BubbleId>,
    },
    /// Puts bubbles in the trash. Answered with [`Response::Done`].
    DropBubbles {
        /// The repository.
        repo: RepoKey,
        /// The bubbles.
        bubbles: Vec<BubbleId>,
    },
    /// Brings a bubble back from the trash. Answered with [`Response::Restored`].
    RestoreBubble {
        /// The repository.
        repo: RepoKey,
        /// The bubble.
        bubble: BubbleId,
    },
    /// Removes bubbles in the trash for good: the namespaces of a bubble, whole. Answered with
    /// [`Response::Done`].
    RemoveBubbles {
        /// The repository.
        repo: RepoKey,
        /// The bubbles.
        bubbles: Vec<BubbleId>,
    },
    /// The bubbles in the trash. Answered with [`Response::Bubbles`].
    BubblesInTrash {
        /// The repository.
        repo: RepoKey,
    },
    /// The bytes the objects of a bubble take on the node. Answered with
    /// [`Response::Bytes`].
    BubbleBytes {
        /// The repository.
        repo: RepoKey,
        /// The bubble.
        bubble: BubbleId,
    },
    /// How many hints the node holds, for each owner, in every repository. Answered with
    /// [`Response::Hints`].
    Hints,
    /// The sets the node holds live, each with the root of its tree for `peer`, the node
    /// that asks: the first step of a round. Answered with [`Response::Sets`].
    Sets {
        /// The node that asks.
        peer: NodeId,
        /// The epoch of the map it computed its digests in: a node of another epoch owns
        /// other objects, and refuses.
        epoch: u64,
    },
    /// The digests of the children of nodes of the tree of a set, for `peer`: each node's
    /// [`FANOUT`](crate::digest::FANOUT) children, left to right, one node after the other.
    /// Answered with [`Response::Digests`].
    Digest {
        /// The repository.
        repo: RepoKey,
        /// The set.
        set: Set,
        /// The node that asks.
        peer: NodeId,
        /// The nodes of the tree, none of them a leaf.
        nodes: Vec<Node>,
    },
    /// What the node holds, that `peer` owns too, in leaves of a set. Answered with
    /// [`Response::Ids`].
    Ids {
        /// The repository.
        repo: RepoKey,
        /// The set.
        set: Set,
        /// The node that asks.
        peer: NodeId,
        /// The leaves.
        leaves: Vec<u16>,
    },
    /// Asks the node to take from `from` what it lacks of a set, as a round found: the
    /// node pulls, checks each object or record, and answers once what it kept is durable.
    /// Nothing is pushed: the node asks `from` for what it takes. Answered with
    /// [`Response::Pulled`].
    Pull {
        /// The repository.
        repo: RepoKey,
        /// The set.
        set: Set,
        /// The node to take them from.
        from: NodeId,
        /// What to take.
        wanted: Wanted,
    },
    /// What the node's anti-entropy did so far. Answered with [`Response::Entropy`].
    Entropy,
    /// Compares each digest the node keeps with one computed again from what it holds.
    /// Answered with [`Response::Audit`].
    Audit,
}

impl Request {
    /// Whether it changes what the node holds.
    pub const fn writes(&self) -> bool {
        matches!(
            self,
            Self::Put { .. }
                | Self::SetRecords { .. }
                | Self::DropRegion { .. }
                | Self::MakeBubble { .. }
                | Self::DropBubbles { .. }
                | Self::RestoreBubble { .. }
                | Self::RemoveBubbles { .. }
                | Self::Pull { .. }
        )
    }

    /// About how many bytes it takes on the wire: its ids, digests, keys and frames, and a
    /// few bytes for each field and element, as a protocol buffer would. For the counts of
    /// what a round exchanges.
    pub fn wire_size(&self) -> usize {
        const FIELD: usize = 2;
        let ns = |ns: &Namespace| FIELD + namespace_size(ns);
        let set = |set: &Set| FIELD + 1 + namespace_size(set.namespace());
        let repo = FIELD + RepoKey::LEN;
        match self {
            Self::Put { ns: n, frames, .. } => {
                repo + ns(n) + frames.iter().map(|f| FIELD + f.len()).sum::<usize>() + 10
            }
            Self::Get { ns: n, ids, .. } | Self::Has { ns: n, ids, .. } => {
                repo + ns(n) + ids.len() * (FIELD + Hash::LEN)
            }
            Self::SetRecords { records, .. } => {
                repo + records
                    .iter()
                    .map(|(k, v)| 3 * FIELD + k.len() + v.len())
                    .sum::<usize>()
            }
            Self::GetRecords { keys, .. } => {
                repo + keys.iter().map(|k| FIELD + k.len()).sum::<usize>()
            }
            Self::Sets { .. } => 2 * (FIELD + 8),
            Self::Digest { set: s, nodes, .. } => repo + set(s) + 10 + nodes.len() * 7,
            Self::Ids { set: s, leaves, .. } => repo + set(s) + 10 + leaves.len() * 3,
            Self::Pull { set: s, wanted, .. } => repo + set(s) + 10 + wanted_size(wanted),
            _ => repo + 80,
        }
    }
}

/// About how many bytes `ns` takes on the wire.
fn namespace_size(ns: &Namespace) -> usize {
    match ns {
        Namespace::Public => 1,
        Namespace::Region(region) => 2 + region.as_str().len(),
        Namespace::Bubble(_) => 2 + BubbleId::LEN,
        Namespace::BubbleRegion(_, region) => 4 + BubbleId::LEN + region.as_str().len(),
    }
}

/// About how many bytes `wanted` takes on the wire.
fn wanted_size(wanted: &Wanted) -> usize {
    match wanted {
        Wanted::Objects(ids) => ids.len() * (2 + Hash::LEN),
        Wanted::Records(keys) => keys.iter().map(|(key, _)| 6 + key.len() + Hash::LEN).sum(),
    }
}

/// What a store node answers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Response {
    /// For each frame of a [`Request::Put`], in order: what the node did, once durable, or
    /// why it refused or failed.
    Put(Vec<Result<Put, StoreError>>),
    /// For each id of a [`Request::Get`], in order: the frame the node holds, `None` if it
    /// holds none, or why it can't read it (a damaged copy among them).
    Frames(Vec<Result<Option<Vec<u8>>, StoreError>>),
    /// For each id of a [`Request::Has`], in order: whether the node holds it.
    Held(Vec<bool>),
    /// For a [`Request::SetRecords`]: what the node did of each record, in order, once
    /// durable, or the first refusal or failure, as
    /// [`set_records`](urd_store::ObjectBackend::set_records) says.
    Set(Result<Vec<SetOnce>, StoreError>),
    /// For each key of a [`Request::GetRecords`], in order: its value and whether it is
    /// provisional, or `None`.
    Records(Vec<Option<Held>>),
    /// The request was done, durably if it writes.
    Done,
    /// The regions a [`Request::RegionsHeld`] asked for.
    Regions(Vec<RegionId>),
    /// Whether a [`Request::RestoreBubble`] brought the bubble back.
    Restored(bool),
    /// The bubbles a [`Request::BubblesInTrash`] asked for.
    Bubbles(Vec<BubbleId>),
    /// The bytes a [`Request::BubbleBytes`] asked for.
    Bytes(u64),
    /// The hints a [`Request::Hints`] asked for: each owner with how many it has, in the
    /// order of their numbers.
    Hints(Vec<(NodeId, u64)>),
    /// The sets a [`Request::Sets`] asked for, in their order.
    Sets(Vec<SetRoot>),
    /// The digests a [`Request::Digest`] asked for: of the children of its nodes, in order.
    Digests(Vec<Short>),
    /// What a [`Request::Ids`] asked for.
    Ids(Listing),
    /// What a [`Request::Pull`] did, once what it kept is durable.
    Pulled(Pulled),
    /// What a [`Request::Entropy`] asked for.
    Entropy(Box<Metrics>),
    /// For a [`Request::Audit`]: each digest that differs from one computed again, said
    /// for the eyes of people; none if all agree.
    Audit(Vec<String>),
    /// The request failed as a whole, or was refused: a store that failed, a namespace in
    /// the trash, a request the node can't read.
    Failed(StoreError),
}

impl Response {
    /// About how many bytes it takes on the wire, as [`Request::wire_size`] counts.
    pub fn wire_size(&self) -> usize {
        const FIELD: usize = 2;
        match self {
            Self::Frames(frames) => frames
                .iter()
                .map(|f| FIELD + f.as_ref().map_or(1, |f| f.as_ref().map_or(1, Vec::len)))
                .sum(),
            Self::Held(held) => held.len() + FIELD,
            Self::Records(values) => values
                .iter()
                .map(|v| FIELD + v.as_ref().map_or(1, |held| held.value.len() + FIELD + 1))
                .sum(),
            Self::Sets(sets) => sets
                .iter()
                .map(|s| 3 * FIELD + RepoKey::LEN + 1 + namespace_size(s.set.namespace()) + 16)
                .sum(),
            Self::Digests(digests) => digests.len() * (FIELD + 16),
            Self::Ids(Listing::Objects(leaves)) => leaves
                .iter()
                .map(|ids| FIELD + ids.len() * (FIELD + Hash::LEN))
                .sum(),
            Self::Ids(Listing::Records(leaves)) => leaves
                .iter()
                .map(|records| {
                    FIELD
                        + records
                            .iter()
                            .map(|(key, _)| 3 * FIELD + key.len() + Hash::LEN)
                            .sum::<usize>()
                })
                .sum(),
            Self::Pulled(_) => 6 * (FIELD + 4),
            _ => 16,
        }
    }
}
