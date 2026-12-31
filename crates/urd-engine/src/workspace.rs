//! Workspaces: made by a user at a changeset, listed, read with their logs, put back to a
//! version of their logs, given the ref their work goes onto, and deleted. Each write is
//! one transaction with the entry of the workspace's log, on the condition of the version
//! the caller read. A deletion takes the workspace's attachments in its transaction.

use std::ops::Bound;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::ObjectBackend;
use urd_types::id::ChangesetId;

use crate::engine::Engine;
use crate::query::page_limit;
use crate::state::{
    Cause, DIR_VALUE, MAX_OWNER_LEN, Move, WORKSPACE_PREFIX, WorkspaceRecord, decode_workspace,
    encode_workspace, land_conflicts_key, log_prefix, owner_key, owner_prefix, workspace_key,
};
use crate::{
    Damage, Error, LogEntry, LogPage, MovesPage, RefName, Refusal, Workspace, WorkspaceInfo,
    WorkspaceName, WorkspacesPage,
};

/// How many times a making of a workspace is tried again when the workspace it found in
/// its way is gone by the time it reads it: deleted meanwhile.
const MAKE_TRIES: usize = 8;

/// How many times a deletion of a workspace reads its attachments again, when a write of
/// one came between its read and its write.
const DELETE_TRIES: usize = 16;

/// How many entries of a log are read at a time to find the entry before one that does not
/// name it: an entry written before the versions were kept.
const LOG_SCAN: usize = 1000;

/// The workspace of `record`, at `version`, as a reader is shown it.
pub(crate) fn info(record: WorkspaceRecord, version: u64) -> WorkspaceInfo {
    WorkspaceInfo {
        head: record.head,
        version,
        owner: record.owner,
        base: record.base,
        made: record.made,
        moved: record.moved,
        onto: record.onto,
    }
}

/// The key that notes the workspace `name` among the workspaces of `owner`.
fn note_of(owner: &str, name: &WorkspaceName) -> Result<Vec<u8>, Error> {
    owner_key(owner, name).ok_or(Error::Refused(Refusal::OwnerTooLong {
        len: owner.len(),
        max: MAX_OWNER_LEN,
    }))
}

/// What a workspace made by `engine` holds at its making: its owner, its note among its
/// owner's, and the times; no ref.
pub(crate) fn made_by<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    head: Option<ChangesetId>,
    base: Option<ChangesetId>,
    millis: i64,
) -> Result<(WorkspaceRecord, Option<Vec<u8>>), Error> {
    let owner = engine.actor().map(str::to_owned);
    let note = owner
        .as_deref()
        .map(|owner| note_of(owner, name))
        .transpose()?;
    let record = WorkspaceRecord {
        head,
        owner,
        base,
        made: Some(millis),
        moved: Some(millis),
        onto: None,
    };
    Ok((record, note))
}

/// Makes the workspace `name` at `base`, its work going onto `onto`. See
/// [`RepoApi::make_workspace`](crate::RepoApi::make_workspace).
pub(crate) async fn make<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    base: Option<ChangesetId>,
    onto: Option<&RefName>,
) -> Result<WorkspaceInfo, Error> {
    if let Some(base) = base
        && !engine.known_named(base).await?
    {
        return Err(Error::Refused(Refusal::UnknownChangeset(base)));
    }
    let key = workspace_key(name);
    for _ in 0..MAKE_TRIES {
        let millis = engine.millis();
        let (mut record, note) = made_by(engine, name, base, base, millis)?;
        record.onto = onto.cloned();
        let entry = Move {
            before: None,
            after: base,
            millis,
            cause: Cause::Made,
            by: record.owner.clone(),
            previous: None,
        };
        let mut writes = vec![Write::Put(key.clone(), encode_workspace(&record))];
        writes.extend(note.map(|note| Write::Put(note, DIR_VALUE.to_vec())));
        writes.push(Write::Append {
            prefix: log_prefix(name),
            value: entry.encode(),
        });
        let txn = Txn::new(vec![Cond::Absent(key.clone())], writes);
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { revision } => {
                engine.tell_move(name, revision, &entry);
                return Ok(info(record, revision));
            }
            Outcome::Conflict { .. } => {
                if let Some((there, _)) = engine.read_record(name).await? {
                    return Err(Error::Refused(Refusal::WorkspaceExists {
                        name: name.clone(),
                        owner: there.owner,
                    }));
                }
            }
        }
    }
    Err(Error::meta(urd_meta::MetaError::Internal(format!(
        "the workspace {name} was made and deleted {MAKE_TRIES} times while it was being made"
    ))))
}

/// A page of the workspaces after `after`, of `owner`'s if given. See
/// [`RepoApi::workspaces`](crate::RepoApi::workspaces).
pub(crate) async fn list<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    owner: Option<&str>,
    after: Option<&WorkspaceName>,
    limit: usize,
) -> Result<WorkspacesPage, Error> {
    let limit = page_limit(limit)?;
    let Some(user) = owner else {
        let mut range = KeyRange::prefix(WORKSPACE_PREFIX);
        if let Some(after) = after {
            range = range.after(&workspace_key(after));
        }
        let read = engine
            .meta
            .scan(range, limit + 1)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() > limit;
        let workspaces = read
            .value
            .into_iter()
            .take(limit)
            .map(|(key, entry)| {
                let name = name_of(&key, WORKSPACE_PREFIX)?;
                let record = decode_workspace(&key, &entry.value)?;
                Ok((name, info(record, entry.version)))
            })
            .collect::<Result<_, Error>>()?;
        return Ok(WorkspacesPage { workspaces, more });
    };
    // No workspace has an owner whose name no key holds.
    let Some(prefix) = owner_prefix(user) else {
        return Ok(WorkspacesPage::default());
    };
    let mut range = KeyRange::prefix(&prefix);
    if let Some(after) = after {
        range = range.after(&[&prefix[..], after.as_str().as_bytes()].concat());
    }
    let read = engine
        .meta
        .scan(range, limit + 1)
        .await
        .map_err(Error::meta)?;
    let more = read.value.len() > limit;
    let names = read
        .value
        .into_iter()
        .take(limit)
        .map(|(key, _)| name_of(&key, &prefix))
        .collect::<Result<Vec<_>, Error>>()?;
    let keys = names.iter().map(workspace_key).collect();
    let records = engine.meta.get_many(keys).await.map_err(Error::meta)?.value;
    let mut workspaces = Vec::with_capacity(names.len());
    for (name, entry) in names.into_iter().zip(records) {
        // Deleted, or deleted and made again by another, between the two reads.
        let Some(entry) = entry else { continue };
        let record = decode_workspace(&workspace_key(&name), &entry.value)?;
        if record.owner.as_deref() == Some(user) {
            workspaces.push((name, info(record, entry.version)));
        }
    }
    Ok(WorkspacesPage { workspaces, more })
}

/// The name of the workspace whose key, under `prefix`, is `key`.
fn name_of(key: &[u8], prefix: &[u8]) -> Result<WorkspaceName, Error> {
    key.strip_prefix(prefix)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| WorkspaceName::new(text).ok())
        .ok_or_else(|| Error::damaged(Damage::NameKey { key: key.to_vec() }))
}

/// The entry of version `version` of the log of the workspace `name`, if there is one.
pub(crate) async fn entry_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    version: u64,
) -> Result<Option<Move>, Error> {
    let key = append_key(&log_prefix(name), version);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    read.value
        .map(|entry| Move::decode(&key, &entry.value).map_err(Error::from))
        .transpose()
}

/// The version of the entry before `moved`, of version `version`, in the log of the
/// workspace `name`: the one it names; none before the entry that made the workspace, the
/// one with no head before that names no version; and for an entry with a head before that
/// names no version, written before the versions were kept, the last entry of the log
/// before it, found by a scan. No workspace was deleted then, so the scan finds no entry of
/// another workspace of the same name.
async fn previous<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    version: u64,
    moved: &Move,
) -> Result<Option<u64>, Error> {
    if moved.previous.is_some() || moved.before.is_none() {
        return Ok(moved.previous);
    }
    let prefix = log_prefix(name);
    let end = Bound::Excluded(append_key(&prefix, version));
    let mut range = KeyRange::new(Bound::Included(prefix.clone()), end);
    let mut last = None;
    loop {
        let read = engine
            .meta
            .scan(range.clone(), LOG_SCAN)
            .await
            .map_err(Error::meta)?;
        let done = read.value.len() < LOG_SCAN;
        if let Some((key, _)) = read.value.last() {
            range = range.after(key);
            let suffix = key
                .strip_prefix(prefix.as_slice())
                .and_then(|suffix| <[u8; 8]>::try_from(suffix).ok())
                .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
            last = Some(u64::from_be_bytes(suffix));
        }
        if done {
            return Ok(last);
        }
    }
}

/// A page of the log of the workspace `name`, newest first. See
/// [`RepoApi::workspace_log`](crate::RepoApi::workspace_log).
pub(crate) async fn log<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    before: Option<u64>,
    limit: usize,
) -> Result<LogPage, Error> {
    let limit = page_limit(limit)?;
    let Some((_, version)) = engine.read_record(name).await? else {
        return Err(Error::Moved { now: None });
    };
    let mut next = match before {
        None => Some(version),
        Some(before) => {
            let Some(moved) = entry_of(engine, name, before).await? else {
                return Err(Error::Refused(Refusal::NoSuchVersion {
                    name: name.clone(),
                    version: before,
                }));
            };
            previous(engine, name, before, &moved).await?
        }
    };
    let mut page = LogPage::default();
    while let Some(version) = next {
        if page.entries.len() == limit {
            page.more = true;
            break;
        }
        let Some(moved) = entry_of(engine, name, version).await? else {
            return Err(Error::damaged(Damage::LogEntry {
                key: append_key(&log_prefix(name), version),
            }));
        };
        next = previous(engine, name, version, &moved).await?;
        page.entries.push(LogEntry { version, moved });
    }
    Ok(page)
}

/// A page of the moves of the name `name` after `after`, oldest first. See
/// [`RepoApi::workspace_moves`](crate::RepoApi::workspace_moves).
pub(crate) async fn moves<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    after: u64,
    limit: usize,
) -> Result<MovesPage, Error> {
    let limit = page_limit(limit)?;
    let prefix = log_prefix(name);
    let range = KeyRange::prefix(&prefix).after(&append_key(&prefix, after));
    let read = engine
        .meta
        .scan(range, limit + 1)
        .await
        .map_err(Error::meta)?;
    let more = read.value.len() > limit;
    let entries = read
        .value
        .into_iter()
        .take(limit)
        .map(|(key, entry)| {
            let version = key
                .strip_prefix(prefix.as_slice())
                .and_then(|suffix| <[u8; 8]>::try_from(suffix).ok())
                .map(u64::from_be_bytes)
                .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
            let moved = Move::decode(&key, &entry.value)?;
            Ok(LogEntry { version, moved })
        })
        .collect::<Result<_, Error>>()?;
    Ok(MovesPage { entries, more })
}

/// The answer to a write of the workspace `name` that expected version `expected`, and
/// found it not there or elsewhere: the lost race, with the workspace as it is now.
async fn lost<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
) -> Error {
    match engine.read_workspace(name).await {
        Ok(now) => Error::Moved { now },
        Err(error) => error,
    }
}

/// The workspace `name` as its key holds it, if it is at version `expected`; else the lost
/// race.
async fn at_expected<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    expected: u64,
) -> Result<WorkspaceRecord, Error> {
    match engine.read_record(name).await? {
        Some((record, version)) if version == expected => Ok(record),
        Some((record, version)) => Err(Error::Moved {
            now: Some(Workspace {
                head: record.head,
                version,
            }),
        }),
        None => Err(Error::Moved { now: None }),
    }
}

/// Puts the head of the workspace `name` back to that of version `version` of its log. See
/// [`RepoApi::restore_workspace`](crate::RepoApi::restore_workspace).
pub(crate) async fn restore<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    version: u64,
    expected: u64,
) -> Result<WorkspaceInfo, Error> {
    let record = at_expected(engine, name, expected).await?;
    // The entry restored, and the last one: a restore of the version the last entry moved
    // from is an undo of it.
    let prefix = log_prefix(name);
    let keys = vec![append_key(&prefix, version), append_key(&prefix, expected)];
    let read = engine
        .meta
        .get_many(keys.clone())
        .await
        .map_err(Error::meta)?;
    let mut entries = keys.iter().zip(read.value).map(|(key, entry)| {
        entry
            .map(|entry| Move::decode(key, &entry.value).map_err(Error::from))
            .transpose()
    });
    let (Some(entry), last) = (
        entries.next().transpose()?.flatten(),
        entries.next().transpose()?.flatten(),
    ) else {
        return Err(Error::Refused(Refusal::NoSuchVersion {
            name: name.clone(),
            version,
        }));
    };
    let undone = last.is_some_and(|last| last.previous == Some(version));
    let millis = engine.millis();
    let restored = WorkspaceRecord {
        head: entry.after,
        moved: Some(millis),
        ..record.clone()
    };
    let moved = Move {
        before: record.head,
        after: entry.after,
        millis,
        cause: if undone {
            Cause::Undone { version }
        } else {
            Cause::Restored { version }
        },
        by: engine.actor().map(str::to_owned),
        previous: Some(expected),
    };
    let key = workspace_key(name);
    let txn = Txn::new(
        vec![Cond::VersionEq(key.clone(), expected)],
        vec![
            Write::Put(key, encode_workspace(&restored)),
            Write::Append {
                prefix: log_prefix(name),
                value: moved.encode(),
            },
        ],
    );
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_move(name, revision, &moved);
            Ok(info(restored, revision))
        }
        Outcome::Conflict { .. } => Err(lost(engine, name).await),
    }
}

/// Sets the ref the work of the workspace `name` goes onto. See
/// [`RepoApi::set_workspace_onto`](crate::RepoApi::set_workspace_onto).
pub(crate) async fn set_onto<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    onto: Option<&RefName>,
    expected: u64,
) -> Result<WorkspaceInfo, Error> {
    let record = at_expected(engine, name, expected).await?;
    if record.onto.as_ref() == onto {
        return Ok(info(record, expected));
    }
    let set = WorkspaceRecord {
        onto: onto.cloned(),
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
    let key = workspace_key(name);
    let txn = Txn::new(
        vec![Cond::VersionEq(key.clone(), expected)],
        vec![
            Write::Put(key, encode_workspace(&set)),
            Write::Append {
                prefix: log_prefix(name),
                value: moved.encode(),
            },
        ],
    );
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_move(name, revision, &moved);
            Ok(info(set, revision))
        }
        Outcome::Conflict { .. } => Err(lost(engine, name).await),
    }
}

/// Deletes the workspace `name`, and its attachments with it. See
/// [`RepoApi::delete_workspace`](crate::RepoApi::delete_workspace).
pub(crate) async fn delete<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    expected: u64,
) -> Result<(), Error> {
    let key = workspace_key(name);
    for _ in 0..DELETE_TRIES {
        let record = at_expected(engine, name, expected).await?;
        let millis = engine.millis();
        let by = engine.actor().map(str::to_owned);
        let going = crate::attach::going_with(engine, name, by.as_deref(), millis).await?;
        let moved = Move {
            before: record.head,
            after: None,
            millis,
            cause: Cause::Deleted,
            by,
            previous: Some(expected),
        };
        // With the records of its refused lands, if it has some.
        let mut writes = vec![
            Write::Delete(key.clone()),
            Write::Delete(land_conflicts_key(name)),
        ];
        if let Some(user) = &record.owner {
            writes.push(Write::Delete(note_of(user, name)?));
        }
        writes.push(Write::Append {
            prefix: log_prefix(name),
            value: moved.encode(),
        });
        writes.extend(going.writes);
        // The workspace's own condition first: its failure is a lost race.
        let mut conditions = vec![Cond::VersionEq(key.clone(), expected)];
        conditions.extend(going.conditions);
        match engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { revision } => {
                engine.tell_move(name, revision, &moved);
                // The history of its attachments, hidden by the transaction, deleted now. A
                // failure leaves it to the next deletion of the name: the workspace is
                // deleted all the same.
                let _ = crate::attach::sweep(engine, name, revision).await;
                return Ok(());
            }
            Outcome::Conflict { failed } if failed.contains(&0) => {
                return Err(lost(engine, name).await);
            }
            // Its attachments changed meanwhile: read them again.
            Outcome::Conflict { .. } => {}
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}
