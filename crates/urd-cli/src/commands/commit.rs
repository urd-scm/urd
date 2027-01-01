//! `urd commit -m <MESSAGE>... [PATH]...`: records every change of the working copy, or
//! those of the files and folders named, as a changeset, the new head of the workspace.
//!
//! In this order, each step stopping the command if it fails, with nothing before it to
//! undo:
//!
//! 1. **The message.** Each `-m` is a paragraph: white space at its end is dropped, an
//!    empty one is left out, and the others are joined by one blank line. None left is
//!    `empty-message`.
//! 2. **Who.** The identity of the configuration (`no-identity` if missing), before any
//!    work; and the agent that commits for the user, if `--provenance` or `URD_PROVENANCE`
//!    names its model (see [`crate::agent`]): `usage` for one that breaks its form.
//! 3. **The status**, as `urd status` takes it (see [`repo::scan`]), with the head of the
//!    workspace and its version; with paths, only the changes at them or below. A path
//!    given is taken from the working directory, its `.` and `..` as written: one outside
//!    the working copy is `usage`, and its top names every change.
//! 4. A problem in it is `problems`, which lists them; no change is `nothing-to-commit`. A
//!    change in a region the user doesn't write, as the regions the status went by say, is
//!    `denied`, naming the region: nothing is sent, and the file stays as it is.
//! 5. **The contents** of the added and modified files, in the order of paths: the engine
//!    is asked which it lacks, and those are read and checked against what the status said
//!    ([`read_verified`]), then sent, in calls within the engine's bounds. One call of
//!    contents at most is in memory. A content the engine holds is not read, nor one read
//!    already for another path. A file that is no longer what the status said is
//!    `changed-during-read`: run the command again. The contents of a file in a region go
//!    to the region's namespace, those of the public paths first.
//! 6. **The changeset**: the head as its parent, if there is one; the file changes, a
//!    deletion for a removed file, sent first as nodes if their list is too long to be
//!    inline; the identity as author, the time of the environment's clock with the offset
//!    of the local time zone (UTC, with a warning, if the program could not tell it), a
//!    fresh change id, and the agent's provenance: its model, its program (`unknown` if
//!    none is given) and its id as the session.
//! 7. **The creation**, on the condition that the workspace is still at the version read
//!    at step 3: `workspace-moved` if it is not, `rejected` if the engine refuses the
//!    changeset. A refusal of the contents or of the changeset when the regions on the
//!    server are no longer those the status went by is `regions-changed`: the working copy
//!    then follows them, as a sync does (see [`follow`]), and the commit run again goes
//!    through.
//! 8. **The close, as the barrier.** The repository is opened to defer durability: every
//!    write above answers once applied, with no sync. Closing it makes them durable, as a
//!    barrier would, the objects first, then the metadata, the new head with it, in the
//!    metadata store's closing commit (see `urd-local`): one commit fewer than a barrier
//!    followed by a close. Only then does the command answer: "committed" means durable. A
//!    close that fails is `io`: the commit may or may not be recorded, as `urd log` tells.
//!    After a failure at an earlier step, a close that fails is a warning.
//!
//! A crash at any point leaves the repository whole: the head is the old one or the new
//! one, and the next status says which. The stat cache was saved at step 3, so a status
//! right after a commit reads no file that did not move.
//!
//! In a virtual working copy, the command takes the message, the author, the time and a
//! fresh change id as above, then the daemon does the steps 3 to 7 on the server, from the
//! status it keeps and the files it holds, and builds the changeset as here, with the same
//! code ([`urd_wc::commit`]): the same edits make the same changeset. Once the server took
//! it, the daemon moves the working copy onto it. A refusal of the server leaves the
//! working copy as it was; a daemon that stops between the two finishes the move when it
//! starts again, once the server's head says it took the changeset.
//!
//! With `--amend`, the changes go into a changeset of the workspace's stack instead, as a
//! new version of it (see [`amend`](crate::commands::amend)).

use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Serialize, Serializer};
use urd_engine::{
    Error, MAX_CALL_BYTES, MAX_ITEMS, RegionAccess, RegionMap, RepoApi, Workspace, WorkspaceName,
};
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_store::{Namespace, RegionId};
use urd_types::agent::Agent;
use urd_types::changeset::{BuiltFileChanges, Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;
use urd_wc::commit::Record;
use urd_wc::{Change, FileState, VerifyError, read_verified};

use crate::checkout::Follows;
use crate::cli::ProvenanceArgs;
use crate::commands::status::{bad_answer, id_of, problem_entry, problem_line, system_path};
use crate::conflicts;
use crate::context::Context;
use crate::failure::{Code, Details, Failure, WorkspaceEntry};
use crate::follow;
use crate::git::IgnoreRules;
use crate::mounted::{self, Mounted};
use crate::output::{Answer, Document};
use crate::remote::Remote;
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

impl Document for Commit {
    const SCHEMA: &'static str = "urd.commit.v1";
}

impl Answer for Commit {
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

/// Runs `urd commit`, whose message is the paragraphs `messages`, of the changes at `paths`,
/// or every change if none is given.
///
/// # Errors
///
/// See the [module documentation](self) for each, in order.
pub async fn run<E: Env>(
    messages: &[String],
    paths: &[PathBuf],
    provenance: &ProvenanceArgs,
    context: &mut Context<E>,
) -> Result<Commit, Failure> {
    let message = message_of(messages)?;
    let author = context.identity().await?;
    let agent = crate::agent::agent(provenance, context.vars())?;
    if let Some(mounted) = context.mounted().await? {
        let what = (message, author, agent);
        return Box::pin(of_mounted(context, &mounted, what, paths)).await;
    }
    let location = context.repository().await?;
    let only = named_paths(&location, context.cwd(), paths)?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let what = What {
        message,
        author,
        agent,
        offset: context.utc_offset(),
        only,
    };
    let repo = repo::open_api(context, &location, repo::Access::Deferred).await?;
    let follows = repo.follows();
    let remote = repo.remote().is_some();
    let mut warnings = Vec::new();
    // Boxed: the command's future stays small, whatever the commit holds.
    let made = Box::pin(commit(
        &env,
        &repo.engine,
        &location,
        context.cwd(),
        what,
        &rules,
        &mut warnings,
    ))
    .await;
    let made = made.map_err(|failure| retold(failure, &follows, remote));
    let made = match (made, repo.remote()) {
        (Err(failure), Some(remote)) if failure.code == Code::RegionsChanged => {
            let kept = (&location, &rules);
            let failure = follow_regions(&env, remote, kept, failure, &mut warnings);
            Err(Box::pin(failure).await)
        }
        (made, _) => made,
    };
    // Durable before it answers: step 8, the close as the barrier.
    // Boxed: the command's future stays small, whatever the close holds.
    let (closed, notes) = Box::pin(repo.finish()).await;
    warnings.extend(notes);
    let made = match made {
        Ok(made) => closed
            .map(|()| made)
            .map_err(|error| durability_failure(&error, &location)),
        Err(failure) => {
            if let Err(error) = closed {
                warnings.push(format!(
                    "can't close the store {}: {error}",
                    repo::store_dir(&location).display()
                ));
            }
            Err(failure)
        }
    };
    for warning in warnings {
        context.warn(warning);
    }
    made
}

/// `failure` told of the workspace the working copy follows, `follows`, rather than of
/// `default`, which names it in the commit: a lost race of a working copy of a remote
/// repository is caught up with by `urd sync`.
fn retold(mut failure: Failure, follows: &Follows, remote: bool) -> Failure {
    let Follows::Workspace(name) = follows else {
        return failure;
    };
    if let Details::WorkspaceMoved { workspace, .. } = &mut *failure.details {
        failure.message = failure.message.replacen(
            &format!("the workspace {workspace} "),
            &format!("the workspace {name} "),
            1,
        );
        name.as_str().clone_into(workspace);
        if remote {
            failure.hint = Some(
                "another moved it on the server: bring the working copy to it with `urd sync`, \
                 then commit again"
                    .to_owned(),
            );
        }
    }
    failure
}

/// The paths of the repository at `location` that `paths`, given on the command line from
/// `cwd`, name: each joined to `cwd`, its `.` and `..` taken as written. The top names
/// every path: then there are none.
///
/// # Errors
///
/// `usage` for a path outside the working copy, or one that is no path of a repository.
pub(crate) fn named_paths(
    location: &Location,
    cwd: &Path,
    paths: &[PathBuf],
) -> Result<Vec<RepoPath>, Failure> {
    let mut named = Vec::with_capacity(paths.len());
    for given in paths {
        let mut full = PathBuf::new();
        for part in cwd.join(given).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    full.pop();
                }
                part => full.push(part),
            }
        }
        let outside = || {
            Failure::new(
                format!(
                    "{} is not in the working copy at {}",
                    given.display(),
                    location.top.display()
                ),
                Some("name files and folders of the working copy".to_owned()),
                Details::Usage {
                    problem: "invalid-value",
                    argument: Some("PATH".to_owned()),
                    value: Some(given.display().to_string()),
                    suggestions: Vec::new(),
                },
            )
        };
        let inside = full.strip_prefix(&location.top).map_err(|_| outside())?;
        if inside.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        let parts: Option<Vec<&str>> = inside
            .components()
            .map(|part| part.as_os_str().to_str())
            .collect();
        let path = parts
            .and_then(|parts| RepoPath::new(parts.join("/")).ok())
            .ok_or_else(outside)?;
        named.push(path);
    }
    Ok(named)
}

/// Whether the change at `path` is among those of `only`: at one of them or below; every
/// change if `only` is empty.
pub(crate) fn among(only: &[RepoPath], path: &RepoPath) -> bool {
    only.is_empty()
        || only
            .iter()
            .any(|named| named == path || named.is_ancestor_of(path))
}

/// Records the changes of the virtual working copy `mounted` at `paths`, or every change,
/// as `what` says: the message and the author. The daemon does it, as the [module
/// documentation](self) says.
///
/// # Errors
///
/// As [`run`]; `no-daemon` if the daemon of the working copy does not run.
async fn of_mounted<E: Env>(
    context: &mut Context<E>,
    mounted: &Mounted,
    (message, author, agent): (String, Person, Option<Agent>),
    paths: &[PathBuf],
) -> Result<Commit, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let only = named_paths(&location, context.cwd(), paths)?;
    let env = context.env().clone();
    let offset_minutes = context.utc_offset().unwrap_or_else(|| {
        context.warn(
            "the local time zone is unknown: the time of the changeset is recorded in UTC"
                .to_owned(),
        );
        0
    });
    let request = pn::CommitRequest {
        workspace: mounted.workspace.clone(),
        message,
        author_name: author.name,
        author_email: author.email,
        millis: millis(&env),
        offset_minutes: offset_minutes.into(),
        change_id: change_id(&env)?.as_bytes().to_vec(),
        paths: only.iter().map(|path| path.as_str().to_owned()).collect(),
        agent: mounted::agent_field(agent.as_ref()),
        ..Default::default()
    };
    let control = mounted::control(&env, &mounted.node).await?;
    let answer = match control.commit(request).await {
        Ok(answer) => answer,
        Err(Error::Moved { now }) => {
            let held = mounted::held(&control, mounted).await?;
            let mut failure = match &held.follows {
                Follows::Workspace(name) => moved(name, held.version, now),
                Follows::Ref(_) => engine_failure(&Error::Moved { now }, &location),
            };
            failure.hint = Some(
                "another moved it on the server: bring the working copy to it with `urd sync`, \
                 then commit again"
                    .to_owned(),
            );
            return Err(failure);
        }
        Err(error) => return Err(engine_failure(&error, &location)),
    };
    let head = answer
        .workspace
        .as_option()
        .map(|workspace| mounted::held_of(workspace, &location))
        .transpose()?
        .map(|held| held.changeset);
    if let Some(refused) = answer.refused.as_option() {
        return Err(refusal(refused, head, &location, context.cwd()));
    }
    for warning in answer.warnings {
        context.warn(warning);
    }
    let id = |bytes: &[u8]| {
        id_of(bytes)
            .map(ChangesetId::from_hash)
            .map_err(|error| bad_answer(&location, &error))
    };
    Ok(Commit {
        changeset: id(&answer.changeset)?,
        parents: answer
            .parents
            .iter()
            .map(|parent| id(parent))
            .collect::<Result<_, _>>()?,
        added: answer.added,
        modified: answer.modified,
        removed: answer.removed,
    })
}

/// The failure of a commit that the daemon refused as `refused`, in the working copy at
/// `location` on `head`, for a call in `cwd`.
pub(crate) fn refusal(
    refused: &pn::Refused,
    head: Option<ChangesetId>,
    location: &Location,
    cwd: &Path,
) -> Failure {
    let path = RepoPath::new(&refused.path).ok();
    match refused.refusal {
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_NOTHING_TO_COMMIT) => {
            let mut failure = nothing_to_commit(head);
            failure.message.clone_from(&refused.message);
            failure
        }
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_CHANGED_DURING_READ) => match path {
            Some(path) => read_failure(VerifyError::Changed, &path, location, cwd, "commit"),
            None => bad_answer(location, &refused.message),
        },
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_DENIED) => Failure::new(
            refused.message.clone(),
            Some(format!(
                "nothing was sent, and the file is as it was; `urd region show {}` names the \
                 region's people, whom an admin of the repository changes",
                refused.region
            )),
            Details::Denied {
                detail: format!("not of the writers of the region {}", refused.region),
            },
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_MOVED) => Failure::new(
            format!("{}: {}", location.top.display(), refused.message),
            Some("run the command again".to_owned()),
            Details::ChangedDuringCall {},
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_CONFLICTED) => {
            conflicted(refused, location, "a commit")
        }
        _ => bad_answer(location, &refused.message),
    }
}

/// The failure of a commit, or an amend as `what` says, that the daemon refused as
/// `refused`, of changes that touch conflicted paths: `conflicted`, as in a materialized
/// working copy.
pub(crate) fn conflicted(refused: &pn::Refused, location: &Location, what: &str) -> Failure {
    let paths: Option<Vec<RepoPath>> = refused
        .paths
        .iter()
        .map(|path| RepoPath::new(path).ok())
        .collect();
    paths
        .and_then(|paths| conflicts::conflicted(&paths, what))
        .unwrap_or_else(|| bad_answer(location, &refused.message))
}

/// The failure of a commit whose close, its barrier, failed: `io`. Its changeset may or may
/// not be recorded.
fn durability_failure(error: &(dyn std::error::Error + 'static), location: &Location) -> Failure {
    let mut failure = Failure::system(
        format!("can't make the commit durable: {error}"),
        &repo::store_dir(location),
        error,
    );
    failure.hint = Some(
        "the commit may or may not be recorded: see `urd log`, and commit again if it is not"
            .to_owned(),
    );
    failure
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
    /// The agent that commits for the author, if one does.
    pub agent: Option<Agent>,
    /// The offset of the local time zone from UTC, in minutes, if the program could tell it.
    pub offset: Option<i16>,
    /// The paths whose changes it records, files or folders: every change if empty.
    pub only: Vec<RepoPath>,
}

/// Records every change of the working copy at `location` through `api`, as the steps 3 to
/// 8 of the [module documentation](self) say, its status following `rules`; for a call in
/// `cwd`. Warnings go to `warnings`.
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
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> Result<Commit, Failure> {
    let scanned = repo::scan(env, api, location, rules, warnings).await?;
    let Workspace { head, version } = scanned.workspace;
    let (mut status, access) = (scanned.status, scanned.access);
    status
        .changes
        .retain(|change| among(&what.only, change.path()));
    if !status.problems.is_empty() {
        return Err(problems(&status, location, cwd));
    }
    if status.changes.is_empty() {
        return Err(nothing_to_commit(head));
    }
    if let Some(refused) = conflicts::refusal(&scanned.conflicts, &status.changes, "a commit") {
        return Err(refused);
    }
    if let Some(refused) = not_written(&status.changes, &access) {
        return Err(refused);
    }
    let links = rules.makes_links();
    let changes = (status.changes.as_slice(), &access);
    if let Err(failure) = put_contents(env, api, location, cwd, changes, links).await {
        return Err(Box::pin(or_regions_changed(api, &access, failure)).await);
    }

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
    let record = Record {
        message: what.message,
        author: what.author,
        time: Timestamp {
            millis: millis(env),
            offset_minutes,
        },
        change_id: change_id(env)?,
        provenance: what.agent.as_ref().map(Agent::provenance),
    };
    let bytes = urd_wc::commit::changeset(&parents, built, record).to_bytes();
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
        // Refused, nothing was made: the regions it went by may be why.
        Err(error @ Error::Refused(_)) => {
            let failure = engine_failure(&error, location);
            Err(Box::pin(or_regions_changed(api, &access, failure)).await)
        }
        Err(error) => Err(engine_failure(&error, location)),
    }
}

/// `failure`, of a commit that made nothing, whose contents went to the namespaces of the
/// regions `access` says; but `regions-changed` if the regions on the server are no longer
/// those, which the failure then comes of. Asked of the engine only on a failure: a commit
/// that goes through costs nothing more.
async fn or_regions_changed<A: RepoApi>(
    api: &A,
    access: &RegionAccess,
    failure: Failure,
) -> Failure {
    let folders = |map: &RegionMap| -> Vec<(RegionId, RepoPath)> {
        map.regions()
            .into_iter()
            .map(|region| (region.id.clone(), region.folder.clone()))
            .collect()
    };
    match api.regions().await {
        Ok(now) if folders(&now) != folders(&access.map) => Failure::new(
            "the regions of the repository changed since the working copy last followed \
             them: nothing was committed",
            Some("`urd sync` follows them; then commit again".to_owned()),
            Details::RegionsChanged {},
        ),
        _ => failure,
    }
}

/// `failure`, a `regions-changed` of the working copy at `location` of `remote`, once the
/// working copy follows the regions as they are now ([`follow::after_change`]), with the
/// hint of what to do next.
async fn follow_regions<E: Env>(
    env: &E,
    remote: &Remote<E>,
    (location, rules): (&Location, &IgnoreRules),
    failure: Failure,
    warnings: &mut Vec<String>,
) -> Failure {
    let followed = follow::after_change(env, remote, location, rules, warnings).await;
    let hint = if followed {
        "the working copy follows them now, and keeps your changes: run the commit again"
    } else {
        "commit again once `urd sync` follows them"
    };
    Failure {
        hint: Some(hint.to_owned()),
        ..failure
    }
}

/// The file changes that record `changes`, built on `parents`, the nodes of a sharded list
/// given to `sink`, as every working copy builds them ([`urd_wc::commit::file_changes`]).
///
/// # Errors
///
/// `rejected`, if the changes break a rule of changesets: a fault of the status.
pub fn file_changes(
    parents: &[ChangesetId],
    changes: &[Change],
    sink: impl FnMut(NewObject),
) -> Result<BuiltFileChanges, Failure> {
    urd_wc::commit::file_changes(parents, changes, sink).map_err(|error| refused_here(&error))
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

/// The refusal of the first of `changes` in a region the user doesn't write, as `access`
/// says, if any: `denied`, naming the region.
pub(crate) fn not_written(changes: &[Change], access: &RegionAccess) -> Option<Failure> {
    if access.is_empty() {
        return None;
    }
    changes.iter().find_map(|change| {
        let path = change.path();
        let unwritten = access.unwritten(path)?;
        let (region, message, detail) = match access.unread(path) {
            Some(unread) => (
                &unread.id,
                format!(
                    "`{path}` is in region {}, whose files you don't read: it can't be committed",
                    unread.id
                ),
                format!("not of the readers of the region {}", unread.id),
            ),
            None => (
                &unwritten.id,
                format!(
                    "`{path}` is written only by the writers of region {}, and you are not one: \
                     it can't be committed",
                    unwritten.id
                ),
                format!("not of the writers of the region {}", unwritten.id),
            ),
        };
        Some(Failure::new(
            message,
            Some(format!(
                "nothing was sent, and the file is as it was; `urd region show {region}` names \
                 the region's people, whom an admin of the repository changes"
            )),
            Details::Denied { detail },
        ))
    })
}

/// Sends the contents of `changes` that the engine lacks, each once in each namespace, in
/// the order of paths, the public namespace first, then each region's, in the order of
/// their ids: see step 5 of the [module documentation](self). The regions say where each
/// path's contents go. `links` says whether the system makes links in the working copy,
/// as for its status.
pub(crate) async fn put_contents<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    cwd: &Path,
    (changes, access): (&[Change], &RegionAccess),
    links: bool,
) -> Result<(), Failure> {
    let mut seen = BTreeSet::new();
    let mut wanted: Vec<(Namespace, &RepoPath, &FileState)> = changes
        .iter()
        .filter_map(|change| {
            let now = change.now()?;
            let ns = if access.is_empty() {
                Namespace::Public
            } else {
                access.namespace_of(change.path())
            };
            Some((ns, change.path(), now))
        })
        .filter(|(ns, _, now)| seen.insert((ns.clone(), now.content)))
        .collect();
    // Stable: each namespace's in the order of paths.
    wanted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut start = 0;
    while start < wanted.len() {
        let ns = &wanted[start].0;
        let end = start + wanted[start..].partition_point(|(other, _, _)| other == ns);
        let files: Vec<(&RepoPath, &FileState)> = wanted[start..end]
            .iter()
            .map(|&(_, path, now)| (path, now))
            .collect();
        put_in(env, api, (location, cwd), ns, &files, links).await?;
        start = end;
    }
    Ok(())
}

/// Sends the contents of `files` that the engine lacks in the namespace `ns`, as
/// [`put_contents`] does.
async fn put_in<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    (location, cwd): (&Location, &Path),
    ns: &Namespace,
    files: &[(&RepoPath, &FileState)],
    links: bool,
) -> Result<(), Failure> {
    let (mut contents, mut cut) = (Vec::new(), Cut::default());
    for chunk in files.chunks(MAX_ITEMS) {
        let ids: Vec<ContentId> = chunk.iter().map(|(_, now)| now.content).collect();
        let held = if ns.is_public() {
            api.has_contents(&ids).await
        } else {
            api.has_contents_in(ns, &ids).await
        }
        .map_err(|error| engine_failure(&error, location))?;
        for (&(path, now), held) in chunk.iter().zip(held) {
            if held {
                continue;
            }
            if cut.starts_call(now.size) {
                send_contents(api, location, ns, std::mem::take(&mut contents)).await?;
            }
            let bytes = read_verified(env, &location.top, path, now, links)
                .await
                .map_err(|error| read_failure(error, path, location, cwd, "commit"))?;
            contents.push(bytes);
        }
    }
    if !contents.is_empty() {
        send_contents(api, location, ns, contents).await?;
    }
    Ok(())
}

async fn send_contents<A: RepoApi>(
    api: &A,
    location: &Location,
    ns: &Namespace,
    contents: Vec<Vec<u8>>,
) -> Result<(), Failure> {
    if ns.is_public() {
        api.put_contents(contents).await
    } else {
        api.put_contents_in(ns, contents).await
    }
    .map_err(|error| engine_failure(&error, location))?;
    Ok(())
}

/// Where a run of items is cut into calls within the engine's bounds: at most
/// [`MAX_ITEMS`] items in a call, and at most [`MAX_CALL_BYTES`] bytes of items in all.
#[derive(Debug, Default)]
struct Cut {
    /// The items of the call being filled.
    items: usize,
    /// Their bytes, in all.
    bytes: u64,
}

impl Cut {
    /// Counts the next item, of `len` bytes, and says whether it starts a new call: the
    /// call so far is full, or has no room left for it. The first item starts none, and an
    /// item alone over the bound of bytes gets a call of its own.
    fn starts_call(&mut self, len: u64) -> bool {
        let starts = self.items > 0
            && (self.items == MAX_ITEMS || self.bytes.saturating_add(len) > MAX_CALL_BYTES);
        if starts {
            *self = Self::default();
        }
        self.items += 1;
        self.bytes = self.bytes.saturating_add(len);
        starts
    }
}

/// Sends the nodes of a sharded list of file changes, in calls within the engine's bounds.
async fn put_nodes<A: RepoApi>(
    api: &A,
    location: &Location,
    nodes: Vec<NewObject>,
) -> Result<(), Failure> {
    let (mut batch, mut cut) = (Vec::new(), Cut::default());
    for node in nodes {
        if cut.starts_call(node.bytes.len() as u64) {
            send_nodes(api, location, std::mem::take(&mut batch)).await?;
        }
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

/// The failure of `command` to read the file at `path` of the working copy, for a call in
/// `cwd`: `changed-during-read` if it is no longer what the status said.
pub(crate) fn read_failure(
    error: VerifyError,
    path: &RepoPath,
    location: &Location,
    cwd: &Path,
    command: &str,
) -> Failure {
    let shown = for_person(cwd, &system_path(&location.top, path));
    match error {
        VerifyError::Changed => Failure::new(
            format!("{} changed while the {command} read it", shown.display()),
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
pub(crate) fn problems(status: &urd_wc::Status, location: &Location, cwd: &Path) -> Failure {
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
pub(crate) fn moved(workspace: &WorkspaceName, expected: u64, now: Option<Workspace>) -> Failure {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::Code;

    #[test]
    fn a_change_is_among_the_paths_named_at_one_of_them_or_below() {
        let path = |text: &str| RepoPath::new(text).unwrap();
        let only = [path("a"), path("b/c")];
        assert!(among(&only, &path("a")));
        assert!(among(&only, &path("a/x")));
        assert!(among(&only, &path("b/c/d")));
        assert!(!among(&only, &path("b")));
        assert!(!among(&only, &path("ab")));
        assert!(among(&[], &path("ab")));
    }

    #[test]
    fn each_refusal_of_the_daemon_is_the_failure_it_names() {
        let location = Location::of_top(PathBuf::from("/wc"));
        let code = |refusal| {
            let refused = pn::Refused {
                refusal: buffa::EnumValue::Known(refusal),
                path: "a".to_owned(),
                region: "hr".to_owned(),
                message: "refused".to_owned(),
                ..Default::default()
            };
            super::refusal(&refused, None, &location, Path::new("/wc")).code
        };
        assert_eq!(
            code(pn::Refusal::REFUSAL_CHANGED_DURING_READ),
            Code::ChangedDuringRead
        );
        assert_eq!(code(pn::Refusal::REFUSAL_DENIED), Code::Denied);
        assert_eq!(code(pn::Refusal::REFUSAL_MOVED), Code::ChangedDuringCall);
    }

    /// The calls that items of `lens` bytes are cut into: how many items in each.
    fn calls(lens: impl IntoIterator<Item = u64>) -> Vec<usize> {
        let mut cut = Cut::default();
        let mut calls: Vec<usize> = Vec::new();
        for len in lens {
            if cut.starts_call(len) || calls.is_empty() {
                calls.push(0);
            }
            *calls.last_mut().unwrap_or(&mut 0) += 1;
        }
        calls
    }

    #[test]
    fn a_call_holds_up_to_the_bound_of_items() {
        let max = MAX_ITEMS;
        assert_eq!(calls(std::iter::repeat_n(1, max)), [max]);
        assert_eq!(calls(std::iter::repeat_n(1, max + 1)), [max, 1]);
        assert_eq!(calls(std::iter::repeat_n(0, 2 * max + 1)), [max, max, 1]);
    }

    #[test]
    fn a_call_holds_up_to_the_bound_of_bytes() {
        let half = MAX_CALL_BYTES / 2;
        assert_eq!(calls([half, MAX_CALL_BYTES - half]), [2]);
        assert_eq!(calls([half, MAX_CALL_BYTES - half + 1]), [1, 1]);
        assert_eq!(calls([half, MAX_CALL_BYTES - half, 1]), [2, 1]);
        // An empty item still fits.
        assert_eq!(calls([half, MAX_CALL_BYTES - half, 0]), [3]);
        assert_eq!(calls([1, MAX_CALL_BYTES, 1]), [1, 1, 1]);
    }

    #[test]
    fn an_item_alone_over_the_bound_of_bytes_has_a_call_of_its_own() {
        assert_eq!(calls([MAX_CALL_BYTES + 1]), [1]);
        assert_eq!(calls([1, MAX_CALL_BYTES + 1, 1]), [1, 1, 1]);
    }
}
