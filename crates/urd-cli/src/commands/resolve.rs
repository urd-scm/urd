//! `urd resolve [PATH]... [--take ours|theirs|base] [--force]`: the conflicts the head of
//! the working copy holds, settled each in the changeset of the workspace that holds it; and
//! `urd resolve --list`: those left, with what whoever settles them reads first.
//!
//! A conflict is held by the changeset whose own change it is: those above carry it on, and
//! a land refuses the stack while that changeset holds it. So a resolution amends that
//! changeset, as `urd commit --amend --into` does, never one on top. In this order, each
//! step stopping the command if it fails, with nothing before it to undo:
//!
//! 1. **The paths**: those named, each a conflicted path or a side file written for one
//!    (`no-such-path` for another), or every conflicted path if none is.
//! 2. **What each takes**: with `--take`, the file of that side, `ours`, `theirs` or `base`
//!    (no file where that side has none); without, the working copy's file at the path (no
//!    file if it was removed). A file that still holds markers (a line of 7 `<` or more at
//!    the start, and later one of `>`), or a conflict whose side files are still there, is
//!    left as it is, unless `--force` takes the path as it stands.
//! 3. **The holders**: walking down from the head, for each path, the changeset whose parent
//!    does not hold the same conflict there.
//! 4. **The amends**: the contents the repository lacks sent, then one amend for each holder,
//!    the newest first, of the files its paths take, the changesets above rebased by the
//!    merge an amend makes; each on the condition that the workspace is where the one before
//!    left it. A rebase that doesn't settle is `rebase-conflict`, and nothing more changes.
//! 5. **The working copy**: a side taken written at its path, the side files removed, and
//!    the record of the conflicts it shows brought up to date.
//!
//! The answer is the document `urd.resolve.v1`: the workspace and its version, each path
//! resolved with the changeset that held it and what it took (`file`, `none`, `ours`,
//! `theirs` or `base`), each changeset amended with its new version and those above it
//! rebased, the new head, and the conflicts left. With some left, named or not, the command
//! fails with `conflicts-left` (exit code 2), naming those resolved and those left.
//!
//! `urd resolve --list` answers the document `urd.conflicts.v1`: the head, and each conflict
//! it holds: its path, the changeset that holds it, its object, how the sides clash, how the
//! working copy shows it (`markers` or `sides`) and whether its files are resolved; the
//! files of the base and of each side; where the three are text, the hunks the merge by
//! lines leaves, at most 32 (`more_hunks` past them), each with its lines on each, counted
//! from 0, end excluded, and both sides' text, 4 KiB at most (`cut` if more); and why the
//! other side changed the path, as the sync that held the conflict answered: the one of
//! this working copy, or, where its record has none, the one the repository kept with the
//! head, whichever working copy ran it.
//!
//! In a virtual working copy, the command asks its daemon, which resolves as above: it
//! reads the files from the working copy's changes, amends the holders on the server, writes
//! the sides taken and removes the side files, then moves the working copy onto the new
//! head, its record of conflicts with it. `--list` reads the conflicts from the daemon's
//! status, and the rest from the server: the same answers, with the same codes.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_engine::{
    Contents, Edit, MAX_CONTEXT_HUNKS, MAX_HUNK_TEXT, MAX_MERGE_BYTES, RegionAccess, RepoApi,
    Workspace, WorkspaceName,
};
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_types::changeset::{FileKind, Person};
use urd_types::id::{ChangesetId, ConflictId};
use urd_types::path::RepoPath;
use urd_types::tree::File;
use urd_wc::Change;

use crate::commands::amend::{self, RebasedEntry};
use crate::commands::commit::{self, named_paths, put_contents};
use crate::commands::status::{bad_answer, id_of, kind_word};
use crate::conflicts::{self, Form, Held, State, WhyEntry};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::materialize::{self, Step, on_disk};
use crate::mounted::{self, Mounted};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_failure};
use crate::repository::Location;
use crate::url::RepoUrl;

/// What `urd resolve` was asked.
#[derive(Clone, Copy, Debug)]
pub struct Asked<'a> {
    /// The paths named: every conflicted path if none.
    pub paths: &'a [PathBuf],
    /// The side each takes, `ours`, `theirs` or `base`, instead of its file.
    pub take: Option<&'a str>,
    /// Whether a file that still holds markers is taken as it is.
    pub force: bool,
}

/// The answer of `urd resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Resolved {
    /// The workspace the working copy follows.
    pub workspace: String,
    /// Its version after.
    pub version: u64,
    /// Each path resolved.
    pub resolved: Vec<ResolvedEntry>,
    /// Each changeset amended, the newest first.
    pub amended: Vec<AmendedEntry>,
    /// The head after, if any.
    pub head: Option<String>,
    /// The conflicts left: none, or the command fails.
    pub left: Vec<String>,
}

/// A path `urd resolve` resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolvedEntry {
    /// The path.
    pub path: String,
    /// The changeset that held its conflict.
    pub changeset: String,
    /// What it took: `file`, `none` (the file removed), `ours`, `theirs` or `base`.
    pub taken: &'static str,
}

/// A changeset `urd resolve` amended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AmendedEntry {
    /// The changeset as it was.
    pub old: String,
    /// Its new version.
    pub new: String,
    /// Each changeset above it, with the one it became.
    pub rebased: Vec<RebasedEntry>,
}

impl Document for Resolved {
    const SCHEMA: &'static str = "urd.resolve.v1";
}

impl Answer for Resolved {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        for entry in &self.resolved {
            writeln!(
                out,
                "resolved {} ({}), held by {}",
                entry.path,
                entry.taken,
                short(&entry.changeset)
            )?;
        }
        for entry in &self.amended {
            writeln!(
                out,
                "amended {} into {}",
                short(&entry.old),
                short(&entry.new)
            )?;
        }
        if self.resolved.is_empty() {
            writeln!(out, "no conflict to resolve")?;
        }
        Ok(())
    }
}

/// The answer of `urd resolve --list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The head of the working copy, if any.
    pub head: Option<String>,
    /// Each conflict it holds, by path.
    pub conflicts: Vec<ListedEntry>,
}

/// A conflict of `urd resolve --list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListedEntry {
    /// Its path.
    pub path: String,
    /// The changeset that holds it.
    pub changeset: String,
    /// The conflict object.
    pub conflict: String,
    /// How its sides clash: `both-changed`, `added-twice`, `changed-and-removed`,
    /// `kind-changed`, `binary`, `too-large`, `time-limit` or `needs-command`.
    pub kind: &'static str,
    /// How the working copy shows it: `markers` or `sides`.
    pub form: &'static str,
    /// `unresolved` or `resolved`, by its files.
    pub state: &'static str,
    /// The file at the base, if any.
    pub base: Option<FileEntry>,
    /// Our side's file, if any.
    pub ours: Option<FileEntry>,
    /// Their side's file, if any.
    pub theirs: Option<FileEntry>,
    /// Where the three are text, the hunks the merge by lines leaves.
    pub hunks: Vec<HunkEntry>,
    /// Whether more hunks follow.
    pub more_hunks: bool,
    /// Why the other side changed the path, as far as the working copy knows.
    pub why: Vec<WhyEntry>,
}

/// A file of a conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileEntry {
    /// The id of its contents.
    pub content: String,
    /// Its size in bytes.
    pub size: u64,
    /// `regular`, `executable` or `symlink`.
    pub kind: &'static str,
}

/// A hunk both sides changed differently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HunkEntry {
    /// Its lines on the base, from 0, end excluded.
    pub base: [u64; 2],
    /// Its lines on our side.
    pub ours: [u64; 2],
    /// Its lines on theirs.
    pub theirs: [u64; 2],
    /// Our side's text.
    pub ours_text: String,
    /// Their side's text.
    pub theirs_text: String,
    /// Whether a side's text was cut.
    pub cut: bool,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.conflicts.v1";
}

impl Answer for Listed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.conflicts.is_empty() {
            return writeln!(out, "no conflict");
        }
        for entry in &self.conflicts {
            writeln!(
                out,
                "{}: {}, {}, {}; held by {}",
                entry.path,
                entry.kind,
                if entry.form == "markers" {
                    "between markers in the file"
                } else {
                    "its sides beside it"
                },
                entry.state,
                short(&entry.changeset)
            )?;
            for hunk in &entry.hunks {
                writeln!(
                    out,
                    "  lines {}..{} of the base: ours {:?}, theirs {:?}",
                    hunk.base[0], hunk.base[1], hunk.ours_text, hunk.theirs_text
                )?;
            }
            for why in &entry.why {
                writeln!(
                    out,
                    "  theirs changed it in {}, by {}: {}",
                    short(&why.changeset),
                    why.author,
                    why.message.lines().next().unwrap_or_default()
                )?;
            }
        }
        Ok(())
    }
}

/// The first 12 letters of an id.
fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// Runs `urd resolve`, as the [module documentation](self) says.
///
/// # Errors
///
/// `conflicts-left` if conflicts are left; `no-such-path` for a path named that holds no
/// conflict; those of an amend; `no-daemon` in a virtual working copy whose daemon does not
/// run.
pub async fn run<E: Env>(asked: Asked<'_>, context: &mut Context<E>) -> Result<Resolved, Failure> {
    if let Some(mounted) = context.mounted().await? {
        let done = Box::pin(of_mounted(context, &mounted, asked)).await?;
        return if done.left.is_empty() {
            Ok(done)
        } else {
            Err(left(&done))
        };
    }
    let committer = context.identity().await?;
    let location = context.repository().await?;
    let only = named_paths(&location, context.cwd(), asked.paths)?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let repo = repo::open_api(context, &location, repo::Access::Deferred).await?;
    let follows = repo.follows();
    let mut warnings = Vec::new();
    let done = match crate::commands::ws::named(None, &follows) {
        Ok(name) => {
            let kept = (&location, context.cwd(), &rules);
            let who = (name, committer, only);
            Box::pin(resolve(&env, &repo.engine, kept, who, asked, &mut warnings)).await
        }
        Err(failure) => Err(failure),
    };
    let (closed, notes) = repo.finish().await;
    warnings.extend(notes);
    for warning in warnings {
        context.warn(warning);
    }
    let done = done?;
    closed.map_err(|error| {
        Failure::system(
            format!("can't make the resolution durable: {error}"),
            &repo::store_dir(&location),
            &error,
        )
    })?;
    if done.left.is_empty() {
        Ok(done)
    } else {
        Err(left(&done))
    }
}

/// Runs `urd resolve --list`, as the [module documentation](self) says.
///
/// # Errors
///
/// The failures of the server and of the disk; `no-daemon` in a virtual working copy whose
/// daemon does not run.
pub async fn list<E: Env>(context: &mut Context<E>) -> Result<Listed, Failure> {
    if let Some(mounted) = context.mounted().await? {
        return Box::pin(list_mounted(context, &mounted)).await;
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let repo = repo::open_api(context, &location, repo::Access::Deferred).await?;
    let mut warnings = Vec::new();
    let listed = Box::pin(listing(
        &env,
        &repo.engine,
        (&location, &rules),
        &mut warnings,
    ))
    .await;
    let (_, notes) = repo.finish().await;
    warnings.extend(notes);
    for warning in warnings {
        context.warn(warning);
    }
    listed
}

/// What a conflicted path takes.
struct Taken {
    /// The path.
    path: RepoPath,
    /// The conflict it holds.
    conflict: ConflictId,
    /// What it takes, as [`ResolvedEntry::taken`] says.
    what: &'static str,
    /// The edit of its holder.
    edit: Edit,
    /// The working copy's file, whose contents are sent.
    send: Option<Change>,
    /// What to write at the path once amended.
    write: Write,
    /// The side files written for it, to remove.
    sides: Vec<RepoPath>,
}

/// What a resolution writes at a path once amended.
enum Write {
    /// Nothing: the working copy's file is taken.
    Nothing,
    /// A side's file, of its kind and bytes.
    File(FileKind, Vec<u8>),
    /// No file: the side taken has none.
    Remove,
}

/// Resolves the conflicts of the working copy at `location` through `api`, as the steps of
/// the [module documentation](self) say: the answer, with the conflicts left.
async fn resolve<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    (location, cwd, rules): (&Location, &Path, &IgnoreRules),
    (name, committer, only): (WorkspaceName, Person, Vec<RepoPath>),
    asked: Asked<'_>,
    warnings: &mut Vec<String>,
) -> Result<Resolved, Failure> {
    let scanned = repo::scan(env, api, location, rules, warnings).await?;
    let Workspace { head, mut version } = scanned.workspace;
    let record = &scanned.conflicts;
    let wanted = wanted(record, &only, head)?;
    let links = rules.makes_links();
    let states = conflicts::states(env, location, record, &scanned.status.changes, links).await?;
    let mut taken = Vec::new();
    let mut left = Vec::new();
    for entry in &states {
        let chosen = if wanted.contains(&entry.path) {
            take(api, &scanned.access, location, entry, asked).await?
        } else {
            None
        };
        match chosen {
            Some(chosen) => taken.push(chosen),
            None => left.push(entry.path.as_str().to_owned()),
        }
    }
    let mut answer = Resolved {
        workspace: name.to_string(),
        version,
        resolved: Vec::new(),
        amended: Vec::new(),
        head: head.map(|head| head.to_string()),
        left,
    };
    let Some(head) = head.filter(|_| !taken.is_empty()) else {
        return Ok(answer);
    };
    let open = taken.iter().map(|t| (t.path.clone(), t.conflict)).collect();
    let holders = holders(api, location, head, open).await?;
    let send: Vec<Change> = taken.iter().filter_map(|t| t.send.clone()).collect();
    put_contents(env, api, location, cwd, (&send, &scanned.access), links).await?;
    let (onto, _) = amend::onto(api, location, None).await?;
    let mut groups: BTreeMap<(usize, ChangesetId), BTreeMap<RepoPath, Edit>> = BTreeMap::new();
    for chosen in &taken {
        if let Some(&(depth, holder)) = holders.get(&chosen.path) {
            let edits = groups.entry((depth, holder)).or_default();
            edits.insert(chosen.path.clone(), chosen.edit.clone());
            answer.resolved.push(ResolvedEntry {
                path: chosen.path.as_str().to_owned(),
                changeset: holder.to_string(),
                taken: chosen.what,
            });
        }
    }
    for ((_, holder), edits) in groups {
        let call = urd_engine::Amend {
            workspace: WorkspaceName::default_workspace(),
            expected: version,
            onto: onto.clone(),
            target: holder,
            edits,
            message: None,
            committer: Some(committer.clone()),
            agent: None,
        };
        let amended = api.amend(call).await.map_err(|error| {
            amend::failure(&error, (&name, version), (holder, onto.as_ref()), location)
        })?;
        version = amended.workspace.version;
        answer.version = version;
        answer.head = amended.workspace.head.map(|head| head.to_string());
        answer.amended.push(amended_entry(&amended));
    }
    settle(env, location, record, &taken).await?;
    answer.resolved.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(answer)
}

/// The conflicted paths of `record` that `only` names, each a path of one or a side file
/// written for one: every one if `only` is empty.
///
/// # Errors
///
/// `no-such-path` for a path named that is neither, in the head `head`.
fn wanted(
    record: &conflicts::Record,
    only: &[RepoPath],
    head: Option<ChangesetId>,
) -> Result<BTreeSet<RepoPath>, Failure> {
    if only.is_empty() {
        return Ok(record.held.keys().cloned().collect());
    }
    let mut wanted = BTreeSet::new();
    for path in only {
        let Some(conflicted) = record.holds(path) else {
            return Err(no_conflict(path.as_str(), head));
        };
        wanted.insert(conflicted.clone());
    }
    Ok(wanted)
}

/// The failure of a path named that holds no conflict in `head`: `no-such-path`.
fn no_conflict(path: &str, head: Option<ChangesetId>) -> Failure {
    let at = head.map_or_else(|| "the head".to_owned(), |head| head.to_string());
    Failure::new(
        format!("{path} holds no conflict in {at}"),
        Some("`urd resolve --list` lists the conflicts".to_owned()),
        Details::NoSuchPath {
            changeset: at,
            path: path.to_owned(),
        },
    )
}

/// What the conflict `entry` takes, as the second step of the [module documentation](self)
/// says: `None` if it is left.
///
/// # Errors
///
/// The failures of the reads of a side through `api`.
async fn take<A: RepoApi>(
    api: &A,
    access: &RegionAccess,
    location: &Location,
    entry: &Held,
    asked: Asked<'_>,
) -> Result<Option<Taken>, Failure> {
    let sides = match entry.shown.form {
        Form::Sides { .. } => entry
            .shown
            .form
            .files(&entry.path)
            .into_iter()
            .map(|(side, _)| side)
            .collect(),
        Form::Markers(_) => Vec::new(),
    };
    let mut taken = Taken {
        path: entry.path.clone(),
        conflict: entry.shown.conflict,
        what: "none",
        edit: Edit::Delete,
        send: None,
        write: Write::Nothing,
        sides,
    };
    if let Some(side) = asked.take {
        let conflict =
            conflicts::object(api, access, location, &entry.path, entry.shown.conflict).await?;
        let (what, file) = match side {
            "ours" => ("ours", conflict.ours()),
            "theirs" => ("theirs", conflict.theirs()),
            _ => ("base", conflict.base),
        };
        taken.what = what;
        taken.write = match file {
            Some(file) => {
                let bytes = materialize::content(api, access, &file, &entry.path, location).await?;
                taken.edit = Edit::Put {
                    contents: Contents::Id(file.content),
                    kind: file.kind,
                };
                Write::File(file.kind, bytes)
            }
            None => Write::Remove,
        };
        return Ok(Some(taken));
    }
    if entry.state == State::Unresolved && !asked.force {
        return Ok(None);
    }
    if let Some(now) = entry.now {
        taken.what = "file";
        taken.edit = Edit::Put {
            contents: Contents::Id(now.content),
            kind: now.kind,
        };
        taken.send = Some(Change::Added {
            path: entry.path.clone(),
            now,
        });
    }
    Ok(Some(taken))
}

/// The changeset of the stack below `head`, `head` included, that holds each conflict of
/// `open`, by path, with its depth below `head`: the first whose parent does not hold the
/// same conflict at the path.
///
/// # Errors
///
/// The failures of the calls of `api`.
async fn holders<A: RepoApi>(
    api: &A,
    location: &Location,
    head: ChangesetId,
    open: BTreeMap<RepoPath, ConflictId>,
) -> Result<BTreeMap<RepoPath, (usize, ChangesetId)>, Failure> {
    urd_node::conflicts::holders(api, head, open)
        .await
        .map_err(|error| engine_failure(&error, location))
}

/// The entry of a changeset amended.
fn amended_entry(amended: &urd_engine::Amended) -> AmendedEntry {
    AmendedEntry {
        old: amended.old.to_string(),
        new: amended.new.to_string(),
        rebased: amended
            .rebased
            .iter()
            .map(|(old, new)| RebasedEntry {
                old: old.to_string(),
                new: new.to_string(),
            })
            .collect(),
    }
}

/// Brings the working copy at `location` to the head the amends made: each side taken
/// written at its path, or the file there removed where the side has none; the side files
/// removed; and the paths of `taken` out of the record `record`.
///
/// # Errors
///
/// `io` if the disk fails.
async fn settle<E: Env>(
    env: &E,
    location: &Location,
    record: &conflicts::Record,
    taken: &[Taken],
) -> Result<(), Failure> {
    let mut steps = Vec::new();
    let mut kept = record.clone();
    for chosen in taken {
        let at = on_disk(&location.top, &chosen.path);
        match &chosen.write {
            Write::File(kind, bytes) => steps.push(Step::Write {
                path: at,
                kind: *kind,
                bytes: bytes.clone(),
            }),
            Write::Remove => steps.push(Step::Remove { path: at }),
            Write::Nothing => {}
        }
        for side in &chosen.sides {
            steps.push(Step::Remove {
                path: on_disk(&location.top, side),
            });
        }
        kept.held.remove(&chosen.path);
    }
    materialize::make(env, location, steps).await?;
    conflicts::write(env, location, &kept).await
}

/// The failure of a resolution that left conflicts: `conflicts-left`.
fn left(done: &Resolved) -> Failure {
    let resolved: Vec<String> = done.resolved.iter().map(|e| e.path.clone()).collect();
    let count = done.left.len();
    Failure::new(
        format!(
            "{count} {} left: {}",
            if count == 1 { "conflict" } else { "conflicts" },
            done.left.join(", ")
        ),
        Some(
            "settle each in its files, then `urd resolve` it, or take a side with `--take`; \
             `urd resolve --list` says why the other side changed them"
                .to_owned(),
        ),
        Details::ConflictsLeft {
            resolved,
            left: done.left.clone(),
        },
    )
}

/// Lists the conflicts of the working copy at `location` through `api`, as the
/// [module documentation](self) says.
async fn listing<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    (location, rules): (&Location, &IgnoreRules),
    warnings: &mut Vec<String>,
) -> Result<Listed, Failure> {
    let mut scanned = repo::scan(env, api, location, rules, warnings).await?;
    let head = scanned.workspace.head;
    let failed = |error: &urd_engine::Error| engine_failure(error, location);
    conflicts::ask_why(&mut scanned.conflicts, api, head)
        .await
        .map_err(|e| failed(&e))?;
    let record = &scanned.conflicts;
    let links = rules.makes_links();
    let states = conflicts::states(env, location, record, &scanned.status.changes, links).await?;
    let mut listed = Listed {
        head: head.map(|head| head.to_string()),
        conflicts: Vec::new(),
    };
    let Some(head) = head.filter(|_| !states.is_empty()) else {
        return Ok(listed);
    };
    let open = states
        .iter()
        .map(|e| (e.path.clone(), e.shown.conflict))
        .collect();
    let holders = holders(api, location, head, open).await?;
    for entry in &states {
        let (path, shown) = (&entry.path, &entry.shown);
        let words = (shown.kind.word(), shown.form.word(), entry.state.word());
        let why = shown.why.iter().map(WhyEntry::from_why).collect();
        let at = (path, shown.conflict, &holders);
        let listed_entry = listed_entry(api, &scanned.access, location, at, words, why).await?;
        listed.conflicts.push(listed_entry);
    }
    Ok(listed)
}

/// The entry of `urd resolve --list` of the conflict `conflict` at `path`, which a
/// changeset of `holders` holds, of the kind, form and state `words`, the other side having
/// changed it for `why`: its files and hunks read through `api`.
///
/// # Errors
///
/// The failures of the reads through `api`.
async fn listed_entry<A: RepoApi>(
    api: &A,
    access: &RegionAccess,
    location: &Location,
    (path, id, holders): (
        &RepoPath,
        ConflictId,
        &BTreeMap<RepoPath, (usize, ChangesetId)>,
    ),
    (kind, form, state): (&'static str, &'static str, &'static str),
    why: Vec<WhyEntry>,
) -> Result<ListedEntry, Failure> {
    let conflict = conflicts::object(api, access, location, path, id).await?;
    let files = [conflict.base, conflict.ours(), conflict.theirs()];
    let (hunks, more_hunks) = hunks(api, access, location, path, files).await?;
    let file = |file: Option<File>| {
        file.map(|file| FileEntry {
            content: file.content.to_string(),
            size: file.size,
            kind: kind_word(file.kind),
        })
    };
    Ok(ListedEntry {
        path: path.as_str().to_owned(),
        changeset: holders
            .get(path)
            .map_or_else(String::new, |(_, holder)| holder.to_string()),
        conflict: id.to_string(),
        kind,
        form,
        state,
        base: file(files[0]),
        ours: file(files[1]),
        theirs: file(files[2]),
        hunks,
        more_hunks,
        why,
    })
}

/// The hunks the merge by lines of the files `[base, ours, theirs]` of the conflict at
/// `path` leaves, when both sides have one and the three are text, not too large to merge:
/// at most [`MAX_CONTEXT_HUNKS`], and whether more follow.
///
/// # Errors
///
/// The failures of the reads through `api`.
async fn hunks<A: RepoApi>(
    api: &A,
    access: &RegionAccess,
    location: &Location,
    path: &RepoPath,
    files: [Option<File>; 3],
) -> Result<(Vec<HunkEntry>, bool), Failure> {
    let [base, Some(ours), Some(theirs)] = files else {
        return Ok((Vec::new(), false));
    };
    let present = [base, Some(ours), Some(theirs)];
    if present
        .iter()
        .flatten()
        .any(|file| file.size > MAX_MERGE_BYTES || file.kind == FileKind::Symlink)
    {
        return Ok((Vec::new(), false));
    }
    let mut read = Vec::with_capacity(3);
    for file in present {
        read.push(match file {
            Some(file) => materialize::content(api, access, &file, path, location).await?,
            None => Vec::new(),
        });
    }
    let [base, ours, theirs] = read.as_slice() else {
        return Ok((Vec::new(), false));
    };
    let Ok(merged) = urd_text::merge(base, ours, theirs) else {
        return Ok((Vec::new(), false));
    };
    let mut hunks = Vec::new();
    for chunk in merged
        .chunks()
        .iter()
        .filter(|chunk| chunk.kind == urd_text::Kind::Conflict)
    {
        if hunks.len() == MAX_CONTEXT_HUNKS {
            return Ok((hunks, true));
        }
        let (ours_text, ours_cut) = cut(ours, &chunk.left);
        let (theirs_text, theirs_cut) = cut(theirs, &chunk.right);
        hunks.push(HunkEntry {
            base: lines(base, &chunk.base),
            ours: lines(ours, &chunk.left),
            theirs: lines(theirs, &chunk.right),
            ours_text,
            theirs_text,
            cut: ours_cut || theirs_cut,
        });
    }
    Ok((hunks, false))
}

/// Resolves the conflicts of the virtual working copy `mounted` as `asked` says: its daemon
/// does, as the [module documentation](self) says.
///
/// # Errors
///
/// As [`run`]; `no-daemon` if its daemon does not run.
async fn of_mounted<E: Env>(
    context: &mut Context<E>,
    mounted: &Mounted,
    asked: Asked<'_>,
) -> Result<Resolved, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let committer = context.identity().await?;
    let only = named_paths(&location, context.cwd(), asked.paths)?;
    let env = context.env().clone();
    let control = mounted::control(&env, &mounted.node).await?;
    let kept = mounted::held(&control, mounted).await?;
    let name = crate::commands::ws::named(None, &kept.follows)?;
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let (onto, _) = amend::onto(&client, &location, None).await?;
    let request = pn::ResolveRequest {
        workspace: mounted.workspace.clone(),
        paths: only.iter().map(|path| path.as_str().to_owned()).collect(),
        take: asked.take.unwrap_or_default().to_owned(),
        force: asked.force,
        committer_name: committer.name,
        committer_email: committer.email,
        onto: onto.as_ref().map(ToString::to_string),
        ..Default::default()
    };
    let answer = control.resolve(request).await.map_err(|error| {
        let at = (kept.changeset, onto.as_ref());
        amend::failure(&error, (&name, kept.version), at, &location)
    })?;
    let workspace = answer
        .workspace
        .as_option()
        .map(|workspace| mounted::held_of(workspace, &location))
        .transpose()?
        .unwrap_or(kept);
    if let Some(refused) = answer.refused.as_option() {
        let head = Some(workspace.changeset);
        return Err(match refused.refusal {
            buffa::EnumValue::Known(pn::Refusal::REFUSAL_NOT_CONFLICTED) => {
                no_conflict(&refused.path, head)
            }
            _ => commit::refusal(refused, head, &location, context.cwd()),
        });
    }
    let id = |bytes: &[u8]| -> Result<String, Failure> {
        id_of(bytes)
            .map(|hash| ChangesetId::from_hash(hash).to_string())
            .map_err(|error| bad_answer(&location, &error))
    };
    let mut resolved = Vec::with_capacity(answer.resolved.len());
    for entry in &answer.resolved {
        let taken = ["file", "none", "ours", "theirs", "base"]
            .into_iter()
            .find(|word| *word == entry.taken)
            .ok_or_else(|| bad_answer(&location, &format!("taken {:?}", entry.taken)))?;
        resolved.push(ResolvedEntry {
            path: entry.path.clone(),
            changeset: id(&entry.changeset)?,
            taken,
        });
    }
    let mut amended = Vec::with_capacity(answer.amended.len());
    for entry in &answer.amended {
        let rebased = entry
            .rebased
            .iter()
            .map(|pair| {
                Ok(RebasedEntry {
                    old: id(&pair.original)?,
                    new: id(&pair.rebased)?,
                })
            })
            .collect::<Result<_, Failure>>()?;
        amended.push(AmendedEntry {
            old: id(&entry.original)?,
            new: id(&entry.amended)?,
            rebased,
        });
    }
    Ok(Resolved {
        workspace: name.to_string(),
        version: workspace.version,
        resolved,
        amended,
        head: Some(workspace.changeset.to_string()),
        left: answer.left,
    })
}

/// Lists the conflicts of the virtual working copy `mounted`: how each stands, and why,
/// from its daemon's status; the rest from the server, why too where the daemon's record
/// has none, as the [module documentation](self) says.
///
/// # Errors
///
/// The failures of the daemon and of the server; `no-daemon` if its daemon does not run.
async fn list_mounted<E: Env>(
    context: &mut Context<E>,
    mounted: &Mounted,
) -> Result<Listed, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let answer = control
        .status(&mounted.workspace, None)
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    let head = answer
        .workspace
        .as_option()
        .map(|workspace| id_of(&workspace.changeset))
        .transpose()
        .map_err(|error| bad_answer(&location, &error))?
        .map(ChangesetId::from_hash);
    let mut listed = Listed {
        head: head.map(|head| head.to_string()),
        conflicts: Vec::new(),
    };
    let Some(head) = head.filter(|_| !answer.conflicts.is_empty()) else {
        return Ok(listed);
    };
    let bad = |error: &dyn std::fmt::Display| bad_answer(&location, error);
    let mut open = BTreeMap::new();
    for held in &answer.conflicts {
        let path = RepoPath::new(&held.path).map_err(|error| bad(&error))?;
        let id = ConflictId::from_hash(id_of(&held.conflict).map_err(|error| bad(&error))?);
        open.insert(path, id);
    }
    let failed = |error: &urd_engine::Error| engine_failure(error, &location);
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let access = client.region_access().await.map_err(|e| failed(&e))?;
    let holders = holders(&client, &location, head, open.clone()).await?;
    // Why, where the daemon's record has none, as the repository keeps it with the head.
    let kept = if answer.conflicts.iter().any(|held| held.why.is_empty()) {
        client.conflicts(head).await.map_err(|e| failed(&e))?
    } else {
        Vec::new()
    };
    for held in &answer.conflicts {
        let path = RepoPath::new(&held.path).map_err(|error| bad(&error))?;
        let id = open[&path];
        let kind = urd_wc::conflict::kind_named(&held.kind)
            .ok_or_else(|| bad(&format!("{}: a kind it knows not", held.path)))?;
        let form = if held.form == "sides" {
            "sides"
        } else {
            "markers"
        };
        let state = if held.state == "resolved" {
            "resolved"
        } else {
            "unresolved"
        };
        let why = if held.why.is_empty() {
            kept.iter()
                .find(|kept| kept.path == path && kept.conflict == id)
                .map_or_else(Vec::new, |kept| kept.why.iter().map(WhyEntry::of).collect())
        } else {
            held.why.iter().map(mounted::why_entry).collect()
        };
        let at = (&path, id, &holders);
        let words = (kind.word(), form, state);
        let entry = listed_entry(&client, &access, &location, at, words, why).await?;
        listed.conflicts.push(entry);
    }
    Ok(listed)
}

/// The lines of `bytes` that the bytes `range` cover, counted from 0, end excluded.
#[allow(
    clippy::naive_bytecount,
    reason = "the lines of files a merge takes, bounded, with no crate to count them"
)]
fn lines(bytes: &[u8], range: &std::ops::Range<usize>) -> [u64; 2] {
    let count = |slice: &[u8]| slice.iter().filter(|&&byte| byte == b'\n').count() as u64;
    let start = count(bytes.get(..range.start).unwrap_or_default());
    let inside = bytes.get(range.clone()).unwrap_or_default();
    let partial = u64::from(inside.last().is_some_and(|&byte| byte != b'\n'));
    [start, start + count(inside) + partial]
}

/// The text of the bytes `range` of `bytes`, at most [`MAX_HUNK_TEXT`] of them, and whether
/// they were cut.
fn cut(bytes: &[u8], range: &std::ops::Range<usize>) -> (String, bool) {
    let inside = bytes.get(range.clone()).unwrap_or_default();
    let kept = inside.get(..MAX_HUNK_TEXT).unwrap_or(inside);
    (
        String::from_utf8_lossy(kept).into_owned(),
        kept.len() < inside.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_of_a_hunk_count_from_zero_and_a_last_line_without_its_end() {
        assert_eq!(lines(b"a\nb\nc", &(2..4)), [1, 2]);
        assert_eq!(lines(b"a\nb\nc", &(4..5)), [2, 3]);
        assert_eq!(lines(b"a\nb\n", &(0..0)), [0, 0]);
        let long = vec![b'x'; MAX_HUNK_TEXT + 1];
        assert!(cut(&long, &(0..long.len())).1);
        assert_eq!(cut(b"ab", &(0..1)), ("a".to_owned(), false));
    }

    #[test]
    fn a_resolution_that_left_conflicts_names_them_and_those_resolved() {
        let done = Resolved {
            workspace: "w".to_owned(),
            version: 3,
            resolved: vec![ResolvedEntry {
                path: "a".to_owned(),
                changeset: "c".repeat(64),
                taken: "ours",
            }],
            amended: Vec::new(),
            head: None,
            left: vec!["b".to_owned()],
        };
        let failure = left(&done);
        assert_eq!(failure.code, crate::failure::Code::ConflictsLeft);
        assert!(
            failure.message.contains("1 conflict left: b"),
            "{}",
            failure.message
        );
    }
}
