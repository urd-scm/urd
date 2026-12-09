//! Errors of the store.

use std::fmt;
use std::io;
use std::sync::Arc;

use crate::txn::InvalidTxn;

/// Why a call to a store failed.
///
/// Only [`MetaError::Invalid`] and [`MetaError::ReadOnly`] say that a transaction was not
/// applied. After any other error from [`MetaBackend::txn`](crate::MetaBackend::txn), the
/// transaction may or may not have been applied: read the state to find out.
#[derive(Clone, Debug)]
pub enum MetaError {
    /// The transaction breaks a rule; it was not applied, and nothing changed.
    Invalid(InvalidTxn),
    /// The store was opened for reading only
    /// ([`LocalMeta::open_reading`](crate::LocalMeta::open_reading)): the transaction was
    /// not applied, and nothing changed.
    ReadOnly,
    /// The disk failed. The store is now poisoned: every later call fails, until it is opened
    /// again.
    Io(Arc<io::Error>),
    /// The file holds something the store can't read: damage, or not a store of this kind.
    Corrupt(String),
    /// An earlier error poisoned the store: open it again.
    Poisoned,
    /// The store was closed.
    Closed,
    /// The store's revision has reached the largest `u64`: no transaction can write any more.
    RevisionExhausted,
    /// The storage engine failed in a way this crate doesn't expect.
    Internal(String),
}

impl MetaError {
    /// Whether the error says that the transaction was not applied: only
    /// [`MetaError::Invalid`] and [`MetaError::ReadOnly`] do.
    pub fn not_applied(&self) -> bool {
        matches!(self, Self::Invalid(_) | Self::ReadOnly)
    }
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid transaction: {why}"),
            Self::ReadOnly => f.write_str("the store was opened for reading only"),
            Self::Io(error) => write!(f, "the disk failed: {error}"),
            Self::Corrupt(why) => write!(f, "the store's file is damaged: {why}"),
            Self::Poisoned => f.write_str("an earlier error stopped the store: open it again"),
            Self::Closed => f.write_str("the store is closed"),
            Self::RevisionExhausted => f.write_str("the store's revision can't grow any more"),
            Self::Internal(why) => write!(f, "the storage engine failed: {why}"),
        }
    }
}

impl std::error::Error for MetaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(why) => Some(why),
            Self::Io(error) => Some(&**error),
            _ => None,
        }
    }
}

impl From<InvalidTxn> for MetaError {
    fn from(why: InvalidTxn) -> Self {
        Self::Invalid(why)
    }
}
