//! The bubbles of workspaces: how an engine acts in one, and how a workspace dropped goes
//! through the trash; what a land promotes out of one is in [`promote`]. See
//! [Bubbles](crate#bubbles).

pub(crate) mod promote;

use std::ops::Bound;
use std::sync::Arc;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend, StoreError};
use urd_types::id::ChangesetId;

use crate::engine::Engine;
use crate::scope::{InRound, Scope};
use crate::state::{
    Cause, DropCause, DroppedWorkspace, EXPIRY_PREFIX, INDEX_VALUE, Move, TRASH_PREFIX,
    decode_dropped, decode_expiry_key, decode_trash_key, decode_workspace, dropped_key,
    encode_dropped, encode_index, encode_workspace, expiry_key, index_key, log_prefix, trash_key,
    workspace_key,
};
use crate::{Error, Refusal, WorkspaceInfo, WorkspaceName};

/// How many days a bubble stays in the trash by default, before a sweep removes it.
pub const TRASH_DAYS: u32 = 7;

/// A day, in milliseconds.
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

/// The most bubbles a sweep, or the drop of expired workspaces, handles in one call: one
/// that handles as many leaves more for the next.
pub const SWEEP_BATCH: usize = 1000;

/// The most operations of a transaction of a sweep: small enough that a read that comes
/// meanwhile waits for a short commit alone.
const SWEEP_OPS: usize = 100;

/// Lets the other tasks run before it goes on: pending once, and woken at once.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return std::task::Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
    .await;
}

/// The most bubbles a sweep claims in one transaction, each with at most three of its
/// operations.
const CLAIMS_PER_TXN: usize = SWEEP_OPS / 3;

impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    /// The id of a new bubble: 16 random bytes, which no other bubble takes.
    pub(crate) fn new_bubble(&self) -> Result<BubbleId, Error> {
        let mut bytes = [0; BubbleId::LEN];
        self.env().fill_random(&mut bytes).map_err(|error| {
            Error::meta(urd_meta::MetaError::Internal(format!(
                "no random bytes for a bubble: {error}"
            )))
        })?;
        Ok(BubbleId::from_bytes(bytes))
    }

    /// The same engine, acting in the workspace `name`: what it puts goes to the
    /// workspace's bubble, and what it reads is looked for there first, then in the
    /// permanent store (see [Bubbles](crate#bubbles)). The bubble is read from the
    /// workspace's record at the first call that needs it; a workspace made before bubbles,
    /// or none of that name, reads and writes the permanent store. A server's engine for a
    /// caller that names its workspace; the command line's, in the workspace it follows.
    #[must_use]
    pub fn in_workspace(&self, name: &WorkspaceName) -> Self {
        if self.objects.scope().names(name) {
            return self.clone();
        }
        let (meta, named) = (self.meta.clone(), name.clone());
        let resolve: crate::scope::Resolve = Arc::new(move || {
            let (meta, name) = (meta.clone(), named.clone());
            Box::pin(async move { bubble_of(&meta, &name).await })
        });
        let mut engine = self.clone();
        engine.objects = self.objects.with_scope(Scope::named(name.clone(), resolve));
        engine
    }

    /// The same engine, as a server's: a call that writes a workspace acts in it (see
    /// [`in_workspace`](Self::in_workspace)) even when the caller names no workspace, so
    /// that it reads the workspace's work and writes to its bubble. An engine that is not
    /// told so, as the command line's for a repository on disk, writes the permanent store
    /// unless it acts in a workspace.
    #[must_use]
    pub fn serving(mut self) -> Self {
        self.serves = true;
        self
    }

    /// The engine a call that writes the workspace `name` runs in: in that workspace, if
    /// this engine acts in one, so that a caller in one workspace never writes another's
    /// changesets in its own bubble, or if it is a server's ([`serving`](Self::serving));
    /// else as it is, in the permanent store, as an engine does unless told.
    pub(crate) fn for_workspace(&self, name: &WorkspaceName) -> Self {
        if self.objects.scope().is_permanent() && !self.serves {
            self.clone()
        } else {
            self.in_workspace(name)
        }
    }

    /// The same engine, in the bubble `bubble`: the permanent store alone for `None`.
    pub(crate) fn in_bubble(&self, bubble: Option<BubbleId>) -> Self {
        let mut engine = self.clone();
        engine.objects = self.objects.with_scope(Scope::of(bubble));
        engine
    }

    /// The same engine, for a round of lands of workspaces whose bubbles are `bubbles`:
    /// it reads the permanent store, then each bubble, and writes the permanent store, as
    /// what a land writes is what lands (see [`promote`]).
    pub(crate) fn in_round(&self, bubbles: impl IntoIterator<Item = BubbleId>) -> Self {
        let bubbles: Vec<BubbleId> = bubbles.into_iter().collect();
        let mut engine = self.clone();
        engine.objects = self.objects.with_scope(if bubbles.is_empty() {
            Scope::Permanent
        } else {
            Scope::Round(Arc::new(InRound::new(bubbles)))
        });
        engine
    }

    /// Whether this engine sees the changeset `id`, whose index entry names the bubble
    /// `bubble`: it does if it reads that bubble, or if a bubble it reads holds the
    /// changeset, made there as well. Two workspaces may make the same changeset, and its
    /// entry names the first that made it (see [`Engine::index_writes`]). The permanent
    /// store never sees it.
    pub(crate) async fn sees_bubble(
        &self,
        bubble: BubbleId,
        id: ChangesetId,
    ) -> Result<bool, Error> {
        let seen = self.objects.sees().await.map_err(Error::objects)?;
        if seen.contains(&bubble) {
            return Ok(true);
        }
        for other in seen {
            let ns = Namespace::Public.in_bubble(other);
            if self
                .objects
                .inner()
                .has_in(&ns, id.hash())
                .await
                .map_err(Error::objects)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The conditions and the writes that make `ids` known, changesets this engine just
    /// made, for a transaction that puts [`KNOWN_KEY`](crate::state::KNOWN_KEY) as well.
    ///
    /// An engine of the permanent store writes each entry empty: what it made is in the
    /// permanent store, whichever bubble made it before.
    ///
    /// An engine that writes in a bubble writes the entry of each that has none, naming its
    /// bubble, on the condition that it still has none; it never writes over an entry:
    /// - an empty one says the changeset is in the permanent store, and known to every
    ///   caller: a land promoted it, or someone made it there. A bubble's name over it
    ///   would hide it from all but that bubble's workspace, the head of a ref as well;
    /// - one that names another bubble keeps naming it: that bubble's workspace sees the
    ///   changeset by its entry, this one by its own copy (see [`Engine::sees_bubble`]).
    ///
    /// A promotion that writes an entry empty after the read makes the transaction fail its
    /// condition: the caller tries again, and finds it written.
    pub(crate) async fn index_writes(
        &self,
        ids: &[ChangesetId],
    ) -> Result<(Vec<Cond>, Vec<Write>), Error> {
        let Some(bubble) = self.objects.bubble().await.map_err(Error::objects)? else {
            let writes = ids
                .iter()
                .map(|&id| Write::Put(index_key(id), INDEX_VALUE.to_vec()))
                .collect();
            return Ok((Vec::new(), writes));
        };
        let keys: Vec<Vec<u8>> = ids.iter().map(|&id| index_key(id)).collect();
        let read = self
            .meta
            .get_many(keys.clone())
            .await
            .map_err(Error::meta)?;
        let value = encode_index(Some(bubble));
        let (mut conds, mut writes) = (Vec::new(), Vec::new());
        for (key, entry) in keys.into_iter().zip(read.value) {
            if entry.is_none() {
                conds.push(Cond::Absent(key.clone()));
                writes.push(Write::Put(key, value.clone()));
            }
        }
        Ok((conds, writes))
    }

    /// The bubble of the workspace `name`, as its record holds it: `None` for a workspace
    /// made before bubbles, or none of the name.
    pub(crate) async fn bubble_of(&self, name: &WorkspaceName) -> Result<Option<BubbleId>, Error> {
        Ok(self
            .read_record(name)
            .await?
            .and_then(|(record, _)| record.bubble))
    }

    /// The error of a call on the workspace `name`, which is not there: refused if it was
    /// dropped, else the workspace moved to nothing.
    pub(crate) async fn missing_workspace(&self, name: &WorkspaceName) -> Error {
        match self.read_dropped(name).await {
            Ok(Some((dropped, _))) => dropped_refusal(name, &dropped),
            Ok(None) => Error::Moved { now: None },
            Err(error) => error,
        }
    }

    /// `answer`, of a call on the workspace `name`: where it found no workspace, or a bubble
    /// in the trash, the refusal of a workspace dropped if it was one.
    pub(crate) async fn or_dropped<T>(
        &self,
        name: &WorkspaceName,
        answer: Result<T, Error>,
    ) -> Result<T, Error> {
        match answer {
            Err(Error::Moved { now: None }) => Err(self.missing_workspace(name).await),
            Err(Error::Refused(Refusal::WorkspaceDropped {
                name: None,
                removed,
            })) => Err(Error::Refused(Refusal::WorkspaceDropped {
                name: Some(name.clone()),
                removed,
            })),
            answer => answer,
        }
    }

    /// The workspace last dropped under the name `name`, with its version.
    pub(crate) async fn read_dropped(
        &self,
        name: &WorkspaceName,
    ) -> Result<Option<(DroppedWorkspace, u64)>, Error> {
        let key = dropped_key(name);
        let read = self.meta.get(&key).await.map_err(Error::meta)?;
        let Some(entry) = read.value else {
            return Ok(None);
        };
        Ok(Some((decode_dropped(&key, &entry.value)?, entry.version)))
    }

    /// How many days a bubble stays in the trash before [`sweep_trash`](Self::sweep_trash)
    /// removes it, and a workspace dropped can be brought back: [`TRASH_DAYS`] unless told
    /// otherwise ([`with_trash_days`](Self::with_trash_days)).
    pub fn trash_days(&self) -> u32 {
        self.trash_days
    }

    /// The same engine, keeping bubbles `days` days in the trash.
    #[must_use]
    pub fn with_trash_days(mut self, days: u32) -> Self {
        self.trash_days = days;
        self
    }

    /// The time a bubble dropped at `dropped` leaves the trash.
    fn out_of_trash(&self, dropped: i64) -> i64 {
        dropped.saturating_add(i64::from(self.trash_days).saturating_mul(DAY_MILLIS))
    }

    /// Drops each workspace whose expiry passed, as a deletion would (see
    /// [`RepoApi::set_workspace_expiry`](crate::RepoApi::set_workspace_expiry)), and gives
    /// their names: at most a thousand a call. A server runs it now and then; a workspace
    /// nobody gave an expiry is never dropped by it.
    ///
    /// They are dropped a transaction for many, as many as a transaction holds; if another
    /// call moved one of them meanwhile, or the transaction fails, each of those alone.
    ///
    /// # Errors
    ///
    /// The first failure, once each workspace was tried: those dropped stay dropped, and a
    /// workspace whose drop fails does not keep the others from theirs.
    pub async fn drop_expired(&self) -> Result<Vec<WorkspaceName>, Error> {
        let now = self.millis();
        let end = [
            EXPIRY_PREFIX,
            &(u64::try_from(now).unwrap_or(0).saturating_add(1)).to_be_bytes(),
        ]
        .concat();
        let range = KeyRange::new(
            Bound::Included(EXPIRY_PREFIX.to_vec()),
            Bound::Excluded(end),
        );
        let read = self
            .meta
            .scan(range, SWEEP_BATCH)
            .await
            .map_err(Error::meta)?;
        let mut drops = Vec::new();
        for (key, _) in read.value {
            let Some((expires, name)) = decode_expiry_key(&key) else {
                continue;
            };
            let Some((record, version)) = self.read_record(&name).await? else {
                continue;
            };
            // A key left by an expiry changed since: the record says.
            if record.expires != Some(expires) {
                continue;
            }
            match crate::workspace::prepare_drop(self, &name, version, DropCause::Expired).await {
                Ok(dropping) => drops.push((name, version, dropping)),
                // Moved meanwhile: the next run reads it again.
                Err(Error::Moved { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        // As many in a transaction as its operations allow; one that needs more, alone.
        let (mut dropped, mut failed) = (Vec::new(), None);
        let (mut start, mut ops) = (0, 0);
        for end in 0..=drops.len() {
            let more = drops
                .get(end)
                .map(|(_, _, dropping)| dropping.conditions.len() + dropping.writes.len());
            let full = more.is_none_or(|more| ops + more > crate::land::MAX_OPS);
            if end > start && full {
                self.drop_together(&drops[start..end], (&mut dropped, &mut failed))
                    .await;
                (start, ops) = (end, 0);
            }
            ops += more.unwrap_or(0);
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(dropped),
        }
    }

    /// Drops the workspaces of `drops`, each read at its version, in one transaction, or
    /// each alone if another call moved one of them meanwhile or the transaction failed.
    /// Adds the names of those dropped to `dropped`, and keeps in `failed` the first
    /// failure, if there was none before.
    async fn drop_together(
        &self,
        drops: &[(WorkspaceName, u64, crate::workspace::Dropping)],
        (dropped, failed): (&mut Vec<WorkspaceName>, &mut Option<Error>),
    ) {
        let mut conditions = Vec::new();
        let mut writes = Vec::new();
        for (_, _, dropping) in drops {
            conditions.extend(dropping.conditions.iter().cloned());
            writes.extend(dropping.writes.iter().cloned());
        }
        let txn = Txn::new(conditions, writes);
        if let Ok(Outcome::Committed { revision }) = self.meta.txn(txn).await {
            dropped.extend(drops.iter().map(|(name, ..)| name.clone()));
            let done: Vec<_> = drops.iter().map(|(_, _, dropping)| dropping).collect();
            // The workspaces are dropped: a bubble left out of the store's trash by a
            // failure here goes there before the sweep removes it.
            if let Err(error) = crate::workspace::finish_drops(self, &done, revision).await {
                failed.get_or_insert(error);
            }
            return;
        }
        for (name, version, _) in drops {
            match crate::workspace::drop_workspace(self, name, *version, DropCause::Expired).await {
                Ok(()) => dropped.push(name.clone()),
                // Moved meanwhile: the next run reads it again.
                Err(Error::Moved { .. } | Error::Refused(Refusal::ChangedDuringCall)) => {}
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
    }

    /// Removes from the store's trash each bubble dropped more than
    /// [`trash_days`](Self::trash_days) ago: at most a thousand a call, the oldest first.
    /// Gives how many it removed. A server runs it now and then. Nothing else ever removes
    /// a bubble.
    ///
    /// It claims them first, in transactions on the condition that each key of the trash
    /// is as it read it: the workspace dropped with each is noted removed, so that an
    /// undeletion that read it before fails at its own transaction, and one after refuses.
    /// An undeletion that took its key away first keeps its bubble: the claim leaves that
    /// one out. Only then does the store move to its trash what a drop cut short left out
    /// of it, and remove the bubbles; then their keys go. Each transaction holds at most
    /// [`SWEEP_OPS`] operations, the task yielding between two, so that reads meanwhile
    /// wait behind no long commit.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if a store fails: what was removed stays removed, and running it
    /// again finishes what was claimed.
    pub async fn sweep_trash(&self) -> Result<usize, Error> {
        let now = self.millis();
        let before = now.saturating_sub(i64::from(self.trash_days).saturating_mul(DAY_MILLIS));
        let end = [
            TRASH_PREFIX,
            &u64::try_from(before).unwrap_or(0).to_be_bytes(),
        ]
        .concat();
        let range = KeyRange::new(Bound::Included(TRASH_PREFIX.to_vec()), Bound::Excluded(end));
        let read = self
            .meta
            .scan(range, SWEEP_BATCH)
            .await
            .map_err(Error::meta)?;
        let found: Vec<InTrash> = read
            .value
            .into_iter()
            .filter_map(|(key, entry)| {
                let (_, bubble) = decode_trash_key(&key)?;
                let name = std::str::from_utf8(&entry.value)
                    .ok()
                    .and_then(|name| WorkspaceName::new(name).ok());
                Some(InTrash {
                    key,
                    version: entry.version,
                    bubble,
                    name,
                })
            })
            .collect();
        if found.is_empty() {
            return Ok(0);
        }
        let claimed = self.claim(found, now).await?;
        if claimed.is_empty() {
            return Ok(0);
        }
        let bubbles: Vec<BubbleId> = claimed.iter().map(|one| one.bubble).collect();
        let store = self.objects.inner();
        // A drop whose last step failed left its bubble out of the trash: in it first.
        store.drop_bubbles(&bubbles).await.map_err(Error::objects)?;
        store
            .remove_bubbles(&bubbles)
            .await
            .map_err(Error::objects)?;
        for part in claimed.chunks(SWEEP_OPS) {
            let keys = part
                .iter()
                .map(|one| Write::Delete(one.key.clone()))
                .collect();
            self.meta
                .txn(Txn::new(Vec::new(), keys))
                .await
                .map_err(Error::meta)?;
            yield_now().await;
        }
        Ok(claimed.len())
    }

    /// Claims each of `found` for removal at `now`, as [`sweep_trash`](Self::sweep_trash)
    /// says: [`CLAIMS_PER_TXN`] in a transaction, or, if another call changed one of them
    /// meanwhile, each of those in one of its own. Gives those claimed.
    async fn claim(&self, found: Vec<InTrash>, now: i64) -> Result<Vec<InTrash>, Error> {
        let mut claimed = Vec::new();
        let mut found = found.into_iter().peekable();
        while found.peek().is_some() {
            let part: Vec<InTrash> = found.by_ref().take(CLAIMS_PER_TXN).collect();
            if self.claim_txn(&part, now).await? {
                claimed.extend(part);
                yield_now().await;
                continue;
            }
            for one in part {
                if self.claim_txn(std::slice::from_ref(&one), now).await? {
                    claimed.push(one);
                }
            }
        }
        Ok(claimed)
    }

    /// Whether the transaction that claims `found` for removal at `now` committed: on the
    /// condition that each key of the trash is as read, and each workspace dropped with one
    /// of them as read, which it notes removed.
    async fn claim_txn(&self, found: &[InTrash], now: i64) -> Result<bool, Error> {
        let mut conditions = Vec::new();
        let mut writes = Vec::new();
        for one in found {
            conditions.push(Cond::VersionEq(one.key.clone(), one.version));
            let Some(name) = &one.name else { continue };
            // The record of a later drop under the name is not this bubble's.
            if let Some((mut dropped, version)) = self.read_dropped(name).await?
                && dropped.record.bubble == Some(one.bubble)
                && dropped.removed.is_none()
            {
                dropped.removed = Some(now);
                conditions.push(Cond::VersionEq(dropped_key(name), version));
                writes.push(Write::Put(dropped_key(name), encode_dropped(&dropped)));
            }
        }
        let txn = Txn::new(conditions, writes);
        match self.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => Ok(true),
            Outcome::Conflict { .. } => Ok(false),
        }
    }
}

/// A bubble found in the trash by a sweep: its key there, as read, and the name of the
/// workspace dropped with it, if the key's value is one.
struct InTrash {
    key: Vec<u8>,
    version: u64,
    bubble: BubbleId,
    name: Option<WorkspaceName>,
}

/// The bubble of the workspace `name` in `meta`: its record's, or that of the workspace
/// last dropped under its name, whose bubble is in the trash (so that a put there is
/// refused, not made in the permanent store); `None` if there is neither, or it has none.
async fn bubble_of<M: MetaBackend>(
    meta: &M,
    name: &WorkspaceName,
) -> Result<Option<BubbleId>, StoreError> {
    let keys = vec![workspace_key(name), dropped_key(name)];
    let read = meta
        .get_many(keys.clone())
        .await
        .map_err(StoreError::failed)?;
    let mut found = read.value.into_iter();
    if let Some(Some(entry)) = found.next() {
        let record = decode_workspace(&keys[0], &entry.value).map_err(StoreError::failed)?;
        return Ok(record.bubble);
    }
    if let Some(Some(entry)) = found.next() {
        let dropped = decode_dropped(&keys[1], &entry.value).map_err(StoreError::failed)?;
        return Ok(dropped.record.bubble);
    }
    Ok(None)
}

/// The refusal of a call on the workspace `name`, dropped as `dropped` says.
fn dropped_refusal(name: &WorkspaceName, dropped: &DroppedWorkspace) -> Error {
    Error::Refused(Refusal::WorkspaceDropped {
        name: Some(name.clone()),
        removed: dropped.removed.is_some(),
    })
}

/// Brings back the workspace `name`, dropped less than the trash's days ago, with its
/// objects. See [`RepoApi::undelete_workspace`](crate::RepoApi::undelete_workspace).
pub(crate) async fn undelete<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
) -> Result<WorkspaceInfo, Error> {
    let Some((dropped, version)) = engine.read_dropped(name).await? else {
        return Err(match engine.read_record(name).await? {
            Some((record, _)) => exists(name, record),
            None => Error::Moved { now: None },
        });
    };
    let now = engine.millis();
    if dropped.removed.is_some() || now >= engine.out_of_trash(dropped.dropped) {
        return Err(Error::Refused(Refusal::WorkspaceDropped {
            name: Some(name.clone()),
            removed: true,
        }));
    }
    if let Some(found) = engine.read_record(name).await? {
        return Err(exists(name, found.0));
    }
    // The objects first: no workspace there is has its bubble in the trash.
    if let Some(bubble) = &dropped.record.bubble {
        match engine.objects.inner().restore_bubble(bubble).await {
            Ok(_) => {}
            Err(StoreError::BeingRemoved { .. }) => {
                return Err(Error::Refused(Refusal::WorkspaceDropped {
                    name: Some(name.clone()),
                    removed: true,
                }));
            }
            Err(error) => return Err(Error::objects(error)),
        }
    }
    let (txn, record, moved) = undelete_txn(name, &dropped, version, now);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_move(name, revision, &moved);
            Ok(crate::workspace::info(record, revision))
        }
        Outcome::Conflict { .. } => {
            // Another made the name meanwhile, or undeleted it: back to the trash, unless
            // the workspace there is the one dropped, with its bubble.
            let now_there = engine.read_record(name).await?;
            let ours = now_there
                .as_ref()
                .is_some_and(|(record, _)| record.bubble == dropped.record.bubble);
            if !ours && let Some(bubble) = &dropped.record.bubble {
                let store = engine.objects.inner();
                store
                    .drop_bubbles(std::slice::from_ref(bubble))
                    .await
                    .map_err(Error::objects)?;
            }
            match now_there {
                Some((record, _)) if !ours => Err(exists(name, record)),
                _ => Err(Error::Refused(Refusal::ChangedDuringCall)),
            }
        }
    }
}

/// The refusal of a workspace brought back where `record`, another, is.
fn exists(name: &WorkspaceName, record: crate::state::WorkspaceRecord) -> Error {
    Error::Refused(Refusal::WorkspaceExists {
        name: name.clone(),
        owner: record.owner,
    })
}

/// The transaction that brings back the workspace `name`, dropped as `dropped` says at
/// version `version`, at `now`: the workspace as it was (an expiry passed taken away, or it
/// would be dropped again at once), its note among its owner's, its expiry, the entry of
/// its log; the record of the drop and its bubble's key of the trash deleted. On the
/// conditions that no workspace has the name, and the drop is the one read.
fn undelete_txn(
    name: &WorkspaceName,
    dropped: &DroppedWorkspace,
    version: u64,
    now: i64,
) -> (Txn, crate::state::WorkspaceRecord, Move) {
    let mut record = dropped.record.clone();
    record.expires = record.expires.filter(|&expires| expires > now);
    record.moved = Some(now);
    let moved = Move {
        before: None,
        after: record.head,
        millis: now,
        cause: Cause::Made,
        by: None,
        previous: None,
    };
    let key = workspace_key(name);
    let mut writes = vec![
        Write::Put(key.clone(), encode_workspace(&record)),
        Write::Delete(dropped_key(name)),
        Write::Append {
            prefix: log_prefix(name),
            value: moved.encode(),
        },
    ];
    if let Some(user) = &record.owner
        && let Some(note) = crate::state::owner_key(user, name)
    {
        writes.push(Write::Put(note, crate::state::DIR_VALUE.to_vec()));
    }
    if let Some(bubble) = &record.bubble {
        writes.push(Write::Delete(trash_key(dropped.dropped, bubble)));
    }
    if let Some(expires) = record.expires {
        writes.push(Write::Put(expiry_key(expires, name), Vec::new()));
    }
    let conditions = vec![
        Cond::Absent(key),
        Cond::VersionEq(dropped_key(name), version),
    ];
    (Txn::new(conditions, writes), record, moved)
}

/// Sets when the workspace `name` is dropped, if it is at version `expected`: one version
/// of its log, its head where it was, as a change of the ref its work goes onto writes
/// (`retargeted`), and its key of expiry moved. See
/// [`RepoApi::set_workspace_expiry`](crate::RepoApi::set_workspace_expiry).
pub(crate) async fn set_expiry<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    expires: Option<i64>,
    expected: u64,
) -> Result<WorkspaceInfo, Error> {
    let key = workspace_key(name);
    let record = match engine.read_record(name).await? {
        Some((record, version)) if version == expected => record,
        Some((record, version)) => {
            return Err(Error::Moved {
                now: Some(crate::Workspace {
                    head: record.head,
                    version,
                }),
            });
        }
        None => return Err(engine.missing_workspace(name).await),
    };
    if record.expires == expires {
        return Ok(crate::workspace::info(record, expected));
    }
    let set = crate::state::WorkspaceRecord {
        expires,
        ..record.clone()
    };
    let moved = Move {
        before: record.head,
        after: record.head,
        millis: engine.millis(),
        cause: Cause::Retargeted,
        by: engine.actor().map(str::to_owned),
        previous: Some(expected),
    };
    let mut writes = vec![
        Write::Put(key.clone(), encode_workspace(&set)),
        Write::Append {
            prefix: log_prefix(name),
            value: moved.encode(),
        },
    ];
    if let Some(before) = record.expires {
        writes.push(Write::Delete(expiry_key(before, name)));
    }
    if let Some(expires) = expires {
        writes.push(Write::Put(expiry_key(expires, name), Vec::new()));
    }
    let txn = Txn::new(vec![Cond::VersionEq(key, expected)], writes);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_move(name, revision, &moved);
            Ok(crate::workspace::info(set, revision))
        }
        Outcome::Conflict { .. } => Err(match engine.read_workspace(name).await {
            Ok(now) => Error::Moved { now },
            Err(error) => error,
        }),
    }
}
