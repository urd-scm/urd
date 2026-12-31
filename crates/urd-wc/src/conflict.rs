//! The conflicts the head of a working copy holds: what a working copy shows for each, what
//! it records of them, and how a conflicted path stands once its files changed. A
//! materialized working copy and a virtual one both go by this module, so that they show
//! the same bytes and answer the same.
//!
//! **What is shown.** A conflict whose files are text is one file at its path: the merge of
//! the base and both sides, each clash between markers, the base's lines between them too
//! (see [`urd_text::held_markers`]):
//!
//! ```text
//! <<<<<<< ours
//! the lines of the work rebased
//! ||||||| base
//! the lines both started from
//! =======
//! the lines of what it was rebased onto
//! >>>>>>> theirs
//! ```
//!
//! A side that holds no file is a side of no line. The file has our side's kind, or theirs
//! where ours holds none. A conflict whose sides a working copy shows whole
//! ([`Kind::shown_whole`]: files that are not text, too large to merge, of kinds that
//! differ), or whose files are links or do not merge as text, shows nothing at its path:
//! each side that holds a file is shown beside it, whole, as `PATH.~ours` and
//! `PATH.~theirs` ([`OURS_SUFFIX`], [`THEIRS_SUFFIX`]). [`render`] decides, and gives the
//! bytes of the file of markers.
//!
//! **What is recorded.** A [`Record`]: each conflicted path the working copy shows, with its
//! conflict, its kind, the files shown ([`Form`]), and why the other side changed the path,
//! as the sync that held the conflict answered ([`Why`]). A status takes the files shown for
//! the head's, so that a conflict left as shown is no change.
//!
//! **How a path stands** ([`states`]): a path shown between markers is unresolved while its
//! file is as shown or still holds a line that opens a conflict and, after it, one that
//! closes it ([`urd_text::has_markers`]); resolved once the file is edited without them,
//! removed, or turned into a link. A path shown as its sides is unresolved while a side file
//! is there, as shown or rewritten; resolved once both are gone. [`stands`] says it without
//! copying the conflicts, and reads only a file between markers that changed, for a status
//! that answers often. A commit refuses any change at a conflicted path or at one of its side
//! files ([`Record::touched`]).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use urd_types::changeset::FileKind;
use urd_types::conflict::{Conflict, Kind, OURS_SUFFIX, THEIRS_SUFFIX};
use urd_types::id::{ConflictId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::File;

use crate::{Change, FileState};

/// A changeset of the other side that touched a conflict's path: why the other side changed
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Why {
    /// The changeset, its id written.
    pub changeset: String,
    /// Its change id, written, if it has one.
    pub change: Option<String>,
    /// Its message, cut at 4 KiB.
    pub message: String,
    /// Its author, `Name <email>`.
    pub author: String,
    /// The names of its change's attachments that are plans.
    pub plans: Vec<String>,
}

/// A conflict a working copy shows at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// The conflict object.
    pub conflict: ConflictId,
    /// How its sides clash.
    pub kind: Kind,
    /// What is shown.
    pub form: Form,
    /// Why the other side changed the path, as the sync that held the conflict in this
    /// working copy answered; none when another working copy synced.
    pub why: Vec<Why>,
}

/// What a working copy shows for a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// One file at the path, both sides between markers: the file shown.
    Markers(File),
    /// Nothing at the path; each side that holds a file beside it, whole.
    Sides {
        /// Our side's file, shown as `PATH.~ours`.
        ours: Option<File>,
        /// Their side's file, shown as `PATH.~theirs`.
        theirs: Option<File>,
    },
}

impl Form {
    /// The files shown for it, each with its path: the file at `path`, or the side files
    /// beside it.
    pub fn files(&self, path: &RepoPath) -> Vec<(RepoPath, File)> {
        self.named(path.as_str())
            .into_iter()
            .filter_map(|(name, file)| Some((RepoPath::new(name).ok()?, file)))
            .collect()
    }

    /// The files shown for it, each with its name, for a conflict named `name`: `name`
    /// itself, or the names of the side files, those that a path can hold.
    pub fn named(&self, name: &str) -> Vec<(String, File)> {
        match *self {
            Self::Markers(file) => vec![(name.to_owned(), file)],
            Self::Sides { ours, theirs } => [(ours, OURS_SUFFIX), (theirs, THEIRS_SUFFIX)]
                .into_iter()
                .filter_map(|(file, suffix)| {
                    let side = format!("{name}{suffix}");
                    // A name grown too long is no name: no side file is shown.
                    RepoPath::new(&side).ok()?;
                    Some((side, file?))
                })
                .collect(),
        }
    }

    /// The word of the form in a document: `markers` or `sides`.
    pub const fn word(&self) -> &'static str {
        match self {
            Self::Markers(_) => "markers",
            Self::Sides { .. } => "sides",
        }
    }
}

/// The path of the side file of `path` that `suffix` names: `None` if the name grew too
/// long, and no side file is shown.
pub fn side_path(path: &RepoPath, suffix: &str) -> Option<RepoPath> {
    RepoPath::new(format!("{path}{suffix}")).ok()
}

/// What a working copy shows for a conflict: the form, and the bytes of the file of
/// markers, if that is what it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The form.
    pub form: Form,
    /// The bytes of the file at the path, for [`Form::Markers`]; `None` for the sides,
    /// whose files are the sides' own.
    pub bytes: Option<Vec<u8>>,
}

/// What a working copy shows for `conflict`, as the [module documentation](self) says: the
/// contents of its files read with `read`, only where the sides may merge as text (the
/// base, ours, then theirs, each that holds a file).
///
/// # Errors
///
/// The errors of `read`.
pub async fn render<F, Fut, Er>(conflict: &Conflict, mut read: F) -> Result<Rendered, Er>
where
    F: FnMut(File) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, Er>>,
{
    let (base, ours, theirs) = (conflict.base, conflict.ours(), conflict.theirs());
    let link = [base, ours, theirs]
        .iter()
        .flatten()
        .any(|file| file.kind == FileKind::Symlink);
    if !conflict.kind.shown_whole() && !link {
        let mut sides = Vec::with_capacity(3);
        for file in [base, ours, theirs] {
            sides.push(match file {
                Some(file) => read(file).await?,
                None => Vec::new(),
            });
        }
        if let [base_bytes, ours_bytes, theirs_bytes] = sides.as_slice()
            && let Some(bytes) = urd_text::held_markers(base_bytes, ours_bytes, theirs_bytes)
        {
            let file = File {
                content: ContentId::of(&bytes),
                size: bytes.len() as u64,
                kind: ours.or(theirs).map_or(FileKind::Regular, |file| file.kind),
            };
            return Ok(Rendered {
                form: Form::Markers(file),
                bytes: Some(bytes),
            });
        }
    }
    Ok(Rendered {
        form: Form::Sides { ours, theirs },
        bytes: None,
    })
}

/// The conflicts a working copy shows, by path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// Each conflicted path, with what it shows.
    pub held: BTreeMap<RepoPath, Shown>,
}

impl Record {
    /// The conflicted path that `path` is, or whose side file it is, if any.
    pub fn holds(&self, path: &RepoPath) -> Option<&RepoPath> {
        if let Some((at, _)) = self.held.get_key_value(path) {
            return Some(at);
        }
        let text = path.as_str();
        [OURS_SUFFIX, THEIRS_SUFFIX].iter().find_map(|suffix| {
            let at = RepoPath::new(text.strip_suffix(suffix)?).ok()?;
            let (at, shown) = self.held.get_key_value(&at)?;
            matches!(shown.form, Form::Sides { .. }).then_some(at)
        })
    }

    /// The files shown for the conflicts, each at its path: what a status takes for the
    /// head's at those paths.
    pub fn files(&self) -> BTreeMap<RepoPath, File> {
        self.held
            .iter()
            .flat_map(|(path, shown)| shown.form.files(path))
            .collect()
    }

    /// The conflicted paths that `changes` touch, at the path or at a side file, in the
    /// order of paths, each once: what a commit of them refuses.
    pub fn touched(&self, changes: &[Change]) -> Vec<RepoPath> {
        let paths: BTreeSet<&RepoPath> = changes
            .iter()
            .filter_map(|change| self.holds(change.path()))
            .collect();
        paths.into_iter().cloned().collect()
    }
}

/// How a conflicted path stands in the working copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Its file holds markers, or a side file is there.
    Unresolved,
    /// Its markers are gone, or its side files: what the path holds is the resolution.
    Resolved,
}

impl State {
    /// The word of the state in a document: `unresolved` or `resolved`.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Unresolved => "unresolved",
            Self::Resolved => "resolved",
        }
    }
}

/// A conflicted path of a working copy, as a status finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// The path.
    pub path: RepoPath,
    /// What the working copy shows for it.
    pub shown: Shown,
    /// How it stands.
    pub state: State,
    /// What the working copy holds at the path: `None` for nothing.
    pub now: Option<FileState>,
}

/// How each conflict of `record` stands in a working copy whose status found `changes`
/// against the head (sorted by path, as a status gives them), the files shown for the
/// conflicts taken for the head's: in the order of paths, as the
/// [module documentation](self) says. A file at a path shown between markers that changed
/// is read with `read`, given its path and what the status found there, for its markers.
///
/// # Errors
///
/// The errors of `read`.
pub async fn states<F, Fut, Er>(
    record: &Record,
    changes: &[Change],
    mut read: F,
) -> Result<Vec<Held>, Er>
where
    F: FnMut(&RepoPath, FileState) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, Er>>,
{
    let now_at = |path: &RepoPath| {
        let at = changes
            .binary_search_by(|change| change.path().cmp(path))
            .ok()?;
        changes.get(at).map(|change| change.now().copied())
    };
    let marked = |path: &RepoPath, now: FileState| {
        let bytes = read(path, now);
        async move { Ok(urd_text::has_markers(&bytes.await?)) }
    };
    let stands = stands(record, now_at, marked).await?;
    Ok(record
        .held
        .iter()
        .zip(stands)
        .map(|((path, shown), (state, now))| Held {
            path: path.clone(),
            shown: shown.clone(),
            state,
            now,
        })
        .collect())
}

/// How each conflict of `record` stands, by the rule of [`states`], in the order of paths:
/// its state, and what the working copy holds at its path (`None` for nothing), as a status
/// needs it, the conflict not copied. `now_at` says what the working copy holds at a path
/// that changed against the head (`Some(None)` for nothing), `None` at one that did not;
/// `marked` whether the file at a path shown between markers, which changed into a file
/// that is no link, still holds markers ([`urd_text::has_markers`]), given what the status
/// found there: asked of no other path.
///
/// # Errors
///
/// The errors of `marked`.
pub async fn stands<N, F, Fut, Er>(
    record: &Record,
    now_at: N,
    mut marked: F,
) -> Result<Vec<(State, Option<FileState>)>, Er>
where
    N: Fn(&RepoPath) -> Option<Option<FileState>>,
    F: FnMut(&RepoPath, FileState) -> Fut,
    Fut: Future<Output = Result<bool, Er>>,
{
    let mut found = Vec::with_capacity(record.held.len());
    for (path, shown) in &record.held {
        found.push(match shown.form {
            Form::Markers(file) => match now_at(path) {
                None => (State::Unresolved, Some(state_of(file))),
                Some(None) => (State::Resolved, None),
                Some(Some(now)) if now.kind == FileKind::Symlink => (State::Resolved, Some(now)),
                Some(Some(now)) => {
                    let state = if marked(path, now).await? {
                        State::Unresolved
                    } else {
                        State::Resolved
                    };
                    (state, Some(now))
                }
            },
            Form::Sides { ours, theirs } => {
                // A side file is left while it is there, as shown or rewritten.
                let left = [(ours, OURS_SUFFIX), (theirs, THEIRS_SUFFIX)]
                    .into_iter()
                    .filter(|(file, _)| file.is_some())
                    .filter_map(|(_, suffix)| side_path(path, suffix))
                    .any(|side| now_at(&side).is_none_or(|now| now.is_some()));
                let state = if left {
                    State::Unresolved
                } else {
                    State::Resolved
                };
                (state, now_at(path).flatten())
            }
        });
    }
    Ok(found)
}

/// The state of a file of a tree, as a status reads it.
fn state_of(file: File) -> FileState {
    FileState {
        content: file.content,
        size: file.size,
        kind: file.kind,
    }
}

/// The kind of conflict whose word ([`Kind::word`]) is `word`, if any.
pub fn kind_named(word: &str) -> Option<Kind> {
    (0..8)
        .filter_map(Kind::from_code)
        .find(|kind| kind.word() == word)
}

/// The word of a kind of file in a document: `regular`, `executable` or `symlink`.
pub const fn file_kind_word(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "regular",
        FileKind::Executable => "executable",
        FileKind::Symlink => "symlink",
    }
}

/// The kind of file whose word ([`file_kind_word`]) is `word`, if any.
pub fn file_kind_named(word: &str) -> Option<FileKind> {
    match word {
        "regular" => Some(FileKind::Regular),
        "executable" => Some(FileKind::Executable),
        "symlink" => Some(FileKind::Symlink),
        _ => None,
    }
}
