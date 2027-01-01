//! The deliberate bugs of the engine, for its tests: each breaks the order of writes or the
//! rule of a move on purpose, so that a test can show that the trial catches it. They exist
//! only with the feature `bugs`; without it, an engine breaks nothing.

/// A deliberate bug of the [`Engine`](crate::Engine), for the tests that check that the
/// trial catches it (feature `bugs`, for tests only).
#[cfg(feature = "bugs")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// The head moves before the trees of the batch are derived: each changeset is stored,
    /// gets its graph record and its index entry, the head moves, and only then are the
    /// trees derived.
    HeadBeforeTree,
    /// The head moves whatever the version of the workspace: the transaction has no
    /// condition.
    HeadWithoutCondition,
    /// The index entries of the batch are written after the head moves.
    IndexAfterHead,
    /// The entry of the log is appended by a transaction of its own, after the one that
    /// moves the head.
    LogApart,
    /// The infos of the contents of a call are written before the contents: a crash between
    /// the two leaves an info that names a content not stored.
    InfoBeforeObject,
    /// A ref moves whatever its version: the transaction has no condition.
    RefMoveWithoutCondition,
    /// The entry of the log of a ref is appended by a transaction of its own, after the one
    /// that makes or moves the ref.
    RefLogApart,
    /// A second making of a tag with another value writes it over the first.
    TagOverwritten,
    /// An entry of a map is written whether its changeset is known or not.
    EntryBeforeChangeset,
    /// A land writes the records of what it promotes before the objects: a crash between
    /// the two leaves records that name what the permanent store lacks.
    PromotedRecordsFirst,
    /// A land writes the changesets it promotes after the records, theirs included, as it
    /// did: a crash between the two leaves a changeset known by its records, which a caller
    /// in no workspace may name once its index entry is gone, though the permanent store
    /// lacks it.
    PromotedChangesetsLast,
}

/// The rule an engine breaks: none, unless a test made it with a deliberate bug.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Breaks {
    #[default]
    Nothing,
    #[cfg(feature = "bugs")]
    Rule(Bug),
}
