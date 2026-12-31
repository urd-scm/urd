//! `urd land [--onto REF] [--squash] [-m MESSAGE]...`: the stack of the workspace the
//! working copy follows, its changesets the ref lacks, landed onto the ref, and the working
//! copy moved to where the workspace is then.
//!
//! 1. The working copy must follow a workspace (`not-a-workspace` otherwise), and hold no
//!    change (`uncommitted-changes`, naming the first of them): commit them first.
//! 2. The repository lands the stack in one step, on the condition that the workspace is at
//!    the version the working copy is at (`workspace-moved` otherwise, and nothing
//!    changes). Where the ref did not move since the stack's base, the stack lands as it
//!    is; else each changeset is made again on the ref's head, committed by the
//!    repository, and the paths of the stack are checked against what landed meanwhile: a
//!    path both changed is `conflict`, naming each path and the changesets that landed and
//!    touched it, and nothing lands. A repository on a server merges such a file first,
//!    with the steps that run no command (lines that align again, the rules of the
//!    attributes file of the ref, the merge by syntax trees, the resolutions the ref's own
//!    landed history taught it): the answer names each file it merged and the step that
//!    settled it, and a conflict names the steps it tried; a land
//!    the ref moved under while it merged, each time, is sent once more. A stack the rules
//!    of lands refuse (a merge or a
//!    snapshot in it, a changeset landed already, a file or a stack too large) is
//!    `rejected`, naming the rule. With `--squash`, the stack lands as one changeset of its
//!    net changes, its message the `-m` given, else the stack's messages joined. A ref that
//!    is not there is `no-such-reference`. An agent that lands for the user, named as `urd
//!    commit` takes it, is kept with the land in the ref's log; the changesets made keep
//!    the stack's provenance.
//! 3. The workspace's plans, its attachments of the kind `plan`, are copied to the change of
//!    the first changeset landed, so that they outlive the workspace; with
//!    `--keep-attachments`, every attachment of the workspace. The land done, a copy that
//!    fails is a warning.
//! 4. The workspace is then at the last changeset landed, and so is the working copy: the
//!    files that differ written or removed, as `urd switch` moves them, since the tree
//!    changed with the rebase. A workspace whose head is in the ref already is up to date:
//!    nothing moves.
//!
//! Without `--onto`, the stack lands onto the ref the workspace's work goes onto (the ref
//! it was made from, or set since with `urd ws set-onto`: `urd ws show` names it), else
//! onto `main`; the answer says which (`reference_from`: `given`, `workspace` or
//! `default`), and so does its text for the workspace's own. A ref given that is not there
//! is `no-such-reference`, as is the workspace's own or `main`.
//!
//! In a virtual working copy, the daemon moves the working copy to the landed changeset as
//! a sync does, merging into it the changes the working copy holds (see
//! [`sync`](crate::commands::sync)).
//!
//! The answer is the document `urd.land.v1`: the workspace and the ref, where the ref came
//! from, the ref's head before and after the land, each changeset of the stack with the
//! changeset it became, whether it landed squashed, what was done (`landed` or
//! `up-to-date`), the attachments kept on the change, the changesets the working copy was
//! and is at, the files written and removed, the files the server merged
//! (`merged_on_server`: each path and the step that settled it, `null` when the lines
//! merged alone), and, in a virtual working copy, what `urd.sync.v1` gives of the daemon's
//! merge.

use std::io;

use serde::Serialize;
use urd_engine::{
    ConflictKind, Error, KeepAttachments, LandRefusal, LandRequest, Landed, RefName, Refusal,
    RepoApi, Step, WorkspaceInfo, WorkspaceName,
};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_types::agent::Agent;
use urd_types::id::ChangesetId;

use crate::checkout::Follows;
use crate::cli::LandArgs;
use crate::commands::attach::{self, AttachmentEntry};
use crate::commands::commit::{message_of, moved, short};
use crate::commands::switch::{Destination, go, no_such_reference};
use crate::commands::sync::{clean, write_conflicts, write_settled};
use crate::commands::ws::{named, not_a_workspace};
use crate::context::Context;
use crate::failure::{Details, Failure, LandConflictEntry};
use crate::git::IgnoreRules;
use crate::materialize::Moved;
use crate::mounted::{self, ConflictEntry, Mounted, RefusedEntry, RegeneratedEntry, ResolvedEntry};
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::repo::{self, Access, Opened, engine_failure};
use crate::repository::Location;
use crate::url::RepoUrl;

/// The ref a land or a sync goes onto when none is given and the workspace has none.
pub const DEFAULT_ONTO: &str = "main";

/// Where the ref a land or a sync of a workspace goes onto came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OntoFrom {
    /// `--onto`.
    Given,
    /// The workspace's own ([`WorkspaceInfo::onto`]).
    Workspace,
    /// [`DEFAULT_ONTO`]: none was given, and the workspace has none.
    Default,
}

impl OntoFrom {
    /// The word a document says it with: `given`, `workspace` or `default`.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Given => "given",
            Self::Workspace => "workspace",
            Self::Default => "default",
        }
    }

    /// What a person is told of it, after the ref's name: the workspace's own only.
    pub const fn note(self) -> &'static str {
        match self {
            Self::Workspace => " (the workspace's ref)",
            Self::Given | Self::Default => "",
        }
    }
}

/// The ref a land or a sync of a workspace goes onto, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Onto {
    /// The ref.
    pub reference: RefName,
    /// Where it came from.
    pub from: OntoFrom,
}

impl Onto {
    /// The ref `given`, else the workspace's own, `kept`, else [`DEFAULT_ONTO`]; none only
    /// if that were not the name of a ref.
    pub fn of(given: Option<&RefName>, kept: Option<&RefName>) -> Option<Self> {
        match (given, kept) {
            (Some(given), _) => Some((given.clone(), OntoFrom::Given)),
            (None, Some(kept)) => Some((kept.clone(), OntoFrom::Workspace)),
            (None, None) => RefName::new(DEFAULT_ONTO)
                .ok()
                .map(|main| (main, OntoFrom::Default)),
        }
        .map(|(reference, from)| Self { reference, from })
    }
}

/// The ref a land of the workspace `name` goes onto, read through `api` at `location`:
/// `given`, else the workspace's own, else [`DEFAULT_ONTO`]. The workspace is read only
/// when none is given; one that is not there has none.
///
/// # Errors
///
/// `usage` if [`DEFAULT_ONTO`] were not a name of a ref; the failures of the repository.
async fn onto_of<A: RepoApi>(
    api: &A,
    location: &Location,
    name: &WorkspaceName,
    given: Option<&RefName>,
) -> Result<Onto, Failure> {
    let kept = match given {
        Some(_) => None,
        None => api
            .workspace_info(name)
            .await
            .map_err(|error| engine_failure(&error, location))?
            .and_then(|info: WorkspaceInfo| info.onto),
    };
    Onto::of(given, kept.as_ref()).ok_or_else(|| {
        Failure::new(
            format!("the ref {DEFAULT_ONTO} is not a name of a ref"),
            None,
            Details::Usage {
                problem: "invalid-value",
                argument: Some("--onto".to_owned()),
                value: None,
                suggestions: Vec::new(),
            },
        )
    })
}

/// The answer of `urd land`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Land {
    /// The workspace whose stack landed.
    pub workspace: String,
    /// The ref it landed onto.
    pub reference: String,
    /// Where the ref came from: `given` by `--onto`, the `workspace`'s own, or `default`,
    /// `main`, for a workspace of none.
    pub reference_from: &'static str,
    /// The ref's head before the land.
    pub before: String,
    /// The ref's head after it.
    pub after: String,
    /// Each changeset of the stack, oldest first, and the changeset it became.
    pub landed: Vec<LandedEntry>,
    /// Whether the stack landed as one changeset of its net changes.
    pub squashed: bool,
    /// What was done: `landed`, or `up-to-date` when the workspace's head was in the ref
    /// already.
    pub action: &'static str,
    /// The attachments of the workspace kept on the change of the first changeset landed.
    pub attachments: Vec<AttachmentEntry>,
    /// The changeset the working copy was at, if any.
    pub from: Option<String>,
    /// The changeset it is at, if any.
    pub to: Option<String>,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
    /// The files the repository merged as it landed the stack, both the stack and the ref
    /// having changed them.
    pub merged_on_server: Vec<MergedOnServer>,
    /// The files whose changes in the working copy were merged with the changeset landed:
    /// in a virtual working copy only.
    pub merged: Vec<String>,
    /// The conflicts of that merge.
    pub conflicts: Vec<ConflictEntry>,
    /// What each step of that merge settled, file by file.
    pub resolved: Vec<ResolvedEntry>,
    /// The files a command made again after that merge.
    pub regenerated: Vec<RegeneratedEntry>,
    /// The commands that merge did not run, as the user's file does not allow them.
    pub refused: Vec<RefusedEntry>,
    /// Whether the working copy is virtual, whose files no land writes.
    #[serde(skip)]
    pub mounted: bool,
}

/// A changeset of a stack, and the changeset it became.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LandedEntry {
    /// The changeset of the stack.
    pub original: String,
    /// The changeset it became: itself, when the stack landed as it was.
    pub landed: String,
}

/// A file the repository merged as it landed a stack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergedOnServer {
    /// Its path.
    pub path: String,
    /// The highest step of the merge that settled it (`re-align`, `union`, `ours`,
    /// `theirs`, `syntax`, `known`); `None` when the lines merged alone, or a side's whole
    /// file was taken.
    pub step: Option<&'static str>,
}

impl Document for Land {
    const SCHEMA: &'static str = "urd.land.v1";
}

impl Answer for Land {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short = |id: &str| {
            id.chars()
                .take(crate::commands::commit::SHORT_ID_DIGITS)
                .collect::<String>()
        };
        let note = if self.reference_from == OntoFrom::Workspace.word() {
            OntoFrom::Workspace.note()
        } else {
            ""
        };
        if self.action == "up-to-date" {
            return writeln!(
                out,
                "{}: up to date with {}{note} at {}",
                self.workspace,
                self.reference,
                short(&self.after)
            );
        }
        let count = self.landed.len();
        let what = match (self.squashed, count) {
            (true, _) => "one changeset".to_owned(),
            (false, 1) => "1 changeset".to_owned(),
            (false, n) => format!("{n} changesets"),
        };
        let how = if self.landed.iter().all(|pair| pair.original == pair.landed) {
            "as it was"
        } else {
            "rebased"
        };
        writeln!(
            out,
            "{}: landed {what} onto {}{note}, {how}: {} at {}",
            self.workspace,
            self.reference,
            self.reference,
            short(&self.after)
        )?;
        if !self.merged_on_server.is_empty() {
            let files: Vec<String> = self
                .merged_on_server
                .iter()
                .map(|file| match file.step {
                    Some(step) => format!("{} ({step})", file.path),
                    None => file.path.clone(),
                })
                .collect();
            writeln!(out, "merged on the server: {}", files.join(", "))?;
        }
        if let Some(first) = self.attachments.first() {
            let count = self.attachments.len();
            let what = if count == 1 {
                "1 attachment".to_owned()
            } else {
                format!("{count} attachments")
            };
            let change = first.subject.change.as_deref().unwrap_or_default();
            let named: Vec<String> = self
                .attachments
                .iter()
                .map(|entry| format!("{} {}", entry.kind, entry.name))
                .collect();
            writeln!(
                out,
                "{what} kept on the change {change}: {}",
                named.join(", ")
            )?;
        }
        if !self.mounted {
            writeln!(
                out,
                "the working copy moved there: {} files written, {} removed",
                self.written, self.removed
            )?;
        }
        write_settled(&self.resolved, &self.regenerated, &self.refused, out)?;
        write_conflicts(&self.conflicts, out)
    }
}

/// What a land asks: the ref given, whether it squashes, the message of a squash, and the
/// attachments it keeps.
struct Asked {
    onto: Option<RefName>,
    squash: bool,
    message: Option<String>,
    keep: KeepAttachments,
    agent: Option<Agent>,
}

/// Runs `urd land`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn run<E: Env>(
    args: &LandArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Land, Failure> {
    let message = if args.messages.is_empty() {
        None
    } else {
        Some(message_of(&args.messages)?)
    };
    let agent = crate::agent::agent(&args.provenance, context.vars())?;
    let asked = Asked {
        agent,
        onto: args.onto.clone(),
        squash: args.squash,
        message,
        keep: if args.keep_attachments {
            KeepAttachments::All
        } else {
            KeepAttachments::Plans
        },
    };
    if let Some(mounted) = context.mounted().await? {
        let allowed = mounted::allowed_by(context).await?;
        let mut warnings = Vec::new();
        let landed = Box::pin(of_mounted(
            context,
            &mounted,
            &allowed,
            asked,
            &mut warnings,
        ))
        .await;
        for warning in warnings {
            context.warn(warning);
        }
        return landed;
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let landed = Box::pin(land(&env, &opened, asked, &rules, &mut line, &mut warnings)).await;
    line.end();
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    landed
}

/// Lands the stack of the workspace the working copy of `opened` follows, as `asked`
/// says, then moves the files.
async fn land<E: Env, M: MetaBackend>(
    env: &E,
    opened: &Opened<E, M>,
    asked: Asked,
    rules: &IgnoreRules,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Land, Failure> {
    let location = &opened.location;
    let name = named(None, &opened.follows())?;
    let remote = opened.remote().is_some();
    let scanned = repo::scan(env, &opened.engine, location, rules, warnings).await?;
    clean(&scanned, "a land", true)?;
    let expected = scanned.workspace.version;
    let from = scanned.workspace.head;
    let onto = onto_of(&opened.engine, location, &name, asked.onto.as_ref()).await?;
    let keep = asked.keep;
    let request = LandRequest {
        workspace: name.clone(),
        expected,
        onto: onto.reference.clone(),
        squash: asked.squash,
        message: asked.message,
        agent: asked.agent.map(Box::new),
    };
    let landed = land_again_if_busy(&opened.engine, request)
        .await
        .map_err(|error| failure(&error, (&name, expected), &onto.reference, location, remote))?;
    let attachments = kept(&opened.engine, &name, &landed, keep, warnings).await;
    let moved = if landed.up_to_date() {
        Moved::default()
    } else {
        let to = Destination {
            follows: Follows::Workspace(name.clone()),
            head: landed.workspace.head,
            version: Some(landed.workspace.version),
        };
        go(env, opened, location, from, to, line, warnings).await?
    };
    let mut answer = answer(&name, &onto, &landed, from);
    answer.attachments = attachments;
    answer.written = moved.written;
    answer.removed = moved.removed;
    Ok(answer)
}

/// Lands the stack of the workspace the virtual working copy `mounted` follows, as `asked`
/// says, on its server; then the daemon moves the working copy there with its changes.
///
/// # Errors
///
/// As [`run`], but for `uncommitted-changes`; `changed-during-call` if another command
/// moved the working copy meanwhile.
async fn of_mounted<E: Env>(
    context: &Context<E>,
    mounted: &Mounted,
    allowed: &urd_node::commands::Allowed,
    asked: Asked,
    warnings: &mut Vec<String>,
) -> Result<Land, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let kept = mounted::held(&control, mounted).await?;
    let name = match &kept.follows {
        Follows::Workspace(name) => name.clone(),
        Follows::Ref(reference) => return Err(not_a_workspace(reference)),
    };
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let onto = onto_of(&client, &location, &name, asked.onto.as_ref()).await?;
    let keep = asked.keep;
    let request = LandRequest {
        workspace: name.clone(),
        expected: kept.version,
        onto: onto.reference.clone(),
        squash: asked.squash,
        message: asked.message,
        agent: asked.agent.map(Box::new),
    };
    let landed = land_again_if_busy(&client, request)
        .await
        .map_err(|error| {
            failure(
                &error,
                (&name, kept.version),
                &onto.reference,
                &location,
                true,
            )
        })?;
    let mut answer = answer(&name, &onto, &landed, Some(kept.changeset));
    answer.mounted = true;
    answer.attachments = self::kept(&client, &name, &landed, keep, warnings).await;
    if let (false, Some(head)) = (landed.up_to_date(), landed.workspace.head) {
        let tree = client
            .root_tree(head)
            .await
            .map_err(|error| engine_failure(&error, &location))?;
        let held = mounted::held_at(&client, head, &[])
            .await
            .map_err(|error| engine_failure(&error, &location))?;
        let moved = mounted::move_to(
            context.env(),
            &control,
            mounted,
            kept.changeset,
            (head, tree, landed.workspace.version),
            (None, allowed, held),
        )
        .await?;
        answer.merged = moved.merged;
        answer.conflicts = moved.conflicts;
        answer.resolved = moved.resolved;
        answer.regenerated = moved.regenerated;
        answer.refused = moved.refused;
    }
    Ok(answer)
}

/// The attachments of the workspace `name` that `which` names, copied through `api` to the
/// change of the first changeset `landed` made: none if nothing landed. The land done, a
/// copy that fails is a warning, and the workspace keeps them.
async fn kept<A: RepoApi>(
    api: &A,
    name: &WorkspaceName,
    landed: &Landed,
    which: KeepAttachments,
    warnings: &mut Vec<String>,
) -> Vec<AttachmentEntry> {
    let Some((_, first)) = landed.landed.first() else {
        return Vec::new();
    };
    match attach::keep(api, name, *first, which).await {
        Ok(kept) => kept,
        Err(error) => {
            warnings.push(format!(
                "the attachments of the workspace {name} were not kept on the change of {first}, \
                 the workspace keeps them: {error}"
            ));
            Vec::new()
        }
    }
}

/// Lands `request` on `api`, and once more if the ref moved under the files it merged each
/// time it merged them: nothing landed, and sent again, it may.
async fn land_again_if_busy<A: RepoApi>(api: &A, request: LandRequest) -> Result<Landed, Error> {
    match api.land(request.clone()).await {
        Err(Error::Refused(Refusal::Land(why))) if matches!(*why, LandRefusal::Busy) => {
            api.land(request).await
        }
        answered => answered,
    }
}

/// The answer of a land of the workspace `name` onto `onto` that did `landed`, from a
/// working copy at `from`; no file moved yet.
fn answer(name: &WorkspaceName, onto: &Onto, landed: &Landed, from: Option<ChangesetId>) -> Land {
    let to = if landed.up_to_date() {
        from
    } else {
        landed.workspace.head
    };
    Land {
        workspace: name.to_string(),
        reference: onto.reference.to_string(),
        reference_from: onto.from.word(),
        before: landed.before.head.to_string(),
        after: landed.after.head.to_string(),
        landed: landed
            .landed
            .iter()
            .map(|(original, made)| LandedEntry {
                original: original.to_string(),
                landed: made.to_string(),
            })
            .collect(),
        squashed: landed.squashed,
        action: if landed.up_to_date() {
            "up-to-date"
        } else {
            "landed"
        },
        attachments: Vec::new(),
        from: from.map(|id| id.to_string()),
        to: to.map(|id| id.to_string()),
        written: 0,
        removed: 0,
        merged_on_server: landed
            .merged
            .iter()
            .map(|file| MergedOnServer {
                path: file.path.as_str().to_owned(),
                step: file.step.map(Step::word),
            })
            .collect(),
        merged: Vec::new(),
        conflicts: Vec::new(),
        resolved: Vec::new(),
        regenerated: Vec::new(),
        refused: Vec::new(),
        mounted: false,
    }
}

/// The failure of a land of the workspace `name`, which the working copy holds at the
/// version `expected`, onto `onto`, in the repository at `location`, that failed with
/// `error`; `remote` if the repository is on a server.
fn failure(
    error: &Error,
    (name, expected): (&WorkspaceName, u64),
    onto: &RefName,
    location: &Location,
    remote: bool,
) -> Failure {
    match error {
        Error::Moved { now } => {
            let mut failure = moved(name, expected, *now);
            failure.message = failure
                .message
                .replacen("during the commit", "meanwhile", 1);
            failure.hint = Some(if remote {
                format!(
                    "bring the working copy to {name} with `urd sync`, then run the command again"
                )
            } else {
                "run the command again".to_owned()
            });
            failure
        }
        Error::RefMoved { now: None } => no_such_reference(onto),
        Error::Refused(Refusal::Land(why)) => match why.as_ref() {
            LandRefusal::Conflicts(conflicts) => conflict(name, onto, conflicts),
            LandRefusal::SquashRequired
            | LandRefusal::Unapproved { .. }
            | LandRefusal::Untested { .. } => {
                let mut failure = engine_failure(error, location);
                failure.hint = Some(rule_hint(why, onto));
                failure
            }
            _ => engine_failure(error, location),
        },
        _ => engine_failure(error, location),
    }
}

/// What to do about a land onto `onto` that its rules refused for `why`.
fn rule_hint(why: &LandRefusal, onto: &RefName) -> String {
    match why {
        LandRefusal::Untested { tree, kind } => format!(
            "nothing landed: run CI on the tree {tree}, which the repository holds, and attest \
             it as one of the users `urd ref rules {onto}` names, with `urd attest --tree-id \
             {tree} --kind {kind}`; then land again: the same land makes the same tree, unless \
             {onto} moved meanwhile"
        ),
        LandRefusal::Unapproved { kind, changesets } => {
            let asks: Vec<String> = changesets
                .iter()
                .map(|one| {
                    format!(
                        "{} more of {}",
                        one.needed.saturating_sub(one.approvals),
                        short(&one.id)
                    )
                })
                .collect();
            format!(
                "nothing landed: ask for approvals ({}) that the rule `urd ref rules {onto}` \
                 shows counts, by users who write the repository, each with `urd attest \
                 REVISION --kind {kind}`; then land again",
                asks.join(", ")
            )
        }
        _ => format!("nothing landed: {onto} takes only squashed lands; land with `--squash`"),
    }
}

/// The paths of `conflicts`, as a document writes them.
pub(crate) fn conflict_entries(conflicts: &[urd_engine::Conflict]) -> Vec<LandConflictEntry> {
    conflicts
        .iter()
        .map(|conflict| {
            let (kind, other) = match &conflict.kind {
                ConflictKind::BothChanged => ("both-changed", None),
                ConflictKind::DeleteChange => ("delete-change", None),
                ConflictKind::Nested => ("nested", None),
                ConflictKind::Case { other } => ("case", Some(other.as_str().to_owned())),
                ConflictKind::Reserved => ("reserved", None),
                ConflictKind::Binary => ("binary", None),
                ConflictKind::Kind => ("kind", None),
                ConflictKind::TooLarge => ("too-large", None),
                ConflictKind::TimeLimit => ("time-limit", None),
                ConflictKind::NeedsCommand => ("needs-command", None),
                // A kind of a later engine.
                _ => ("other", None),
            };
            LandConflictEntry {
                path: conflict.path.as_str().to_owned(),
                kind,
                other,
                landed: conflict.landed.iter().map(ToString::to_string).collect(),
                tried: conflict.tried.iter().map(|step| step.word()).collect(),
            }
        })
        .collect()
}

/// The failure of a land of the workspace `name` onto `onto` whose stack clashes with the
/// ref at `conflicts`: `conflict`.
fn conflict(name: &WorkspaceName, onto: &RefName, conflicts: &[urd_engine::Conflict]) -> Failure {
    let entries = conflict_entries(conflicts);
    // A file the repository merged but could not settle, or had no time or no command
    // for, may settle where the merge also runs the formatters, the commands of
    // `regenerate` and the resolutions known before, which no server runs.
    let mergeable = conflicts.iter().any(|conflict| {
        !conflict.tried.is_empty()
            || matches!(
                conflict.kind,
                ConflictKind::NeedsCommand | ConflictKind::TimeLimit
            )
    });
    let shown: Vec<&str> = entries
        .iter()
        .take(crate::commands::sync::SHOWN_PATHS)
        .map(|entry| entry.path.as_str())
        .collect();
    let more = if entries.len() > shown.len() {
        ", …"
    } else {
        ""
    };
    Failure::new(
        format!(
            "the stack of {name} clashes with what landed on {onto} since its base, at {} \
             {}: {}{more}",
            entries.len(),
            if entries.len() == 1 { "path" } else { "paths" },
            shown.join(", ")
        ),
        Some(if mergeable {
            format!(
                "nothing landed: `urd sync` merges in a working copy with the formatters, the \
                 commands of `regenerate` and the resolutions known before, which a server \
                 never runs, and may settle these paths; else redo their changes on the \
                 newest {onto} (`urd log {onto}` shows what landed); then land again"
            )
        } else {
            format!(
                "nothing landed: redo the changes of these paths on the newest {onto} (`urd log \
                 {onto}` shows what landed), then land again"
            )
        }),
        Details::Conflict {
            workspace: name.to_string(),
            reference: onto.to_string(),
            conflicts: entries,
        },
    )
}
