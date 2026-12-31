//! The small mutable state of a repository.
//!
//! Nearly everything a repository holds never changes once written. A small part does: where
//! each branch points, the log of its moves, the state of each workspace, leases, policies.
//! That part is tiny, and it is the only part where two writers can disagree, so it changes
//! only by **conditional transactions**: "if these keys are still as I saw them, apply these
//! writes, all or nothing". Moving a branch is one such transaction.
//!
//! This crate defines the transactions and the state they act on, as a **deterministic state
//! machine**: applying a transaction is a function of the state and the transaction alone,
//! with no clock, no randomness and no dependence on timing. So several machines that apply
//! the same transactions in the same order reach the same state, byte for byte.
//!
//! # The model
//!
//! The state is an ordered map from **keys** to **values**, both byte strings. Keys compare
//! bytewise. A key is 1 to 1,024 bytes long; a value is at most 1 MiB (see [`Limits`]). This
//! crate knows no schema: the layers above choose key prefixes as their tables.
//!
//! The store has a **revision**, a `u64` that starts at 0. Each committed transaction that
//! writes something raises it by exactly one, and its writes carry that new revision. Every
//! key remembers its **version**: the revision of the transaction that last wrote it. A key
//! that is removed and created again gets a new, higher version, so a version never repeats
//! for a key, and "the version is still 12" means "nobody wrote this key since".
//!
//! # A transaction
//!
//! A [`Txn`] has [conditions](Cond) and [writes](Write). Applying it goes in this order:
//!
//! 1. **Validate** the transaction alone ([`Txn::validate`]): the sizes of its keys and
//!    values, at most 1,024 conditions and writes together, at most 4 MiB in all, no key
//!    written twice, an append prefix short enough for its key. An invalid transaction is an
//!    error, [`MetaError::Invalid`], not an outcome, and changes nothing.
//! 2. **Check every condition** against the state before the transaction:
//!    [`Cond::Absent`] holds if the key has no value, [`Cond::VersionEq`] if it has one of
//!    that version. If any fails, the outcome is [`Outcome::Conflict`] with the positions of
//!    **all** that failed, and nothing changes.
//! 3. If there are no writes: [`Outcome::Committed`] with the current revision, and nothing
//!    changes. A transaction of conditions alone checks that a set of keys is as it was.
//! 4. Otherwise the revision goes up by one, every write is applied with it, and the outcome
//!    is [`Outcome::Committed`] with the new revision:
//!    - [`Write::Put`] sets the value and the version;
//!    - [`Write::Delete`] removes the key; deleting a missing key is fine, and still a write;
//!    - [`Write::Append`] puts its value at the key [`append_key`]`(prefix, revision)`.
//!
//!    One check can only happen here, as it needs the revision: an append whose key is a key
//!    that another write of the transaction names makes the transaction invalid, and it
//!    changes nothing.
//!
//! # Logs
//!
//! An append writes at its prefix followed by the transaction's revision, as 8 big-endian
//! bytes. Keys compare bytewise, so the entries of one prefix sort in the order of their
//! commits, and no writer ever has to read "the last number" before adding one: two writers
//! that append to one log never conflict. Each entry's version is its revision. To read a log,
//! [scan](MetaBackend::scan) its [prefix](KeyRange::prefix); to trim it, delete the keys of
//! its oldest entries, in the same transaction as an append if need be.
//!
//! Moving a branch and logging the move is one transaction:
//!
//! ```
//! use urd_meta::{Cond, KeyRange, MemMeta, MetaBackend, Outcome, Txn, Write};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let meta = MemMeta::new();
//! let create = Txn::new(
//!     vec![Cond::Absent(b"ref/main".to_vec())],
//!     vec![Write::Put(b"ref/main".to_vec(), b"c1".to_vec())],
//! );
//! assert_eq!(meta.txn(create).await?, Outcome::Committed { revision: 1 });
//!
//! // Move main from c1 to c2, if nobody moved it since it was read.
//! let seen = meta.get(b"ref/main").await?.value.unwrap();
//! let move_main = Txn::new(
//!     vec![Cond::VersionEq(b"ref/main".to_vec(), seen.version)],
//!     vec![
//!         Write::Put(b"ref/main".to_vec(), b"c2".to_vec()),
//!         Write::Append { prefix: b"log/main/".to_vec(), value: b"c1 -> c2".to_vec() },
//!     ],
//! );
//! assert_eq!(meta.txn(move_main.clone()).await?, Outcome::Committed { revision: 2 });
//! // The same move again finds main moved: a conflict on condition 0.
//! assert_eq!(meta.txn(move_main).await?, Outcome::Conflict { failed: vec![0] });
//!
//! let log = meta.scan(KeyRange::prefix(b"log/main/"), 100).await?;
//! assert_eq!(log.value.len(), 1);
//! assert_eq!(log.value[0].1.value, b"c1 -> c2");
//! # Ok::<(), urd_meta::MetaError>(())
//! # }).unwrap();
//! ```
//!
//! # The promises of a store
//!
//! A [`MetaBackend`] keeps the state and applies transactions to it:
//!
//! - **A transaction is answered only once its outcome is durable.** A [`Outcome::Committed`]
//!   that was answered survives any crash. After an error other than [`MetaError::Invalid`],
//!   the transaction may or may not have been applied, but never in part. A store opened to
//!   defer durability answers once the transaction is applied, and its barrier makes it
//!   durable ([`LocalOptions::defer`]).
//! - **Reads are consistent.** A read sees every transaction answered before the read began,
//!   and each transaction entirely or not at all; a [scan](MetaBackend::scan) is one picture,
//!   in key order, of one revision, which [`Read::revision`] gives, and so is a read of many
//!   keys at once ([`MetaBackend::get_many`]), in the order of its keys.
//! - **Transactions apply in the order they are submitted.** A transaction is submitted when
//!   [`MetaBackend::txn`] is called, not when its future is first polled, so the transactions
//!   of one task apply in the order of its calls.
//! - Many tasks may call a store at once.
//!
//! # The stores
//!
//! - [`MemMeta`] keeps the state in memory, and nothing is durable. It is the reference model
//!   of the rules, and the store to use in tests.
//! - [`LocalMeta`] keeps it in one file on disk, through the environment of `urd-env`, so
//!   that it runs alike on a real disk and in the simulation. Transactions that wait together
//!   are grouped into one durable commit. After any error of the disk it is **poisoned**:
//!   every later call fails with [`MetaError::Poisoned`] until it is opened again, which finds
//!   every transaction that was answered. It may instead defer durability to a barrier
//!   ([`LocalOptions::defer`]): it answers once applied, and a barrier makes everything
//!   before it durable in one commit.
//!
//! Both run the same code for the rules, and give the same answers to the same calls.
//!
//! # The state of a replicated group
//!
//! The rules depend on nothing but the state and the transaction, so a group of machines
//! that agree on a log of transactions, and apply it in order, reach the same state. A
//! [`LocalMeta`] can be the state of such a group: [`LocalMeta::apply_logged`] applies a
//! batch of the log's entries and writes the group's record of what it applied (the last
//! entry, the membership) **in the same commit**, so that after any crash the record names
//! exactly the entries the state holds, none applied twice and none lost.
//! [`LocalMeta::picture`] gives the durable state at one moment, with that record, for a
//! snapshot, and [`LocalMeta::install`] replaces the whole state with a snapshot's, in one
//! durable commit. The group decides what the record says; the store keeps its bytes.

use std::future::Future;

mod backend;
mod bug;
mod error;
mod local;
mod machine;
mod mem;
mod read;
mod txn;

pub use backend::{FileStorage, Gate};
#[cfg(feature = "bugs")]
pub use bug::Bug;
pub use error::MetaError;
pub use local::{
    Activity, CommitterDoing, Feed, GroupState, LOCAL_FILE, LocalMeta, LocalOptions, LoggedAnswers,
    Picture,
};
pub use mem::MemMeta;
pub use read::{Entry, KeyRange, Read};
pub use txn::{
    APPEND_SUFFIX_LEN, Cond, InvalidTxn, Key, Limits, Outcome, Part, Txn, Value, Write, append_key,
};

/// A store of the state: an ordered map from keys to values, changed only by conditional
/// transactions.
///
/// See the crate documentation for the rules of a transaction and the promises of a store.
pub trait MetaBackend: Clone + Send + Sync + 'static {
    /// Applies `txn`, and answers once its outcome is durable; a store opened to defer
    /// durability answers once it is applied, and its barrier makes it durable.
    ///
    /// The transaction is submitted when this is called, before the future is polled: the
    /// transactions one task submits apply in the order of its calls, and dropping the future
    /// doesn't withdraw the transaction.
    ///
    /// # Errors
    ///
    /// [`MetaError::Invalid`] if the transaction breaks a rule, and then it was not applied.
    /// After any other error, it may or may not have been applied.
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send;

    /// The entry of `key`, if it has one.
    ///
    /// # Errors
    ///
    /// If the store fails.
    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send;

    /// The entries of `keys`, in the order given: for each key what [`get`](Self::get)
    /// finds, `None` for a key with no value, and a key given twice answered twice. All are
    /// read from one revision, which [`Read::revision`] gives: a transaction is in every
    /// answer or in none.
    ///
    /// The answers are held in memory together: the caller bounds the list, as the limit of
    /// a [scan](Self::scan) bounds what it holds.
    ///
    /// [`MemMeta`] and [`LocalMeta`] read every key in one read: on disk, one blocking work
    /// and one read transaction, where a get per key would make one of each. The default
    /// reads one key after another with [`get`](Self::get), each from its own revision, and
    /// gives the last of them (with no key, the revision a scan of nothing gives): it is
    /// for a store that wraps another in tests, never for a store of data.
    ///
    /// # Errors
    ///
    /// If the store fails.
    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        async move {
            if keys.is_empty() {
                let read = self.scan(KeyRange::all(), 0).await?;
                return Ok(Read {
                    revision: read.revision,
                    value: Vec::new(),
                });
            }
            let mut revision = 0;
            let mut value = Vec::with_capacity(keys.len());
            for key in &keys {
                let read = self.get(key).await?;
                revision = read.revision;
                value.push(read.value);
            }
            Ok(Read { revision, value })
        }
    }

    /// The first `limit` entries of `range`, in key order, all from one revision.
    ///
    /// # Errors
    ///
    /// If the store fails.
    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send;
}
