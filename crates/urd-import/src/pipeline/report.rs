//! What an import answers: what it did with each commit and each reference, and the time
//! and bytes of each stage.

use std::time::Duration;

use urd_engine::{NoGitTree, Ref, RefName, Tag};
use urd_git::oid::{Kind, Oid};
use urd_types::id::ChangesetId;

use crate::changes::Broken;

/// What an import did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The commits walked, imported, skipped and verified.
    pub commits: Commits,
    /// The commits whose trees git calls broken, imported by the configuration that keeps
    /// going as well as they can be: they can't be verified by their tree's id.
    pub not_verifiable: Vec<NotVerifiable>,
    /// With the configuration that keeps going, the commits whose changesets do not give
    /// their tree's id: those below a broken tree that they keep, and any other. By default
    /// such a commit fails the import instead.
    pub not_verified: Vec<NotVerified>,
    /// What became of each ref chosen, in the order given.
    pub refs: Vec<RefDone>,
    /// What became of each tag chosen, in the order given.
    pub tags: Vec<TagDone>,
    /// The time and bytes of each stage.
    pub stages: Stages,
    /// The readers of the repository of git used at once.
    pub readers: usize,
    /// The commits of a batch.
    pub batch: usize,
    /// The batches made durable.
    pub batches: u64,
    /// The most each part of the import held at once.
    pub held: Held,
}

/// What became of the commits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Commits {
    /// The commits the chosen references reach.
    pub walked: u64,
    /// The commits converted, put and mapped by this import.
    pub imported: u64,
    /// The commits mapped already, by an earlier import of the source: skipped.
    pub skipped: u64,
    /// The commits imported whose changesets give their tree's id.
    pub verified: u64,
}

/// A commit that can't be verified, as its tree is broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotVerifiable {
    /// The commit.
    pub commit: Oid,
    /// What is broken in its tree.
    pub broken: Vec<Broken>,
}

/// A commit whose changeset does not give its tree's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotVerified {
    /// The commit.
    pub commit: Oid,
    /// Its tree.
    pub tree: Oid,
    /// What its changeset gives.
    pub found: Result<Oid, NoGitTree>,
}

/// What became of a ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefDone {
    /// Its name.
    pub name: RefName,
    /// The whole name of the reference of git it follows.
    pub git: Vec<u8>,
    /// What became of it.
    pub outcome: RefOutcome,
}

/// What became of a ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefOutcome {
    /// It was made, at this changeset.
    Made {
        /// Its head.
        at: ChangesetId,
    },
    /// It was there, and moved forward.
    Moved {
        /// Where it was.
        from: ChangesetId,
        /// Where it is.
        to: ChangesetId,
    },
    /// It was there already, at this changeset.
    There {
        /// Its head.
        at: ChangesetId,
    },
    /// It was not made or moved; what was there stays.
    Refused(RefRefused),
}

/// Why a ref was not made or moved.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefRefused {
    /// The reference of git does not come to a commit.
    NotACommit {
        /// What it comes to.
        kind: Kind,
    },
    /// The ref is there and moves only forward, and the commit does not descend from its
    /// head: a branch rewritten at the source.
    NotForward {
        /// Its head.
        head: ChangesetId,
        /// Where the import would move it.
        to: ChangesetId,
    },
    /// Its name would be a directory of another ref's, or below it.
    Clash {
        /// The other ref.
        other: RefName,
    },
    /// Another call made or moved it while the import did.
    Moved {
        /// The ref as it is.
        now: Option<Ref>,
    },
}

/// What became of a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagDone {
    /// Its name.
    pub name: RefName,
    /// The whole name of the reference of git it comes from.
    pub git: Vec<u8>,
    /// What became of it.
    pub outcome: TagOutcome,
}

/// What became of a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagOutcome {
    /// It was made, at this changeset.
    Made {
        /// The changeset it names.
        at: ChangesetId,
    },
    /// It was there already, with the same value.
    There {
        /// The changeset it names.
        at: ChangesetId,
    },
    /// It was not made; what was there stays.
    Refused(TagRefused),
}

/// Why a tag was not made.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TagRefused {
    /// The reference of git does not come to a commit: a tag of a tree or of a blob, which a
    /// tag of Urd can't name.
    NotACommit {
        /// What it comes to.
        kind: Kind,
    },
    /// The tag is there with another value: a tag is never moved.
    Exists {
        /// What is there.
        there: Box<Tag>,
    },
    /// Its name would be a directory of another tag's, or below it.
    Clash {
        /// The other tag.
        other: RefName,
    },
    /// Its value is larger than the metadata store holds.
    TooLarge {
        /// The length of its value, in bytes.
        len: usize,
        /// The most a value may be.
        max: usize,
    },
}

/// The time and bytes of each stage. The stages run at the same time, so their times add
/// up to more than the whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stages {
    /// The whole import, from its start to its answer.
    pub total: Duration,
    /// The walk and the look-ups in the map: commits walked.
    pub walk: Stage,
    /// The readers' work, summed over the readers: objects and bytes read.
    pub read: Stage,
    /// The look-ups of blobs among the contents stored: blobs looked up.
    pub lookup: Stage,
    /// The conversion of commits to changesets, and the put of their sharded lists:
    /// commits, bytes of changesets.
    pub convert: Stage,
    /// Storing contents and checking their git blob ids, summed over the stores at once:
    /// contents and bytes stored.
    pub upload: Stage,
    /// Putting changesets: changesets.
    pub put: Stage,
    /// Verifying changesets by their tree's id: commits.
    pub verify: Stage,
    /// Writing the map: entries.
    pub map: Stage,
    /// Making what was written durable: barriers.
    pub barriers: Stage,
    /// Making and moving refs and tags: references.
    pub refs: Stage,
}

/// The time a stage took, how many things it did, and how many bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stage {
    /// Its time.
    pub time: Duration,
    /// How many things it did.
    pub count: u64,
    /// How many bytes.
    pub bytes: u64,
}

impl Stage {
    /// Adds `time`, `count` and `bytes` to the stage.
    pub(crate) fn add(&mut self, time: Duration, count: u64, bytes: u64) {
        self.time += time;
        self.count += count;
        self.bytes += bytes;
    }
}

/// The most each part of an import held at once: what bounds its memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// The commits whose changesets were kept for their children.
    pub commits: u64,
    /// The contents of git blobs kept by blob id.
    pub blobs: u64,
    /// The bytes of trees kept.
    pub trees: u64,
    /// The commits between the walk and the conversion: walked and not converted.
    pub queued: u64,
    /// The changes of commits read and not converted.
    pub changes: u64,
    /// The bytes of blobs read and not stored.
    pub blob_bytes: u64,
    /// The bytes of changesets converted and not put.
    pub batch_bytes: u64,
}
