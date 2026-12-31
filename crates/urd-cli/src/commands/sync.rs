//! `urd sync`: the working copy of a remote repository moved to the head of the workspace,
//! or the newest head of the ref, it follows on the server.
//!
//! 1. A sync that stopped on the way, with the checkout naming its target, finishes first.
//! 2. The working copy must hold no change: a status against the base first, and
//!    `uncommitted-changes` if it finds any, to commit before; but for the changes in the
//!    folders of the regions the user doesn't read, which no move writes over.
//! 3. The regions are asked of the server: where the user reads others than the working
//!    copy knew, its files are moved to them first, at the base (see
//!    [`follow`]).
//! 4. A workspace is read on the server. Where the ref its work goes onto moved past the
//!    base of its stack (the ref `--onto` names, else the workspace's own, which `urd ws
//!    show` names, else `main`), the server first rebases the stack onto it, by the merge a
//!    land makes: what doesn't settle is held as a conflict in the changeset where it
//!    arises, the changesets above carrying on from it, and the working copy writes it (see
//!    [`crate::conflicts`]) for `urd resolve`; the server keeps why the other side changed
//!    each path with the changeset that holds it, for every working copy of the workspace.
//!    A ref `--onto` names that is not there is `no-such-reference`, and nothing changes;
//!    the workspace's own, or `main`, not there is no rebase. A server that refuses, as for
//!    a workspace the user doesn't write or a stack it can't rebase, leaves the workspace
//!    where it is, with a warning. At the base: nothing to do, but to take its version.
//!    Elsewhere, wherever it is (another working copy committed on it, or put it back to an
//!    older version): the tree of its head is fetched into the cache, the checkout names it
//!    as its target, the files that differ are written or removed (see
//!    [`materialize`](crate::materialize)), then the checkout moves to it, at its version.
//!    A workspace no longer there is `no-such-workspace`.
//! 5. A ref is read on the server. At the base: nothing to do. Ahead of the base: the files
//!    move to it, as to a workspace. Behind the base, as after a commit whose ref could not
//!    be moved: the ref is moved forward to the base. Missing: it is made at the base.
//!    Anywhere else: `diverged`, and nothing changes. A working copy that follows a ref has
//!    no stack to rebase: `--onto` is `usage` there.
//!
//! In a virtual working copy, the changes stay: the workspace or the ref is read on the
//! server as above, and the daemon moves the working copy where it goes, merging its
//! changes into the changeset there (see [`mounted::move_to`]). A file both changed is
//! merged if their changes don't overlap, and holds both between conflict markers if they
//! do; the other clashes keep the working copy's side. Each is a conflict of the answer,
//! and the command still succeeds. The kernel is told of every file the move changed, so
//! that what a program reads next, through a file it holds open too, is the new file.
//!
//! The answer is the document `urd.sync.v1`: the ref, or the workspace, the changesets the
//! working copy was and is at, what was done (`up-to-date`, `forward` when the files moved,
//! `ahead` or `made`), the files written and removed, for a workspace the ref its work goes
//! onto and where it came from (`toward`; `toward_from`: `given`, `workspace` or
//! `default`), the ref the server rebased onto and the conflicts it held (each with its
//! path, the changeset that holds it, its object, its kind and why the other side changed
//! it), and, in a virtual working copy, the files whose changes were merged and the
//! conflicts (each with its path, its kind, and the file at the base, in the working copy
//! and in the changeset moved to), what each step of the merge settled without a person
//! (`resolved`: each file, the step and how many conflicts), the files a command made again
//! (`regenerated`: each file, its command, whether it ran and why not), and the commands
//! not run as the user's file does not allow them (`refused`: each file and its command).
//! The merge settles what conflicts it can by the rules of the repository's attributes
//! file, `.urdattributes`, the formatters and commands the user's file allows, each whole,
//! its program and every argument (`merge.commands`, see [`crate::config`]), and the
//! resolutions the daemon learned from the conflicts committed after earlier moves.

use std::io;

use serde::Serialize;
use urd_engine::{
    Error, Moves, RefName, RefRules, Refusal, RepoApi, SyncOnto, SyncRequest, Synced, Transport,
    TransportKind, WorkspaceName,
};
use urd_env::Env;
use urd_rpc::{FetchProgress, RemoteClient};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_wc::Change;

use crate::checkout::{Checkout, Follows};
use crate::cli::SyncArgs;
use crate::commands::export::no_such;
use crate::commands::land::{Onto, OntoFrom};
use crate::conflicts::{self, HeldEntry, WhyEntry};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::follow;
use crate::git::IgnoreRules;
use crate::materialize::{Moved, materialize, record_links_as_files};
use crate::mounted::{self, ConflictEntry, Mounted, RefusedEntry, RegeneratedEntry, ResolvedEntry};
use crate::output::{Answer, Document};
use crate::progress::{self, Line};
use crate::remote::{Remote, objects_failure};
use crate::repo::{self, Access, engine_failure};
use crate::repository::Location;
use crate::url::RepoUrl;
use urd_node::commands::Allowed;

/// The answer of `urd sync`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sync {
    /// The ref the working copy follows, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The workspace the working copy follows, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The changeset it was at, if any.
    pub from: Option<String>,
    /// The changeset it is at, if any.
    pub to: Option<String>,
    /// What was done: `up-to-date`, `forward` (the files moved to the head of the ref or
    /// the workspace), `ahead` (the ref moved forward to the working copy's changeset) or
    /// `made` (the ref made there).
    pub action: &'static str,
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
    /// The ref the server rebases the workspace's stack onto when it moved past its base:
    /// `--onto`, else the workspace's own, else `main`. In a working copy that follows a
    /// workspace only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toward: Option<String>,
    /// Where `toward` came from: `given`, `workspace` or `default`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toward_from: Option<&'static str>,
    /// The ref the server rebased the workspace's stack onto first, as it had moved past
    /// its base: the workspace's own changesets were not on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onto: Option<String>,
    /// The conflicts that rebase held in the changesets of the stack, each written in the
    /// working copy, for `urd resolve`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldEntry>,
    /// Whether the working copy is virtual, whose files no sync writes.
    #[serde(skip)]
    pub mounted: bool,
}

impl Document for Sync {
    const SCHEMA: &'static str = "urd.sync.v1";
}

impl Answer for Sync {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let at = self.to.as_deref().unwrap_or("no changeset");
        let name = self
            .reference
            .as_deref()
            .or(self.workspace.as_deref())
            .unwrap_or_default();
        if let Some(onto) = &self.onto {
            let note = if self.toward_from == Some(OntoFrom::Workspace.word()) {
                OntoFrom::Workspace.note()
            } else {
                ""
            };
            writeln!(out, "{name}: rebased onto {onto}{note} on the server")?;
        }
        match self.action {
            "forward" if self.mounted => writeln!(out, "{name}: moved to {at}")?,
            "forward" => writeln!(
                out,
                "{name}: moved to {at}: {} files written, {} removed",
                self.written, self.removed
            )?,
            "ahead" => writeln!(out, "{name}: moved forward on the server to {at}")?,
            "made" => writeln!(out, "{name}: made on the server at {at}")?,
            _ => writeln!(out, "{name}: up to date at {at}")?,
        }
        write_settled(&self.resolved, &self.regenerated, &self.refused, out)?;
        write_conflicts(&self.conflicts, out)?;
        for held in &self.held {
            writeln!(out, "{}", held.text())?;
        }
        if !self.held.is_empty() {
            writeln!(
                out,
                "{} held: settle each in its files, then `urd resolve`; `urd resolve --list` \
                 says why the other side changed them",
                if self.held.len() == 1 {
                    "1 conflict".to_owned()
                } else {
                    format!("{} conflicts", self.held.len())
                }
            )?;
        }
        Ok(())
    }
}

/// The lines of what the merge settled without a person, the files commands made again,
/// and the commands not run as the user's file does not allow them.
pub(crate) fn write_settled(
    resolved: &[ResolvedEntry],
    regenerated: &[RegeneratedEntry],
    refused: &[RefusedEntry],
    out: &mut dyn io::Write,
) -> io::Result<()> {
    for entry in resolved {
        writeln!(out, "{}", entry.text())?;
    }
    for entry in regenerated {
        writeln!(out, "{}", entry.text())?;
    }
    for entry in refused {
        writeln!(out, "{}", entry.text())?;
    }
    Ok(())
}

/// The lines of `conflicts` for a person, and what to do with them.
pub(crate) fn write_conflicts(
    conflicts: &[ConflictEntry],
    out: &mut dyn io::Write,
) -> io::Result<()> {
    for conflict in conflicts {
        writeln!(out, "{}", conflict.text())?;
    }
    if !conflicts.is_empty() {
        writeln!(
            out,
            "{} {}: settle each, then commit",
            conflicts.len(),
            if conflicts.len() == 1 {
                "conflict"
            } else {
                "conflicts"
            }
        )?;
    }
    Ok(())
}

/// Runs `urd sync`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `not-remote` in a local repository; `uncommitted-changes` if the working copy holds
/// changes; `diverged` if it and the ref went separate ways; `no-such-workspace` if the
/// workspace it follows is gone; the failures of the server and of the disk.
pub async fn run<E: Env>(
    args: &SyncArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Sync, Failure> {
    let onto = args.onto.as_ref();
    if let Some(mounted) = context.mounted().await? {
        let allowed = mounted::allowed_by(context).await?;
        let mut warnings = Vec::new();
        let at = (&mounted, &allowed);
        let synced = Box::pin(of_mounted(context, at, onto, &mut warnings)).await;
        for warning in warnings {
            context.warn(warning);
        }
        return synced;
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let synced = match opened.remote() {
        None => Err(Failure::new(
            "the repository is local: there is no server to sync with",
            Some("`urd publish` sends it to a server, which it then works through".to_owned()),
            Details::NotRemote {},
        )),
        Some(remote) => {
            let at = (&location, Some(&rules));
            sync(&env, remote, at, onto, &mut line, &mut warnings).await
        }
    };
    line.end();
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    synced
}

/// Syncs the working copy at `location` with `remote`, as the [module documentation](self)
/// says, a workspace's stack rebased onto the ref `onto` if given; with no status first if
/// `rules` is `None`, for a working copy that a clone just made, which holds no change.
///
/// # Errors
///
/// As [`run`].
pub async fn sync<E: Env>(
    env: &E,
    remote: &Remote<E>,
    (location, rules): (&Location, Option<&IgnoreRules>),
    onto: Option<&RefName>,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Sync, Failure> {
    let mut checkout = remote.checkout();
    no_stack_to_rebase(&checkout.follows, onto)?;
    let from = checkout.base;
    let mut moved = Moved::default();
    if let Some(target) = checkout.target {
        let version = checkout.version;
        moved = move_to(
            env,
            remote,
            location,
            &mut checkout,
            Some(target),
            version,
            line,
        )
        .await?;
        record_links_as_files(env, location, &moved, warnings).await;
    }
    let finished = moved != Moved::default();
    let scanned = match rules {
        Some(rules) => Some(Box::pin(repo::scan(env, remote, location, rules, warnings)).await?),
        None => None,
    };
    let now = follow::ask(remote, location).await?;
    if let Some(scanned) = &scanned {
        Box::pin(follow::clean(
            remote,
            location,
            scanned,
            &now,
            false,
            ("a sync", false),
        ))
        .await?;
    }
    let shown = Box::pin(follow::follow(
        env,
        remote,
        location,
        (scanned.as_ref(), now),
        line,
        warnings,
    ))
    .await?;
    // The files of the folders the user reads now, or no longer, count with the others.
    moved.add(shown);
    let follows = checkout.follows.clone();
    let mut rebased = Rebased::default();
    let (action, more) = match &follows {
        Follows::Workspace(name) => {
            let at = (location, &mut checkout);
            let synced = sync_workspace(env, remote, at, (name, onto), line, warnings).await?;
            rebased = synced.1;
            match synced.0 {
                Some(more) => ("forward", more),
                None if finished => ("forward", Moved::default()),
                None => ("up-to-date", Moved::default()),
            }
        }
        Follows::Ref(name) => {
            sync_ref(env, remote, location, &mut checkout, name, finished, line).await?
        }
    };
    record_links_as_files(env, location, &more, warnings).await;
    let id = |id: Option<ChangesetId>| id.map(|id| id.to_string());
    Ok(Sync {
        reference: follows.reference().map(ToString::to_string),
        workspace: follows.workspace().map(ToString::to_string),
        from: id(from),
        to: id(checkout.base),
        action,
        written: moved.written + more.written,
        removed: moved.removed + more.removed,
        merged: Vec::new(),
        conflicts: Vec::new(),
        resolved: Vec::new(),
        regenerated: Vec::new(),
        refused: Vec::new(),
        toward: rebased.toward_text(),
        toward_from: rebased.toward.as_ref().map(|toward| toward.from.word()),
        onto: rebased.onto.as_ref().map(ToString::to_string),
        held: rebased.held,
        mounted: false,
    })
}

/// What a sync on the server did to the workspace before the working copy moved: the ref
/// its work goes onto, the ref it rebased the stack onto, and the conflicts it held there.
#[derive(Debug, Default)]
struct Rebased {
    /// The ref its work goes onto, and where it came from: none for a ref followed.
    toward: Option<Onto>,
    /// The ref, if the server rebased.
    onto: Option<RefName>,
    /// The conflicts held.
    held: Vec<HeldEntry>,
}

impl Rebased {
    /// The name of the ref its work goes onto, if it is a workspace's.
    fn toward_text(&self) -> Option<String> {
        self.toward
            .as_ref()
            .map(|toward| toward.reference.to_string())
    }
}

/// Refuses `onto` for a working copy that `follows` a ref: it has no stack to rebase.
///
/// # Errors
///
/// `usage` if it follows a ref and `onto` is given.
fn no_stack_to_rebase(follows: &Follows, onto: Option<&RefName>) -> Result<(), Failure> {
    match (follows, onto) {
        (Follows::Ref(name), Some(onto)) => Err(Failure::new(
            format!("the working copy follows the ref {name}: it has no stack to rebase"),
            Some("`--onto` works in a working copy that follows a workspace".to_owned()),
            Details::Usage {
                problem: "invalid-value",
                argument: Some("--onto".to_owned()),
                value: Some(onto.as_str().to_owned()),
                suggestions: Vec::new(),
            },
        )),
        _ => Ok(()),
    }
}

/// Has the server rebase the stack of the workspace `name`, at `head` and `version`, onto
/// the ref `toward`, if that ref moved past its base: what the server answered; `None` if
/// the ref holds no changeset the stack lacks, or was not given and is not there. A server
/// that refuses, as for a workspace the user doesn't write or a stack it can't rebase (a
/// merge, a snapshot), is no failure: the working copy follows the workspace where it is,
/// with a warning.
///
/// # Errors
///
/// `no-such-reference` if the ref given is not there; `workspace-moved` if the workspace
/// moved meanwhile; the failures of the server.
async fn rebase(
    client: &RemoteClient,
    location: &Location,
    (name, toward): (&WorkspaceName, &Onto),
    (head, version): (ChangesetId, u64),
    warnings: &mut Vec<String>,
) -> Result<Option<Synced>, Failure> {
    let failed = |error: &Error| engine_failure(error, location);
    let onto = &toward.reference;
    let Some(target) = client.reference(onto).await.map_err(|e| failed(&e))? else {
        return match toward.from {
            OntoFrom::Given => Err(no_such(onto, "ref")),
            OntoFrom::Workspace | OntoFrom::Default => Ok(None),
        };
    };
    if target.head == head
        || client
            .is_ancestor(target.head, head)
            .await
            .map_err(|e| failed(&e))?
    {
        return Ok(None);
    }
    let request = SyncRequest {
        workspace: name.clone(),
        expected: version,
        onto: SyncOnto::Ref(onto.clone()),
        committer: None,
    };
    match client.sync(request).await {
        Ok(synced) => Ok(Some(synced)),
        Err(
            error @ (Error::Refused(Refusal::Sync(_) | Refusal::NotOwner { .. })
            | Error::Transport(Transport {
                kind: TransportKind::Denied,
                ..
            })),
        ) => {
            warnings.push(format!(
                "the server did not rebase {name} onto {onto}: {error}; the working copy \
                 follows it where it is"
            ));
            Ok(None)
        }
        Err(error) => Err(failed(&error)),
    }
}

/// Keeps in the record of the working copy at `location` why the other side changed each
/// path of `held`, which the working copy now shows.
///
/// # Errors
///
/// The failures of the disk.
async fn keep_why<E: Env>(env: &E, location: &Location, held: &[HeldEntry]) -> Result<(), Failure> {
    let mut record = conflicts::read(env, location).await?;
    let mut changed = false;
    for entry in held {
        if let Ok(path) = RepoPath::new(&entry.path)
            && let Some(shown) = record.held.get_mut(&path)
            && shown.conflict.to_string() == entry.conflict
        {
            shown.why = entry.why.iter().map(WhyEntry::why).collect();
            changed = true;
        }
    }
    if changed {
        conflicts::write(env, location, &record).await?;
    }
    Ok(())
}

/// Syncs the virtual working copy `mounted`: the workspace or the ref it follows read on
/// the server, as for a materialized one, and the daemon moving it there with its changes.
///
/// # Errors
///
/// As [`run`], but for `uncommitted-changes`; `changed-during-call` if another command
/// moved the working copy meanwhile.
async fn of_mounted<E: Env>(
    context: &Context<E>,
    (mounted, allowed): (&Mounted, &Allowed),
    onto: Option<&RefName>,
    warnings: &mut Vec<String>,
) -> Result<Sync, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let kept = mounted::held(&control, mounted).await?;
    no_stack_to_rebase(&kept.follows, onto)?;
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let failed = |error: &Error| engine_failure(error, &location);
    let base = kept.changeset;
    let mut rebased = Rebased::default();
    let (action, target) = match &kept.follows {
        Follows::Workspace(name) => {
            let at = (base, kept.version);
            let (action, target, synced) =
                mounted_workspace(&client, &location, at, (name, onto), warnings).await?;
            rebased = synced;
            (action, target)
        }
        Follows::Ref(name) => match client.reference(name).await.map_err(|e| failed(&e))? {
            None => {
                let rules = RefRules {
                    moves: Moves::Forward,
                    ..RefRules::default()
                };
                client
                    .make_ref(name, base, rules)
                    .await
                    .map_err(|e| failed(&e))?;
                ("made", None)
            }
            Some(now) if now.head == base => ("up-to-date", None),
            Some(now) => {
                if client
                    .is_ancestor(base, now.head)
                    .await
                    .map_err(|e| failed(&e))?
                {
                    ("forward", Some((now.head, kept.version + 1)))
                } else if client
                    .is_ancestor(now.head, base)
                    .await
                    .map_err(|e| failed(&e))?
                {
                    client
                        .move_ref(name, base, now.version)
                        .await
                        .map_err(|e| failed(&e))?;
                    ("ahead", None)
                } else {
                    return Err(diverged(name, Some(base), now.head));
                }
            }
        },
    };
    let mut moved = mounted::MovedTo::default();
    let mut to = base;
    if let Some((head, version)) = target {
        let tree = client.root_tree(head).await.map_err(|e| failed(&e))?;
        let held = mounted::held_at(&client, head, &rebased.held)
            .await
            .map_err(|e| failed(&e))?;
        moved = mounted::move_to(
            context.env(),
            &control,
            mounted,
            base,
            (head, tree, version),
            (None, allowed, held),
        )
        .await?;
        to = head;
    }
    Ok(Sync {
        reference: kept.follows.reference().map(ToString::to_string),
        workspace: kept.follows.workspace().map(ToString::to_string),
        from: Some(base.to_string()),
        to: Some(to.to_string()),
        action,
        written: 0,
        removed: 0,
        merged: moved.merged,
        conflicts: moved.conflicts,
        resolved: moved.resolved,
        regenerated: moved.regenerated,
        refused: moved.refused,
        toward: rebased.toward_text(),
        toward_from: rebased.toward.as_ref().map(|toward| toward.from.word()),
        onto: rebased.onto.as_ref().map(ToString::to_string),
        held: rebased.held,
        mounted: true,
    })
}

/// Where the virtual working copy at `location`, at `base` and `version`, which follows the
/// workspace `name`, moves: what is done, the head and version it moves to if it moves, and
/// what the server's rebase onto the ref its work goes onto (`onto` if given) did, if that
/// ref moved past the stack's base.
///
/// # Errors
///
/// `no-such-workspace` if the workspace is gone or has no changeset; `no-such-reference`
/// if `onto` is not there; the failures of the server.
async fn mounted_workspace(
    client: &RemoteClient,
    location: &Location,
    (base, version): (ChangesetId, u64),
    (name, onto): (&WorkspaceName, Option<&RefName>),
    warnings: &mut Vec<String>,
) -> Result<(&'static str, Option<(ChangesetId, u64)>, Rebased), Failure> {
    let (mut now, mut rebased) = workspace_toward(client, location, name, onto).await?;
    if let Some(head) = now.head
        && let Some(toward) = &rebased.toward
        && let Some(synced) = rebase(
            client,
            location,
            (name, toward),
            (head, now.version),
            warnings,
        )
        .await?
    {
        rebased.onto = Some(toward.reference.clone());
        rebased.held = synced.conflicts.iter().map(HeldEntry::of).collect();
        now = synced.workspace;
    }
    let (action, target) = match now.head {
        Some(head) if head != base => ("forward", Some((head, now.version))),
        // Where nothing moved but its version, as after a workspace put back and forward
        // again, the working copy takes it, or its commit would be refused.
        Some(_) if now.version != version => ("up-to-date", Some((base, now.version))),
        Some(_) => ("up-to-date", None),
        None => {
            return Err(Failure::new(
                format!(
                    "the workspace {name} has no changeset on the server: a virtual working \
                     copy can't follow it there"
                ),
                Some("`urd switch` follows another workspace or a ref".to_owned()),
                Details::NoSuchWorkspace {
                    workspace: name.to_string(),
                },
            ));
        }
    };
    Ok((action, target, rebased))
}

/// Moves the working copy at `location`, whose checkout is `checkout` and which follows the
/// ref `name`, as the fourth step of the [module documentation](self) says: what was done,
/// and the files it moved. `finished` is whether the sync finished a move that stopped,
/// which makes a ref at the base a move `forward` rather than `up-to-date`.
///
/// # Errors
///
/// `diverged` if the working copy and the ref went separate ways; the failures of the
/// server and of the disk.
async fn sync_ref<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    checkout: &mut Checkout,
    name: &RefName,
    finished: bool,
    line: &mut Line<'_>,
) -> Result<(&'static str, Moved), Failure> {
    let failed = |error: &Error| engine_failure(error, location);
    let head = remote.reference(name).await.map_err(|e| failed(&e))?;
    let action = match (head, checkout.base) {
        (None, None) => "up-to-date",
        (None, Some(base)) => {
            let rules = RefRules {
                moves: Moves::Forward,
                ..RefRules::default()
            };
            remote
                .make_ref(name, base, rules)
                .await
                .map_err(|e| failed(&e))?;
            "made"
        }
        (Some(now), base) if Some(now.head) == base => {
            if finished {
                "forward"
            } else {
                "up-to-date"
            }
        }
        (Some(now), base) => {
            let forward = match base {
                None => true,
                Some(base) => remote
                    .is_ancestor(base, now.head)
                    .await
                    .map_err(|e| failed(&e))?,
            };
            if forward {
                let version = checkout.version + 1;
                let more = move_to(
                    env,
                    remote,
                    location,
                    checkout,
                    Some(now.head),
                    version,
                    line,
                )
                .await?;
                return Ok(("forward", more));
            } else if let Some(base) = base
                && remote
                    .is_ancestor(now.head, base)
                    .await
                    .map_err(|e| failed(&e))?
            {
                remote
                    .move_ref(name, base, now.version)
                    .await
                    .map_err(|e| failed(&e))?;
                "ahead"
            } else {
                return Err(diverged(name, checkout.base, now.head));
            }
        }
    };
    Ok((action, Moved::default()))
}

/// Moves the working copy at `location`, whose checkout is `checkout` and which follows the
/// workspace `name`, to the workspace's head on the server, wherever it is, its stack
/// rebased onto the ref its work goes onto (`onto` if given) first, as the fourth step of
/// the [module documentation](self) says; the files it moved, or `None` if the working copy
/// was at the head.
///
/// # Errors
///
/// `no-such-workspace` if the workspace is gone; `no-such-reference` if `onto` is not
/// there; the failures of the server and of the disk.
async fn sync_workspace<E: Env>(
    env: &E,
    remote: &Remote<E>,
    (location, checkout): (&Location, &mut Checkout),
    (name, onto): (&WorkspaceName, Option<&RefName>),
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<(Option<Moved>, Rebased), Failure> {
    let (mut now, mut rebased) = workspace_toward(remote.client(), location, name, onto).await?;
    if let Some(head) = now.head
        && let Some(toward) = &rebased.toward
        && let Some(synced) = rebase(
            remote.client(),
            location,
            (name, toward),
            (head, now.version),
            warnings,
        )
        .await?
    {
        rebased.onto = Some(toward.reference.clone());
        rebased.held = synced.conflicts.iter().map(HeldEntry::of).collect();
        now = synced.workspace;
    }
    if now.head != checkout.base {
        let moved = move_to(env, remote, location, checkout, now.head, now.version, line).await?;
        if !rebased.held.is_empty() {
            keep_why(env, location, &rebased.held).await?;
        }
        return Ok((Some(moved), rebased));
    }
    if now.version != checkout.version {
        checkout.version = now.version;
        remote.set_checkout(checkout.clone()).await?;
    }
    Ok((None, rebased))
}

/// The workspace `name` as the server holds it, read through `client`, and the ref its work
/// goes onto: `given`, else its own, else `main`; nothing rebased yet.
///
/// # Errors
///
/// `no-such-workspace` if it is not there; the failures of the server.
async fn workspace_toward(
    client: &RemoteClient,
    location: &Location,
    name: &WorkspaceName,
    given: Option<&RefName>,
) -> Result<(urd_engine::Workspace, Rebased), Failure> {
    let info = client
        .workspace_info(name)
        .await
        .map_err(|error| engine_failure(&error, location))?
        .ok_or_else(|| no_such_workspace(name))?;
    let rebased = Rebased {
        toward: Onto::of(given, info.onto.as_ref()),
        ..Rebased::default()
    };
    Ok((info.workspace(), rebased))
}

/// Refuses a working copy whose status `scanned` holds changes, which `what` would
/// overwrite: `uncommitted-changes`, with the paths of the first of them if `named`.
/// The changes in the folders of the regions the user doesn't read are not counted: no move
/// writes over them.
///
/// # Errors
///
/// `uncommitted-changes` if there are changes.
pub fn clean(scanned: &repo::Scanned, what: &str, named: bool) -> Result<(), Failure> {
    let changes: Vec<&Change> = scanned.in_the_way().collect();
    refuse(&changes, what, named)
}

/// Refuses `changes`, which `what` would overwrite: `uncommitted-changes`, with the paths of
/// the first of them if `named`; nothing if there are none.
///
/// # Errors
///
/// `uncommitted-changes` if there are changes.
pub fn refuse(changes: &[&Change], what: &str, named: bool) -> Result<(), Failure> {
    let count = changes.len() as u64;
    if count == 0 {
        return Ok(());
    }
    let paths: Vec<String> = if named {
        changes
            .iter()
            .take(SHOWN_PATHS)
            .map(|change| change.path().as_str().to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let shown = match paths.len() {
        0 => String::new(),
        n if n < changes.len() => format!(": {}, …", paths.join(", ")),
        _ => format!(": {}", paths.join(", ")),
    };
    let changes = count;
    Err(Failure::new(
        format!("the working copy holds {changes} changes, which {what} would overwrite{shown}"),
        Some("commit them first, with `urd commit`".to_owned()),
        Details::UncommittedChanges { changes, paths },
    ))
}

/// How many paths of the changes a refusal of a working copy that holds some names.
pub(crate) const SHOWN_PATHS: usize = 10;

/// The failure of a workspace `name` that is not there.
pub fn no_such_workspace(name: &WorkspaceName) -> Failure {
    Failure::new(
        format!("there is no workspace {name}"),
        Some("`urd ws list` lists the workspaces".to_owned()),
        Details::NoSuchWorkspace {
            workspace: name.to_string(),
        },
    )
}

/// Moves the working copy at `location` to `target` (`None` for no changeset), at
/// `version`: its tree fetched into the cache, the checkout naming it as its target, the
/// files moved, then the checkout at it.
///
/// # Errors
///
/// The failures of the server and of the disk.
pub async fn move_to<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    checkout: &mut Checkout,
    target: Option<ChangesetId>,
    version: u64,
    line: &mut Line<'_>,
) -> Result<Moved, Failure> {
    let failed = |error: Error| engine_failure(&error, location);
    let before = match checkout.base {
        Some(base) => Some(remote.root_tree(base).await.map_err(failed)?),
        None => None,
    };
    let regions = remote.regions();
    let trees = (remote.trees(), &regions);
    let Some(target) = target else {
        // The tree of no file: nothing to fetch, nothing to finish after a stop.
        let moved = materialize(env, remote, trees, location, before, None).await?;
        checkout.base = None;
        checkout.target = None;
        checkout.version = version;
        remote.set_checkout(checkout.clone()).await?;
        return Ok(moved);
    };
    let root = remote.root_tree(target).await.map_err(failed)?;
    let progress = FetchProgress::default();
    let fetch = remote.fetch(root, &progress);
    let describe = || {
        format!(
            "fetched {} objects, {}",
            progress.objects(),
            progress::size(progress.bytes())
        )
    };
    let fetched = line.during(fetch, describe).await;
    line.end();
    fetched.map_err(|error| failed(objects_failure(error)))?;
    checkout.target = Some(target);
    remote.set_checkout(checkout.clone()).await?;
    let moved = materialize(env, remote, trees, location, before, Some(root)).await?;
    checkout.base = Some(target);
    checkout.target = None;
    checkout.version = version;
    remote.set_checkout(checkout.clone()).await?;
    Ok(moved)
}

/// The failure of a working copy at `base` whose ref `reference` went elsewhere, to
/// `head`.
fn diverged(reference: &RefName, base: Option<ChangesetId>, head: ChangesetId) -> Failure {
    let base = base.map(|base| base.to_string());
    Failure::new(
        format!(
            "the working copy and `{reference}` went separate ways: the ref is at {head} on the \
             server, and the working copy at {}",
            base.as_deref().unwrap_or("no changeset")
        ),
        Some("neither is ahead of the other: nothing was changed".to_owned()),
        Details::Diverged {
            reference: reference.to_string(),
            base,
            head: head.to_string(),
        },
    )
}

#[cfg(test)]
mod tests {
    use urd_types::changeset::FileKind;
    use urd_types::path::RepoPath;
    use urd_wc::FileState;

    use super::*;

    fn sync(action: &'static str, mounted: bool, conflicts: Vec<ConflictEntry>) -> Sync {
        Sync {
            reference: None,
            workspace: Some("main".to_owned()),
            from: None,
            to: Some("c0ffee".to_owned()),
            action,
            written: 2,
            removed: 1,
            merged: Vec::new(),
            conflicts,
            resolved: Vec::new(),
            regenerated: Vec::new(),
            refused: Vec::new(),
            toward: None,
            toward_from: None,
            onto: None,
            held: Vec::new(),
            mounted,
        }
    }

    fn text(answer: &Sync) -> String {
        let mut out = Vec::new();
        answer.write_text(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn conflict(path: &str) -> ConflictEntry {
        ConflictEntry {
            path: path.to_owned(),
            kind: "markers",
            base: None,
            local: None,
            other: None,
        }
    }

    #[test]
    fn a_sync_says_what_it_did_and_a_virtual_working_copy_writes_no_file() {
        assert_eq!(
            text(&sync("forward", false, Vec::new())),
            "main: moved to c0ffee: 2 files written, 1 removed\n"
        );
        assert_eq!(
            text(&sync("forward", true, Vec::new())),
            "main: moved to c0ffee\n"
        );
        assert_eq!(
            text(&sync("ahead", false, Vec::new())),
            "main: moved forward on the server to c0ffee\n"
        );
        assert_eq!(
            text(&sync("made", false, Vec::new())),
            "main: made on the server at c0ffee\n"
        );
        assert_eq!(
            text(&sync("up-to-date", true, Vec::new())),
            "main: up to date at c0ffee\n"
        );
    }

    #[test]
    fn a_sync_of_a_virtual_working_copy_lists_its_conflicts_and_counts_them() {
        let markers = "both sides changed it: it holds both, between conflict markers";
        assert_eq!(
            text(&sync("forward", true, vec![conflict("a")])),
            format!(
                "main: moved to c0ffee\nC  a: {markers}\n1 conflict: settle each, then commit\n"
            )
        );
        assert_eq!(
            text(&sync("forward", true, vec![conflict("a"), conflict("b")])),
            format!(
                "main: moved to c0ffee\nC  a: {markers}\nC  b: {markers}\n2 conflicts: settle \
                 each, then commit\n"
            )
        );
    }

    fn added(n: usize) -> Change {
        Change::Added {
            path: RepoPath::new(format!("f{n:02}")).unwrap(),
            now: FileState::of(b"x", FileKind::Regular),
        }
    }

    #[test]
    fn a_refusal_names_the_first_changes_and_says_when_there_are_more() {
        let changes: Vec<Change> = (0..=SHOWN_PATHS).map(added).collect();
        let refs = |n: usize| changes.iter().take(n).collect::<Vec<_>>();
        assert!(refuse(&[], "a sync", true).is_ok());
        let one = refuse(&refs(1), "a sync", true).unwrap_err();
        assert_eq!(
            one.message,
            "the working copy holds 1 changes, which a sync would overwrite: f00"
        );
        let all = refuse(&refs(SHOWN_PATHS), "a sync", true).unwrap_err();
        assert!(
            all.message
                .ends_with(": f00, f01, f02, f03, f04, f05, f06, f07, f08, f09")
        );
        let more = refuse(&refs(SHOWN_PATHS + 1), "a sync", true).unwrap_err();
        assert!(
            more.message
                .ends_with(": f00, f01, f02, f03, f04, f05, f06, f07, f08, f09, …")
        );
        let unnamed = refuse(&refs(2), "a sync", false).unwrap_err();
        assert_eq!(
            unnamed.message,
            "the working copy holds 2 changes, which a sync would overwrite"
        );
    }
}
