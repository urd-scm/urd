//! The store as the state of a replicated group.
//!
//! A group of machines that agree on a log of transactions applies each entry of the log to
//! its store, in the log's order. It must know, after any crash, which entry its store has
//! applied last: an entry applied twice would raise the revision twice, and one forgotten
//! would lose its writes. So the group records the last entry applied, and the membership
//! it applied last, in the store itself, in a table of its own (`group`), **in the same
//! commit as the writes of the entries**: whatever a power cut keeps, the record names
//! exactly the entries whose writes are there ([`LocalMeta::apply_logged`]).
//!
//! The record is the group's bytes: this crate stores them, and never reads them.
//!
//! Two more calls serve the group's snapshots. [`LocalMeta::picture`] makes everything
//! applied durable and returns the state at that moment, record included, to stream while
//! later entries apply. [`LocalMeta::install`] replaces the whole state, the revision and
//! the record with what a snapshot holds, in one durable commit: a power cut keeps the old
//! state or the new one, never a mix.
//!
//! A store that never served a group has no `group` table: its record is empty, and a
//! version of this crate that knows no group reads the file as before, ignoring the table.

use std::fmt;

use redb::{ReadTransaction, ReadableTable, TableDefinition, WriteTransaction};
use tokio::sync::oneshot;
use urd_env::Env;

use super::{
    Committer, Done, ENTRIES, Group, Handle, LocalMeta, Msg, STATE, apply_one, begin_write, decode,
    engine, revision,
};
use crate::error::MetaError;
use crate::machine::Table as _;
use crate::read::{Entry, Read};
use crate::txn::{InvalidTxn, Key, Limits, Outcome, Txn};

/// The group's record: the last entry applied, and the last membership applied.
const GROUP: TableDefinition<&str, &[u8]> = TableDefinition::new("group");
const APPLIED_KEY: &str = "applied";
const MEMBERSHIP_KEY: &str = "membership";

/// What a replicated group records of its log in the store, beside the entries: written in
/// the same commit as the writes of the entries it names, so that the two never part.
///
/// The store keeps the bytes as they are given: the group encodes them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct GroupState {
    /// The last entry of the log applied, if any.
    pub applied: Option<Vec<u8>>,
    /// The last membership applied, if any.
    pub membership: Option<Vec<u8>>,
}

/// The answer to each entry of a batch applied from a log: `None` for an entry without a
/// transaction.
pub type LoggedAnswers = Vec<Option<Result<Outcome, MetaError>>>;

/// What an install reads its entries from: called once, in blocking work, with a sink to
/// which it gives every entry, in key order.
pub type Feed = Box<
    dyn FnOnce(&mut dyn FnMut(Key, Entry) -> Result<(), MetaError>) -> Result<(), MetaError> + Send,
>;

/// A batch of a log's entries, as the committer applies it.
pub(super) struct Logged {
    /// Each entry: none, a valid transaction, or why its transaction is invalid.
    pub(super) txns: Vec<Option<Result<Txn, InvalidTxn>>>,
    /// The record written with them.
    pub(super) state: GroupState,
}

impl Logged {
    /// The bytes of its transactions, as [`Txn::size`] counts them.
    pub(super) fn size(&self) -> usize {
        self.txns
            .iter()
            .flatten()
            .flatten()
            .fold(0, |total: usize, txn| total.saturating_add(txn.size()))
    }
}

pub(super) type LoggedAnswer = oneshot::Sender<Result<LoggedAnswers, MetaError>>;
pub(super) type PictureAnswer = oneshot::Sender<Result<Picture, MetaError>>;

/// An install, as the committer makes it.
pub(super) struct Install {
    revision: u64,
    state: GroupState,
    feed: Feed,
    limits: Limits,
    pub(super) done: Done,
}

/// The durable state of a store at one moment, with the group's record: see
/// [`LocalMeta::picture`]. It holds a read transaction of the store: the pages it reads are
/// not reused while it lives, so drop it once read.
pub struct Picture {
    revision: u64,
    state: GroupState,
    read: ReadTransaction,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("revision", &self.revision)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Picture {
    /// The revision of the state.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The group's record in the state.
    pub fn state(&self) -> &GroupState {
        &self.state
    }

    /// Gives every entry of the state to `f`, in key order. It reads the file: call it in
    /// blocking work ([`Env::blocking`]).
    ///
    /// # Errors
    ///
    /// The first error of `f`, or of the store's file.
    pub fn for_each<X: From<MetaError>>(
        &self,
        mut f: impl FnMut(&[u8], Entry) -> Result<(), X>,
    ) -> Result<(), X> {
        let entries = self.read.open_table(ENTRIES).map_err(engine)?;
        for item in entries.iter().map_err(engine)? {
            let (key, stored) = item.map_err(engine)?;
            f(key.value(), decode(stored.value())?)?;
        }
        Ok(())
    }
}

impl<E: Env> LocalMeta<E> {
    /// The group's record, as the last batch applied from a log left it: empty in a store
    /// that never served a group.
    ///
    /// # Errors
    ///
    /// If the store fails.
    pub async fn group_state(&self) -> Result<GroupState, MetaError> {
        Ok(self.read(read_state).await?.value)
    }

    /// Applies a batch of entries of a replicated group's log, in order, and records
    /// `state`, the group's record of what it applied, **in the same commit**: after any
    /// crash, the record names exactly the entries whose writes the store holds.
    ///
    /// Each entry is a transaction, or `None` for an entry of the log that writes nothing
    /// here. Each transaction is applied as [`MetaBackend::txn`](crate::MetaBackend::txn)
    /// applies one, and answered as it answers, an invalid one included, in the order of
    /// the entries. The batch is submitted when this is called, in order with the
    /// transactions; it is answered once durable, or in a store that defers durability,
    /// once applied, as they are.
    ///
    /// # Errors
    ///
    /// If the store fails: then the batch may or may not have been applied, with its record,
    /// never in part.
    pub async fn apply_logged(
        &self,
        txns: Vec<Option<Txn>>,
        state: GroupState,
    ) -> Result<LoggedAnswers, MetaError> {
        let shared = &self.shared;
        let txns = txns
            .into_iter()
            .map(|txn| txn.map(|txn| txn.validate(&shared.limits).map(|()| txn)))
            .collect();
        let answered = self.ask(|answer| Msg::Logged(Logged { txns, state }, answer))?;
        answered.await.unwrap_or(Err(MetaError::Closed))
    }

    /// Makes durable everything applied before it, as a barrier does, and returns the state
    /// right after that commit, with its revision and the group's record: no later commit
    /// comes between, so the picture is exactly the durable state. Its entries are read
    /// from the file as [`Picture::for_each`] goes, while the store goes on.
    ///
    /// # Errors
    ///
    /// If the store fails.
    pub async fn picture(&self) -> Result<Picture, MetaError> {
        let answered = self.ask(Msg::Picture)?;
        answered.await.unwrap_or(Err(MetaError::Closed))
    }

    /// Replaces the whole state with the entries `feed` gives, at `revision`, with the
    /// group's record `state`, **in one durable commit**: after a power cut, the store holds
    /// the old state or the new one. Every transaction submitted before is applied first.
    ///
    /// The entries must come in strictly increasing key order, each within the limits of a
    /// transaction, at a version no later than `revision`.
    ///
    /// # Errors
    ///
    /// [`MetaError::Corrupt`] if the entries break those rules, or `feed` fails: nothing
    /// changed, and the store goes on. Any other error of the store poisons it, as a commit
    /// that fails does: the install may or may not have been made, whole or not at all.
    pub async fn install(
        &self,
        revision: u64,
        state: GroupState,
        feed: Feed,
    ) -> Result<(), MetaError> {
        let limits = self.shared.limits;
        let answered = self.ask(|done| {
            Msg::Install(Box::new(Install {
                revision,
                state,
                feed,
                limits,
                done,
            }))
        })?;
        answered.await.unwrap_or(Err(MetaError::Closed))
    }

    /// Queues the request that `msg` makes of an answer's sender, for the committer.
    fn ask<T>(
        &self,
        msg: impl FnOnce(oneshot::Sender<Result<T, MetaError>>) -> Msg,
    ) -> Result<oneshot::Receiver<Result<T, MetaError>>, MetaError> {
        let shared = &self.shared;
        shared.status.check()?;
        if !shared.writable {
            return Err(MetaError::ReadOnly);
        }
        let (answer, answered) = oneshot::channel();
        shared
            .queue
            .send(msg(answer))
            .map_err(|_| MetaError::Closed)?;
        Ok(answered)
    }
}

impl<E: Env> Committer<E> {
    /// Answers `pictures` once the barrier that `made` answers returned: with a read
    /// transaction opened right after its commit.
    pub(super) async fn picture(
        &self,
        pictures: Vec<PictureAnswer>,
        made: oneshot::Receiver<Result<(), MetaError>>,
    ) {
        let count = pictures.len();
        let taken = match made.await.unwrap_or(Err(MetaError::Closed)) {
            // Each answer has a read transaction of its own, all opened in one blocking work
            // right after the commit: they see the same state.
            Ok(()) => {
                let db = self.db.clone().read_owned().await;
                self.env
                    .blocking(move || {
                        let db = &db.as_ref().ok_or(MetaError::Closed)?.database;
                        (0..count)
                            .map(|_| take_picture(db))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        match taken {
            Ok(taken) => {
                for (answer, picture) in pictures.into_iter().zip(taken) {
                    let _ = answer.send(Ok(picture));
                }
            }
            Err(error) => {
                self.fail(&error);
                for answer in pictures {
                    let _ = answer.send(Err(error.clone()));
                }
            }
        }
    }

    /// Makes `install`, in one durable commit, and answers it.
    pub(super) async fn install(&self, install: Install) {
        let Install {
            revision,
            state,
            feed,
            limits,
            done,
        } = install;
        let made = if let Err(error) = self.status.check() {
            Err(error)
        } else {
            let db = self.db.clone().read_owned().await;
            self.env
                .blocking(move || {
                    let db = db.as_ref().ok_or(MetaError::Closed)?;
                    install_state(db.database.writer()?, revision, &state, feed, &limits)
                })
                .await
        };
        let made = match made {
            Ok(Ok(())) => {
                self.status
                    .held
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                self.settled.advance(revision);
                Ok(())
            }
            // Refused before the commit: nothing changed, and the store goes on.
            Ok(Err(refused)) => Err(refused),
            Err(error) => {
                self.fail(&error);
                Err(error)
            }
        };
        let _ = done.send(made);
    }
}

/// Applies the entries of a log's batch to `group`: each valid transaction as one is, each
/// invalid one answered so. An error of the store stops the batch.
pub(super) fn apply_entries(
    group: &mut Group<'_>,
    txns: &[Option<Result<Txn, InvalidTxn>>],
) -> Result<LoggedAnswers, MetaError> {
    let mut answers = Vec::with_capacity(txns.len());
    for txn in txns {
        answers.push(match txn {
            None => None,
            Some(Err(why)) => Some(Err(MetaError::Invalid(*why))),
            Some(Ok(txn)) => Some(apply_one(group, txn)?),
        });
    }
    Ok(answers)
}

/// Writes the group's record in the write transaction `write`.
pub(super) fn write_state(write: &WriteTransaction, state: &GroupState) -> Result<(), MetaError> {
    let mut table = write.open_table(GROUP).map_err(engine)?;
    for (key, value) in [
        (APPLIED_KEY, &state.applied),
        (MEMBERSHIP_KEY, &state.membership),
    ] {
        match value {
            Some(bytes) => drop(table.insert(key, bytes.as_slice()).map_err(engine)?),
            None => drop(table.remove(key).map_err(engine)?),
        }
    }
    Ok(())
}

/// The group's record in the read transaction `read`, and its revision.
fn read_state(read: &ReadTransaction) -> Result<Read<GroupState>, MetaError> {
    let revision = revision(&read.open_table(STATE).map_err(engine)?)?;
    let table = match read.open_table(GROUP) {
        Ok(table) => table,
        // A store that never served a group.
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(Read {
                revision,
                value: GroupState::default(),
            });
        }
        Err(error) => return Err(engine(error)),
    };
    let get = |key| -> Result<Option<Vec<u8>>, MetaError> {
        Ok(table
            .get(key)
            .map_err(engine)?
            .map(|stored| stored.value().to_vec()))
    };
    Ok(Read {
        revision,
        value: GroupState {
            applied: get(APPLIED_KEY)?,
            membership: get(MEMBERSHIP_KEY)?,
        },
    })
}

/// The state of the database as its last commit left it.
fn take_picture(db: &Handle) -> Result<Picture, MetaError> {
    let read = db.begin_read().map_err(engine)?;
    let Read {
        revision,
        value: state,
    } = read_state(&read)?;
    Ok(Picture {
        revision,
        state,
        read,
    })
}

/// Replaces the whole state of `db`, in one durable write transaction: the entries of
/// `feed`, checked, at `revision`, with the record `state`. `Ok(Err(_))` if the entries
/// were refused: the transaction is dropped, and nothing changed.
fn install_state(
    db: &redb::Database,
    revision: u64,
    state: &GroupState,
    feed: Feed,
    limits: &Limits,
) -> Result<Result<(), MetaError>, MetaError> {
    let write = begin_write(db)?;
    write.delete_table(ENTRIES).map_err(engine)?;
    let written = {
        let mut group = Group {
            entries: write.open_table(ENTRIES).map_err(engine)?,
            state: write.open_table(STATE).map_err(engine)?,
            revision,
        };
        let mut last: Option<Key> = None;
        let mut sink = |key: Key, entry: Entry| -> Result<(), MetaError> {
            check_installed(&key, &entry, last.as_deref(), revision, limits)?;
            group.put(&key, &entry.value, entry.version)?;
            last = Some(key);
            Ok(())
        };
        let given = feed(&mut sink);
        given.and_then(|()| group.set_revision(revision))
    };
    match written {
        Ok(()) => {}
        // Refused, or the feed failed: dropped, the transaction changes nothing.
        Err(error @ (MetaError::Corrupt(_) | MetaError::Invalid(_))) => {
            write.abort().map_err(engine)?;
            return Ok(Err(MetaError::Corrupt(error.to_string())));
        }
        Err(error) => return Err(error),
    }
    write_state(&write, state)?;
    write.commit().map_err(engine)?;
    Ok(Ok(()))
}

/// Checks an entry an install brings: after `last`, within `limits`, at a version no later
/// than `revision`.
fn check_installed(
    key: &[u8],
    entry: &Entry,
    last: Option<&[u8]>,
    revision: u64,
    limits: &Limits,
) -> Result<(), MetaError> {
    let refuse = |why: String| Err(MetaError::Corrupt(why));
    if last.is_some_and(|last| key <= last) {
        return refuse("the entries of an install are out of order".to_owned());
    }
    if key.is_empty() || key.len() > limits.max_key_len {
        return refuse(format!("an installed key of {} bytes", key.len()));
    }
    if entry.value.len() > limits.max_value_len {
        return refuse(format!("an installed value of {} bytes", entry.value.len()));
    }
    if entry.version > revision {
        return refuse(format!(
            "an installed entry at version {}, past the revision {revision}",
            entry.version
        ));
    }
    Ok(())
}
