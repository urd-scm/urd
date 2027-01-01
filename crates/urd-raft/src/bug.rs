//! Deliberate bugs, for the tests that check that the simulation and its checks catch them
//! (feature `bugs`, for tests only). Each is a mistake a change could make in this crate.

/// A deliberate bug of a group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bug {
    /// No bug.
    #[default]
    None,
    /// A follower answers a linearizable read from its own state, without asking the leader
    /// for the index the read must wait for.
    FollowerReadsOwnState,
    /// The store's record of what it applied ignores the entries that change the membership:
    /// it keeps the first membership it recorded, or the one of the last snapshot installed.
    /// A node restarted after a voter's removal counts the removed voter in its quorums
    /// again.
    CountsRemovedVoter,
    /// A node receiving a snapshot trusts all that a crash left of its file, and installs it
    /// once it has as many bytes as announced, without checking its hash: it may apply a
    /// snapshot before it is whole.
    InstallBeforeWhole,
}
