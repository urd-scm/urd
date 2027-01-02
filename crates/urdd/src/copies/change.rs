//! The changes of the registry: each one transaction of the directory, made from the copy,
//! conditional on the version of every key it read.
//!
//! A change is made by a function of the copy ([`View`]) that gives the transaction to
//! write, or what to answer without one ([`Step`]). The transaction holds a condition for
//! each key the change read: its version as the copy holds it, or its absence. So a change
//! made from a copy that lagged the directory fails whole, and is made again from the copy
//! read again; and a change is never a read of the directory followed by writes of
//! several transactions.
//!
//! - **A refusal, or an answer with nothing to write, is given only from a copy read
//!   linearizably** since the change began: a change that finds a name unknown or a user
//!   missing reads the directory first, and is made again.
//! - **A change whose outcome is unknown** (the node that took it went down before its
//!   answer) is settled by the directory read again: if it holds every write of the
//!   change, the change is done; if not, it is made again from what the directory holds,
//!   which its conditions make safe.
//! - **A change that takes rights away** ([`Tx::removes`]) is answered once every other
//!   node said its copy holds it, or once a node that did not lost its lease: see
//!   [`crate::copies`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use urd_meta::{Cond, Entry, Key, Outcome, Txn, Write};
use urd_raft::WriteError;

use super::stored::{self, Named};
use super::{Copies, CopyError, Source, lock};
use crate::registry::{Record, Registry, RepoId};
use crate::roster::Roster;
use crate::users::User;

/// How many times a change is made again after a conflict before it fails.
const TRIES: usize = 64;

/// How long a change waits before it tries again a write no leader took.
const PAUSE: Duration = Duration::from_millis(50);

/// The copy, as a change reads it: every part of it at one revision.
pub(crate) struct View<'a> {
    entries: &'a BTreeMap<Key, Entry>,
    registry: &'a Registry,
    roster: &'a Roster,
}

impl View<'_> {
    /// The table of the repositories.
    pub(crate) fn registry(&self) -> &Registry {
        self.registry
    }

    /// The user `name`, or why its entry does not read; `None` if there is none.
    pub(crate) fn user(&self, name: &str) -> Option<Result<User, String>> {
        self.roster.user(name)
    }

    /// The entry of `key`.
    pub(crate) fn entry(&self, key: &[u8]) -> Option<&Entry> {
        self.entries.get(key)
    }

    /// What holds the name `name`, as its key says.
    pub(crate) fn named(&self, name: &str) -> Option<Named> {
        Named::decode(&self.entries.get(&stored::name_key(name))?.value).ok()
    }

    /// The record of the repository `id`, as its key holds it.
    pub(crate) fn record(&self, id: RepoId) -> Option<Record> {
        let key = stored::record_key(id);
        stored::decode_record(&key, &self.entries.get(&key)?.value).ok()
    }

    /// The keys of the users, with their entries.
    pub(crate) fn users(&self) -> impl Iterator<Item = (&Key, &Entry)> {
        self.entries
            .range(stored::USERS.to_vec()..)
            .take_while(|(key, _)| key.starts_with(stored::USERS))
    }

    /// The revoked tokens, with when each expires (0 if unknown).
    pub(crate) fn revoked(&self) -> impl Iterator<Item = (&[u8], u64)> {
        self.entries
            .range(stored::REVOKED.to_vec()..)
            .take_while(|(key, _)| key.starts_with(stored::REVOKED))
            .filter_map(|(key, entry)| {
                let expires = stored::decode_revoked(&entry.value).ok()?;
                Some((&key[stored::REVOKED.len()..], expires))
            })
    }

    /// Every entry of the registry.
    pub(crate) fn entries(&self) -> &BTreeMap<Key, Entry> {
        self.entries
    }
}

/// A transaction of the directory, built from a [`View`]: each key it writes or expects,
/// conditional on its version as the view holds it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tx {
    conditions: BTreeMap<Key, Cond>,
    writes: BTreeMap<Key, Write>,
    removes: bool,
}

impl Tx {
    /// A transaction that writes nothing yet.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Makes the transaction conditional on `key` as `view` holds it.
    pub(crate) fn expect(&mut self, view: &View<'_>, key: &[u8]) -> &mut Self {
        let condition = match view.entry(key) {
            Some(entry) => Cond::VersionEq(key.to_vec(), entry.version),
            None => Cond::Absent(key.to_vec()),
        };
        self.conditions.entry(key.to_vec()).or_insert(condition);
        self
    }

    /// Writes `value` to `key`, conditional on `key` as `view` holds it.
    pub(crate) fn put(&mut self, view: &View<'_>, key: Key, value: Vec<u8>) -> &mut Self {
        self.expect(view, &key);
        self.writes.insert(key.clone(), Write::Put(key, value));
        self
    }

    /// Deletes `key`, conditional on `key` as `view` holds it.
    pub(crate) fn delete(&mut self, view: &View<'_>, key: Key) -> &mut Self {
        self.expect(view, &key);
        self.writes.insert(key.clone(), Write::Delete(key));
        self
    }

    /// Says that the change takes rights away: it is answered once every node serving
    /// calls holds it, or can answer none with a copy without it.
    pub(crate) fn removes(&mut self) -> &mut Self {
        self.removes = true;
        self
    }

    /// Whether it writes nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// How many conditions and writes it holds.
    pub(crate) fn ops(&self) -> usize {
        self.conditions.len() + self.writes.len()
    }

    /// Its bytes, roughly: its keys and values.
    pub(crate) fn bytes(&self) -> usize {
        let keys: usize = self.conditions.keys().map(Vec::len).sum();
        let writes: usize = self
            .writes
            .iter()
            .map(|(key, write)| match write {
                Write::Put(_, value) => key.len() + value.len(),
                _ => key.len(),
            })
            .sum();
        keys + writes
    }

    /// The transaction of the directory.
    pub(crate) fn txn(&self) -> Txn {
        Txn::new(
            self.conditions.values().cloned().collect(),
            self.writes.values().cloned().collect(),
        )
    }

    /// Whether `view` holds every write of the transaction.
    fn holds(&self, view: &View<'_>) -> bool {
        self.writes.values().all(|write| match write {
            Write::Put(key, value) => view.entry(key).is_some_and(|entry| entry.value == *value),
            Write::Delete(key) => view.entry(key).is_none(),
            Write::Append { .. } => false,
        })
    }
}

/// What a change does, as its function gives it from the copy.
pub(crate) enum Step<T, R> {
    /// Writes the transaction, then answers.
    Write(Tx, T),
    /// Answers, with nothing to write.
    Done(T),
    /// Refuses.
    Refuse(R),
}

/// Why a change was not made.
#[derive(Debug)]
pub(crate) enum ChangeError<R> {
    /// Its function refused, from a copy read linearizably.
    Refused(R),
    /// The directory could not be read or written, or the change conflicted too often:
    /// it is not made, or it is and was not answered.
    Failed(String),
}

impl<R: fmt::Display> fmt::Display for ChangeError<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => why.fmt(f),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl<R> From<CopyError> for ChangeError<R> {
    fn from(error: CopyError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl Copies {
    /// Reads the copy through `read`, every part of it at one revision.
    pub(crate) fn view<T>(&self, read: impl FnOnce(&View<'_>) -> T) -> T {
        let held = lock(&self.held);
        let view = View {
            entries: &held.entries,
            registry: &self.registry,
            roster: &self.roster,
        };
        read(&view)
    }

    /// Checks `check` against the copy: a refusal only from a copy read linearizably
    /// since this was called.
    ///
    /// # Errors
    ///
    /// [`ChangeError::Refused`] if `check` refused so; [`ChangeError::Failed`] if the
    /// directory could not be read.
    pub(crate) async fn check<R>(
        &self,
        check: impl Fn(&View<'_>) -> Result<(), R>,
    ) -> Result<(), ChangeError<R>> {
        if self.view(&check).is_ok() {
            return Ok(());
        }
        self.sync().await?;
        self.view(&check).map_err(ChangeError::Refused)
    }

    /// Makes the change that `make` gives from the copy: see the [module
    /// documentation](self). Gives what `make` answered.
    ///
    /// # Errors
    ///
    /// [`ChangeError::Refused`] if `make` refused from a copy read linearizably;
    /// [`ChangeError::Failed`] if the directory could not be read or written.
    pub(crate) async fn change<T, R>(
        &self,
        mut make: impl FnMut(&View<'_>) -> Step<T, R>,
    ) -> Result<T, ChangeError<R>> {
        let source = self.source().await?;
        let mut synced = false;
        for _ in 0..TRIES {
            let (tx, answer) = match self.view(&mut make) {
                Step::Write(tx, answer) => (tx, answer),
                Step::Done(answer) if synced => return Ok(answer),
                Step::Refuse(why) if synced => return Err(ChangeError::Refused(why)),
                Step::Done(_) | Step::Refuse(_) => {
                    self.sync().await?;
                    synced = true;
                    continue;
                }
            };
            match source.write(tx.txn()).await {
                Ok(Outcome::Committed { revision }) => {
                    self.settle(&source, revision, tx.removes).await?;
                    return Ok(answer);
                }
                Ok(Outcome::Conflict { .. }) => {}
                Err(WriteError::NotApplied(error)) => {
                    tracing::debug!(target: "urdd::copies", %error, "a change no leader took: tried again");
                    tokio::time::sleep(PAUSE).await;
                    continue;
                }
                Err(WriteError::Unknown(error)) => {
                    tracing::debug!(target: "urdd::copies", %error, "a change of unknown outcome: read again");
                    self.sync().await?;
                    synced = true;
                    if self.view(|view| tx.holds(view)) {
                        let revision = self.revision();
                        self.settle(&source, revision, tx.removes).await?;
                        return Ok(answer);
                    }
                    continue;
                }
            }
            self.sync().await?;
            synced = true;
        }
        Err(ChangeError::Failed(format!(
            "the change conflicted with others {TRIES} times: try again"
        )))
    }

    /// Waits until the copy holds the change written at `revision`; and, if it `removes`,
    /// until every other node's does, or a node whose does not lost its lease.
    async fn settle(
        &self,
        source: &Arc<dyn Source>,
        revision: u64,
        removes: bool,
    ) -> Result<(), CopyError> {
        self.wait_for(source, revision).await?;
        if removes {
            self.everywhere(source, revision).await;
        }
        Ok(())
    }

    /// Waits until every other node of the cluster said its copy holds the revision
    /// `revision`, or until a node that did not lost its lease.
    ///
    /// A node's copy is known current from the start of a linearizable read of the
    /// directory, for its lease. One that does not hold the change was last known current
    /// from a read that began before the change was answered, so it refuses calls from at
    /// most a lease after the answer. The wait is a tenth longer, for clocks that do not
    /// run at the same rate.
    async fn everywhere(&self, source: &Arc<dyn Source>, revision: u64) {
        let answered = Instant::now();
        let lost = self.lease + self.lease / 10;
        let nodes = match source.members().await {
            Ok(nodes) => nodes,
            Err(error) => {
                tracing::warn!(target: "urdd::copies", %error, "can't read the members to ask: waits for their leases");
                tokio::time::sleep_until(answered + lost).await;
                return;
            }
        };
        if nodes.is_empty() {
            return;
        }
        let others = lock(&self.others).clone();
        let confirmed = match others {
            Some(others) => {
                let asked = others.confirm(nodes.clone(), revision, lost);
                tokio::time::timeout(lost, asked).await.unwrap_or_default()
            }
            None => BTreeSet::default(),
        };
        if nodes.iter().all(|(node, _)| confirmed.contains(node)) {
            return;
        }
        tokio::time::sleep_until(answered + lost).await;
    }
}

/// How often the node that leads the directory forgets the revoked tokens that expired.
const PRUNE_EVERY: Duration = Duration::from_hours(1);

/// How long after it expired a revoked token is kept, in seconds: a day, for the clocks
/// of the nodes, which a token's expiry is read against.
const PRUNE_AFTER: u64 = 24 * 60 * 60;

/// The most revoked tokens one pass forgets: one small transaction.
const PRUNE_AT_ONCE: usize = 256;

impl Copies {
    /// Forgets, every [`PRUNE_EVERY`] on the node that leads the directory, the revoked
    /// tokens that expired a day or more before `now` says, in seconds since 1970: a token
    /// past its expiry is refused without them. The task of a server, which its stop ends.
    ///
    /// A crash is safe at any point: each pass is one transaction, conditional on what it
    /// read, and a token forgotten too early is one that expired.
    pub(crate) async fn prune(self: Arc<Self>, now: impl Fn() -> u64 + Send + 'static) {
        let mut every = tokio::time::interval(PRUNE_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let Ok(source) = self.source().await else {
                return;
            };
            if !source.leads() {
                continue;
            }
            let now = now();
            let pruned = self
                .change(|view| {
                    let mut tx = Tx::new();
                    let expired: Vec<Key> = view
                        .revoked()
                        .filter(|(_, expires)| {
                            *expires != 0 && expires.saturating_add(PRUNE_AFTER) < now
                        })
                        .take(PRUNE_AT_ONCE)
                        .map(|(id, _)| stored::revoked_key(id))
                        .collect();
                    let count = expired.len();
                    for key in expired {
                        tx.delete(view, key);
                    }
                    if tx.is_empty() {
                        Step::<usize, std::convert::Infallible>::Done(0)
                    } else {
                        Step::Write(tx, count)
                    }
                })
                .await;
            match pruned {
                Ok(0) => {}
                Ok(count) => {
                    tracing::info!(target: "urdd::copies", count, "forgot revoked tokens that expired");
                }
                Err(error) => {
                    tracing::warn!(target: "urdd::copies", %error, "can't forget the revoked tokens that expired");
                }
            }
        }
    }
}
