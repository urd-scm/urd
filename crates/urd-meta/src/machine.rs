//! The rules of a transaction, written once over a small view of a table, so that every
//! store runs the same code.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::error::MetaError;
use crate::txn::{Cond, InvalidTxn, Outcome, Txn, Write, append_key};

/// What the rules read of the state.
pub(crate) trait View {
    /// The store's revision.
    fn revision(&self) -> Result<u64, MetaError>;

    /// The version of `key`, if it has a value.
    fn version(&self, key: &[u8]) -> Result<Option<u64>, MetaError>;
}

/// What the rules change of the state.
pub(crate) trait Table: View {
    /// Sets the value and the version of `key`.
    fn put(&mut self, key: &[u8], value: &[u8], version: u64) -> Result<(), MetaError>;

    /// Removes `key`, if it has a value.
    fn delete(&mut self, key: &[u8]) -> Result<(), MetaError>;

    /// Sets the store's revision.
    fn set_revision(&mut self, revision: u64) -> Result<(), MetaError>;
}

/// Applies the valid transaction `txn` to `table`: checks its conditions against the state
/// before it, then, if they all hold, applies its writes.
pub(crate) fn apply(table: &mut impl Table, txn: &Txn) -> Result<Outcome, MetaError> {
    let failed = failed_conditions(table, txn)?;
    if !failed.is_empty() {
        return Ok(Outcome::Conflict { failed });
    }
    write(table, txn)
}

/// The positions of the conditions of `txn` that fail on `view`, in order.
pub(crate) fn failed_conditions(view: &impl View, txn: &Txn) -> Result<Vec<usize>, MetaError> {
    let mut failed = Vec::new();
    for (i, cond) in txn.conditions.iter().enumerate() {
        let version = view.version(cond.key())?;
        let holds = match cond {
            Cond::Absent(_) => version.is_none(),
            Cond::VersionEq(_, expected) => version == Some(*expected),
        };
        if !holds {
            failed.push(i);
        }
    }
    Ok(failed)
}

/// Applies the writes of the valid transaction `txn` to `table`, at the next revision,
/// whatever its conditions. A transaction without writes changes nothing.
pub(crate) fn write(table: &mut impl Table, txn: &Txn) -> Result<Outcome, MetaError> {
    let revision = table.revision()?;
    if txn.writes.is_empty() {
        return Ok(Outcome::Committed { revision });
    }
    let next = revision
        .checked_add(1)
        .ok_or(MetaError::RevisionExhausted)?;
    let keys = keys(txn, next)?;
    for (write, key) in txn.writes.iter().zip(&keys) {
        match write {
            Write::Put(_, value) | Write::Append { value, .. } => table.put(key, value, next)?,
            Write::Delete(_) => table.delete(key)?,
        }
    }
    table.set_revision(next)?;
    Ok(Outcome::Committed { revision: next })
}

/// The key of each write of `txn`, committed at `revision`.
///
/// Validation found no key written twice, but it couldn't know the keys of appends: one that
/// is the key of another write makes the transaction invalid now.
fn keys(txn: &Txn, revision: u64) -> Result<Vec<Cow<'_, [u8]>>, MetaError> {
    let named: BTreeMap<&[u8], usize> = txn
        .writes
        .iter()
        .enumerate()
        .filter_map(|(i, write)| match write {
            Write::Put(key, _) | Write::Delete(key) => Some((key.as_slice(), i)),
            Write::Append { .. } => None,
        })
        .collect();
    let mut keys = Vec::with_capacity(txn.writes.len());
    for (i, write) in txn.writes.iter().enumerate() {
        match write {
            Write::Put(key, _) | Write::Delete(key) => keys.push(Cow::Borrowed(key.as_slice())),
            Write::Append { prefix, .. } => {
                let key = append_key(prefix, revision);
                if let Some(&other) = named.get(key.as_slice()) {
                    return Err(MetaError::Invalid(InvalidTxn::KeyWrittenTwice {
                        first: other.min(i),
                        second: other.max(i),
                    }));
                }
                keys.push(Cow::Owned(key));
            }
        }
    }
    Ok(keys)
}
