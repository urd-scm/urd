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
use crate::map::NodeId;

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
    /// Sets each record once, in the order given, as
    /// [`set_records`](urd_store::ObjectBackend::set_records) does: many in each transaction,
    /// each transaction committed durably after the one before, so that a record is durable
    /// only with every record before it. With `hint`, for that node, as [`Request::Put`]
    /// says; [`ReplicatedObjects`](crate::ReplicatedObjects) sends records to their owners
    /// alone, with no hint (see [Records](crate::replicated#records)). Answered with
    /// [`Response::Set`], once durable.
    SetRecords {
        /// The repository.
        repo: RepoKey,
        /// The records, `(key, value)`.
        records: Vec<(Vec<u8>, Vec<u8>)>,
        /// The owner the node keeps them for, if it is not one.
        hint: Option<NodeId>,
    },
    /// The value of each record `keys`. Answered with [`Response::Records`].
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
        )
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
    /// For each key of a [`Request::GetRecords`], in order: its value, or `None`.
    Records(Vec<Option<Vec<u8>>>),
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
    /// The request failed as a whole, or was refused: a store that failed, a namespace in
    /// the trash, a request the node can't read.
    Failed(StoreError),
}
