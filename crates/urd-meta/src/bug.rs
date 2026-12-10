//! The deliberate bugs of the disk store, for its tests: each breaks one promise on purpose,
//! so that a test can show that the trial catches it. They exist only with the feature
//! `bugs`; without it, a store breaks nothing.

/// A deliberate bug of [`LocalMeta`](crate::LocalMeta), for the tests that check that the
/// trial catches it (feature `bugs`, for tests only).
#[cfg(feature = "bugs")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// A transaction is answered once its group is applied, before the commit that stores
    /// it is durable.
    AnswerBeforeDurable,
    /// A transaction's conditions are checked in a read of their own before it is queued,
    /// and the commit that applies its writes doesn't check them again.
    ConditionsOutsideCommit,
    /// When the commit of a group fails, its transactions are answered as if it had not.
    AnswerFailedGroup,
    /// In a store that defers durability, a barrier is answered before its durable commit
    /// returns.
    BarrierBeforeDurable,
    /// In a store that defers durability, a group held back is answered, then rolled back:
    /// the reads after it do not see it.
    HeldBackRolledBack,
    /// In a store that defers durability, a close with transactions held back drops them,
    /// as a crash would, and answers `Ok`.
    CloseDropsHeldBack,
    /// A store that defers durability commits every group durably all the same: what it
    /// holds becomes durable in the middle of a session, before any barrier.
    DurableMidSession,
}

/// The promises a store breaks: none, unless a test opened it with a deliberate bug.
#[derive(Clone, Copy, Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag per deliberate bug, at most one of them set"
)]
pub(crate) struct Breaks {
    pub(crate) answer_before_durable: bool,
    pub(crate) conditions_outside_commit: bool,
    pub(crate) answer_failed_group: bool,
    pub(crate) barrier_before_durable: bool,
    pub(crate) held_back_rolled_back: bool,
    pub(crate) close_drops_held_back: bool,
    pub(crate) durable_mid_session: bool,
}

#[cfg(feature = "bugs")]
impl From<Bug> for Breaks {
    fn from(bug: Bug) -> Self {
        Self {
            answer_before_durable: bug == Bug::AnswerBeforeDurable,
            conditions_outside_commit: bug == Bug::ConditionsOutsideCommit,
            answer_failed_group: bug == Bug::AnswerFailedGroup,
            barrier_before_durable: bug == Bug::BarrierBeforeDurable,
            held_back_rolled_back: bug == Bug::HeldBackRolledBack,
            close_drops_held_back: bug == Bug::CloseDropsHeldBack,
            durable_mid_session: bug == Bug::DurableMidSession,
        }
    }
}
