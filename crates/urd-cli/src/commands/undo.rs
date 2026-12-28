//! `urd undo` and `urd restore VERSION`: the workspace the working copy follows put back to
//! an earlier version of its log, with the files following.
//!
//! Every move of a workspace is a version in its log ([`crate::commands::ws`]). `urd undo`
//! puts its head back where it was before its last move, whatever the move was: a commit,
//! a restore, an undo. So an undo of an undo gives the head back. `urd restore VERSION`
//! puts it back to the head of any version of its log. Either is itself a new version:
//! nothing is lost.
//!
//! 1. The working copy must follow a workspace (`not-a-workspace` otherwise), and hold no
//!    change (`uncommitted-changes`, naming the first of them).
//! 2. The workspace is put back on the condition that it is at the version the working copy
//!    is at: where another moved it meanwhile, `workspace-moved`, and nothing changes. A
//!    workspace whose log holds nothing before its making has nothing to undo
//!    (`nothing-to-undo`); a version its log does not hold is `no-such-version`.
//! 3. The files move to the new head, as `urd switch` moves them.
//!
//! The answers are the documents `urd.undo.v1` and `urd.restore.v1`: the workspace, its new
//! version, the version whose head it took, the changesets the working copy was and is at,
//! and the files written and removed.

use std::io;

use serde::Serialize;
use urd_engine::{Error, RepoApi, WorkspaceName};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_types::id::ChangesetId;

use crate::checkout::Follows;
use crate::commands::commit::moved;
use crate::commands::switch::{Destination, go};
use crate::commands::sync::clean;
use crate::commands::ws::{named, workspace_failure};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::repo::{self, Access, Opened, engine_failure};
use crate::repository::Location;

/// The answer of `urd restore`, and of `urd undo` ([`Undone`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Restored {
    /// The workspace.
    pub workspace: String,
    /// Its new version.
    pub version: u64,
    /// The version whose head it took.
    pub restored: u64,
    /// The changeset the working copy was at, if any.
    pub from: Option<String>,
    /// The changeset it is at, if any.
    pub to: Option<String>,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
}

impl Document for Restored {
    const SCHEMA: &'static str = "urd.restore.v1";
}

impl Answer for Restored {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let at: String = self.to.as_deref().map_or_else(
            || "no changeset".to_owned(),
            |to| {
                to.chars()
                    .take(crate::commands::commit::SHORT_ID_DIGITS)
                    .collect()
            },
        );
        writeln!(
            out,
            "{}: put back to version {}, at {at}, as version {}: {} files written, {} removed",
            self.workspace, self.restored, self.version, self.written, self.removed
        )
    }
}

/// The answer of `urd undo`: a restore of the version before the last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Undone(pub Restored);

impl Document for Undone {
    const SCHEMA: &'static str = "urd.undo.v1";
}

impl Answer for Undone {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.0.write_text(out)
    }
}

/// Runs `urd undo`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn undo<E: Env>(
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Undone, Failure> {
    run(None, context, err).await.map(Undone)
}

/// Runs `urd restore VERSION`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn restore<E: Env>(
    version: u64,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Restored, Failure> {
    run(Some(version), context, err).await
}

/// Puts the workspace back to `version`, or to the one before the last if `None`.
async fn run<E: Env>(
    version: Option<u64>,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Restored, Failure> {
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let restored = put_back(
        &env,
        &opened,
        &location,
        version,
        &rules,
        &mut line,
        &mut warnings,
    )
    .await;
    line.end();
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    restored
}

/// Puts the workspace the working copy of `opened` follows back to `version`, or to the one
/// before the last, and the files with it.
async fn put_back<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    location: &Location,
    version: Option<u64>,
    rules: &IgnoreRules,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Restored, Failure> {
    let follows = opened.follows();
    let name = named(None, &follows)?;
    let remote = opened.remote().is_some();
    let scanned = repo::scan(env, &opened.engine, location, rules, warnings).await?;
    let what = if version.is_some() {
        "a restore"
    } else {
        "an undo"
    };
    clean(&scanned, what, true)?;
    let expected = scanned.workspace.version;
    let from = scanned.workspace.head;
    let lost = |now| retold(moved(&name, expected, now), &name, remote);
    let target = if let Some(version) = version {
        version
    } else {
        before_last(&opened.engine, &name, expected, remote, location).await?
    };
    let info = match opened
        .engine
        .restore_workspace(&name, target, expected)
        .await
    {
        Ok(info) => info,
        Err(Error::Moved { now: Some(now) }) => return Err(lost(Some(now))),
        Err(error) => return Err(workspace_failure(&error, &name, location)),
    };
    let to = Destination {
        follows: Follows::Workspace(name.clone()),
        head: info.head,
        version: Some(info.version),
    };
    let moved = go(env, opened, location, from, to, line, warnings).await?;
    let id = |id: Option<ChangesetId>| id.map(|id| id.to_string());
    Ok(Restored {
        workspace: name.to_string(),
        version: info.version,
        restored: target,
        from: id(from),
        to: id(info.head),
        written: moved.written,
        removed: moved.removed,
    })
}

/// The version an undo of the workspace `name`, which the working copy holds at the version
/// `expected`, puts it back to, read through `api`: the one before its last.
///
/// # Errors
///
/// `workspace-moved` if the workspace is no longer at `expected`; `nothing-to-undo` if its
/// log holds nothing before its making; the failures of the repository.
async fn before_last<A: RepoApi>(
    api: &A,
    name: &WorkspaceName,
    expected: u64,
    remote: bool,
    location: &Location,
) -> Result<u64, Failure> {
    let page = api
        .workspace_log(name, None, 2)
        .await
        .map_err(|error| workspace_failure(&error, name, location))?;
    match page.entries.as_slice() {
        [newest, ..] if newest.version != expected => {
            let now = api
                .workspace_info(name)
                .await
                .map_err(|error| engine_failure(&error, location))?
                .map(|info| info.workspace());
            Err(retold(moved(name, expected, now), name, remote))
        }
        [_, before, ..] => Ok(before.version),
        _ => Err(nothing_to_undo(name)),
    }
}

/// The failure of a lost race, `failure`, on the workspace `name`: of a repository on a
/// server, `urd sync` catches up first.
pub(crate) fn retold(mut failure: Failure, name: &WorkspaceName, remote: bool) -> Failure {
    failure.message = failure
        .message
        .replacen("during the commit", "meanwhile", 1);
    failure.hint = Some(if remote {
        format!("bring the working copy to {name} with `urd sync`, then run the command again")
    } else {
        "run the command again".to_owned()
    });
    failure
}

/// The failure of an undo of the workspace `name`, whose log holds nothing before its
/// making.
fn nothing_to_undo(name: &WorkspaceName) -> Failure {
    Failure::new(
        format!("{name} has nothing to undo: its log holds nothing before its making"),
        None,
        Details::NothingToUndo {
            workspace: name.to_string(),
        },
    )
}
