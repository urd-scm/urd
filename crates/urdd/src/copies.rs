//! The registry of the servers in the cluster's directory — the repositories and their
//! names, the users, the revoked tokens — and each node's copies of it in memory.
//!
//! The directory is the one place every node follows: linearizable and durable, a group
//! of the consensus. The registry lives there under a prefix of its own
//! ([`stored`]), and every node that serves calls keeps copies of it in memory: the
//! table of the repositories ([`Registry`]), the users ([`Roster`]) and the list of
//! revoked tokens of its checker ([`Verifier`]), built from the directory and kept by
//! following it ([`Copies::follow`]). The rights of a call are read from them at each
//! call, with no read of the directory.
//!
//! A copy lags the directory by the time its node takes to apply a change, so:
//!
//! - **What gives a right is seen at once everywhere.** A refusal — a repository or a
//!   name unknown, a right missing, a user or a key unknown — is given only after the
//!   node read the directory linearizably and found it still so ([`Copies::sync`]): a
//!   repository made through one node is reachable through every other at the next call.
//! - **What takes a right away is done everywhere before it is answered.** A change that
//!   removes — a grant or a key taken away, a token revoked, a repository deleted, purged
//!   or made private — is answered once every other node said its copy holds it, or once
//!   a node that did not can no longer answer a call with its copy: every node reads the
//!   directory linearizably every quarter of its lease (`cluster.copy_lease`), and a node
//!   whose copy was last known current longer than its lease ago refuses calls until it
//!   is current again ([`Copies::ready`]).
//!
//! A server alone is a cluster of one, and takes the same path: its copies follow its own
//! directory.
//!
//! # Why a crash at any point is safe
//!
//! The copies are memory, built again at each start from the directory, where every
//! change is one transaction of the directory's log, applied whole or not at all. A
//! change is made from a copy, conditional on the version of every key it read
//! ([`change`]): one made from a copy that lagged fails, and is made again from a copy
//! read again.

mod change;
pub(crate) mod import;
mod source;
pub(crate) mod stored;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::{ConnectError, ErrorCode};
use tokio::sync::Notify;
use tokio::time::Instant;
use urd_auth::{Revoked, Verifier};
use urd_meta::{Entry, Key, MetaError};

pub(crate) use change::{ChangeError, Step, Tx, View};
pub(crate) use source::{Boxed, Local, Remote, Source};

use crate::registry::{Record, Registry, RepoId};
use crate::roster::Roster;
use crate::users::{User, UserName};

/// How long a node's copy may go without being known current before the node refuses
/// calls, by default: `cluster.copy_lease`.
pub(crate) const COPY_LEASE: Duration = Duration::from_secs(2);

/// How long a call waits for the copy to be current again before it is refused.
const READY_WAIT: Duration = Duration::from_secs(10);

/// How long a read of the directory that failed waits before it is tried again.
const NO_LEADER_PAUSE: Duration = Duration::from_millis(10);

/// What asks the other nodes of the cluster whether their copies hold a change.
pub(crate) trait Others: Send + Sync + 'static {
    /// Asks each node of `nodes`, at its cluster address, whether its copy holds the
    /// revision `revision` of the directory, waiting at most `within`: the nodes that said
    /// so.
    fn confirm(
        &self,
        nodes: Vec<(u64, String)>,
        revision: u64,
        within: Duration,
    ) -> Boxed<'_, BTreeSet<u64>>;
}

/// Why the copies can't be read.
#[derive(Clone, Debug)]
pub(crate) enum CopyError {
    /// The node has no directory yet, or reaches none: for this reason.
    Unavailable(String),
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(
                f,
                "this node's copy of the registry is not current, and it can't read the \
                 cluster's directory: {why}"
            ),
        }
    }
}

impl std::error::Error for CopyError {}

impl From<MetaError> for CopyError {
    fn from(error: MetaError) -> Self {
        Self::Unavailable(error.to_string())
    }
}

/// The copies of a node: see the [module documentation](self).
pub(crate) struct Copies {
    registry: Arc<Registry>,
    roster: Arc<Roster>,
    /// The checker whose list of revoked tokens the copy keeps, if any: a command has
    /// none.
    verifier: Option<Arc<Verifier>>,
    /// This node.
    node: u64,
    /// `cluster.copy_lease`.
    lease: Duration,
    /// What [`Copies::current`] counts from.
    base: Instant,
    /// When the last read that made the copy current began, in nanoseconds since `base`,
    /// plus one; 0 if none did.
    current: AtomicU64,
    /// Whether calls may be answered from the copy: once the server's start settled its
    /// folder, so that no call makes a repository while the start removes what a cut left.
    open: AtomicBool,
    held: Mutex<Held>,
    /// Told after each change of `held`.
    applied: Notify,
    source: Mutex<Option<Arc<dyn Source>>>,
    /// Told once the source is there, or gone.
    attached: Notify,
    /// Why the copies will have no source, if they won't.
    gone: Mutex<Option<String>>,
    others: Mutex<Option<Arc<dyn Others>>>,
    /// Held by each read that makes the copy current, so that reads asked at once share
    /// one.
    syncing: tokio::sync::Mutex<()>,
}

impl fmt::Debug for Copies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Copies")
            .field("node", &self.node)
            .field("revision", &self.revision())
            .finish_non_exhaustive()
    }
}

/// The entries of the registry a copy was built from.
#[derive(Debug, Default)]
struct Held {
    /// The revision of the directory they were read at.
    revision: u64,
    /// Whether a read built them yet.
    built: bool,
    entries: BTreeMap<Key, Entry>,
}

impl Copies {
    /// The copies of the node `node`, empty, whose calls wait for them to be built: the
    /// table of repositories `registry`, the users `roster`, and the revoked tokens of
    /// `verifier`, if given.
    pub(crate) fn new(
        registry: Arc<Registry>,
        roster: Arc<Roster>,
        verifier: Option<Arc<Verifier>>,
        node: u64,
        lease: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            roster,
            verifier,
            node,
            lease,
            base: Instant::now(),
            current: AtomicU64::new(0),
            open: AtomicBool::new(false),
            held: Mutex::new(Held::default()),
            applied: Notify::new(),
            source: Mutex::new(None),
            attached: Notify::new(),
            gone: Mutex::new(None),
            others: Mutex::new(None),
            syncing: tokio::sync::Mutex::new(()),
        })
    }

    /// The table of the repositories.
    pub(crate) fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The users.
    pub(crate) fn roster(&self) -> &Arc<Roster> {
        &self.roster
    }

    /// This node.
    pub(crate) fn node(&self) -> u64 {
        self.node
    }

    /// `cluster.copy_lease`.
    pub(crate) fn lease(&self) -> Duration {
        self.lease
    }

    /// The revision of the directory the copies were built at.
    pub(crate) fn revision(&self) -> u64 {
        lock(&self.held).revision
    }

    /// Reads and writes the registry through `source` from now on.
    pub(crate) fn attach(&self, source: Arc<dyn Source>) {
        *lock(&self.source) = Some(source);
        self.attached.notify_waiters();
    }

    /// Asks the other nodes through `others` from now on, for the changes that remove.
    pub(crate) fn ask_others(&self, others: Arc<dyn Others>) {
        *lock(&self.others) = Some(others);
    }

    /// Says that the copies will have no source, for `why`: the calls that wait for one
    /// fail.
    pub(crate) fn detach(&self, why: impl Into<String>) {
        *lock(&self.gone) = Some(why.into());
        self.attached.notify_waiters();
    }

    /// The source, once there is one.
    async fn source(&self) -> Result<Arc<dyn Source>, CopyError> {
        loop {
            let attached = self.attached.notified();
            if let Some(source) = lock(&self.source).clone() {
                return Ok(source);
            }
            if let Some(why) = lock(&self.gone).clone() {
                return Err(CopyError::Unavailable(why));
            }
            attached.await;
        }
    }

    /// Whether the copy was known current less than its lease ago: a call may be answered
    /// from it. Costs a read of the clock.
    pub(crate) fn is_current(&self) -> bool {
        let at = self.current.load(Ordering::Acquire);
        self.open.load(Ordering::Acquire)
            && at != 0
            && self.since_base().saturating_sub(at - 1) <= nanos(self.lease)
    }

    /// Lets calls be answered from the copy, once the start settled the folder.
    pub(crate) fn open_to_calls(&self) {
        self.open.store(true, Ordering::Release);
        self.applied.notify_waiters();
    }

    /// The time since `base`, in nanoseconds.
    fn since_base(&self) -> u64 {
        nanos(self.base.elapsed())
    }

    /// Waits until a call may be answered from the copy: at once if it is current, else
    /// once a read of the directory made it so, within a few seconds.
    ///
    /// # Errors
    ///
    /// [`CopyError::Unavailable`] if the directory can't be read in time: the call is
    /// refused.
    pub(crate) async fn ready(&self) -> Result<(), CopyError> {
        if self.is_current() {
            return Ok(());
        }
        let opened_and_synced = async {
            loop {
                let changed = self.changed();
                if self.open.load(Ordering::Acquire) {
                    break;
                }
                changed.await;
            }
            self.sync().await
        };
        match tokio::time::timeout(READY_WAIT, opened_and_synced).await {
            Ok(synced) => synced,
            Err(_) => Err(CopyError::Unavailable(
                "no read of the directory answered in time".to_owned(),
            )),
        }
    }

    /// Answers `call` from a copy read linearizably since the call came: for the calls
    /// that must not run twice, as those that spend the proof of a key (see
    /// [`crate::accounts`]), which [`Copies::refusing`] would run again.
    ///
    /// # Errors
    ///
    /// The refusal of `call`; `unavailable` if the directory can't be read.
    pub(crate) async fn synced<T, F, Fut>(&self, call: F) -> Result<T, ConnectError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, ConnectError>>,
    {
        self.sync()
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        call().await
    }

    /// Answers `call`, run on the copy; run again once the copy was read again from the
    /// directory if it refused (`not_found`, `permission_denied`, `unauthenticated`): so a
    /// refusal is given only from a copy read linearizably since the call came. A call
    /// that refuses changes nothing, so running it again is safe.
    ///
    /// # Errors
    ///
    /// The refusal of `call`, run again; `unavailable` if the directory can't be read.
    pub(crate) async fn refusing<T, F, Fut>(&self, call: F) -> Result<T, ConnectError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, ConnectError>>,
    {
        match call().await {
            Err(error) if refuses(&error) => {
                self.sync()
                    .await
                    .map_err(|error| ConnectError::unavailable(error.to_string()))?;
                call().await
            }
            answered => answered,
        }
    }

    /// Makes the copy current: reads the directory's revision linearizably, then the
    /// registry if the copy is behind it. A read that began after this was called, and
    /// made the copy current, is shared.
    ///
    /// # Errors
    ///
    /// [`CopyError::Unavailable`] if the node has no directory, or the directory can't be
    /// read.
    pub(crate) async fn sync(&self) -> Result<(), CopyError> {
        let asked = self.since_base();
        let _one = self.syncing.lock().await;
        let at = self.current.load(Ordering::Acquire);
        if at != 0 && at > asked {
            return Ok(());
        }
        self.sync_now().await
    }

    /// As [`Copies::sync`], with no sharing.
    async fn sync_now(&self) -> Result<(), CopyError> {
        let source = self.source().await?;
        let began = self.since_base();
        let revision = self.revision_of(&source).await?;
        if self.revision() < revision || !lock(&self.held).built {
            let read = source.stale().await?;
            self.apply(read.revision, read.value);
        }
        if self.revision() < revision {
            return Err(CopyError::Unavailable(format!(
                "the registry read at the revision {} is behind the directory's {revision}",
                self.revision()
            )));
        }
        self.current.fetch_max(began + 1, Ordering::AcqRel);
        Ok(())
    }

    /// The revision of the directory, read linearizably from `source`: tried again for as
    /// long as the lease while it fails, as it does while the directory elects a leader, a
    /// cluster of one's included at its opening. Past the lease, a copy not read is not
    /// current anyway.
    async fn revision_of(&self, source: &Arc<dyn Source>) -> Result<u64, CopyError> {
        let deadline = Instant::now() + self.lease;
        loop {
            match source.revision().await {
                Ok(revision) => return Ok(revision),
                Err(MetaError::Closed) => return Err(MetaError::Closed.into()),
                Err(error) if Instant::now() >= deadline => return Err(error.into()),
                Err(error) => {
                    tracing::debug!(target: "urdd::copies", %error, "the directory not read: tried again");
                    tokio::time::sleep(NO_LEADER_PAUSE).await;
                }
            }
        }
    }

    /// Builds the copy from the registry the node reads at once: the first build, after
    /// which calls may wait for the copy to be current.
    ///
    /// # Errors
    ///
    /// [`CopyError::Unavailable`] if the node has no directory, or it can't be read.
    pub(crate) async fn build(&self) -> Result<(), CopyError> {
        let source = self.source().await?;
        let read = source.stale().await?;
        self.apply(read.revision, read.value);
        Ok(())
    }

    /// Follows the directory for ever: each time the node applies something of it, the
    /// registry is read again and the copy takes what changed. The task of a server,
    /// which its stop ends.
    pub(crate) async fn follow(self: Arc<Self>) {
        let Ok(source) = self.source().await else {
            return;
        };
        loop {
            source.next(self.lease / 4).await;
            match source.stale().await {
                Ok(read) => self.apply(read.revision, read.value),
                Err(error) => {
                    tracing::warn!(target: "urdd::copies", %error, "can't read the registry");
                    tokio::time::sleep(self.lease / 4).await;
                }
            }
        }
    }

    /// Keeps the copy known current for ever: reads the directory linearizably every
    /// quarter of the lease. A node cut off from the directory can't, and refuses calls
    /// once its lease ends. The task of a server, which its stop ends.
    pub(crate) async fn keep_current(self: Arc<Self>) {
        if self.source().await.is_err() {
            return;
        }
        let mut failing = false;
        loop {
            match self.sync().await {
                Ok(()) if failing => {
                    failing = false;
                    tracing::info!(target: "urdd::copies", "the copy of the registry is current again");
                }
                Err(error) if !failing => {
                    failing = true;
                    tracing::warn!(target: "urdd::copies", %error, "the copy of the registry can't be kept current");
                }
                Ok(()) | Err(_) => {}
            }
            tokio::time::sleep(self.lease / 4).await;
        }
    }

    /// Waits until the copy holds the revision `revision` of the directory, or `within`
    /// passed; reads the directory linearizably if it does not hold it by then. Gives the
    /// revision it holds: what another node's question is answered.
    ///
    /// # Errors
    ///
    /// [`CopyError::Unavailable`] if the directory can't be read.
    pub(crate) async fn caught_up(
        &self,
        revision: u64,
        within: Duration,
    ) -> Result<u64, CopyError> {
        let deadline = Instant::now() + within;
        loop {
            let applied = self.changed();
            if self.revision() >= revision {
                return Ok(self.revision());
            }
            if tokio::time::timeout_at(deadline, applied).await.is_err() {
                break;
            }
        }
        self.sync().await?;
        Ok(self.revision())
    }

    /// Waits until the copy holds the revision `revision`, reading the node's registry
    /// until it does.
    async fn wait_for(&self, source: &Arc<dyn Source>, revision: u64) -> Result<(), CopyError> {
        let deadline = Instant::now() + READY_WAIT;
        while self.revision() < revision {
            if Instant::now() >= deadline {
                return self.sync().await;
            }
            let read = source.stale().await?;
            self.apply(read.revision, read.value);
            if self.revision() < revision {
                source.next(Duration::from_millis(20)).await;
            }
        }
        Ok(())
    }

    /// What is told of the next change of the copy after this call: awaited, it ends once
    /// the copy changed.
    pub(crate) fn changed(&self) -> std::pin::Pin<Box<tokio::sync::futures::Notified<'_>>> {
        let mut notified = Box::pin(self.applied.notified());
        notified.as_mut().enable();
        notified
    }

    /// The user `name`, as the copy holds it; read again from the directory if the copy
    /// holds none, so that a user made through another node is found.
    ///
    /// # Errors
    ///
    /// [`CopyError::Unavailable`] if the copy holds none and the directory can't be read;
    /// the reason the user's entry does not read.
    pub(crate) async fn user(&self, name: &UserName) -> Result<Option<User>, UserReadError> {
        self.user_if(name, |_| true).await
    }

    /// The user `name`, as the copy holds it if it holds it and `enough` says it is as the
    /// caller needs; read again from the directory otherwise, so that what a refusal reads
    /// is read linearizably.
    ///
    /// # Errors
    ///
    /// As [`Copies::user`].
    pub(crate) async fn user_if(
        &self,
        name: &UserName,
        enough: impl Fn(&User) -> bool,
    ) -> Result<Option<User>, UserReadError> {
        match self.roster.user(name.as_str()) {
            Some(Ok(user)) if enough(&user) => return Ok(Some(user)),
            _ => {}
        }
        self.sync().await.map_err(UserReadError::Copy)?;
        self.roster
            .user(name.as_str())
            .transpose()
            .map_err(UserReadError::Unread)
    }

    /// Takes the entries `entries` of the registry, read at the revision `revision`, if
    /// the copy is older: the table, the users and the revoked tokens change with what
    /// differs, each in one step.
    fn apply(&self, revision: u64, entries: Vec<(Key, Entry)>) {
        let mut held = lock(&self.held);
        if held.built && revision <= held.revision {
            return;
        }
        let entries: BTreeMap<Key, Entry> = entries.into_iter().collect();
        let changed = changed_keys(&held.entries, &entries);
        let (mut records, mut users, mut revoked) = (false, false, false);
        for key in &changed {
            records |= key.starts_with(stored::RECORDS);
            users |= key.starts_with(stored::USERS);
            revoked |= key.starts_with(stored::REVOKED);
        }
        if records || !held.built {
            self.take_records(&held.entries, &entries, &changed);
        }
        if users || records || !held.built {
            // A repository renamed, made or gone renames the users' entries, by ids.
            let all = records || !held.built;
            self.take_users(&entries, &changed, all);
        }
        if (revoked || !held.built)
            && let Some(verifier) = &self.verifier
        {
            verifier.revoke(revoked_of(&entries));
        }
        held.entries = entries;
        held.revision = revision;
        held.built = true;
        drop(held);
        self.applied.notify_waiters();
    }

    /// Changes the table with the records of `changed` that differ from `before` to
    /// `after`.
    fn take_records(
        &self,
        before: &BTreeMap<Key, Entry>,
        after: &BTreeMap<Key, Entry>,
        changed: &BTreeSet<Key>,
    ) {
        let mut put = Vec::new();
        let mut gone = Vec::new();
        for key in changed
            .iter()
            .filter(|key| key.starts_with(stored::RECORDS))
        {
            match after.get(key) {
                Some(entry) => match stored::decode_record(key, &entry.value) {
                    Ok(record) => put.push(record),
                    Err(why) => {
                        tracing::error!(target: "urdd::copies", key = %String::from_utf8_lossy(key), why, "a record of the directory does not read: left out");
                        gone.extend(id_of_key(key));
                    }
                },
                None if before.contains_key(key) => gone.extend(id_of_key(key)),
                None => {}
            }
        }
        self.registry.update(put, gone);
    }

    /// Changes the users with those of `changed`, or reads them all again if `all`.
    fn take_users(&self, entries: &BTreeMap<Key, Entry>, changed: &BTreeSet<Key>, all: bool) {
        let read = |key: &Key, entry: &Entry| -> Option<(String, Result<User, String>)> {
            let name = match stored::user_of_key(key) {
                Ok(name) => name,
                Err(why) => {
                    tracing::error!(target: "urdd::copies", why, "a user's key of the directory does not read");
                    return None;
                }
            };
            let user = stored::decode_user(&name, &entry.value, &self.registry).map(
                |(user, left_out)| {
                    for repo in left_out {
                        tracing::warn!(target: "urdd::copies", user = %name, repo, "the user's entry names a repository the registry does not hold: left out");
                    }
                    user
                },
            );
            if let Err(why) = &user {
                tracing::error!(target: "urdd::copies", user = %name, why, "the user's entry does not read: its tokens are refused");
            }
            Some((name.as_str().to_owned(), user))
        };
        let users = entries
            .range(stored::USERS.to_vec()..)
            .take_while(|(key, _)| key.starts_with(stored::USERS));
        if all {
            let every = users.filter_map(|(key, entry)| read(key, entry)).collect();
            self.roster.replace(every);
            return;
        }
        let mut updates = Vec::new();
        for key in changed.iter().filter(|key| key.starts_with(stored::USERS)) {
            match entries.get(key) {
                Some(entry) => {
                    updates.extend(read(key, entry).map(|(name, user)| (name, Some(user))));
                }
                None => {
                    if let Ok(name) = stored::user_of_key(key) {
                        updates.push((name.as_str().to_owned(), None));
                    }
                }
            }
        }
        self.roster.update(updates);
    }

    /// The entry of `key` in the copy, if any.
    pub(crate) fn entry(&self, key: &[u8]) -> Option<Entry> {
        lock(&self.held).entries.get(key).cloned()
    }

    /// Whether the copy holds the import's mark.
    pub(crate) fn imported(&self) -> bool {
        self.entry(stored::IMPORTED).is_some()
    }

    /// The records whose data this node holds, as the copy holds them.
    pub(crate) fn held_here(&self) -> Vec<Record> {
        let held = lock(&self.held);
        held.entries
            .range(stored::RECORDS.to_vec()..)
            .take_while(|(key, _)| key.starts_with(stored::RECORDS))
            .filter_map(|(key, entry)| stored::decode_record(key, &entry.value).ok())
            .filter(|record| record.holder == self.node)
            .collect()
    }
}

/// Why a user can't be read.
#[derive(Debug)]
pub(crate) enum UserReadError {
    /// The copy can't be made current.
    Copy(CopyError),
    /// The user's entry does not read, for this reason.
    Unread(String),
}

impl fmt::Display for UserReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Copy(error) => error.fmt(f),
            Self::Unread(why) => write!(f, "the user's entry does not read: {why}"),
        }
    }
}

impl std::error::Error for UserReadError {}

/// The keys whose entries differ between `before` and `after`: added, removed, or of
/// another version.
fn changed_keys(before: &BTreeMap<Key, Entry>, after: &BTreeMap<Key, Entry>) -> BTreeSet<Key> {
    let mut changed: BTreeSet<Key> = before
        .keys()
        .filter(|key| !after.contains_key(*key))
        .cloned()
        .collect();
    for (key, entry) in after {
        if before
            .get(key)
            .is_none_or(|was| was.version != entry.version)
        {
            changed.insert(key.clone());
        }
    }
    changed
}

/// The id of the repository whose record is under `key`.
fn id_of_key(key: &[u8]) -> Option<RepoId> {
    std::str::from_utf8(key.strip_prefix(stored::RECORDS)?)
        .ok()?
        .parse()
        .ok()
}

/// The revoked tokens of `entries`.
fn revoked_of(entries: &BTreeMap<Key, Entry>) -> Revoked {
    Revoked::of(
        entries
            .range(stored::REVOKED.to_vec()..)
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(stored::REVOKED))
            .map(|key| key[stored::REVOKED.len()..].to_vec()),
    )
}

/// Whether `error` refuses a call: what a copy read again may answer otherwise.
pub(crate) fn refuses(error: &ConnectError) -> bool {
    matches!(
        error.code,
        ErrorCode::NotFound | ErrorCode::PermissionDenied | ErrorCode::Unauthenticated
    )
}

/// `duration` in nanoseconds, at most `u64::MAX`.
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
