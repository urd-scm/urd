//! `urd commit -m <MESSAGE>...`: records every change of the working copy as a changeset,
//! the new head of the workspace.
//!
//! In this order, each step stopping the command if it fails, with nothing before it to
//! undo:
//!
//! 1. **The message.** Each `-m` is a paragraph: white space at its end is dropped, an
//!    empty one is left out, and the others are joined by one blank line. None left is
//!    `empty-message`.
//! 2. **Who.** The identity of the configuration (`no-identity` if missing), before any
//!    work.
//! 3. **The status**, as `urd status` takes it (see [`repo::scan`]), with the head of the
//!    workspace and its version.
//! 4. A problem in it is `problems`, which lists them; no change is `nothing-to-commit`.
//! 5. **The contents** of the added and modified files, in the order of paths: the engine
//!    is asked which it lacks, and those are read and checked against what the status said
//!    ([`read_verified`]), then sent, in calls within the engine's bounds. One call of
//!    contents at most is in memory. A content the engine holds is not read, nor one read
//!    already for another path. A file that is no longer what the status said is
//!    `changed-during-read`: run the command again.
//! 6. **The changeset**: the head as its parent, if there is one; the file changes, a
//!    deletion for a removed file, sent first as nodes if their list is too long to be
//!    inline; the identity as author, the time of the environment's clock with the offset
//!    of the local time zone (UTC, with a warning, if the program could not tell it), and
//!    a fresh change id.
//! 7. **The creation**, on the condition that the workspace is still at the version read
//!    at step 3: `workspace-moved` if it is not, `rejected` if the engine refuses the
//!    changeset.
//!
//! A crash at any point leaves the repository whole: the head is the old one or the new
//! one, and the next status says which. The stat cache was saved at step 3, so a status
//! right after a commit reads no file that did not move.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Serialize, Serializer};
use urd_engine::{Error, MAX_CALL_BYTES, MAX_ITEMS, RepoApi, Workspace, WorkspaceName};
use urd_env::Env;
use urd_types::changeset::{
    BuiltFileChanges, Changeset, FileChange, FileChangesBuilder, Person, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;
use urd_wc::{Change, FileState, VerifyError, read_verified};

use crate::commands::status::{problem_entry, problem_line, system_path};
use crate::context::Context;
use crate::failure::{Details, Failure, WorkspaceEntry};
use crate::output::Answer;
use crate::repo::{self, FAULT_HINT, engine_failure, for_person};
use crate::repository::Location;

/// The answer of `urd commit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Commit {
    /// The id of the changeset made: the new head.
    #[serde(serialize_with = "id")]
    pub changeset: ChangesetId,
    /// Its parents: the head before it, or none.
    #[serde(serialize_with = "ids")]
    pub parents: Vec<ChangesetId>,
    /// The number of files added.
    pub added: u64,
    /// The number of files modified.
    pub modified: u64,
    /// The number of files removed.
    pub removed: u64,
}

fn id<S: Serializer>(id: &ChangesetId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

fn ids<S: Serializer>(ids: &[ChangesetId], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(ids.iter().map(ToString::to_string))
}

/// The digits of an id that a person is shown.
pub const SHORT_ID_DIGITS: usize = 12;

/// The first [`SHORT_ID_DIGITS`] digits of `id`.
pub fn short(id: &ChangesetId) -> String {
    let mut text = id.to_string();
    text.truncate(SHORT_ID_DIGITS);
    text
}

impl Answer for Commit {
    const SCHEMA: &'static str = "urd.commit.v1";

    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "committed {}: {} added, {} modified, {} removed",
            short(&self.changeset),
            self.added,
            self.modified,
            self.removed
        )
    }
}

/// Runs `urd commit`, whose message is the paragraphs `messages`.
///
/// # Errors
///
/// See the [module documentation](self) for each, in order.
pub async fn run<E: Env>(messages: &[String], context: &mut Context<E>) -> Result<Commit, Failure> {
    let message = message_of(messages)?;
    let author = context.identity().await?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let what = What {
        message,
        author,
        offset: context.utc_offset(),
    };
    let repo = repo::open(&env, &location).await?;
    let mut warnings = Vec::new();
    let made = commit(
        &env,
        &repo.engine,
        &location,
        context.cwd(),
        what,
        &mut warnings,
    )
    .await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    made
}

/// The message of the paragraphs `messages`: each without the white space at its end, the
/// empty ones left out, joined by one blank line.
///
/// # Errors
///
/// `empty-message` if nothing is left.
pub fn message_of(messages: &[String]) -> Result<String, Failure> {
    let paragraphs: Vec<&str> = messages
        .iter()
        .map(|paragraph| paragraph.trim_end())
        .filter(|paragraph| !paragraph.is_empty())
        .collect();
    if paragraphs.is_empty() {
        return Err(Failure::new(
            "the message is empty",
            Some("give one with -m: each -m is a paragraph".to_owned()),
            Details::EmptyMessage {},
        ));
    }
    Ok(paragraphs.join("\n\n"))
}

/// What a commit records besides the files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct What {
    /// The message.
    pub message: String,
    /// The author.
    pub author: Person,
    /// The offset of the local time zone from UTC, in minutes, if the program could tell it.
    pub offset: Option<i16>,
}

/// Records every change of the working copy at `location` through `api`, as the steps 3 to
/// 8 of the [module documentation](self) say; for a call in `cwd`. Warnings go to
/// `warnings`.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn commit<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    cwd: &Path,
    what: What,
    warnings: &mut Vec<String>,
) -> Result<Commit, Failure> {
    let scanned = repo::scan(env, api, location, warnings).await?;
    let Workspace { head, version } = scanned.workspace;
    let status = scanned.status;
    if !status.problems.is_empty() {
        return Err(problems(&status, location, cwd));
    }
    if status.changes.is_empty() {
        return Err(nothing_to_commit(head));
    }
    put_contents(env, api, location, cwd, &status.changes).await?;

    let parents: Vec<ChangesetId> = head.into_iter().collect();
    let mut nodes = Vec::new();
    let built = file_changes(&parents, &status.changes, |node| nodes.push(node))?;
    put_nodes(api, location, nodes).await?;
    let count = |kind: fn(&Change) -> bool| {
        status.changes.iter().filter(|change| kind(change)).count() as u64
    };
    let added = count(|change| matches!(change, Change::Added { .. }));
    let modified = count(|change| matches!(change, Change::Modified { .. }));
    let removed = count(|change| matches!(change, Change::Removed { .. }));

    let offset_minutes = what.offset.unwrap_or_else(|| {
        warnings.push(
            "the local time zone is unknown: the time of the changeset is recorded in UTC"
                .to_owned(),
        );
        0
    });
    let mut changeset = Changeset::new(
        what.author,
        Timestamp {
            millis: millis(env),
            offset_minutes,
        },
    );
    changeset.parents.clone_from(&parents);
    changeset.message = what.message;
    changeset.file_changes = built.file_changes;
    changeset.change_id = Some(change_id(env)?);
    let bytes = changeset.to_bytes();
    let made = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));

    let workspace = WorkspaceName::default_workspace();
    match api
        .create_changesets(&workspace, vec![bytes], version)
        .await
    {
        Ok(_) => Ok(Commit {
            changeset: made,
            parents,
            added,
            modified,
            removed,
        }),
        Err(Error::Moved { now }) => Err(moved(&workspace, version, now)),
        Err(error) => Err(engine_failure(&error, location)),
    }
}

/// The file changes that record `changes`, built on `parents`, the nodes of a sharded list
/// given to `sink`: a change for each file added or modified, a deletion for each file
/// removed. But a file removed below a path that becomes a file has no deletion: writing
/// that file removes what the directory held, and the rules of changesets refuse a change
/// inside a path that is written.
///
/// # Errors
///
/// `rejected`, if the changes break a rule of changesets: a fault of the status.
pub fn file_changes(
    parents: &[ChangesetId],
    changes: &[Change],
    sink: impl FnMut(NewObject),
) -> Result<BuiltFileChanges, Failure> {
    let mut builder = FileChangesBuilder::new(parents, sink);
    // The last path written: the paths inside it come right after it, in the order of
    // paths.
    let mut written: Option<&RepoPath> = None;
    for change in changes {
        let path = change.path();
        let file_change = match change.now() {
            Some(now) => {
                written = Some(path);
                file_change(now)
            }
            None if written.is_some_and(|file| file.is_ancestor_of(path)) => continue,
            None => FileChange::Delete,
        };
        builder
            .push(path.clone(), file_change)
            .map_err(|error| refused_here(&error))?;
    }
    builder.finish().map_err(|error| refused_here(&error))
}

/// The change that writes `state` at a path.
fn file_change(state: &FileState) -> FileChange {
    FileChange::Change {
        content: state.content,
        size: state.size,
        kind: state.kind,
        copy_from: None,
    }
}

/// The time of the environment's clock, in milliseconds since the Unix epoch.
fn millis<E: Env>(env: &E) -> i64 {
    match env.now().duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |m| -m),
    }
}

/// A fresh change id, from the environment's randomness.
fn change_id<E: Env>(env: &E) -> Result<ChangeId, Failure> {
    let mut bytes = [0; ChangeId::LEN];
    env.fill_random(&mut bytes)
        .map_err(|error| Failure::io("can't draw a change id", None, &error))?;
    Ok(ChangeId::from_bytes(bytes))
}

/// Sends the contents of `changes` that the engine lacks, each once, in the order of
/// paths: see step 5 of the [module documentation](self).
async fn put_contents<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    cwd: &Path,
    changes: &[Change],
) -> Result<(), Failure> {
    let mut seen = BTreeSet::new();
    let wanted: Vec<(&RepoPath, &FileState)> = changes
        .iter()
        .filter_map(|change| Some((change.path(), change.now()?)))
        .filter(|(_, now)| seen.insert(now.content))
        .collect();
    let mut batch = Contents::default();
    for chunk in wanted.chunks(MAX_ITEMS) {
        let ids: Vec<ContentId> = chunk.iter().map(|(_, now)| now.content).collect();
        let held = api
            .has_contents(&ids)
            .await
            .map_err(|error| engine_failure(&error, location))?;
        for (&(path, now), held) in chunk.iter().zip(held) {
            if held {
                continue;
            }
            if batch.contents.len() == MAX_ITEMS || batch.bytes + now.size > MAX_CALL_BYTES {
                batch.send(api, location).await?;
            }
            let bytes = read_verified(env, &location.top, path, now)
                .await
                .map_err(|error| read_failure(error, path, location, cwd))?;
            batch.bytes += now.size;
            batch.contents.push(bytes);
        }
    }
    batch.send(api, location).await
}

/// Contents to send in one call.
#[derive(Default)]
struct Contents {
    contents: Vec<Vec<u8>>,
    bytes: u64,
}

impl Contents {
    /// Sends the contents, if any, and empties the batch.
    async fn send<A: RepoApi>(&mut self, api: &A, location: &Location) -> Result<(), Failure> {
        if self.contents.is_empty() {
            return Ok(());
        }
        let contents = std::mem::take(&mut self.contents);
        self.bytes = 0;
        api.put_contents(contents)
            .await
            .map_err(|error| engine_failure(&error, location))?;
        Ok(())
    }
}

/// Sends the nodes of a sharded list of file changes, in calls within the engine's bounds.
async fn put_nodes<A: RepoApi>(
    api: &A,
    location: &Location,
    nodes: Vec<NewObject>,
) -> Result<(), Failure> {
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0;
    for node in nodes {
        let len = node.bytes.len() as u64;
        if batch.len() == MAX_ITEMS || bytes + len > MAX_CALL_BYTES {
            send_nodes(api, location, std::mem::take(&mut batch)).await?;
            bytes = 0;
        }
        bytes += len;
        batch.push(node.bytes);
    }
    if !batch.is_empty() {
        send_nodes(api, location, batch).await?;
    }
    Ok(())
}

async fn send_nodes<A: RepoApi>(
    api: &A,
    location: &Location,
    nodes: Vec<Vec<u8>>,
) -> Result<(), Failure> {
    api.put_change_lists(nodes)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(())
}

/// The failure to read the file at `path` for its contents.
fn read_failure(error: VerifyError, path: &RepoPath, location: &Location, cwd: &Path) -> Failure {
    let shown = for_person(cwd, &system_path(&location.top, path));
    match error {
        VerifyError::Changed => Failure::new(
            format!("{} changed while the commit read it", shown.display()),
            Some("run the command again".to_owned()),
            Details::ChangedDuringRead {
                path: path.as_str().to_owned(),
            },
        ),
        VerifyError::Io(error) => Failure::io(
            "can't read",
            Some(&system_path(&location.top, path)),
            &error,
        ),
    }
}

/// The failure of a status that found problems.
fn problems(status: &urd_wc::Status, location: &Location, cwd: &Path) -> Failure {
    let count = status.problems.len();
    let mut hint: String = status
        .problems
        .iter()
        .map(|problem| problem_line(problem, location, cwd))
        .collect();
    hint.push_str("fix each, or leave it out with an ignore file, then commit again");
    Failure::new(
        format!(
            "can't commit: {count} {} in the working copy",
            if count == 1 { "problem" } else { "problems" }
        ),
        Some(hint),
        Details::Problems {
            problems: status.problems.iter().map(problem_entry).collect(),
        },
    )
}

/// The failure of a commit with no change, on `head`.
fn nothing_to_commit(head: Option<ChangesetId>) -> Failure {
    Failure::new(
        if head.is_some() {
            "nothing to commit: no file differs from the head"
        } else {
            "nothing to commit: the working copy holds no file"
        },
        None,
        Details::NothingToCommit {
            head: head.map(|head| head.to_string()),
        },
    )
}

/// The failure of a creation on `workspace` that expected `expected`, where the workspace
/// is `now`.
fn moved(workspace: &WorkspaceName, expected: u64, now: Option<Workspace>) -> Failure {
    let at = match now {
        None => "is gone".to_owned(),
        Some(Workspace {
            head: Some(head),
            version,
        }) => format!("is at version {version}, at {}", short(&head)),
        Some(Workspace {
            head: None,
            version,
        }) => format!("is at version {version}, with no head"),
    };
    Failure::new(
        format!(
            "the workspace {} moved during the commit: it {at}, not at version {expected}",
            workspace.as_str()
        ),
        Some("see what changed with `urd status`, then commit again".to_owned()),
        Details::WorkspaceMoved {
            workspace: workspace.as_str().to_owned(),
            expected,
            now: now.map(|now| WorkspaceEntry {
                head: now.head.map(|head| head.to_string()),
                version: now.version,
            }),
        },
    )
}

/// The failure of changes that the rules of changesets refuse before any engine sees them:
/// the status gave changes that no changeset can hold, a fault of urd.
fn refused_here(error: &dyn std::error::Error) -> Failure {
    Failure::new(
        format!("the changes can't make a changeset: {error}"),
        Some(FAULT_HINT.to_owned()),
        Details::Rejected {
            reason: "changeset-rules",
            changeset: None,
            path: None,
        },
    )
}
