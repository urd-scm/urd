//! `urd revert REVISION` and `urd graft REVISION`: the changes of a changeset taken back, or
//! made again, by a new changeset on the workspace the working copy follows, with the files
//! following.
//!
//! The repository makes the changeset, on the head of the workspace, not the working copy:
//! on a server, the server reads the trees and merges, and nothing but the answer comes
//! back before the files move. A revert takes the changes back; a graft applies them again
//! (a cherry-pick), and keeps the author, the author's time and the message of the
//! changeset it applies, recording where it came from (`urd show` says `grafted`). Where
//! the head changed a file the changeset changed, the file is merged, three ways, by the
//! rules of the head's `.urdattributes` that need no program; a file no such rule settles
//! is a conflict, and nothing changes.
//!
//! 1. The working copy must follow a workspace (`not-a-workspace` otherwise), and hold no
//!    change (`uncommitted-changes`, naming the first of them).
//! 2. The revision is resolved. The changes of a merge are taken against one of its
//!    parents, which `--parent N` names, counted from 1 (`merge-needs-parent` without it,
//!    `no-such-parent` past its parents); those of any other changeset against its parent.
//! 3. The repository makes the changeset on the condition that the workspace is at the
//!    version the working copy is at: where another moved it meanwhile, `workspace-moved`,
//!    and nothing changes. Files the merge does not settle are `conflicts`: the first
//!    1,000, each with why (`content`, `binary`, `too-large`, `removed`, `kind`,
//!    `directory`).
//! 4. The files move to the new head, as `urd switch` moves them.
//!
//! The answers are the documents `urd.revert.v1` and `urd.graft.v1`: the workspace, its new
//! version, the changeset taken back or applied, the one made, the changesets the working
//! copy was and is at, the files the repository merged with the steps that settled them,
//! and the files written and removed.

use std::io;

use serde::Serialize;
use urd_engine::{
    Error, Graft, MergeConflictKind, MergedFile, Refusal, RepoApi, Revert, WorkspaceName,
};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_types::changeset::Person;
use urd_types::id::ChangesetId;

use crate::checkout::Follows;
use crate::commands::commit::{moved, short};
use crate::commands::switch::{Destination, go};
use crate::commands::sync::clean;
use crate::commands::undo::retold;
use crate::commands::ws::{named, workspace_failure};
use crate::context::Context;
use crate::failure::{Details, Failure, MergeConflictEntry};
use crate::git::IgnoreRules;
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::repo::{self, Access, Opened};
use crate::repository::Location;
use crate::resolve::Resolver;

/// A file the repository merged, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergedEntry {
    /// Its path, from the top.
    pub path: String,
    /// The steps that settled its conflicts, in order, each with how many it settled: none
    /// where the three sides merged without one.
    pub steps: Vec<StepEntry>,
}

/// A step that settled conflicts of a file merged, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StepEntry {
    /// The step, as a word: `realign`, `format`, `union`, `ours`, `theirs` and the others
    /// the resolver knows.
    pub step: &'static str,
    /// How many conflicts it settled.
    pub hunks: u64,
}

/// The answer of `urd revert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reverted {
    /// The workspace.
    pub workspace: String,
    /// Its new version.
    pub version: u64,
    /// The changeset taken back.
    pub reverted: String,
    /// The changeset made, the new head.
    pub changeset: String,
    /// The changeset the working copy was at, if any.
    pub from: Option<String>,
    /// The changeset it is at.
    pub to: String,
    /// The files the repository merged.
    pub merged: Vec<MergedEntry>,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
}

impl Document for Reverted {
    const SCHEMA: &'static str = "urd.revert.v1";
}

impl Answer for Reverted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let done = Done {
            workspace: &self.workspace,
            version: self.version,
            verb: "reverted",
            source: &self.reverted,
            changeset: &self.changeset,
            merged: &self.merged,
            written: self.written,
            removed: self.removed,
        };
        done.write(out)
    }
}

/// The answer of `urd graft`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Grafted {
    /// The workspace.
    pub workspace: String,
    /// Its new version.
    pub version: u64,
    /// The changeset applied again.
    pub grafted: String,
    /// The changeset made, the new head.
    pub changeset: String,
    /// The changeset the working copy was at, if any.
    pub from: Option<String>,
    /// The changeset it is at.
    pub to: String,
    /// The files the repository merged.
    pub merged: Vec<MergedEntry>,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
}

impl Document for Grafted {
    const SCHEMA: &'static str = "urd.graft.v1";
}

impl Answer for Grafted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let done = Done {
            workspace: &self.workspace,
            version: self.version,
            verb: "grafted",
            source: &self.grafted,
            changeset: &self.changeset,
            merged: &self.merged,
            written: self.written,
            removed: self.removed,
        };
        done.write(out)
    }
}

/// What a person reads of a revert or a graft.
struct Done<'a> {
    workspace: &'a str,
    version: u64,
    verb: &'static str,
    source: &'a str,
    changeset: &'a str,
    merged: &'a [MergedEntry],
    written: u64,
    removed: u64,
}

impl Done<'_> {
    fn write(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short = |id: &str| -> String {
            id.chars()
                .take(crate::commands::commit::SHORT_ID_DIGITS)
                .collect()
        };
        writeln!(
            out,
            "{}: {} {} as {}, version {}: {} files written, {} removed",
            self.workspace,
            self.verb,
            short(self.source),
            short(self.changeset),
            self.version,
            self.written,
            self.removed
        )?;
        write_merged(self.merged, out)
    }
}

/// Writes the files merged, `merged`, one line each, with the steps that settled them.
pub(crate) fn write_merged(merged: &[MergedEntry], out: &mut dyn io::Write) -> io::Result<()> {
    for file in merged {
        let steps: Vec<String> = file
            .steps
            .iter()
            .map(|step| format!("{} {}", step.step, step.hunks))
            .collect();
        if steps.is_empty() {
            writeln!(out, "merged {}", file.path)?;
        } else {
            writeln!(out, "merged {} ({})", file.path, steps.join(", "))?;
        }
    }
    Ok(())
}

/// The files merged, `merged`, as a document writes them.
pub(crate) fn merged_entries(merged: &[MergedFile]) -> Vec<MergedEntry> {
    merged
        .iter()
        .map(|file| MergedEntry {
            path: file.path.to_string(),
            steps: file
                .settled
                .iter()
                .map(|settled| StepEntry {
                    step: settled.step.word(),
                    hunks: settled.hunks as u64,
                })
                .collect(),
        })
        .collect()
}

/// What the command does: a revert or a graft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Revert,
    Graft,
}

impl Pick {
    /// The name of the command, as a refusal over changes says it.
    fn what(self) -> &'static str {
        match self {
            Self::Revert => "a revert",
            Self::Graft => "a graft",
        }
    }
}

/// What a revert or a graft did.
struct Picked {
    workspace: String,
    version: u64,
    source: ChangesetId,
    changeset: ChangesetId,
    from: Option<ChangesetId>,
    merged: Vec<MergedEntry>,
    written: u64,
    removed: u64,
}

/// Runs `urd revert REVISION`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn revert<E: Env>(
    revision: &str,
    parent: Option<u32>,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Reverted, Failure> {
    let picked = run(Pick::Revert, revision, parent, context, err).await?;
    Ok(Reverted {
        workspace: picked.workspace,
        version: picked.version,
        reverted: picked.source.to_string(),
        changeset: picked.changeset.to_string(),
        from: picked.from.map(|id| id.to_string()),
        to: picked.changeset.to_string(),
        merged: picked.merged,
        written: picked.written,
        removed: picked.removed,
    })
}

/// Runs `urd graft REVISION`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn graft<E: Env>(
    revision: &str,
    parent: Option<u32>,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Grafted, Failure> {
    let picked = run(Pick::Graft, revision, parent, context, err).await?;
    Ok(Grafted {
        workspace: picked.workspace,
        version: picked.version,
        grafted: picked.source.to_string(),
        changeset: picked.changeset.to_string(),
        from: picked.from.map(|id| id.to_string()),
        to: picked.changeset.to_string(),
        merged: picked.merged,
        written: picked.written,
        removed: picked.removed,
    })
}

/// Reverts or grafts `revision`, as `pick` says, against `parent`.
async fn run<E: Env>(
    pick: Pick,
    revision: &str,
    parent: Option<u32>,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Picked, Failure> {
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let author = match pick {
        Pick::Revert => Some(context.identity().await?),
        Pick::Graft => None,
    };
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let asked = Asked {
        pick,
        revision,
        parent,
        author,
    };
    let picked = apply(
        &env,
        &opened,
        &location,
        asked,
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
    picked
}

/// What a revert or a graft was asked.
struct Asked<'a> {
    pick: Pick,
    revision: &'a str,
    parent: Option<u32>,
    author: Option<Person>,
}

/// Reverts or grafts as `asked` says on the workspace the working copy of `opened`
/// follows, and moves the files to the new head.
async fn apply<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    location: &Location,
    asked: Asked<'_>,
    rules: &IgnoreRules,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Picked, Failure> {
    let follows = opened.follows();
    let name = named(None, &follows)?;
    let remote = opened.remote().is_some();
    let scanned = repo::scan(env, &opened.engine, location, rules, warnings).await?;
    clean(&scanned, asked.pick.what(), true)?;
    let source = Resolver::new(&opened.engine, location)
        .parse(asked.revision)
        .await?;
    let expected = scanned.workspace.version;
    let from = scanned.workspace.head;
    let made = match asked.pick {
        Pick::Revert => {
            let call = Revert {
                workspace: name.clone(),
                expected,
                changeset: source,
                parent: asked.parent,
                author: asked.author,
                land: None,
            };
            opened.engine.revert(call).await
        }
        Pick::Graft => {
            let call = Graft {
                workspace: name.clone(),
                expected,
                changeset: source,
                parent: asked.parent,
                land: None,
            };
            opened.engine.graft(call).await
        }
    };
    let made = made.map_err(|error| failure(&error, &name, expected, remote, location))?;
    let to = Destination {
        follows: Follows::Workspace(name.clone()),
        head: Some(made.head),
        version: Some(made.version),
    };
    let moved = go(env, opened, location, from, to, line, warnings).await?;
    Ok(Picked {
        workspace: name.to_string(),
        version: made.version,
        source,
        changeset: made.head,
        from,
        merged: merged_entries(&made.merged),
        written: moved.written,
        removed: moved.removed,
    })
}

/// What a failure of a changeset the repository makes on the workspace `name`, expected at
/// the version `expected`, is: `workspace-moved` for a lost race, retold for a repository
/// on a server if `remote`; `conflicts`, `no-such-parent`, `merge-needs-parent`;
/// `no-such-path` for a copy from a path the parent lacks; the failures of a call on a
/// workspace otherwise.
pub(crate) fn failure(
    error: &Error,
    name: &WorkspaceName,
    expected: u64,
    remote: bool,
    location: &Location,
) -> Failure {
    match error {
        Error::Moved { now: Some(now) } => retold(moved(name, expected, Some(*now)), name, remote),
        Error::Refused(Refusal::Conflicts { conflicts, more }) => {
            let entries: Vec<MergeConflictEntry> = conflicts
                .iter()
                .map(|conflict| MergeConflictEntry {
                    path: conflict.path.to_string(),
                    kind: conflict.kind.word(),
                })
                .collect();
            let shown: Vec<String> = conflicts
                .iter()
                .take(3)
                .map(|conflict| format!("{} ({})", conflict.path, why(conflict.kind)))
                .collect();
            let others = if conflicts.len() > 3 || *more {
                ", and others"
            } else {
                ""
            };
            Failure::new(
                format!(
                    "the repository can't merge {}{others}: nothing changed",
                    shown.join(", ")
                ),
                Some(
                    "merge in a working copy instead: switch to the changeset, make the \
                     change there, and commit"
                        .to_owned(),
                ),
                Details::MergeConflicts {
                    conflicts: entries,
                    more: *more,
                },
            )
        }
        Error::Refused(Refusal::NoSuchParent {
            changeset,
            parent,
            parents,
        }) => Failure::new(
            format!(
                "{} has {parents} parents: there is no parent {parent}",
                short(changeset)
            ),
            Some("count the parents from 1, as `urd show` lists them".to_owned()),
            Details::NoSuchParent {
                changeset: changeset.to_string(),
                parent: *parent,
                parents: *parents,
            },
        ),
        Error::Refused(Refusal::MergeNeedsParent { changeset, parents }) => Failure::new(
            format!(
                "{} is a merge of {parents} parents: its changes are taken against one of them",
                short(changeset)
            ),
            Some("name it with --parent N, counted from 1, as `urd show` lists them".to_owned()),
            Details::MergeNeedsParent {
                changeset: changeset.to_string(),
                parents: *parents,
            },
        ),
        Error::Refused(Refusal::CopyFromMissing { path, from }) => Failure::new(
            format!("{path} is copied from {from}, which the head of {name} does not hold"),
            None,
            Details::NoSuchPath {
                changeset: name.to_string(),
                path: from.to_string(),
            },
        ),
        _ => workspace_failure(error, name, location),
    }
}

/// Why a file is not merged, for a person.
fn why(kind: MergeConflictKind) -> &'static str {
    match kind {
        MergeConflictKind::Content => "both sides changed the same lines",
        MergeConflictKind::Binary => "not text",
        MergeConflictKind::TooLarge => "too long to merge",
        MergeConflictKind::Removed => "removed on one side, changed on the other",
        MergeConflictKind::Kind => "its kind changed",
        MergeConflictKind::Directory => "a file where a directory is, or below a file",
        _ => "not merged",
    }
}
