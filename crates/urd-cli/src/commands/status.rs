//! `urd status`: which files of the working copy differ from the head of the workspace, and
//! what can't be tracked.
//!
//! It opens the repository, reads the head of the workspace `default`, and compares the
//! working copy with the head's tree, reading the tree one directory at a time through the
//! engine (see [`repo::scan`]). The stat cache spares reading the files that it can vouch
//! for, and listing the directories of the head's tree that it found level with the
//! working copy; it is saved again if the status gained something by it. A file that is
//! ignored (see `urd-wc`) is left out, unless the head holds it: by `.urdignore` files, and
//! where the configuration says so (`ignore.git`), by git's rules too (see
//! [`git`](crate::git)), whose files outside the tree are read at each status.
//!
//! **Not paged.** A status is computed whole, and can't be taken up again where it stopped:
//! the files may move between two calls. A working copy with many changes gives a long
//! answer.
//!
//! The answer lists the changes in the order of paths, then the problems: entries that
//! can't be tracked (a socket, a name that is not UTF-8, a file too large), ignore files
//! that can't be applied, and directories that hold a repository of their own, which
//! nothing leaves out. It exits with 0 whatever it finds.
//!
//! **Conflicts** the head holds are listed apart (see [`conflicts`]), each with why the
//! other side changed its path where it is known: as the working copy's record keeps it,
//! or, where it has none, as the repository keeps it with the head; a status that can't
//! ask it says so in a warning, and lists the conflicts all the same.
//!
//! **A virtual working copy** (see [`mounted`]): the daemon that mounts it
//! answers, from what it saw written, without reading the files again. The answer has no
//! problems, as such an entry can't be made there, and gives a `token`: `--since TOKEN`
//! then gives only the files that changed since that answer, and says whether the daemon
//! knew each change since (`complete`), giving every file that differs when it did not.
//! `--since` is refused elsewhere. Its conflicts are listed as in a materialized working
//! copy, from the daemon's record of them, and why from the repository where the record
//! has none and the daemon was not told the repository keeps none. The answer is read where
//! it came, and the paths are shown from the folders between the working copy's and the
//! caller's, looked at once: a status of many conflicts stays quick.
//!
//! **Regions**: the folder of a region the user doesn't read is left out of the working copy
//! (see [`access`](crate::access)), and of the head's tree the status compares it with:
//! nothing of it is ever said removed. A file the user puts there is said added, and
//! `restricted`; a change in a region the user doesn't write names the region, as a commit
//! of it is refused.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::path::{Component, Path, PathBuf};

use buffa::MessageView as _;
use serde::{Serialize, Serializer};
use urd_engine::{RegionAccess, RepoApi as _};
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_types::changeset::FileKind;
use urd_types::conflict::{OURS_SUFFIX, THEIRS_SUFFIX};
use urd_types::hash::Hash;
use urd_types::id::{ChangesetId, ConflictId, ContentId};
use urd_types::path::{PathError, RepoPath};
use urd_wc::{Change, FileState, Problem, ProblemKind};

use crate::cli::StatusArgs;
use crate::conflicts;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::mounted::{self, Mounted};
use crate::output::{Answer, Document};
use crate::repo::{self, for_person};
use crate::repository::Location;
use crate::url::RepoUrl;

/// The answer of `urd status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The head of the workspace that the working copy was compared with; `None` in a
    /// repository without history.
    #[serde(serialize_with = "optional_id")]
    pub head: Option<ChangesetId>,
    /// The files that differ from the head's tree, in the order of paths.
    pub changes: Vec<ChangeEntry>,
    /// What can't be tracked, in the order of paths.
    pub problems: Vec<ProblemEntry>,
    /// The paths the head holds conflicts at, in the order of paths, listed apart from the
    /// changes: what the working copy holds there, and its side files, are in none of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<HeldEntry>,
    /// Of a virtual working copy: the token of this answer, for a later `--since`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// With `--since`: whether the daemon knew every change since the token; when not,
    /// `changes` holds every file that differs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete: Option<bool>,
    /// The answer for a person: one line per change, then one per problem.
    #[serde(skip)]
    pub text: String,
}

/// A conflicted path of the working copy, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HeldEntry {
    /// Its path in the repository.
    pub path: String,
    /// The id of its conflict object, written as its text.
    #[serde(serialize_with = "id_text")]
    pub conflict: ConflictId,
    /// How the sides clash: `both-changed`, `added-twice`, `changed-and-removed`,
    /// `kind-changed`, `binary`, `too-large`, `time-limit` or `needs-command`.
    pub kind: &'static str,
    /// What the working copy wrote: `markers` (one file, both sides between conflict
    /// markers) or `sides` (`PATH.~ours` and `PATH.~theirs` beside the path, nothing at it).
    pub form: &'static str,
    /// `unresolved` while the markers, or the side files, are there; `resolved` once they
    /// are gone, for `urd resolve` to take what the path holds.
    pub state: &'static str,
    /// Why the other side changed the path, as the sync that held the conflict answered
    /// (see [`conflicts`]): left out where it is not known.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<conflicts::WhyEntry>,
}

impl HeldEntry {
    /// The entry of `held`.
    pub fn of(held: &conflicts::Held) -> Self {
        Self {
            path: held.path.as_str().to_owned(),
            conflict: held.shown.conflict,
            kind: held.shown.kind.word(),
            form: held.shown.form.word(),
            state: held.state.word(),
            why: held
                .shown
                .why
                .iter()
                .map(conflicts::WhyEntry::from_why)
                .collect(),
        }
    }

    /// Its lines for a person, the path as `shown`: the conflict, then why the other side
    /// changed it.
    fn line(&self, shown: &Path) -> String {
        let mut line = String::new();
        self.write_lines(&mut line, &shown.to_string_lossy());
        line
    }

    /// Writes its lines for a person into `out`, the path as `shown`: as
    /// [`line`](Self::line) gives them.
    fn write_lines(&self, out: &mut String, shown: &str) {
        out.push(if self.state == "resolved" { 'R' } else { 'C' });
        out.push_str("  ");
        out.push_str(shown);
        out.push_str("  (conflict, ");
        match (self.state, self.form) {
            ("resolved", _) => out.push_str("resolved: `urd resolve` takes it"),
            (_, "sides") => {
                out.push_str(self.kind);
                out.push_str(": its sides beside it, .~ours and .~theirs");
            }
            _ => {
                out.push_str(self.kind);
                out.push_str(": between markers in the file");
            }
        }
        out.push_str(")\n");
        for why in &self.why {
            out.push_str("     theirs changed it in ");
            out.push_str(why.changeset.get(..12).unwrap_or(&why.changeset));
            out.push_str(", by ");
            out.push_str(&why.author);
            out.push_str(": ");
            out.push_str(why.message.lines().next().unwrap_or_default());
            out.push('\n');
        }
    }
}

/// A file that differs from the base, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChangeEntry {
    /// Its path in the repository, with `/` between names.
    pub path: String,
    /// `added`, `modified` or `removed`.
    pub change: &'static str,
    /// What the base holds at the path: `None` if the file was added.
    pub was: Option<StateEntry>,
    /// What the working copy holds at the path: `None` if the file was removed.
    pub now: Option<StateEntry>,
    /// Whether the file is in a region the user doesn't read: what it holds is not shown,
    /// and the user can't commit it. Written only when it is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool,
    /// Of a status: the region the file is in that the user doesn't write, if any, which a
    /// commit of the change is refused for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// What a file holds, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StateEntry {
    /// The id of its content.
    pub content: String,
    /// The size of its content, in bytes.
    pub size: u64,
    /// `regular`, `executable` or `symlink`.
    pub kind: &'static str,
}

/// An entry that can't be tracked, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProblemEntry {
    /// Its path in the repository, with `/` between names; what of its name is not UTF-8
    /// is written as U+FFFD.
    pub path: String,
    /// Whether `path` is its name exactly: `false` if the name is not UTF-8.
    pub exact: bool,
    /// What is wrong, as a word: `not-utf8`, `invalid-name`, `special`,
    /// `link-target-not-utf8`, `too-large`, `busy`, `ignore-not-utf8`, `ignore-too-large`,
    /// `nested-repository` (a directory that holds a repository of its own, which nothing
    /// leaves out: not looked into).
    pub problem: &'static str,
    /// Of `too-large` and `ignore-too-large`: the size of the file, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Of `invalid-name`: why the name or its path can't be in a repository, as a word:
    /// `empty`, `too-long`, `empty-name`, `dot-name`, `nul`, `slash`, `name-too-long`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[expect(
    clippy::ref_option,
    reason = "serde gives a reference to the field, which is an `Option`"
)]
fn optional_id<S: Serializer>(id: &Option<ChangesetId>, serializer: S) -> Result<S::Ok, S::Error> {
    match id {
        Some(id) => serializer.collect_str(id),
        None => serializer.serialize_none(),
    }
}

/// Writes the id `id` as its text.
fn id_text<S: Serializer>(id: &ConflictId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

impl Document for Status {
    const SCHEMA: &'static str = "urd.status.v1";
}

impl Answer for Status {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        out.write_all(self.text.as_bytes())
    }
}

/// Runs `urd status`, of the files that changed since `args.since` if given.
///
/// # Errors
///
/// `not-a-repository` if there is none; the failures of opening it
/// ([`repo::open_reading`]); `io` if a file or a directory of the working copy can't be read.
/// In a virtual working copy, `no-daemon` if its daemon does not run, and the daemon's
/// failures; elsewhere, `usage` with `--since`.
pub async fn run<E: Env>(args: &StatusArgs, context: &mut Context<E>) -> Result<Status, Failure> {
    if let Some(mounted) = context.mounted().await? {
        return of_mounted(context, &mounted, args.since.as_deref()).await;
    }
    if args.since.is_some() {
        return Err(Failure::new(
            "--since works in a virtual working copy only",
            Some("run `urd status` without it".to_owned()),
            Details::Usage {
                problem: "invalid-value",
                argument: Some("--since".to_owned()),
                value: args.since.clone(),
                suggestions: Vec::new(),
            },
        ));
    }
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let mut scanned = repo::scan(&env, &repo.engine, &location, &rules, &mut warnings).await;
    if let Ok(scanned) = &mut scanned {
        let head = scanned.workspace.head;
        if let Err(error) = conflicts::ask_why(&mut scanned.conflicts, &repo.engine, head).await {
            warnings.push(format!(
                "why the other side changed the conflicted paths is not known: {error}"
            ));
        }
    }
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    let scanned = scanned?;
    let held = conflicts::states(
        &env,
        &location,
        &scanned.conflicts,
        &scanned.status.changes,
        rules.makes_links(),
    )
    .await?;
    Ok(answer(&scanned, &held, &location, context.cwd()))
}

/// The answer of the status `scanned`, whose conflicts stand as `held`, in the working copy
/// at `location`, for a call in `cwd`.
pub(crate) fn answer(
    scanned: &repo::Scanned,
    held: &[conflicts::Held],
    location: &Location,
    cwd: &Path,
) -> Status {
    let status = &scanned.status;
    let changes: Vec<&Change> = status
        .changes
        .iter()
        .filter(|change| scanned.conflicts.holds(change.path()).is_none())
        .collect();
    let entries: Vec<ChangeEntry> = changes
        .iter()
        .map(|change| in_regions(change_entry(change), change.path(), &scanned.access))
        .collect();
    let mut lines: Vec<String> = changes
        .iter()
        .zip(&entries)
        .map(|(change, entry)| {
            let letter = match change {
                Change::Added { .. } => 'A',
                Change::Modified { .. } => 'M',
                Change::Removed { .. } => 'D',
            };
            let path = for_person(cwd, &system_path(&location.top, change.path()));
            let region = match (&entry.region, entry.restricted) {
                (Some(region), true) => format!("  (restricted: region {region}, not read)"),
                (Some(region), false) => format!("  (region {region}, not written)"),
                (None, _) => String::new(),
            };
            format!("{letter}  {}{region}\n", path.display())
        })
        .collect();
    lines.extend(
        status
            .problems
            .iter()
            .map(|problem| problem_line(problem, location, cwd)),
    );
    let held: Vec<HeldEntry> = held.iter().map(HeldEntry::of).collect();
    for (entry, path) in held.iter().zip(scanned.conflicts.held.keys()) {
        lines.push(entry.line(&for_person(cwd, &system_path(&location.top, path))));
    }
    let text = if lines.is_empty() {
        "no changes\n".to_owned()
    } else {
        lines.concat()
    };
    Status {
        head: scanned.workspace.head,
        changes: entries,
        problems: status.problems.iter().map(problem_entry).collect(),
        conflicts: held,
        token: None,
        complete: None,
        text,
    }
}

/// The status of the virtual working copy `mounted`, as its daemon gives it: of the files
/// that changed since `since` if given. The repository is asked why the other side changed
/// a conflicted path only where the daemon knows none and was not told it keeps none.
///
/// # Errors
///
/// `no-daemon` if its daemon does not run; the daemon's failures.
async fn of_mounted<E: Env>(
    context: &mut Context<E>,
    mounted: &Mounted,
    since: Option<&str>,
) -> Result<Status, Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let mut answered = control
        .read_status(&mounted.workspace, since, |answer| {
            Answered::of(answer, &location)
        })
        .await
        .map_err(|error| repo::engine_failure(&error, &location))??;
    if answered.unknown_why
        && let Some(head) = answered.head
        && let Err(error) = ask_mounted_why(context, mounted, head, &mut answered.conflicts).await
    {
        context.warn(format!(
            "why the other side changed the conflicted paths is not known: {error}"
        ));
    }
    let complete = since.map(|_| answered.complete);
    mounted_answer(answered, &location, context.cwd(), complete)
}

/// What a status of a virtual working copy takes of its daemon's answer.
struct Answered {
    /// The head.
    head: Option<ChangesetId>,
    /// Each file that differs, as the daemon said.
    changes: Vec<pn::Change>,
    /// Each conflicted path, with why where the daemon knows it.
    conflicts: Vec<HeldEntry>,
    /// Whether a conflicted path has no why, and the daemon was not told the repository
    /// keeps none.
    unknown_why: bool,
    /// The token of the answer.
    token: String,
    /// Whether the daemon knew every change since the token asked.
    complete: bool,
}

impl Answered {
    /// What the daemon's answer `answer` says of the working copy at `location`.
    fn of(
        answer: &pn::__buffa::view::StatusResponseView<'_>,
        location: &Location,
    ) -> Result<Self, Failure> {
        let head = answer
            .workspace
            .as_option()
            .map(|workspace| id_of(workspace.changeset))
            .transpose()
            .map_err(|error| bad_answer(location, &error))?
            .map(ChangesetId::from_hash);
        let conflicts = answer
            .conflicts
            .iter()
            .map(|held| held_entry(held, location))
            .collect::<Result<Vec<_>, _>>()?;
        let unknown_why = answer
            .conflicts
            .iter()
            .any(|held| held.why.is_empty() && !held.why_complete);
        let changes = answer
            .changes
            .iter()
            .map(|change| {
                change
                    .to_owned_message()
                    .map_err(|error| bad_answer(location, &error))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            head,
            changes,
            conflicts,
            unknown_why,
            token: answer.token.to_owned(),
            complete: answer.complete,
        })
    }
}

/// The answer of the status of the virtual working copy at `location` that its daemon
/// answered as `answered`, for a call in `cwd`; with whether the daemon knew every change
/// since the token asked, if one was.
fn mounted_answer(
    answered: Answered,
    location: &Location,
    cwd: &Path,
    complete: Option<bool>,
) -> Result<Status, Failure> {
    let shown = Shown::new(cwd, &location.top);
    let apart = Apart::of(&answered.conflicts, !answered.changes.is_empty());
    let mut entries = Vec::with_capacity(answered.changes.len());
    let mut text = String::new();
    let mut path_text = String::new();
    for change in &answered.changes {
        if apart.holds(&change.path) {
            continue;
        }
        let entry = mounted_change(change, location)?;
        let letter = match entry.change {
            "added" => 'A',
            "removed" => 'D',
            _ => 'M',
        };
        let path = RepoPath::new(&entry.path).map_err(|error| bad_answer(location, &error))?;
        shown.write(&mut path_text, path.as_str());
        let _ = writeln!(text, "{letter}  {path_text}");
        entries.push(entry);
    }
    for entry in &answered.conflicts {
        // A path [`held_entry`] checked.
        shown.write(&mut path_text, &entry.path);
        entry.write_lines(&mut text, &path_text);
    }
    if text.is_empty() {
        text.push_str("no changes\n");
    }
    Ok(Status {
        head: answered.head,
        changes: entries,
        problems: Vec::new(),
        conflicts: answered.conflicts,
        token: Some(answered.token),
        complete,
        text,
    })
}

/// How the paths of a working copy are shown to a person: each from the folder they are in,
/// as [`for_person`] writes it, the folders between the working copy's and theirs looked at
/// once for all.
struct Shown<'a> {
    cwd: &'a Path,
    top: &'a Path,
    /// The names of the folders from the working copy's top down to `cwd`, when `cwd` is
    /// in it: then a path is shown from them alone.
    below: Option<Vec<&'a OsStr>>,
}

impl<'a> Shown<'a> {
    /// The paths of the working copy at `top`, for a person in `cwd`.
    fn new(cwd: &'a Path, top: &'a Path) -> Self {
        let mut from = cwd.components();
        let inside = top.components().next().is_some()
            && top.components().all(|name| from.next() == Some(name));
        let below = (cfg!(unix) && inside).then(|| from.map(Component::as_os_str).collect());
        Self { cwd, top, below }
    }

    /// Writes into `out`, emptied first, the path `path` of the repository, checked as
    /// [`RepoPath::new`] checks it, as the person reads it.
    fn write(&self, out: &mut String, path: &str) {
        out.clear();
        let Some(below) = &self.below else {
            let at = path
                .split('/')
                .fold(self.top.to_path_buf(), |dir, name| dir.join(name));
            out.push_str(&for_person(self.cwd, &at).to_string_lossy());
            return;
        };
        let common = below
            .iter()
            .zip(path.split('/'))
            .take_while(|(folder, name)| **folder == OsStr::new(name))
            .count();
        let up = std::iter::repeat_n("..", below.len() - common);
        for name in up.chain(path.split('/').skip(common)) {
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(name);
        }
        if out.is_empty() {
            out.push('.');
        }
    }
}

/// The conflicted paths of a status, and the side files shown for them: what it lists apart
/// from its changes.
struct Apart<'a> {
    /// The conflicted paths.
    paths: std::collections::BTreeSet<&'a str>,
    /// Those of them shown as their sides.
    sides: std::collections::BTreeSet<&'a str>,
}

impl<'a> Apart<'a> {
    /// The paths of `held`; none looked at unless `needed`.
    fn of(held: &'a [HeldEntry], needed: bool) -> Self {
        let held = if needed { held } else { &[] };
        Self {
            paths: held.iter().map(|entry| entry.path.as_str()).collect(),
            sides: held
                .iter()
                .filter(|entry| entry.form == "sides")
                .map(|entry| entry.path.as_str())
                .collect(),
        }
    }

    /// Whether `path` is a conflicted path, or a side file shown for one.
    fn holds(&self, path: &str) -> bool {
        self.paths.contains(path)
            || [OURS_SUFFIX, THEIRS_SUFFIX].iter().any(|suffix| {
                path.strip_suffix(suffix)
                    .is_some_and(|at| self.sides.contains(at))
            })
    }
}

/// The entry of the conflicted path `held` of a daemon's answer, for the working copy at
/// `location`.
fn held_entry(
    held: &pn::__buffa::view::HeldConflictView<'_>,
    location: &Location,
) -> Result<HeldEntry, Failure> {
    let path = RepoPath::new(held.path).map_err(|error| bad_answer(location, &error))?;
    let bad = |what: &str| bad_answer(location, &format!("{}: {what}", held.path));
    let kind = urd_wc::conflict::kind_named(held.kind).ok_or_else(|| bad("a kind it knows not"))?;
    let form = match held.form {
        "markers" => "markers",
        "sides" => "sides",
        _ => return Err(bad("a form it knows not")),
    };
    let state = match held.state {
        "unresolved" => "unresolved",
        "resolved" => "resolved",
        _ => return Err(bad("a state it knows not")),
    };
    Ok(HeldEntry {
        path: path.into_string(),
        conflict: ConflictId::from_hash(id_of(held.conflict).map_err(|error| bad(&error))?),
        kind: kind.word(),
        form,
        state,
        why: held
            .why
            .iter()
            .map(|why| conflicts::WhyEntry {
                changeset: why.changeset.to_owned(),
                change: why.change.map(str::to_owned),
                message: why.message.to_owned(),
                author: why.author.to_owned(),
                plans: why.plans.iter().map(|text| (*text).to_owned()).collect(),
            })
            .collect(),
    })
}

/// Gives each entry of `entries` that has no why the one the repository of the virtual
/// working copy `mounted` keeps with `head`, as [`conflicts::ask_why`] does for a
/// materialized one. Nothing is asked if each has one.
///
/// # Errors
///
/// Why the repository could not be asked.
async fn ask_mounted_why<E: Env>(
    context: &Context<E>,
    mounted: &Mounted,
    head: ChangesetId,
    entries: &mut [HeldEntry],
) -> Result<(), String> {
    if entries.iter().all(|entry| !entry.why.is_empty()) {
        return Ok(());
    }
    let url = RepoUrl::parse(&mounted.url).map_err(|failure| failure.to_string())?;
    let client = repo::client(context, &url)
        .await
        .map_err(|failure| failure.to_string())?;
    let kept = client
        .conflicts(head)
        .await
        .map_err(|error| error.to_string())?;
    for kept in kept {
        let entry = entries.iter_mut().find(|entry| {
            entry.why.is_empty()
                && entry.path == kept.path.as_str()
                && entry.conflict == kept.conflict
        });
        if let Some(entry) = entry {
            entry.why = kept.why.iter().map(conflicts::WhyEntry::of).collect();
        }
    }
    Ok(())
}

/// The entry of the change `change` of a daemon's answer, for the working copy at
/// `location`.
fn mounted_change(change: &pn::Change, location: &Location) -> Result<ChangeEntry, Failure> {
    let was = change.before.as_option().map(mounted_state).transpose();
    let now = change.after.as_option().map(mounted_state).transpose();
    let (was, now) = was
        .and_then(|was| Ok((was, now?)))
        .map_err(|error| bad_answer(location, &error))?;
    let word = match (&was, &now) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        (Some(_), Some(_)) => "modified",
        (None, None) => return Err(bad_answer(location, &"a change of no file")),
    };
    Ok(ChangeEntry {
        path: change.path.clone(),
        change: word,
        was,
        now,
        restricted: false,
        region: None,
    })
}

/// The entry of the file `state` of a daemon's answer; or what is wrong with it.
pub(crate) fn mounted_state(state: &pn::FileState) -> Result<StateEntry, String> {
    mounted_file(state).map(|state| state_entry(&state))
}

/// The file `state` of a daemon's answer; or what is wrong with it.
pub(crate) fn mounted_file(state: &pn::FileState) -> Result<FileState, String> {
    let kind = match state.kind {
        buffa::EnumValue::Known(pn::FileKind::FILE_KIND_REGULAR) => FileKind::Regular,
        buffa::EnumValue::Known(pn::FileKind::FILE_KIND_EXECUTABLE) => FileKind::Executable,
        buffa::EnumValue::Known(pn::FileKind::FILE_KIND_SYMLINK) => FileKind::Symlink,
        other => return Err(format!("a file of no kind it knows: {other:?}")),
    };
    Ok(FileState {
        content: ContentId::from_hash(id_of(&state.content)?),
        size: state.size,
        kind,
    })
}

/// The change `change` of a daemon's answer; or what is wrong with it.
pub(crate) fn mounted_wc_change(change: &pn::Change) -> Result<Change, String> {
    let path = RepoPath::new(&change.path).map_err(|error| error.to_string())?;
    let was = change.before.as_option().map(mounted_file).transpose()?;
    let now = change.after.as_option().map(mounted_file).transpose()?;
    match (was, now) {
        (None, Some(now)) => Ok(Change::Added { path, now }),
        (Some(was), None) => Ok(Change::Removed { path, was }),
        (Some(was), Some(now)) => Ok(Change::Modified { path, was, now }),
        (None, None) => Err("a change of no file".to_owned()),
    }
}

/// The id of 32 `bytes`.
pub(crate) fn id_of(bytes: &[u8]) -> Result<Hash, String> {
    <[u8; Hash::LEN]>::try_from(bytes)
        .map(Hash::from_bytes)
        .map_err(|_| format!("an id of {} bytes", bytes.len()))
}

/// The failure of a daemon's answer that does not read, for the working copy at
/// `location`: `why`.
pub(crate) fn bad_answer(location: &Location, why: &dyn std::fmt::Display) -> Failure {
    Failure::io(
        "the daemon gave a status that does not read",
        Some(&location.top),
        &io::Error::new(io::ErrorKind::InvalidData, why.to_string()),
    )
}

/// `entry`, of the file at `path`, with what the regions `access` say of it: whether the
/// user reads it, and the region it is in that the user doesn't write.
pub(crate) fn in_regions(
    mut entry: ChangeEntry,
    path: &RepoPath,
    access: &RegionAccess,
) -> ChangeEntry {
    if !access.is_empty() {
        entry.restricted = access.unread(path).is_some();
        entry.region = access.unwritten(path).map(|region| region.id.to_string());
    }
    entry
}

/// The path on the system of `path`, in the working copy whose top is `top`: joined name by
/// name.
pub(crate) fn system_path(top: &Path, path: &RepoPath) -> PathBuf {
    path.components()
        .fold(top.to_path_buf(), |dir, name| dir.join(name))
}

/// The line of `problem` for a person in `cwd`: `!`, two spaces, the path, a colon and
/// what is wrong.
pub(crate) fn problem_line(problem: &Problem, location: &Location, cwd: &Path) -> String {
    format!("!  {}\n", problem_text(problem, location, cwd))
}

/// What `problem` is, for a person in `cwd`: the path, a colon and what is wrong.
pub(crate) fn problem_text(problem: &Problem, location: &Location, cwd: &Path) -> String {
    let dir = match &problem.dir {
        Some(dir) => system_path(&location.top, dir),
        None => location.top.clone(),
    };
    let path = for_person(cwd, &dir.join(&problem.name));
    format!("{}: {}", path.display(), problem.kind)
}

/// The entry of `change` in a document.
pub(crate) fn change_entry(change: &Change) -> ChangeEntry {
    let word = match change {
        Change::Added { .. } => "added",
        Change::Modified { .. } => "modified",
        Change::Removed { .. } => "removed",
    };
    ChangeEntry {
        path: change.path().as_str().to_owned(),
        change: word,
        was: change.was().map(state_entry),
        now: change.now().map(state_entry),
        restricted: false,
        region: None,
    }
}

/// The entry of `state` in a document.
pub(crate) fn state_entry(state: &FileState) -> StateEntry {
    StateEntry {
        content: state.content.to_string(),
        size: state.size,
        kind: kind_word(state.kind),
    }
}

/// The word of a kind of file in a document: `regular`, `executable` or `symlink`.
pub(crate) const fn kind_word(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "regular",
        FileKind::Executable => "executable",
        FileKind::Symlink => "symlink",
    }
}

/// The entry of `problem` in a document.
pub fn problem_entry(problem: &Problem) -> ProblemEntry {
    let name: &OsStr = &problem.name;
    let mut path = String::new();
    if let Some(dir) = &problem.dir {
        path.push_str(dir.as_str());
        path.push('/');
    }
    path.push_str(&name.to_string_lossy());
    let (word, size, reason) = match problem.kind {
        ProblemKind::NotUtf8 => ("not-utf8", None, None),
        ProblemKind::InvalidName(error) => ("invalid-name", None, Some(reason(error))),
        ProblemKind::Special => ("special", None, None),
        ProblemKind::LinkTargetNotUtf8 => ("link-target-not-utf8", None, None),
        ProblemKind::TooLarge { size } => ("too-large", Some(size), None),
        ProblemKind::Busy => ("busy", None, None),
        ProblemKind::IgnoreNotUtf8 => ("ignore-not-utf8", None, None),
        ProblemKind::IgnoreTooLarge { size } => ("ignore-too-large", Some(size), None),
        ProblemKind::NestedRepository => ("nested-repository", None, None),
        // A kind of a later `urd-wc`: its words come with it.
        _ => ("other", None, None),
    };
    ProblemEntry {
        path,
        exact: name.to_str().is_some(),
        problem: word,
        size,
        reason,
    }
}

/// Why a name can't be in a repository, as a word.
fn reason(error: PathError) -> &'static str {
    match error {
        PathError::Empty => "empty",
        PathError::TooLong { .. } => "too-long",
        PathError::EmptyName { .. } => "empty-name",
        PathError::DotName { .. } => "dot-name",
        PathError::Nul { .. } => "nul",
        PathError::Slash { .. } => "slash",
        PathError::NameTooLong { .. } => "name-too-long",
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use urd_types::path::RepoPath;

    use super::{Shown, system_path};
    use crate::repo::for_person;

    #[test]
    fn a_path_is_shown_from_the_folder_of_the_call_as_for_person_shows_it() {
        let top = Path::new("/w/top");
        let cwds = [
            "/w/top",
            "/w/top/",
            "/w/top/a",
            "/w/top/a/b",
            "/w/top/./a",
            "/w/top/d/e",
            "/w/top/a/../d",
            "/w",
            "/w/topper",
            "/x/y",
            "/",
        ];
        let mut out = String::new();
        for cwd in cwds {
            let shown = Shown::new(Path::new(cwd), top);
            for path in ["a", "a/b", "a/b/c.txt", "a/bc", "d", "d/e/f"] {
                let path = RepoPath::new(path).unwrap();
                shown.write(&mut out, path.as_str());
                let expected = for_person(Path::new(cwd), &system_path(top, &path));
                assert_eq!(out, expected.to_string_lossy(), "{path} from {cwd}");
            }
        }
    }
}
