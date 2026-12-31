//! `urd commit --amend [-m MESSAGE]... [--into REVISION] [--onto REF] [PATH]...`: folds the
//! changes of the working copy, or those of the files and folders named, into a changeset
//! of the workspace's stack, as a new version of it that keeps its change id; the changesets
//! above it are rebased onto the new version.
//!
//! The repository makes the new versions, not the working copy: on a server, the server
//! reads the trees and rebases, and only the answer comes back. In this order, each step
//! stopping the command if it fails, with nothing before it to undo:
//!
//! 1. **The message**, if `-m` is given, as `urd commit` takes it: the new message of the
//!    changeset amended. Without one, it keeps its own.
//! 2. **Who.** The identity of the configuration (`no-identity` if missing): the committer
//!    of the new versions. The author, the author's time and the change id stay. An agent
//!    that amends for the user, named as `urd commit` takes it, becomes the provenance of
//!    the new version; without one, the changeset keeps its own.
//! 3. **The workspace.** The working copy must follow one (`not-a-workspace` otherwise).
//! 4. **The status**, as `urd commit` takes it, with paths naming the changes folded in.
//!    A problem in it is `problems`; no change, without `-m`, is `nothing-to-commit`
//!    (nothing to amend). A workspace without a changeset has nothing to amend either.
//! 5. **The changeset amended**: the head, or the one `--into` names. `--into` takes a
//!    revision, or the start of the change id of a changeset of the stack (4 letters or
//!    more, from `k` to `z`): a text that names one changeset each way, two different ones,
//!    is `ambiguous-revision`. The changesets of the ref the stack lands onto (`--onto`, or
//!    `main` when the repository has it) are never amended: such a changeset, or one not
//!    below the head, is `not-in-stack`. Below the head, a change to a file that the
//!    changesets above it changed is `rebase-conflict`, naming each: folded in there, the
//!    file would carry their changes; amend the head instead, or commit on top.
//! 6. **The contents** of the added and modified files the engine lacks, sent as `urd
//!    commit` sends them, after the check that the user writes each path's region
//!    (`denied` otherwise).
//! 7. **The amend**, in one call, on the condition that the workspace is still at the
//!    version read at step 4: `workspace-moved` if it is not. Where a changeset above
//!    changed a file the amend changes too, the repository merges it, by the rules that need
//!    no program; a file that does not settle is `rebase-conflict`, naming the changeset
//!    above and each path, and nothing changes. A rule of amends broken (a merge or a
//!    snapshot in the stack, a stack too long) is `rejected`.
//! 8. **The working copy** is then at the new head. Its files are already those of the new
//!    head: the changes folded in were taken from them, and the changesets above changed
//!    none of those files. The changes folded in are no longer pending; the others stay.
//!
//! Nothing changed, the same changes and the same message, is no new version: the answer
//! says so, and the workspace does not move. `urd undo` after an amend puts the old head
//! back, and the workspace's log says `amended`.
//!
//! In a virtual working copy, the command resolves `--into` and `--onto` as above, then the
//! daemon takes the changes from the status it keeps and the files it holds, asks the
//! server, and moves the working copy onto the new head, as it does for a commit.
//!
//! The answer is the document `urd.amend.v1`: the workspace and its version, the changeset
//! amended and its new version, the change id they share, each changeset above with the
//! one it became, the files the repository merged with the step that settled each, the new
//! head, and the counts of files added, modified and removed by the amend.

use std::io;
use std::path::PathBuf;

use serde::Serialize;
use urd_engine::{
    AmendRefusal, Contents, Edit, Error, RefName, Refusal, RepoApi, Workspace, WorkspaceName,
};
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_types::agent::Agent;
use urd_types::changeset::Person;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_wc::Change;

use crate::checkout::Follows;
use crate::cli::ProvenanceArgs;
use crate::commands::commit::{
    self, among, message_of, moved, named_paths, not_written, problems, put_contents, short,
};
use crate::commands::land::conflict_entries;
use crate::commands::status::{bad_answer, id_of};
use crate::commands::switch::no_such_reference;
use crate::commands::ws::{named, not_a_workspace};
use crate::conflicts;
use crate::context::Context;
use crate::failure::{Code, Details, Failure, LandConflictEntry};
use crate::git::IgnoreRules;
use crate::mounted::{self, Mounted};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::url::RepoUrl;

/// The fewest letters of a change id that `--into` takes as its start.
pub const MIN_CHANGE_LETTERS: usize = 4;

/// How many changesets below the head `--into` looks at for a change id: more than a stack
/// the repository amends holds.
const STACK_LOOK: usize = 256;

/// What a lost race of a working copy of a server hints at.
const SYNC_HINT: &str = "another moved it on the server: bring the working copy to it with `urd sync`, then amend \
     again";

/// What `urd commit --amend` was asked.
#[derive(Clone, Copy, Debug)]
pub struct Asked<'a> {
    /// The paragraphs of the new message: none to keep the old one.
    pub messages: &'a [String],
    /// The paths whose changes are folded in: every change if none.
    pub paths: &'a [PathBuf],
    /// The changeset to amend, if not the head.
    pub into: Option<&'a str>,
    /// The ref the stack lands onto, if given.
    pub onto: Option<&'a RefName>,
    /// The agent that amends for the user, as the line names it.
    pub provenance: &'a ProvenanceArgs,
}

/// A changeset rebased by an amend below it, as the document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RebasedEntry {
    /// The changeset as it was.
    pub old: String,
    /// The changeset it became.
    pub new: String,
}

/// A file the repository merged while it rebased a changeset above, as the document writes
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AmendMergedEntry {
    /// The changeset above, as it was.
    pub changeset: String,
    /// The path.
    pub path: String,
    /// The step that settled it, as a word; `None` where the lines merged alone.
    pub step: Option<&'static str>,
}

/// The answer of `urd commit --amend`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Amended {
    /// The workspace.
    pub workspace: String,
    /// Its version after the amend: as it was if nothing changed.
    pub version: u64,
    /// The changeset amended.
    pub old: String,
    /// Its new version: the same if nothing changed.
    pub new: String,
    /// The change id they share, if they have one.
    pub change_id: Option<String>,
    /// The changesets above, each with the one it became, from the lowest.
    pub rebased: Vec<RebasedEntry>,
    /// The files the repository merged while it rebased them.
    pub merged: Vec<AmendMergedEntry>,
    /// The new head of the workspace.
    pub head: Option<String>,
    /// The files the amend added.
    pub added: u64,
    /// The files it modified.
    pub modified: u64,
    /// The files it removed.
    pub removed: u64,
    /// Whether the working copy is a virtual one, which its daemon moved.
    pub mounted: bool,
}

impl Document for Amended {
    const SCHEMA: &'static str = "urd.amend.v1";
}

impl Answer for Amended {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short = |id: &str| -> String { id.chars().take(commit::SHORT_ID_DIGITS).collect() };
        if self.old == self.new {
            return writeln!(
                out,
                "nothing changed: {} has these changes and this message already",
                short(&self.old)
            );
        }
        writeln!(
            out,
            "amended {} as {}: {} added, {} modified, {} removed",
            short(&self.old),
            short(&self.new),
            self.added,
            self.modified,
            self.removed
        )?;
        for rebased in &self.rebased {
            writeln!(
                out,
                "rebased {} as {}",
                short(&rebased.old),
                short(&rebased.new)
            )?;
        }
        for merged in &self.merged {
            match merged.step {
                Some(step) => writeln!(
                    out,
                    "merged {} of {} ({step})",
                    merged.path,
                    short(&merged.changeset)
                )?,
                None => writeln!(
                    out,
                    "merged {} of {}",
                    merged.path,
                    short(&merged.changeset)
                )?,
            }
        }
        Ok(())
    }
}

/// Runs `urd commit --amend` as `asked` says.
///
/// # Errors
///
/// See the [module documentation](self) for each, in order.
pub async fn run<E: Env>(asked: Asked<'_>, context: &mut Context<E>) -> Result<Amended, Failure> {
    let message = if asked.messages.is_empty() {
        None
    } else {
        Some(message_of(asked.messages)?)
    };
    let committer = context.identity().await?;
    let agent = crate::agent::agent(asked.provenance, context.vars())?;
    if let Some(mounted) = context.mounted().await? {
        let what = (message, committer, agent);
        return Box::pin(of_mounted(context, &mounted, what, asked)).await;
    }
    let location = context.repository().await?;
    let only = named_paths(&location, context.cwd(), asked.paths)?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let repo = repo::open_api(context, &location, repo::Access::Deferred).await?;
    let follows = repo.follows();
    let remote = repo.remote().is_some();
    let mut warnings = Vec::new();
    let made = match named(None, &follows) {
        Ok(name) => {
            let what = What {
                name,
                message,
                committer,
                agent,
                only,
            };
            let kept = (&location, context.cwd(), &rules);
            Box::pin(amend(&env, &repo.engine, kept, what, asked, &mut warnings)).await
        }
        Err(failure) => Err(failure),
    };
    let made = made.map_err(|mut failure| {
        if remote && failure.code == Code::WorkspaceMoved {
            failure.hint = Some(SYNC_HINT.to_owned());
        }
        failure
    });
    let (closed, notes) = repo.finish().await;
    warnings.extend(notes);
    let made = match (made, closed) {
        (Ok(made), Ok(())) => Ok(made),
        (Ok(_), Err(error)) => Err(Failure::system(
            format!("can't make the amend durable: {error}"),
            &repo::store_dir(&location),
            &error,
        )),
        (Err(failure), closed) => {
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

/// What an amend records besides the files.
struct What {
    /// The workspace the working copy follows.
    name: WorkspaceName,
    /// The new message, if any.
    message: Option<String>,
    /// The committer of the new versions.
    committer: Person,
    /// The agent that amends for the committer, if one does.
    agent: Option<Agent>,
    /// The paths whose changes are folded in: every change if empty.
    only: Vec<RepoPath>,
}

/// Folds the changes of the working copy at `location` into a changeset of its workspace's
/// stack through `api`, as the steps 4 to 7 of the [module documentation](self) say.
async fn amend<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    (location, cwd, rules): (&Location, &std::path::Path, &IgnoreRules),
    what: What,
    asked: Asked<'_>,
    warnings: &mut Vec<String>,
) -> Result<Amended, Failure> {
    let scanned = repo::scan(env, api, location, rules, warnings).await?;
    let Workspace { head, version } = scanned.workspace;
    let (mut status, access) = (scanned.status, scanned.access);
    status
        .changes
        .retain(|change| among(&what.only, change.path()));
    if !status.problems.is_empty() {
        return Err(problems(&status, location, cwd));
    }
    let Some(head) = head else {
        return Err(nothing_to_amend(None));
    };
    if status.changes.is_empty() && what.message.is_none() {
        return Err(nothing_to_amend(Some(head)));
    }
    if let Some(refused) = conflicts::refusal(&scanned.conflicts, &status.changes, "an amend") {
        return Err(refused);
    }
    let (onto, base) = onto(api, location, asked.onto).await?;
    let target = match asked.into {
        None => head,
        Some(text) => into(api, location, (head, base), text).await?,
    };
    if target != head {
        let changed = changed_above(api, location, target, head).await?;
        if let Some(failure) = folded_above(&what.name, target, &status.changes, &changed) {
            return Err(failure);
        }
    }
    if let Some(refused) = not_written(&status.changes, &access) {
        return Err(refused);
    }
    let links = rules.makes_links();
    let changes = (status.changes.as_slice(), &access);
    put_contents(env, api, location, cwd, changes, links).await?;
    let call = urd_engine::Amend {
        workspace: WorkspaceName::default_workspace(),
        expected: version,
        onto: onto.clone(),
        target,
        edits: edits(&status.changes),
        message: what.message,
        committer: Some(what.committer),
        agent: what.agent.map(Box::new),
    };
    let amended = api.amend(call).await.map_err(|error| {
        let at = (target, onto.as_ref());
        failure(&error, (&what.name, version), at, location)
    })?;
    let change_id = change_id_of(api, location, amended.new).await?;
    let count = |kind: fn(&Change) -> bool| {
        status.changes.iter().filter(|change| kind(change)).count() as u64
    };
    Ok(answer(
        &what.name,
        &amended,
        change_id,
        [
            count(|change| matches!(change, Change::Added { .. })),
            count(|change| matches!(change, Change::Modified { .. })),
            count(|change| matches!(change, Change::Removed { .. })),
        ],
    ))
}

/// The answer of an amend of the workspace `name` that the repository answered `amended`:
/// `change_id` the change id of its versions, `counts` the files added, modified and removed.
fn answer(
    name: &WorkspaceName,
    amended: &urd_engine::Amended,
    change_id: Option<String>,
    [added, modified, removed]: [u64; 3],
) -> Amended {
    Amended {
        workspace: name.to_string(),
        version: amended.workspace.version,
        old: amended.old.to_string(),
        new: amended.new.to_string(),
        change_id,
        rebased: amended
            .rebased
            .iter()
            .map(|(old, new)| RebasedEntry {
                old: old.to_string(),
                new: new.to_string(),
            })
            .collect(),
        merged: amended
            .merged
            .iter()
            .map(|file| AmendMergedEntry {
                changeset: file.changeset.to_string(),
                path: file.path.to_string(),
                step: file.step.map(urd_engine::Step::word),
            })
            .collect(),
        head: amended.workspace.head.map(|head| head.to_string()),
        added,
        modified,
        removed,
        mounted: false,
    }
}

/// The edits that fold `changes` in: a file added or modified put by the id of its
/// contents, sent before; a file removed deleted.
fn edits(changes: &[Change]) -> std::collections::BTreeMap<RepoPath, Edit> {
    changes
        .iter()
        .map(|change| {
            let edit = match change.now() {
                Some(now) => Edit::Put {
                    contents: Contents::Id(now.content),
                    kind: now.kind,
                },
                None => Edit::Delete,
            };
            (change.path().clone(), edit)
        })
        .collect()
}

/// The change id of the changeset `id`, as its letters, read through `api`.
async fn change_id_of<A: RepoApi>(
    api: &A,
    location: &Location,
    id: ChangesetId,
) -> Result<Option<String>, Failure> {
    let found = api
        .changesets(&[id])
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(found
        .into_iter()
        .flatten()
        .next()
        .and_then(|changeset| changeset.change_id)
        .map(|change| change.to_string()))
}

/// The ref the stack lands onto, `given` or else `main` if the repository has it, and its
/// head; neither where it has no `main`.
///
/// # Errors
///
/// `no-such-reference` for a ref given that is not there; the failures of the engine.
pub(crate) async fn onto<A: RepoApi>(
    api: &A,
    location: &Location,
    given: Option<&RefName>,
) -> Result<(Option<RefName>, Option<ChangesetId>), Failure> {
    let name = match given {
        Some(name) => name.clone(),
        None => match RefName::new(crate::commands::land::DEFAULT_ONTO) {
            Ok(main) => main,
            Err(_) => return Ok((None, None)),
        },
    };
    let found = api
        .reference(&name)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    match (found, given) {
        (Some(found), _) => Ok((Some(name), Some(found.head))),
        (None, Some(name)) => Err(no_such_reference(name)),
        (None, None) => Ok((None, None)),
    }
}

/// The changeset that `text`, given to `--into`, names, in the stack of `head` above
/// `base`, the head of the ref it lands onto: by the start of its change id, or as a
/// revision.
///
/// # Errors
///
/// `ambiguous-revision` for the start of the change ids of several changesets of the
/// stack, or for a text that names one changeset by its change id and another as a
/// revision; the failures of [`Resolver::parse`].
pub(crate) async fn into<A: RepoApi>(
    api: &A,
    location: &Location,
    (head, base): (ChangesetId, Option<ChangesetId>),
    text: &str,
) -> Result<ChangesetId, Failure> {
    let letters = (MIN_CHANGE_LETTERS..=32).contains(&text.len())
        && text.bytes().all(|byte| (b'k'..=b'z').contains(&byte));
    let by_change = if letters {
        let exclude: Vec<ChangesetId> = base.into_iter().collect();
        let page = api
            .history(&[head], &exclude, STACK_LOOK)
            .await
            .map_err(|error| engine_failure(&error, location))?;
        page.changesets
            .into_iter()
            .filter(|(_, changeset)| {
                changeset
                    .change_id
                    .is_some_and(|change| change.to_string().starts_with(text))
            })
            .map(|(id, _)| id)
            .collect()
    } else {
        Vec::new()
    };
    let mut resolver = Resolver::with_head(api, location, Some(head));
    match by_change.as_slice() {
        [] => resolver.parse(text).await,
        [one] => match resolver.parse(text).await {
            Ok(other) if other != *one => Err(ambiguous(text, &[*one, other])),
            _ => Ok(*one),
        },
        several => Err(ambiguous(text, several)),
    }
}

/// The failure of `text`, which names each of `matches`: `ambiguous-revision`.
fn ambiguous(text: &str, matches: &[ChangesetId]) -> Failure {
    let mut sorted = matches.to_vec();
    sorted.sort_unstable();
    let shown: Vec<String> = sorted.iter().map(short).collect();
    Failure::new(
        format!(
            "ambiguous revision `{text}`: it names {}",
            shown.join(" and ")
        ),
        Some("give more letters of the change id, or the changeset's id".to_owned()),
        Details::AmbiguousRevision {
            text: text.to_owned(),
            matches: sorted.iter().map(ToString::to_string).collect(),
            more: false,
            forms: Vec::new(),
        },
    )
}

/// The paths that differ between the trees of `target` and `head`: what the changesets
/// above `target` changed.
async fn changed_above<A: RepoApi>(
    api: &A,
    location: &Location,
    target: ChangesetId,
    head: ChangesetId,
) -> Result<Vec<RepoPath>, Failure> {
    let mut paths = Vec::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = api
            .changed_files(
                Some(target),
                Some(head),
                after.as_ref(),
                urd_engine::MAX_PAGE,
            )
            .await
            .map_err(|error| engine_failure(&error, location))?;
        after = page.files.last().map(|(path, _)| path.clone());
        paths.extend(page.files.into_iter().map(|(path, _)| path));
        if !page.more || after.is_none() {
            return Ok(paths);
        }
    }
}

/// The failure of folding `changes` into `target`, of the workspace `name`, where the
/// changesets above changed the paths `above`, in the order of paths: `rebase-conflict`
/// for those of the changes among them; `None` if there are none.
fn folded_above(
    name: &WorkspaceName,
    target: ChangesetId,
    changes: &[Change],
    above: &[RepoPath],
) -> Option<Failure> {
    let clashing: Vec<LandConflictEntry> = changes
        .iter()
        .filter(|change| above.binary_search(change.path()).is_ok())
        .map(|change| LandConflictEntry {
            path: change.path().to_string(),
            kind: "both-changed",
            other: None,
            landed: Vec::new(),
            tried: Vec::new(),
        })
        .collect();
    let first = clashing.first()?.path.clone();
    Some(Failure::new(
        format!(
            "{first} changed in the changesets above {}: folded into it, it would carry their \
             changes; nothing changed",
            short(&target)
        ),
        Some(
            "amend the head with these files instead, leave them out by naming the others, or \
             commit them on top"
                .to_owned(),
        ),
        Details::RebaseConflict {
            workspace: name.to_string(),
            amended: target.to_string(),
            above: None,
            conflicts: clashing,
        },
    ))
}

/// The failure of a commit with nothing to amend, on `head`: `nothing-to-commit`.
fn nothing_to_amend(head: Option<ChangesetId>) -> Failure {
    Failure::new(
        if head.is_some() {
            "nothing to amend: no file differs from the head, and no message is given"
        } else {
            "nothing to amend: the workspace has no changeset"
        },
        head.map(|_| "change files, or give a new message with -m".to_owned()),
        Details::NothingToCommit {
            head: head.map(|head| head.to_string()),
        },
    )
}

/// The failure of an amend of `target` in the workspace `name`, expected at a version, that
/// the repository refused as `error`: `workspace-moved` for a lost race, `not-in-stack`,
/// `rebase-conflict`; the failures of the engine otherwise. `onto` is the ref the stack
/// lands onto, if any.
pub(crate) fn failure(
    error: &Error,
    (name, expected): (&WorkspaceName, u64),
    (target, onto): (ChangesetId, Option<&RefName>),
    location: &Location,
) -> Failure {
    match error {
        Error::Moved { now } => moved(name, expected, *now),
        Error::RefMoved { now: None } => match onto {
            Some(onto) => no_such_reference(onto),
            None => engine_failure(error, location),
        },
        Error::Refused(Refusal::Amend(why)) => match why.as_ref() {
            AmendRefusal::NotInStack { changeset } => Failure::new(
                match onto {
                    Some(onto) => format!(
                        "{} is not in the stack of {name}: not below its head, or in {onto} \
                         already",
                        short(changeset)
                    ),
                    None => format!(
                        "{} is not in the stack of {name}: not below its head",
                        short(changeset)
                    ),
                },
                Some(
                    "amend a changeset of the workspace's own (`urd log` shows them); one of the \
                     ref changes with a new changeset on top"
                        .to_owned(),
                ),
                Details::NotInStack {
                    workspace: name.to_string(),
                    changeset: changeset.to_string(),
                    reference: onto.map(ToString::to_string),
                },
            ),
            AmendRefusal::Conflicts { above, conflicts } => {
                let entries = conflict_entries(conflicts);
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
                        "the rebase of {} does not settle {}{more}: nothing changed",
                        short(above),
                        shown.join(", ")
                    ),
                    Some(
                        "amend the changeset above instead, or switch to the head and commit \
                         the change on top"
                            .to_owned(),
                    ),
                    Details::RebaseConflict {
                        workspace: name.to_string(),
                        amended: target.to_string(),
                        above: Some(above.to_string()),
                        conflicts: entries,
                    },
                )
            }
            _ => engine_failure(error, location),
        },
        _ => engine_failure(error, location),
    }
}

/// Folds the changes of the virtual working copy `mounted` into a changeset of its stack,
/// as `asked` says, with the message and the committer of `what`. The daemon does it, as
/// the [module documentation](self) says.
///
/// # Errors
///
/// As [`run`]; `no-daemon` if the daemon of the working copy does not run.
async fn of_mounted<E: Env>(
    context: &mut Context<E>,
    mounted: &Mounted,
    (message, committer, agent): (Option<String>, Person, Option<Agent>),
    asked: Asked<'_>,
) -> Result<Amended, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let only = named_paths(&location, context.cwd(), asked.paths)?;
    let env = context.env().clone();
    let control = mounted::control(&env, &mounted.node).await?;
    let held = mounted::held(&control, mounted).await?;
    let name = match &held.follows {
        Follows::Workspace(name) => name.clone(),
        Follows::Ref(reference) => return Err(not_a_workspace(reference)),
    };
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let (onto, base) = onto(&client, &location, asked.onto).await?;
    let target = match asked.into {
        None => held.changeset,
        Some(text) => Box::pin(into(&client, &location, (held.changeset, base), text)).await?,
    };
    let request = pn::CommitRequest {
        workspace: mounted.workspace.clone(),
        message: message.unwrap_or_default(),
        author_name: committer.name,
        author_email: committer.email,
        paths: only.iter().map(|path| path.as_str().to_owned()).collect(),
        amend: true,
        into: if target == held.changeset {
            Vec::new()
        } else {
            target.hash().as_bytes().to_vec()
        },
        onto: onto.as_ref().map(ToString::to_string),
        agent: mounted::agent_field(agent.as_ref()),
        ..Default::default()
    };
    let answer = match control.commit(request).await {
        Ok(answer) => answer,
        Err(error) => {
            let at = (target, onto.as_ref());
            let mut failure = failure(&error, (&name, held.version), at, &location);
            if failure.code == Code::WorkspaceMoved {
                failure.hint = Some(SYNC_HINT.to_owned());
            }
            return Err(failure);
        }
    };
    let workspace = answer
        .workspace
        .as_option()
        .map(|workspace| mounted::held_of(workspace, &location))
        .transpose()?;
    if let Some(refused) = answer.refused.as_option() {
        let on = workspace.as_ref().map(|held| held.changeset);
        let at = (&name, target, on);
        return Err(refusal(refused, at, &location, context.cwd()));
    }
    for warning in answer.warnings {
        context.warn(warning);
    }
    let id = |bytes: &[u8]| -> Result<ChangesetId, Failure> {
        id_of(bytes)
            .map(ChangesetId::from_hash)
            .map_err(|error| bad_answer(&location, &error))
    };
    let new = id(&answer.changeset)?;
    let old = id(&answer.amended)?;
    let rebased = answer
        .rebased
        .iter()
        .map(|pair| {
            Ok(RebasedEntry {
                old: id(&pair.original)?.to_string(),
                new: id(&pair.rebased)?.to_string(),
            })
        })
        .collect::<Result<_, Failure>>()?;
    let merged = answer
        .merged
        .iter()
        .map(|file| {
            Ok(AmendMergedEntry {
                changeset: id(&file.changeset)?.to_string(),
                path: file.path.clone(),
                step: urd_engine::Step::from_word(&file.step).map(urd_engine::Step::word),
            })
        })
        .collect::<Result<_, Failure>>()?;
    let change_id = change_id_of(&client, &location, new).await?;
    Ok(Amended {
        workspace: name.to_string(),
        version: workspace.as_ref().map_or(held.version, |held| held.version),
        old: old.to_string(),
        new: new.to_string(),
        change_id,
        rebased,
        merged,
        head: workspace.map(|held| held.changeset.to_string()),
        added: answer.added,
        modified: answer.modified,
        removed: answer.removed,
        mounted: true,
    })
}

/// The failure of an amend of `target` that the daemon refused as `refused`, in the working
/// copy at `location` of the workspace `name`, on `head`, for a call in `cwd`.
fn refusal(
    refused: &pn::Refused,
    (name, target, head): (&WorkspaceName, ChangesetId, Option<ChangesetId>),
    location: &Location,
    cwd: &std::path::Path,
) -> Failure {
    match refused.refusal {
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_NOTHING_TO_COMMIT) => nothing_to_amend(head),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_CHANGED_ABOVE) => Failure::new(
            refused.message.clone(),
            Some(
                "amend the head with these files instead, leave them out by naming the others, \
                 or commit them on top"
                    .to_owned(),
            ),
            Details::RebaseConflict {
                workspace: name.to_string(),
                amended: target.to_string(),
                above: None,
                conflicts: vec![LandConflictEntry {
                    path: refused.path.clone(),
                    kind: "both-changed",
                    other: None,
                    landed: Vec::new(),
                    tried: Vec::new(),
                }],
            },
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_NO_STACK) => Failure::new(
            refused.message.clone(),
            Some("follow a workspace with `urd switch WORKSPACE`".to_owned()),
            Details::NotAWorkspace {
                reference: String::new(),
            },
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_CONFLICTED) => {
            commit::conflicted(refused, location, "an amend")
        }
        _ => commit::refusal(refused, head, location, cwd),
    }
}
