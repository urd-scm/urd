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
}

/// The promises a store breaks: none, unless a test opened it with a deliberate bug.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Breaks {
    pub(crate) answer_before_durable: bool,
    pub(crate) conditions_outside_commit: bool,
    pub(crate) answer_failed_group: bool,
}

#[cfg(feature = "bugs")]
impl From<Bug> for Breaks {
    fn from(bug: Bug) -> Self {
        Self {
            answer_before_durable: bug == Bug::AnswerBeforeDurable,
            conditions_outside_commit: bug == Bug::ConditionsOutsideCommit,
            answer_failed_group: bug == Bug::AnswerFailedGroup,
        }
    }
}
