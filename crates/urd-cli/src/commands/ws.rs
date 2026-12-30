//! `urd ws`: the workspaces of a repository, made, listed, shown and deleted, and their
//! logs read.
//!
//! A workspace is a head that moves: by the commits of the working copies that follow it,
//! and by `urd undo` and `urd restore`. Each has an owner, the user who made it, who alone
//! writes it on a server, with whoever holds a token that administers the repository
//! (`default`, the workspace a repository starts with, has none: any token that writes
//! writes it); anyone who reads the repository reads every workspace. Its log keeps every
//! version: the head, who moved it there, when, and why.
//!
//! - `urd ws new NAME [--from REVISION]` makes a workspace at a changeset, `@` if none is
//!   given, owned by the user: on a server, the user of the token; in a local repository,
//!   the configured `user.name`. It does not switch to it (`urd switch` does).
//! - `urd ws list [--mine]` lists the workspaces in the order of names, each with its owner
//!   and its head; the one the working copy follows is marked `*`. For a program, a page of
//!   at most `--limit` (100 if absent), after `--after`, and `more`.
//! - `urd ws show [NAME]` shows a workspace: its owner, where it started, its head, its
//!   version, when it was made and last moved.
//! - `urd ws log [NAME]` lists its versions, newest first: for a program, a page of at most
//!   `--limit`, before the version `--before`, and `more`.
//! - `urd ws watch [NAME…]` prints, for each workspace named (the one the working copy
//!   follows if none is), the workspace as it is, then each move of it as it comes, until
//!   it is stopped: a line each, for a program a document `urd.ws.move.v1` each. Only a
//!   server tells the moves (`not-remote` in a local repository). A watch the server cuts,
//!   as at its stop, starts again by itself from the last version printed of each, and
//!   prints every move since, once.
//! - `urd ws delete NAME` deletes it; its changesets and its log stay. The one the working
//!   copy follows is not deleted (`followed`).
//!
//! The answers are the documents `urd.ws-new.v1`, `urd.ws-list.v1`, `urd.ws-show.v1`,
//! `urd.ws-log.v1`, `urd.ws.move.v1` and `urd.ws-delete.v1`. Times are milliseconds since
//! the Unix epoch.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use serde::Serialize;
use urd_engine::state::{Cause, Move};
use urd_engine::{
    Error, LogEntry, RepoApi, Transport, TransportKind, WorkspaceInfo, WorkspaceName,
};
use urd_env::Env;
use urd_rpc::{RemoteClient, WorkspaceEvent};
use urd_types::changeset::Timestamp;
use urd_types::id::ChangesetId;

use crate::changeset::time_text;
use crate::checkout::Follows;
use crate::commands::sync::no_such_workspace;
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document, Parts, Stop, write_document};
use crate::repo::{self, Access, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;

/// A workspace, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceEntry {
    /// Its name.
    pub name: String,
    /// Its owner, if it has one.
    pub owner: Option<String>,
    /// The changeset it is at, if any.
    pub head: Option<String>,
    /// Where it started, if that is known.
    pub base: Option<String>,
    /// Its version.
    pub version: u64,
    /// When it was made, if that is known.
    pub made: Option<i64>,
    /// When its head last moved, if that is known.
    pub moved: Option<i64>,
}

impl WorkspaceEntry {
    /// The entry of the workspace `name`, which is `info`.
    pub fn of(name: &WorkspaceName, info: &WorkspaceInfo) -> Self {
        let id = |id: Option<ChangesetId>| id.map(|id| id.to_string());
        Self {
            name: name.to_string(),
            owner: info.owner.clone(),
            head: id(info.head),
            base: id(info.base),
            version: info.version,
            made: info.made,
            moved: info.moved,
        }
    }
}

/// A time for a person, in the local offset if it is known: see [`time_text`].
fn when(millis: i64, offset: Option<i16>) -> String {
    time_text(Timestamp {
        millis,
        offset_minutes: offset.unwrap_or(0),
    })
}

/// The first digits of a changeset's id written as a document writes it, or `-`.
fn short_text(id: Option<&str>) -> String {
    id.map_or_else(
        || "-".to_owned(),
        |id| {
            id.chars()
                .take(crate::commands::commit::SHORT_ID_DIGITS)
                .collect()
        },
    )
}

// ---------------------------------------------------------------------------------------
// `urd ws new`.

/// The answer of `urd ws new`: the workspace made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Made {
    /// The workspace.
    #[serde(flatten)]
    pub workspace: WorkspaceEntry,
}

impl Document for Made {
    const SCHEMA: &'static str = "urd.ws-new.v1";
}

impl Answer for Made {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let ws = &self.workspace;
        match &ws.head {
            Some(head) => writeln!(out, "made {} at {}", ws.name, short_text(Some(head))),
            None => writeln!(out, "made {}, with no changeset", ws.name),
        }
    }
}

/// Runs `urd ws new`.
///
/// # Errors
///
/// `workspace-exists` if there is one of that name; the failures of resolving `from`, and
/// of the repository.
pub async fn new<E: Env>(
    name: &WorkspaceName,
    from: &str,
    context: &mut Context<E>,
) -> Result<Made, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let made = make(&opened.engine, &location, name, from).await;
    opened.close(context).await;
    made
}

/// Makes the workspace `name` at `from` through `api`.
async fn make<A: RepoApi>(
    api: &A,
    location: &Location,
    name: &WorkspaceName,
    from: &str,
) -> Result<Made, Failure> {
    let mut resolver = Resolver::new(api, location);
    // A repository without history: a workspace made at `@` has no head either.
    let base = if from == "@" {
        resolver.head().await?
    } else {
        Some(resolver.parse(from).await?)
    };
    let info = api
        .make_workspace(name, base)
        .await
        .map_err(|error| workspace_failure(&error, name, location))?;
    Ok(Made {
        workspace: WorkspaceEntry::of(name, &info),
    })
}

/// What a failure of a call on the workspace `name` is: `workspace-exists`,
/// `no-such-workspace`, `no-such-version`, `denied` for a workspace of another, or the
/// failures of [`engine_failure`].
pub(crate) fn workspace_failure(
    error: &Error,
    name: &WorkspaceName,
    location: &Location,
) -> Failure {
    match error {
        Error::Refused(urd_engine::Refusal::WorkspaceExists { owner, .. }) => {
            let whose = owner
                .as_deref()
                .map_or_else(String::new, |owner| format!(", {owner}'s"));
            Failure::new(
                format!("there is a workspace {name} already{whose}"),
                Some(format!(
                    "pick another name, or follow it with `urd switch {name}`"
                )),
                Details::WorkspaceExists {
                    workspace: name.to_string(),
                    owner: owner.clone(),
                },
            )
        }
        Error::Refused(urd_engine::Refusal::NoSuchVersion { version, .. }) => Failure::new(
            format!("the log of {name} has no version {version}"),
            Some(format!("`urd ws log {name}` lists its versions")),
            Details::NoSuchVersion {
                workspace: name.to_string(),
                version: *version,
            },
        ),
        Error::Moved { now: None } => no_such_workspace(name),
        _ => engine_failure(error, location),
    }
}

// ---------------------------------------------------------------------------------------
// `urd ws list`.

/// The document of `urd ws list`: a page of the workspaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The workspaces, in the order of names.
    pub workspaces: Vec<WorkspaceEntry>,
    /// The one the working copy follows, if it follows one.
    pub followed: Option<String>,
    /// Whether more workspaces follow the last one.
    pub more: bool,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.ws-list.v1";
}

/// What `urd ws list` asks for.
#[derive(Clone, Debug, Default)]
pub struct ListArgs {
    /// The user's own only.
    pub mine: bool,
    /// After this name only.
    pub after: Option<WorkspaceName>,
    /// At most this many.
    pub limit: Option<usize>,
}

/// The owner whose workspaces `args` asks for: the caller's own for `--mine`.
async fn owner_of<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ListArgs,
) -> Result<Option<Option<String>>, Failure> {
    if !args.mine {
        return Ok(None);
    }
    let caller = api
        .caller()
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(Some(caller))
}

/// Runs `urd ws list` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, and of the repository.
pub async fn list_document<E: Env>(
    args: &ListArgs,
    context: &mut Context<E>,
) -> Result<Listed, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let followed = opened.follows().workspace().map(ToString::to_string);
    let page = list_page(&opened.engine, &location, args, document_limit(args.limit)).await;
    opened.close(context).await;
    let (workspaces, more) = page?;
    Ok(Listed {
        workspaces,
        followed,
        more,
    })
}

/// A page of at most `limit` workspaces that `args` asks for, read through `api`.
async fn list_page<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ListArgs,
    limit: usize,
) -> Result<(Vec<WorkspaceEntry>, bool), Failure> {
    let owner = match owner_of(api, location, args).await? {
        // A caller the repository knows no one for owns nothing.
        Some(None) => return Ok((Vec::new(), false)),
        Some(Some(user)) => Some(user),
        None => None,
    };
    let page = api
        .workspaces(owner.as_deref(), args.after.as_ref(), limit)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    let workspaces = page
        .workspaces
        .iter()
        .map(|(name, info)| WorkspaceEntry::of(name, info))
        .collect();
    Ok((workspaces, page.more))
}

/// Runs `urd ws list` for a person: the workspaces, a page at a time, to `parts`.
///
/// # Errors
///
/// The failures of [`list_document`]; the stops of the output.
pub async fn list_text<E: Env>(
    args: &ListArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let followed = opened.follows().workspace().cloned();
    let mut warnings = Vec::new();
    let written = list_write(
        &opened.engine,
        &location,
        args,
        followed.as_ref(),
        parts,
        &mut warnings,
    )
    .await;
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// Writes the workspaces `args` asks for, read through `api`, to `parts`; warnings go to
/// `warnings`.
async fn list_write<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ListArgs,
    followed: Option<&WorkspaceName>,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let mut args = args.clone();
    let mut left = args.limit;
    loop {
        let (page, more) = list_page(api, location, &args, person_page(left)).await?;
        parts.write(|out| {
            let mut text = String::new();
            for entry in &page {
                let mark = if followed.is_some_and(|name| name.as_str() == entry.name) {
                    '*'
                } else {
                    ' '
                };
                let _ = writeln!(
                    text,
                    "{mark} {}  {}  {}",
                    short_text(entry.head.as_deref()),
                    entry.name,
                    entry.owner.as_deref().unwrap_or("-")
                );
            }
            out.write_all(text.as_bytes())
        })?;
        left = left.map(|left| left.saturating_sub(page.len()));
        let Some(last) = page.last() else {
            return Ok(());
        };
        if !more {
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(format!(
                "more workspaces follow: `--after {}` goes on",
                last.name
            ));
            return Ok(());
        }
        args.after = WorkspaceName::new(last.name.as_str()).ok();
    }
}

// ---------------------------------------------------------------------------------------
// `urd ws show`.

/// The answer of `urd ws show`: a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// The workspace.
    #[serde(flatten)]
    pub workspace: WorkspaceEntry,
    /// Whether the working copy follows it.
    pub followed: bool,
    /// The offset of the local time zone, for the text: not in the document.
    #[serde(skip)]
    pub offset: Option<i16>,
}

impl Document for Shown {
    const SCHEMA: &'static str = "urd.ws-show.v1";
}

impl Answer for Shown {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let ws = &self.workspace;
        let id = |id: &Option<String>| id.clone().unwrap_or_else(|| "-".to_owned());
        let time = |millis: Option<i64>| {
            millis.map_or_else(|| "-".to_owned(), |millis| when(millis, self.offset))
        };
        let mut text = String::new();
        let followed = if self.followed { " (followed)" } else { "" };
        let _ = writeln!(text, "workspace {}{followed}", ws.name);
        let _ = writeln!(text, "owner     {}", ws.owner.as_deref().unwrap_or("-"));
        let _ = writeln!(text, "head      {}", id(&ws.head));
        let _ = writeln!(text, "base      {}", id(&ws.base));
        let _ = writeln!(text, "version   {}", ws.version);
        let _ = writeln!(text, "made      {}", time(ws.made));
        let _ = writeln!(text, "moved     {}", time(ws.moved));
        out.write_all(text.as_bytes())
    }
}

/// The workspace `name`, or the one the working copy follows: the name, or the failure of a
/// working copy that follows a ref.
pub(crate) fn named(
    given: Option<&WorkspaceName>,
    follows: &Follows,
) -> Result<WorkspaceName, Failure> {
    match (given, follows) {
        (Some(name), _) | (None, Follows::Workspace(name)) => Ok(name.clone()),
        (None, Follows::Ref(reference)) => Err(not_a_workspace(reference)),
    }
}

/// The failure of a command on the workspace of a working copy that follows the ref
/// `reference`.
pub(crate) fn not_a_workspace(reference: &urd_engine::RefName) -> Failure {
    Failure::new(
        format!("the working copy follows the ref `{reference}`, not a workspace"),
        Some(
            "name a workspace, or follow one with `urd switch WORKSPACE`; a ref moves with \
             `urd promote`"
                .to_owned(),
        ),
        Details::NotAWorkspace {
            reference: reference.to_string(),
        },
    )
}

/// Runs `urd ws show`.
///
/// # Errors
///
/// `no-such-workspace` if it is not there; `not-a-workspace` without a name in a working
/// copy that follows a ref; the failures of the repository.
pub async fn show<E: Env>(
    name: Option<&WorkspaceName>,
    context: &mut Context<E>,
) -> Result<Shown, Failure> {
    let location = context.repository().await?;
    let offset = context.utc_offset();
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let shown = async {
        let name = named(name, &follows)?;
        let info = opened
            .engine
            .workspace_info(&name)
            .await
            .map_err(|error| engine_failure(&error, &location))?
            .ok_or_else(|| no_such_workspace(&name))?;
        Ok(Shown {
            workspace: WorkspaceEntry::of(&name, &info),
            followed: follows.workspace() == Some(&name),
            offset,
        })
    }
    .await;
    opened.close(context).await;
    shown
}

// ---------------------------------------------------------------------------------------
// `urd ws log`.

/// One version of a workspace, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogEntryDoc {
    /// The version.
    pub version: u64,
    /// Why the head moved: `made`, `created`, `restored`, `deleted`, `landed`, `amended` or
    /// `undone`.
    pub cause: &'static str,
    /// The head before, if any.
    pub before: Option<String>,
    /// The head after, if any.
    pub after: Option<String>,
    /// Who moved it, if that is known.
    pub by: Option<String>,
    /// When, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// For a restore or an undo, the version whose head it put back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored: Option<u64>,
}

impl LogEntryDoc {
    /// The entry of `entry`.
    pub fn of(entry: &LogEntry) -> Self {
        let Move {
            before,
            after,
            millis,
            cause,
            by,
            ..
        } = &entry.moved;
        let id = |id: &Option<ChangesetId>| id.map(|id| id.to_string());
        let (cause, restored) = match cause {
            Cause::Made => ("made", None),
            Cause::Created => ("created", None),
            Cause::Restored { version } => ("restored", Some(*version)),
            Cause::Deleted => ("deleted", None),
            Cause::Landed => ("landed", None),
            Cause::Amended => ("amended", None),
            Cause::Synced => ("synced", None),
            Cause::Undone { version } => ("undone", Some(*version)),
        };
        Self {
            version: entry.version,
            cause,
            before: id(before),
            after: id(after),
            by: by.clone(),
            millis: *millis,
            restored,
        }
    }
}

/// The document of `urd ws log`: a page of the log of a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Logged {
    /// The workspace.
    pub workspace: String,
    /// Its versions, newest first.
    pub entries: Vec<LogEntryDoc>,
    /// Whether older versions follow the last one.
    pub more: bool,
}

impl Document for Logged {
    const SCHEMA: &'static str = "urd.ws-log.v1";
}

/// What `urd ws log` asks for.
#[derive(Clone, Debug, Default)]
pub struct LogArgs {
    /// The workspace: the followed one if none.
    pub name: Option<WorkspaceName>,
    /// Before this version only.
    pub before: Option<u64>,
    /// At most this many.
    pub limit: Option<usize>,
}

/// Runs `urd ws log` for a program: one page.
///
/// # Errors
///
/// `no-such-workspace`, `no-such-version` for a `--before` not in the log,
/// `not-a-workspace`; the failures of the repository.
pub async fn log_document<E: Env>(
    args: &LogArgs,
    context: &mut Context<E>,
) -> Result<Logged, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let logged = async {
        let name = named(args.name.as_ref(), &follows)?;
        let page = opened
            .engine
            .workspace_log(&name, args.before, document_limit(args.limit))
            .await
            .map_err(|error| workspace_failure(&error, &name, &location))?;
        Ok(Logged {
            workspace: name.to_string(),
            entries: page.entries.iter().map(LogEntryDoc::of).collect(),
            more: page.more,
        })
    }
    .await;
    opened.close(context).await;
    logged
}

/// Runs `urd ws log` for a person: its versions, a page at a time, to `parts`.
///
/// # Errors
///
/// The failures of [`log_document`]; the stops of the output.
pub async fn log_text<E: Env>(
    args: &LogArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let offset = context.utc_offset();
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let mut warnings = Vec::new();
    let written = async {
        let name = named(args.name.as_ref(), &follows)?;
        let mut before = args.before;
        let mut left = args.limit;
        loop {
            let page = opened
                .engine
                .workspace_log(&name, before, person_page(left))
                .await
                .map_err(|error| workspace_failure(&error, &name, &location))?;
            parts.write(|out| {
                let mut text = String::new();
                for entry in &page.entries {
                    let doc = LogEntryDoc::of(entry);
                    let what = match doc.restored {
                        Some(version) => format!("{} {version}", doc.cause),
                        None => doc.cause.to_owned(),
                    };
                    let _ = writeln!(
                        text,
                        "{:>8}  {}  {:<12}  {}  {}",
                        doc.version,
                        short_text(doc.after.as_deref()),
                        what,
                        doc.by.as_deref().unwrap_or("-"),
                        when(doc.millis, offset)
                    );
                }
                out.write_all(text.as_bytes())
            })?;
            left = left.map(|left| left.saturating_sub(page.entries.len()));
            let Some(last) = page.entries.last() else {
                return Ok(());
            };
            if !page.more {
                return Ok(());
            }
            if left == Some(0) {
                warnings.push(format!(
                    "older versions follow: `--before {}` goes on",
                    last.version
                ));
                return Ok(());
            }
            before = Some(last.version);
        }
    }
    .await;
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

// ---------------------------------------------------------------------------------------
// `urd ws watch`.

/// One line of `urd ws watch`, as a document writes it: the workspace as it is where the
/// watch starts it (`now`), or one move of it (`move`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum WatchedDoc {
    /// The workspace as it is.
    Now {
        /// Its name.
        workspace: String,
        /// Whether there is a workspace of the name.
        exists: bool,
        /// Its version: for none, that of the deletion of the last of the name, or 0.
        version: u64,
        /// Its head, if any.
        head: Option<String>,
        /// Whether it comes in place of the moves after a version the log does not hold:
        /// what was printed of it before is to be forgotten.
        reset: bool,
    },
    /// A move of it, as its log keeps it.
    Move {
        /// Its name.
        workspace: String,
        /// The version it made.
        version: u64,
        /// Why the head moved: `made`, `created`, `restored`, `deleted`, `landed`, `amended`
        /// or `undone`.
        cause: &'static str,
        /// The head before, if any.
        before: Option<String>,
        /// The head after, if any.
        after: Option<String>,
        /// Who moved it, if that is known.
        by: Option<String>,
        /// When, in milliseconds since the Unix epoch.
        millis: i64,
        /// For a restore or an undo, the version whose head it put back.
        #[serde(skip_serializing_if = "Option::is_none")]
        restored: Option<u64>,
    },
}

impl Document for WatchedDoc {
    const SCHEMA: &'static str = "urd.ws.move.v1";
}

impl WatchedDoc {
    /// The line of `event`.
    pub fn of(event: &WorkspaceEvent) -> Self {
        match event {
            WorkspaceEvent::Now {
                name,
                version,
                head,
                exists,
                reset,
            } => Self::Now {
                workspace: name.to_string(),
                exists: *exists,
                version: *version,
                head: head.map(|id| id.to_string()),
                reset: *reset,
            },
            WorkspaceEvent::Moved { name, entry } => {
                let LogEntryDoc {
                    version,
                    cause,
                    before,
                    after,
                    by,
                    millis,
                    restored,
                } = LogEntryDoc::of(entry);
                Self::Move {
                    workspace: name.to_string(),
                    version,
                    cause,
                    before,
                    after,
                    by,
                    millis,
                    restored,
                }
            }
        }
    }

    /// The line for a person: the workspace, the version, the head, what happened, and for
    /// a move who and when.
    fn text(&self, offset: Option<i16>) -> String {
        match self {
            Self::Now {
                workspace,
                exists,
                version,
                head,
                reset,
            } => {
                let what = if *exists { "now" } else { "none" };
                let reset = if *reset { " (reset)" } else { "" };
                format!(
                    "{workspace}  {version:>8}  {}  {what}{reset}",
                    short_text(head.as_deref())
                )
            }
            Self::Move {
                workspace,
                version,
                cause,
                after,
                by,
                millis,
                restored,
                ..
            } => {
                let what = match restored {
                    Some(version) => format!("{cause} {version}"),
                    None => (*cause).to_owned(),
                };
                format!(
                    "{workspace}  {version:>8}  {}  {what:<12}  {}  {}",
                    short_text(after.as_deref()),
                    by.as_deref().unwrap_or("-"),
                    when(*millis, offset)
                )
            }
        }
    }
}

/// How long `urd ws watch` waits before it watches again after a cut, at first; each cut in
/// a row doubles it, up to [`WATCH_AGAIN_MOST`].
const WATCH_AGAIN_FIRST: Duration = Duration::from_millis(250);

/// The longest `urd ws watch` waits before it watches again.
const WATCH_AGAIN_MOST: Duration = Duration::from_secs(10);

/// Runs `urd ws watch`: the workspaces `names`, or the one the working copy follows, as they
/// are then as they move, a line each to `parts`, for a program if `json`; until stopped.
///
/// # Errors
///
/// `not-remote` in a local repository; `not-a-workspace` without a name in a working copy
/// that follows a ref; the failures of the repository that watching again does not mend (a
/// token refused, a request refused); the stops of the output.
pub async fn watch<E: Env>(
    names: &[WorkspaceName],
    json: bool,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let offset = context.utc_offset();
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let chosen = (|| {
        let client = opened.remote().ok_or_else(not_remote)?.client().clone();
        let mut chosen = names.to_vec();
        if chosen.is_empty() {
            chosen.push(named(None, &follows)?);
        }
        chosen.sort();
        chosen.dedup();
        Ok::<_, Failure>((client, chosen))
    })();
    // The repository is closed, and its lock freed, for as long as the watch lasts.
    opened.close(context).await;
    let (client, chosen) = chosen?;
    watch_with(&client, &chosen, &location, parts, |event| {
        let doc = WatchedDoc::of(event);
        let mut line = Vec::new();
        if json {
            write_document(WatchedDoc::SCHEMA, &doc, &mut line)?;
        } else {
            line.extend(doc.text(offset).into_bytes());
            line.push(b'\n');
        }
        Ok(line)
    })
    .await
}

/// Watches `names` through `client`, again after each cut from the last version written of
/// each, writing each event as `line` gives it to `parts`.
async fn watch_with(
    client: &RemoteClient,
    names: &[WorkspaceName],
    location: &Location,
    parts: &mut Parts<'_>,
    line: impl Fn(&WorkspaceEvent) -> io::Result<Vec<u8>>,
) -> Result<(), Stop> {
    let mut held: BTreeMap<WorkspaceName, Option<u64>> =
        names.iter().map(|name| (name.clone(), None)).collect();
    let mut pause = WATCH_AGAIN_FIRST;
    loop {
        let asked: Vec<(WorkspaceName, Option<u64>)> = held
            .iter()
            .map(|(name, version)| (name.clone(), *version))
            .collect();
        let cut = match client.watch_workspaces(&asked).await {
            Ok(mut watch) => loop {
                match watch.next().await {
                    Ok(Some(part)) => {
                        pause = WATCH_AGAIN_FIRST;
                        if part.events.is_empty() {
                            continue;
                        }
                        let mut text = Vec::new();
                        for event in &part.events {
                            text.extend(line(event).map_err(|error| Stop::of_output(&error))?);
                            held.insert(event.name().clone(), Some(event.version()));
                        }
                        parts.write(|out| out.write_all(&text))?;
                    }
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                }
            },
            Err(error) => Some(error),
        };
        if let Some(error) = cut
            && !passes(&error)
        {
            return Err(engine_failure(&error, location).into());
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(WATCH_AGAIN_MOST);
    }
}

/// Whether the cut of a watch by `error` passes, and watching again mends it: the server
/// unreachable, stopping or gone, the connection broken or silent, the watcher behind.
fn passes(error: &Error) -> bool {
    match error {
        Error::Transport(Transport { kind, detail }) => match kind {
            TransportKind::Unreachable | TransportKind::Broken | TransportKind::TimedOut => true,
            TransportKind::Rejected => {
                detail.starts_with("unavailable") || detail.starts_with("resource_exhausted")
            }
            _ => false,
        },
        _ => false,
    }
}

/// The failure of `urd ws watch` in a repository without a server: `not-remote`.
fn not_remote() -> Failure {
    Failure::new(
        "the repository is local: the moves of workspaces are told by a server",
        Some("`urd ws log` lists the moves of a workspace".to_owned()),
        Details::NotRemote {},
    )
}

// ---------------------------------------------------------------------------------------
// `urd ws delete`.

/// The answer of `urd ws delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Deleted {
    /// The workspace.
    pub name: String,
    /// The changeset it was at, if any.
    pub head: Option<String>,
}

impl Document for Deleted {
    const SCHEMA: &'static str = "urd.ws-delete.v1";
}

impl Answer for Deleted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "deleted {}, which was at {}: its changesets and its log stay",
            self.name,
            short_text(self.head.as_deref())
        )
    }
}

/// Runs `urd ws delete`.
///
/// # Errors
///
/// `followed` for the workspace the working copy follows; `no-such-workspace`; `denied` for
/// a workspace of another; `workspace-moved` if another moved it meanwhile; the failures of
/// the repository.
pub async fn delete<E: Env>(
    name: &WorkspaceName,
    context: &mut Context<E>,
) -> Result<Deleted, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let follows = opened.follows();
    let deleted = async {
        if follows.workspace() == Some(name) {
            return Err(Failure::new(
                format!("the working copy follows {name}"),
                Some("switch to another first, with `urd switch WORKSPACE`".to_owned()),
                Details::Followed {
                    workspace: name.to_string(),
                },
            ));
        }
        let info = opened
            .engine
            .workspace_info(name)
            .await
            .map_err(|error| engine_failure(&error, &location))?
            .ok_or_else(|| no_such_workspace(name))?;
        match opened.engine.delete_workspace(name, info.version).await {
            Ok(()) => Ok(Deleted {
                name: name.to_string(),
                head: info.head.map(|head| head.to_string()),
            }),
            Err(Error::Moved { now: Some(now) }) => Err(crate::commands::commit::moved(
                name,
                info.version,
                Some(now),
            )),
            Err(error) => Err(workspace_failure(&error, name, &location)),
        }
    }
    .await;
    opened.close(context).await;
    deleted
}

// ---------------------------------------------------------------------------------------
// The user's own workspace, as a clone and a publish make it.

/// How many names a workspace of the user's own is tried with: `NAME`, then `NAME-2` up to
/// `NAME-100`.
const PERSONAL_TRIES: u32 = 100;

/// The longest stem of the name of a workspace of the user's own, leaving room for a number.
const PERSONAL_STEM: usize = WorkspaceName::MAX_LEN - 4;

/// `text` as a part of the name of a workspace: lowercase letters and digits, each run of
/// anything else one `-`, none at either end.
fn slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// The stem of the name of the workspace of `user`'s own for the working copy whose top is
/// named `folder`: `<user>-<folder>`, each part a [`slug`].
pub(crate) fn personal_stem(user: &str, folder: &str) -> String {
    let user = slug(user);
    let folder = slug(folder);
    let user = if user.is_empty() { "user" } else { &user };
    let folder = if folder.is_empty() { "wc" } else { &folder };
    let mut stem = format!("{user}-{folder}");
    stem.truncate(PERSONAL_STEM);
    stem.trim_end_matches('-').to_owned()
}

/// Makes a workspace of the caller's own at `base` through `api`, for the working copy at
/// `location`: named `<user>-<folder>`, the folder the last name of its top, numbered if a
/// workspace has the name. The user is the one the repository takes the caller for, else `fallback`. Where
/// `reuse`, a workspace of the name that is the user's and at `base` is taken as it is: a
/// publish run again finds the one it made.
///
/// # Errors
///
/// `workspace-exists` if every name is taken; the failures of the repository.
pub(crate) async fn personal<A: RepoApi>(
    api: &A,
    location: &Location,
    fallback: Option<String>,
    base: Option<ChangesetId>,
    reuse: bool,
) -> Result<(WorkspaceName, WorkspaceInfo), Failure> {
    let failed = |error: &Error| engine_failure(error, location);
    let caller = api.caller().await.map_err(|e| failed(&e))?;
    let user = caller.or(fallback).unwrap_or_default();
    let folder = location
        .top
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let stem = personal_stem(&user, &folder);
    let mut last = None;
    for n in 1..=PERSONAL_TRIES {
        let text = if n == 1 {
            stem.clone()
        } else {
            format!("{stem}-{n}")
        };
        let name = WorkspaceName::new(text.as_str()).map_err(|error| {
            Failure::new(
                format!("can't name a workspace {text:?}: {error}"),
                None,
                Details::Usage {
                    problem: "invalid-value",
                    argument: None,
                    value: Some(text.clone()),
                    suggestions: Vec::new(),
                },
            )
        })?;
        match api.make_workspace(&name, base).await {
            Ok(info) => return Ok((name, info)),
            Err(Error::Refused(urd_engine::Refusal::WorkspaceExists { .. })) => {
                if reuse
                    && let Some(info) = api.workspace_info(&name).await.map_err(|e| failed(&e))?
                    && info.head == base
                    && info.owner.as_deref() == Some(user.as_str())
                {
                    return Ok((name, info));
                }
                last = Some(name);
            }
            Err(error) => return Err(workspace_failure(&error, &name, location)),
        }
    }
    let name = last.unwrap_or_else(WorkspaceName::default_workspace);
    Err(Failure::new(
        format!("every name of a workspace of yours, from {stem} to {name}, is taken"),
        Some("name one with --workspace".to_owned()),
        Details::WorkspaceExists {
            workspace: name.to_string(),
            owner: None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stem_of_a_workspace_of_ones_own() {
        assert_eq!(personal_stem("ada", "mono"), "ada-mono");
        assert_eq!(personal_stem("Ada Lovelace", "b"), "ada-lovelace-b");
        assert_eq!(personal_stem("--Zoë!!", "My Repo/"), "zo-my-repo");
        assert_eq!(personal_stem("", "..."), "user-wc");
        let long = personal_stem(&"a".repeat(100), "b");
        assert!(long.len() <= PERSONAL_STEM, "{long}");
        assert!(WorkspaceName::new(format!("{long}-100")).is_ok());
    }
}
