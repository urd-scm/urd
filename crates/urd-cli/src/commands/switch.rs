//! `urd switch WORKSPACE` and `urd switch --ref REF`: the working copy made to follow
//! another workspace, or a ref, with the files of its head.
//!
//! 1. The working copy must hold no change: a status against its head first, and
//!    `uncommitted-changes` naming the first of them if it finds any; but for the changes
//!    in the folders of the regions the user doesn't read, which no move writes over. On a
//!    server, the regions are asked of it, and followed first, as a sync does (see
//!    [`follow`]).
//! 2. The workspace, or the ref, is read: `no-such-workspace` or `no-such-reference` if it
//!    is not there.
//! 3. The files that differ between the two heads are written or removed (see
//!    [`materialize`](crate::materialize)): afterwards the files are exactly the new head's.
//!    The checkout then names what the working copy follows. On a server, the checkout
//!    names the new head as its target first, so that `urd sync` finishes a switch that
//!    stopped on the way.
//!
//! A working copy of a local repository follows a workspace of it: `--ref` is for a working
//! copy of a repository on a server (`not-remote` otherwise).
//!
//! In a virtual working copy, the changes stay: the daemon moves it to the head of the
//! workspace or the ref, merging its changes there as a sync does (see
//! [`sync`](crate::commands::sync)), and it follows them from then on.
//!
//! The answer is the document `urd.switch.v1`: the workspace or the ref followed, the
//! changesets the working copy was and is at, the files written and removed, and, in a
//! virtual working copy, the files merged, the conflicts, what the merge settled, the
//! files commands made again and the commands not run, as `urd.sync.v1` gives them.

use std::io;

use serde::Serialize;
use urd_engine::{RefName, RepoApi};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::StoreFetch;
use urd_types::id::ChangesetId;

use crate::api::Api;
use crate::checkout::{self, Follows};
use crate::cli::SwitchArgs;
use crate::commands::sync::{clean, move_to, no_such_workspace, write_conflicts, write_settled};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::follow;
use crate::git::IgnoreRules;
use crate::materialize::{Moved, StoreTrees, materialize, record_links_as_files};
use crate::mounted::{self, ConflictEntry, Mounted, RefusedEntry, RegeneratedEntry, ResolvedEntry};
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::repo::{self, Access, Opened, engine_failure};
use crate::repository::Location;

/// The answer of `urd switch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Switched {
    /// The workspace the working copy follows now, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The ref the working copy follows now, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The changeset it was at, if any.
    pub from: Option<String>,
    /// The changeset it is at, if any.
    pub to: Option<String>,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
    /// The files whose changes in the working copy were merged with the changeset moved
    /// to: in a virtual working copy only.
    pub merged: Vec<String>,
    /// The conflicts of that merge.
    pub conflicts: Vec<ConflictEntry>,
    /// What each step of that merge settled, file by file.
    pub resolved: Vec<ResolvedEntry>,
    /// The files a command made again after that merge.
    pub regenerated: Vec<RegeneratedEntry>,
    /// The commands that merge did not run, as the user's file does not allow them.
    pub refused: Vec<RefusedEntry>,
    /// Whether the working copy is virtual, whose files no switch writes.
    #[serde(skip)]
    pub mounted: bool,
}

impl Document for Switched {
    const SCHEMA: &'static str = "urd.switch.v1";
}

impl Answer for Switched {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let what = match (&self.workspace, &self.reference) {
            (Some(name), _) => format!("workspace {name}"),
            (None, Some(name)) => format!("ref {name}"),
            (None, None) => String::new(),
        };
        let at = self.to.as_deref().map_or("no changeset", |to| to);
        if self.mounted {
            writeln!(out, "following {what} at {}", short_text(at))?;
        } else {
            writeln!(
                out,
                "following {what} at {}: {} files written, {} removed",
                short_text(at),
                self.written,
                self.removed
            )?;
        }
        write_settled(&self.resolved, &self.regenerated, &self.refused, out)?;
        write_conflicts(&self.conflicts, out)
    }
}

/// The first digits of an id written whole, or the text as it is.
fn short_text(text: &str) -> String {
    text.chars()
        .take(crate::commands::commit::SHORT_ID_DIGITS)
        .collect()
}

/// Where a working copy goes: what it follows then, and the head and version it is at.
pub(crate) struct Destination {
    /// What it follows.
    pub follows: Follows,
    /// The head.
    pub head: Option<ChangesetId>,
    /// The version of the workspace at the head; `None` for a ref, whose checkout counts
    /// the moves of its base.
    pub version: Option<u64>,
}

/// Moves the working copy of `opened`, at `location`, whose files are at `from`, to `to`:
/// the files that differ written or removed, and what it follows recorded. Where the
/// system made no links, that is recorded too ([`record_links_as_files`]), and said in
/// `warnings`.
///
/// # Errors
///
/// The failures of the repository and of the disk.
pub(crate) async fn go<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    location: &Location,
    from: Option<ChangesetId>,
    to: Destination,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Moved, Failure> {
    let failed = |error: urd_engine::Error| engine_failure(&error, location);
    let moved = match &opened.engine {
        Api::Remote(remote) => {
            let mut checkout = remote.checkout();
            let version = to.version.unwrap_or(checkout.version + 1);
            // The files of a workspace's head are read in that workspace, whose bubble may
            // hold them; those of the head left, in the cache or as before.
            let moving = match &to.follows {
                Follows::Workspace(name) if checkout.follows != to.follows => {
                    remote.in_workspace(name)
                }
                _ => remote.clone(),
            };
            checkout.follows = to.follows;
            let moved = move_to(
                env,
                &moving,
                location,
                &mut checkout,
                to.head,
                version,
                line,
            )
            .await;
            remote.take_from(&moving);
            moved?
        }
        Api::Local(engine, followed) => {
            let before = match from {
                Some(id) => Some(engine.root_tree(id).await.map_err(failed)?),
                None => None,
            };
            let after = match to.head {
                Some(id) => Some(engine.root_tree(id).await.map_err(failed)?),
                None => None,
            };
            if let Follows::Workspace(name) = &to.follows
                && name != followed
            {
                checkout::write_followed(env, location, name).await?;
            }
            let trees = StoreTrees(StoreFetch::new(&opened.local));
            let regions = engine.region_access().await.map_err(failed)?;
            materialize(env, engine, (trees, &regions), location, before, after).await?
        }
    };
    record_links_as_files(env, location, &moved, warnings).await;
    Ok(moved)
}

/// Runs `urd switch`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `uncommitted-changes` if the working copy holds changes; `no-such-workspace`,
/// `no-such-reference`; `not-remote` for `--ref` in a local repository; the failures of the
/// repository and of the disk.
pub async fn run<E: Env>(
    args: &SwitchArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Switched, Failure> {
    if let Some(mounted) = context.mounted().await? {
        let allowed = mounted::allowed_by(context).await?;
        return Box::pin(of_mounted(args, context, &mounted, &allowed)).await;
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let switched = switch(
        &env,
        &opened,
        &location,
        args,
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
    switched
}

/// Switches the virtual working copy `mounted` as `args` says: the workspace or the ref
/// read on the server, and the daemon moving the working copy there with its changes.
///
/// # Errors
///
/// As [`run`], but for `uncommitted-changes`; `changed-during-call` if another command
/// moved the working copy meanwhile.
async fn of_mounted<E: Env>(
    args: &SwitchArgs,
    context: &Context<E>,
    mounted: &Mounted,
    allowed: &urd_node::commands::Allowed,
) -> Result<Switched, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let kept = mounted::held(&control, mounted).await?;
    let client = mounted::client(context, mounted, &kept.follows).await?;
    let failed = |error: urd_engine::Error| engine_failure(&error, &location);
    let (follows, head, version) = match (&args.workspace, &args.reference) {
        (Some(name), _) => {
            let now = client
                .workspace(name)
                .await
                .map_err(failed)?
                .ok_or_else(|| no_such_workspace(name))?;
            (Follows::Workspace(name.clone()), now.head, now.version)
        }
        (None, Some(reference)) => {
            let found = client
                .reference(reference)
                .await
                .map_err(failed)?
                .ok_or_else(|| no_such_reference(reference))?;
            (
                Follows::Ref(reference.clone()),
                Some(found.head),
                kept.version + 1,
            )
        }
        (None, None) => return Err(missing_destination()),
    };
    let Some(head) = head else {
        return Err(Failure::new(
            format!(
                "{follows} has no changeset on the server: a virtual working copy can't follow it"
            ),
            Some("switch to a workspace or a ref with changesets".to_owned()),
            Details::NoSuchWorkspace {
                workspace: follows.to_string(),
            },
        ));
    };
    // Read where it goes, which may be the unlanded work of the workspace it goes to.
    let client = mounted::client(context, mounted, &follows).await?;
    let tree = client.root_tree(head).await.map_err(failed)?;
    let there = mounted::held_at(&client, head, &[]).await.map_err(failed)?;
    let moved = mounted::move_to(
        context.env(),
        &control,
        mounted,
        kept.changeset,
        (head, tree, version),
        (Some(&follows), allowed, there),
    )
    .await?;
    Ok(Switched {
        workspace: follows.workspace().map(ToString::to_string),
        reference: follows.reference().map(ToString::to_string),
        from: Some(kept.changeset.to_string()),
        to: Some(head.to_string()),
        written: 0,
        removed: 0,
        merged: moved.merged,
        conflicts: moved.conflicts,
        resolved: moved.resolved,
        regenerated: moved.regenerated,
        refused: moved.refused,
        mounted: true,
    })
}

/// The failure of a switch that names neither a workspace nor a ref.
fn missing_destination() -> Failure {
    Failure::new(
        "name a workspace to switch to, or a ref with --ref",
        Some("`urd help switch` tells what it accepts".to_owned()),
        Details::Usage {
            problem: "missing-argument",
            argument: Some("WORKSPACE".to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
}

/// Switches the working copy of `opened` as `args` says.
async fn switch<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    location: &Location,
    args: &SwitchArgs,
    rules: &IgnoreRules,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Switched, Failure> {
    let failed = |error: urd_engine::Error| engine_failure(&error, location);
    let to = match (&args.workspace, &args.reference) {
        (Some(name), _) => {
            let info = opened
                .engine
                .workspace_info(name)
                .await
                .map_err(failed)?
                .ok_or_else(|| no_such_workspace(name))?;
            Destination {
                follows: Follows::Workspace(name.clone()),
                head: info.head,
                version: Some(info.version),
            }
        }
        (None, Some(reference)) => {
            if opened.remote().is_none() {
                return Err(Failure::new(
                    "the working copy of a local repository follows a workspace, not a ref",
                    Some(
                        "switch to a workspace; once the repository is published, a working \
                         copy may follow a ref"
                            .to_owned(),
                    ),
                    Details::NotRemote {},
                ));
            }
            let found = opened
                .engine
                .reference(reference)
                .await
                .map_err(failed)?
                .ok_or_else(|| no_such_reference(reference))?;
            Destination {
                follows: Follows::Ref(reference.clone()),
                head: Some(found.head),
                version: None,
            }
        }
        (None, None) => return Err(missing_destination()),
    };
    let scanned = repo::scan(env, &opened.engine, location, rules, warnings).await?;
    match opened.remote() {
        None => clean(&scanned, "a switch", true)?,
        Some(remote) => {
            let now = follow::ask(remote, location).await?;
            Box::pin(follow::clean(
                remote,
                location,
                &scanned,
                &now,
                false,
                ("a switch", true),
            ))
            .await?;
            let regions = (Some(&scanned), now);
            Box::pin(follow::follow(
                env, remote, location, regions, line, warnings,
            ))
            .await?;
        }
    }
    let from = scanned.workspace.head;
    let (workspace, reference) = match &to.follows {
        Follows::Workspace(name) => (Some(name.to_string()), None),
        Follows::Ref(name) => (None, Some(name.to_string())),
    };
    let head = to.head;
    let moved = go(env, opened, location, from, to, line, warnings).await?;
    let id = |id: Option<ChangesetId>| id.map(|id| id.to_string());
    Ok(Switched {
        workspace,
        reference,
        from: id(from),
        to: id(head),
        written: moved.written,
        removed: moved.removed,
        merged: Vec::new(),
        conflicts: Vec::new(),
        resolved: Vec::new(),
        regenerated: Vec::new(),
        refused: Vec::new(),
        mounted: false,
    })
}

/// The failure of a ref `name` that is not there.
pub(crate) fn no_such_reference(name: &RefName) -> Failure {
    Failure::new(
        format!("there is no ref {name}"),
        Some("`urd refs` lists the refs".to_owned()),
        Details::NoSuchReference {
            kind: "ref",
            name: name.to_string(),
        },
    )
}
