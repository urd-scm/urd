//! The files that differ between two changesets, and what differs in each: the pieces the
//! command line's patch and a server's readable diff are both made of.
//!
//! - [`changed`]: a page of the files that differ between the trees of two changesets, as
//!   the repository compares them, reading only where they differ; the same changeset on
//!   both sides differs in nothing and is answered at once.
//! - [`content`]: the contents a tree names, which the repository must hold.
//! - [`text`]: what differs between the bytes of two sides of a file: nothing, or a side
//!   that is not text, or the hunks of the line diff of `urd-text`, with unchanged lines
//!   around each change.
//! - [`page`]: all three put together for a reader, a page of files at a time, each with
//!   its kind of change, its two sides and its hunks, held to [`Limits`] that the answer
//!   states: a file past one is named, and its hunks are left out with the reason.
//!
//! **Regions.** The contents of each side are read in the namespace of its path. A side
//! the caller may not read (the repository refuses it as in a region the caller does not
//! read) is not read: the file is named, with its sides' sizes and ids, and its hunks are
//! left out as restricted ([`Omitted::Restricted`]); the rest of the page is as it would be.
//!
//! **Text.** A side is text when [`urd_text::is_text`] takes it (no NUL byte in its first
//! 8,000 bytes) and [`urd_text::Lines`] takes its lines; an absent side is text, with no
//! line. Two sides that hold the same bytes have no hunk, whatever their kinds. A link's
//! contents are its target, as stored, and are diffed as text.
//!
//! **Conflicts.** A workspace's changeset may hold conflicts in its tree: a page names
//! each path where either side holds one ([`Page::conflicted`]), with the conflict's id;
//! a file on the other side is in the files too, as removed or added.
//!
//! **Renames and copies.** The trees know nothing of them; a changeset may record, for a
//! file it writes, the path in a parent it was copied or moved from. Compared with its
//! first parent, a file added that the changeset records so is renamed if the source is
//! gone from the changeset's tree, and copied otherwise; its hunks are then against the
//! source. The source's removal is named at its own path all the same, as the trees give
//! it. Between any other two changesets, nothing is renamed.

use std::ops::Range;

use urd_engine::{Error, FilesPage, MAX_PAGE, Refusal, RegionMap, RepoApi};
use urd_store::Namespace;
use urd_text::{Lines, Unified, is_text, unified};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_types::shard::Change;
use urd_types::tree::{Entry, File, Leaf};

use crate::paths::before;

/// How many unchanged lines a hunk shows around its changes, unless the reader says
/// otherwise: 3, as `diff -u` and git show.
pub const CONTEXT: u32 = urd_text::CONTEXT;

/// One side of a file that differs: its kind and its bytes (a link's target, for a link).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Side<'a> {
    /// What kind of file it is.
    pub kind: FileKind,
    /// What it holds.
    pub bytes: &'a [u8],
}

/// What differs between the bytes of two sides of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Text<'a> {
    /// The two sides hold the same bytes: no hunk. Their kinds may differ, or an empty
    /// file came or went.
    Same,
    /// A side is not text, or has more lines than [`Lines`] takes.
    Binary,
    /// The hunks of the line diff.
    Hunks(Unified<'a>),
}

/// What differs between `was` (`None` for a file added) and `now` (`None` for a file
/// removed), with `context` unchanged lines around each change.
pub fn text<'a>(was: Option<Side<'a>>, now: Option<Side<'a>>, context: u32) -> Text<'a> {
    let old = bytes(was);
    let new = bytes(now);
    if old == new {
        return Text::Same;
    }
    match (lines(old), lines(new)) {
        (Some(old), Some(new)) => Text::Hunks(unified(&old, &new, context)),
        _ => Text::Binary,
    }
}

/// The bytes of `side`: none for a side that is absent.
fn bytes(side: Option<Side<'_>>) -> &[u8] {
    side.map_or(&[][..], |side| side.bytes)
}

/// The lines of `bytes`, if they are text: `None` for bytes that are binary, or have more
/// lines than [`Lines`] takes.
fn lines(bytes: &[u8]) -> Option<Lines<'_>> {
    if !is_text(bytes) {
        return None;
    }
    Lines::new(bytes).ok()
}

/// A page of the files that differ between the trees of `from` (`None` for the tree of no
/// file) and `to`, of the paths after `after` if given, at most `limit`; the same changeset
/// on both sides differs in nothing, and reads no tree.
///
/// # Errors
///
/// The failures of [`RepoApi::changed_files`].
pub async fn changed<A: RepoApi>(
    api: &A,
    from: Option<ChangesetId>,
    to: ChangesetId,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<FilesPage, Error> {
    if from == Some(to) {
        return Ok(FilesPage::default());
    }
    api.changed_files(from, Some(to), after, limit).await
}

/// Why contents a tree names can't be read.
#[derive(Clone, Debug)]
pub enum ContentError {
    /// The repository failed.
    Failed(Error),
    /// The repository lacks them: it is damaged.
    Missing,
}

/// The contents `id`, which a tree names.
///
/// # Errors
///
/// [`ContentError::Missing`] if the repository lacks them; [`ContentError::Failed`] if it
/// fails.
pub async fn content<A: RepoApi>(api: &A, id: ContentId) -> Result<Vec<u8>, ContentError> {
    content_in(api, &Namespace::Public, id).await
}

/// The contents `id`, which a tree names at a path of the namespace `ns`.
///
/// # Errors
///
/// As [`content`]; [`ContentError::Failed`] with the repository's refusal if the caller
/// does not read the region of `ns`.
pub async fn content_in<A: RepoApi>(
    api: &A,
    ns: &Namespace,
    id: ContentId,
) -> Result<Vec<u8>, ContentError> {
    api.read_content_in(ns, id)
        .await
        .map_err(ContentError::Failed)?
        .ok_or(ContentError::Missing)
}

/// The limits the hunks of a page of [`page`] are held to. Past one, a file is named with
/// its sides, and its hunks are left out with the reason ([`Omitted`]).
///
/// The first file of a page is never past a limit of the page under [`LIMITS`]: a file
/// within the limits of a file fits a page alone. So a reader who starts a page at a file
/// left out for the page's sake gets its hunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most files of a page whose contents are read and compared.
    pub files: usize,
    /// The most lines of hunks of a page, over all its files: removed, added and unchanged.
    pub lines: u64,
    /// The most bytes of contents a page reads, both sides of all its files: a bound on its
    /// work, and on the bytes of its hunks.
    pub bytes: u64,
    /// The most lines of hunks of one file.
    pub file_lines: u64,
    /// The largest size, in bytes, of a side of a file whose contents are read.
    pub file_bytes: u64,
}

/// The limits a server holds a page of a diff to.
pub const LIMITS: Limits = Limits {
    files: 300,
    lines: 20_000,
    bytes: 16 << 20,
    file_lines: 10_000,
    file_bytes: 1 << 20,
};

/// Why the hunks of a file are left out of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Omitted {
    /// A side is not text.
    Binary,
    /// A side is larger than [`Limits::file_bytes`]; its contents were not read.
    TooLarge,
    /// Its hunks hold more lines than [`Limits::file_lines`].
    TooManyLines,
    /// The page has read the contents of [`Limits::files`] files. Every file after it
    /// whose sides differ is left out for the same reason, unless a side is too large.
    PageFiles,
    /// Its hunks would take the page past [`Limits::lines`]. Every file after it whose
    /// sides differ is left out for the same reason, unless a side is too large.
    PageLines,
    /// Reading its sides would take the page past [`Limits::bytes`]. Every file after it
    /// whose sides differ is left out for the same reason, unless a side is too large.
    PageBytes,
    /// A side is in a region whose contents the caller does not read: its path, sizes and
    /// ids are given, its bytes are not.
    Restricted,
}

/// What differs at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Only the new side holds the file.
    Added,
    /// Only the old side holds the file.
    Removed,
    /// Both hold it, with other contents; the kinds may differ too.
    Modified,
    /// Both hold it, with the same contents, as files of other kinds.
    ModeChanged,
    /// Added where the changeset recorded it moved from another path, which its tree no
    /// longer holds.
    Renamed,
    /// Added where the changeset recorded it copied from another path, which its tree still
    /// holds.
    Copied,
}

/// What a line of a hunk is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineKind {
    /// A line both sides hold.
    Unchanged,
    /// A line only the new side holds.
    Added,
    /// A line only the old side holds.
    Removed,
}

/// A line of a hunk.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Line {
    /// What it is.
    pub kind: LineKind,
    /// Its bytes, without the newline that ends it.
    pub bytes: Vec<u8>,
    /// Whether a newline ends it: all but maybe the last line of a file.
    pub newline: bool,
}

/// A hunk: a range of lines of each side, numbered from 0, and its lines.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hunk {
    /// The hunk's lines of the old side.
    pub before: Range<u32>,
    /// The hunk's lines of the new side.
    pub after: Range<u32>,
    /// The lines, in order.
    pub lines: Vec<Line>,
}

/// A file that differs, as a page of [`page`] gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// Its path.
    pub path: RepoPath,
    /// What differs.
    pub kind: Kind,
    /// What the old side holds there, or at [`from_path`](Self::from_path) for a file
    /// renamed or copied; `None` for a file added.
    pub before: Option<File>,
    /// What the new side holds; `None` for a file removed.
    pub after: Option<File>,
    /// Where a file renamed or copied comes from.
    pub from_path: Option<RepoPath>,
    /// Its hunks, in order: none if they are left out, or if the two sides hold the same
    /// bytes.
    pub hunks: Vec<Hunk>,
    /// Why its hunks are left out, if they are.
    pub omitted: Option<Omitted>,
    /// How many lines its hunks add.
    pub added: u32,
    /// How many lines its hunks remove.
    pub removed: u32,
}

/// The old side of a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Old {
    /// The first parent of the new side, or the tree of no file if it has none.
    FirstParent,
    /// This changeset.
    Changeset(ChangesetId),
}

/// What a page of [`page`] is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked<'a> {
    /// The old side.
    pub old: Old,
    /// The new side.
    pub new: ChangesetId,
    /// The files after this path only.
    pub after: Option<&'a RepoPath>,
    /// The most files, cut to [`MAX_PAGE`].
    pub limit: usize,
    /// How many unchanged lines each hunk shows around its changes.
    pub context: u32,
    /// The limits of the hunks.
    pub limits: Limits,
}

/// A page of the files that differ between two changesets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The old side: `None` for the tree of no file.
    pub from: Option<ChangesetId>,
    /// The new side.
    pub to: ChangesetId,
    /// The files, in the order of paths.
    pub files: Vec<FileDiff>,
    /// The paths of the page where either tree holds a conflict, in the order of paths,
    /// with what each tree holds there: never skipped. A file a conflict took the place of,
    /// or that took a conflict's, is in [`files`](Self::files) too, removed or added.
    pub conflicted: Vec<(RepoPath, Change<Leaf>)>,
    /// Whether more files follow the last one: the next page starts after its path.
    pub more: bool,
}

/// Why a page of a diff can't be made.
#[derive(Clone, Debug)]
pub enum DiffError {
    /// The repository failed, or refused the question.
    Failed(Error),
    /// A tree names contents the repository lacks: it is damaged.
    Missing {
        /// The path of the file.
        path: RepoPath,
        /// Its contents.
        content: ContentId,
    },
}

impl From<Error> for DiffError {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for DiffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "{error}"),
            Self::Missing { path, content } => write!(
                f,
                "the repository is damaged: the contents {content} of `{path}` are missing"
            ),
        }
    }
}

impl std::error::Error for DiffError {}

/// The page of the diff that `asked` says, read through `api`: the files that differ, in
/// the order of paths, each with its kind of change, its two sides and its hunks, within
/// the limits `asked` gives (see the [module documentation](self)).
///
/// # Errors
///
/// [`Error::Unknown`] if the new side, or the old one, is not known, and the other
/// failures of the repository; [`DiffError::Missing`] if a tree names contents the
/// repository lacks.
pub async fn page<A: RepoApi>(api: &A, asked: &Asked<'_>) -> Result<Page, DiffError> {
    let to = asked.new;
    let changeset = api
        .changesets(&[to])
        .await?
        .into_iter()
        .next()
        .flatten()
        .ok_or(Error::Unknown(to))?;
    let first = changeset.parents.first().copied();
    let from = match asked.old {
        Old::FirstParent => first,
        Old::Changeset(id) => Some(id),
    };
    let found = changed(api, from, to, asked.after, asked.limit.min(MAX_PAGE)).await?;
    // Renames and copies are known against the first parent only, where the changeset
    // records them.
    let copies = if from.is_some() && from == first {
        let added: Vec<&RepoPath> = found
            .files
            .iter()
            .filter(|(_, change)| matches!(change, Change::Added(_)))
            .map(|(path, _)| path)
            .collect();
        copies(api, to, &changeset, &added).await?
    } else {
        Vec::new()
    };
    // The contents of a file are in the namespace of its path.
    let regions = if found.files.is_empty() {
        RegionMap::new()
    } else {
        api.regions().await?
    };
    let mut budget = Budget::new(asked.limits);
    let mut files = Vec::with_capacity(found.files.len());
    for (path, change) in found.files {
        let mut file = match &change {
            Change::Added(after) => FileDiff::new(path, Kind::Added, None, Some(*after)),
            Change::Removed(before) => FileDiff::new(path, Kind::Removed, Some(*before), None),
            Change::Changed { before, after } => {
                let kind = if before.content == after.content {
                    Kind::ModeChanged
                } else {
                    Kind::Modified
                };
                FileDiff::new(path, kind, Some(*before), Some(*after))
            }
        };
        if let Some((_, source)) = copies.iter().find(|(at, _)| *at == file.path) {
            renamed(api, from, to, source, &mut file).await?;
        }
        compare(api, &regions, &mut file, asked.context, &mut budget).await?;
        files.push(file);
    }
    Ok(Page {
        from,
        to,
        files,
        conflicted: found.conflicted,
        more: found.more,
    })
}

impl FileDiff {
    /// The file at `path`, `kind`, with its sides and no hunk yet.
    fn new(path: RepoPath, kind: Kind, before: Option<File>, after: Option<File>) -> Self {
        Self {
            path,
            kind,
            before,
            after,
            from_path: None,
            hunks: Vec::new(),
            omitted: None,
            added: 0,
            removed: 0,
        }
    }
}

/// What a page has used of its limits.
struct Budget {
    limits: Limits,
    /// The files whose contents it read.
    files: usize,
    /// The lines of its hunks.
    lines: u64,
    /// The bytes of contents it read.
    bytes: u64,
    /// The reason the page is full, once it is: every file after gets it.
    full: Option<Omitted>,
}

impl Budget {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            files: 0,
            lines: 0,
            bytes: 0,
            full: None,
        }
    }
}

/// Makes `file`, which the changeset `to` records copied or moved from `source` in `from`,
/// renamed or copied: its old side is the source's.
///
/// # Errors
///
/// The failures of the repository.
async fn renamed<A: RepoApi>(
    api: &A,
    from: Option<ChangesetId>,
    to: ChangesetId,
    source: &RepoPath,
    file: &mut FileDiff,
) -> Result<(), Error> {
    let Some(from) = from else {
        return Ok(());
    };
    let Some(Entry::File {
        content,
        size,
        kind,
    }) = api.entry(from, source).await?
    else {
        // The source is no file of the parent: the copy says nothing that can be shown.
        return Ok(());
    };
    let gone = !matches!(api.entry(to, source).await?, Some(Entry::File { .. }));
    file.kind = if gone { Kind::Renamed } else { Kind::Copied };
    file.before = Some(File {
        content,
        size,
        kind,
    });
    file.from_path = Some(source.clone());
    Ok(())
}

/// Reads the two sides of `file`, each in the namespace of its path among `regions`, and
/// puts its hunks in it, or the reason they are left out, within what is left of `budget`.
///
/// # Errors
///
/// The failures of the repository; [`DiffError::Missing`] if it lacks a side's contents.
async fn compare<A: RepoApi>(
    api: &A,
    regions: &RegionMap,
    file: &mut FileDiff,
    context: u32,
    budget: &mut Budget,
) -> Result<(), DiffError> {
    let before = file.before;
    let after = file.after;
    if let (Some(before), Some(after)) = (before, after)
        && before.content == after.content
    {
        // The same bytes: nothing to read, no hunk.
        return Ok(());
    }
    let size = |side: Option<File>| side.map_or(0, |file| file.size);
    let limits = budget.limits;
    if size(before) > limits.file_bytes || size(after) > limits.file_bytes {
        file.omitted = Some(Omitted::TooLarge);
        return Ok(());
    }
    if let Some(full) = budget.full {
        file.omitted = Some(full);
        return Ok(());
    }
    let read = size(before).saturating_add(size(after));
    if budget.files >= limits.files {
        full(file, budget, Omitted::PageFiles);
        return Ok(());
    }
    if budget.bytes.saturating_add(read) > limits.bytes {
        full(file, budget, Omitted::PageBytes);
        return Ok(());
    }
    let was = file.from_path.as_ref().unwrap_or(&file.path);
    let (Some(old), Some(new)) = (
        side_bytes(api, regions, was, before).await?,
        side_bytes(api, regions, &file.path, after).await?,
    ) else {
        // Nothing of it is read, and nothing counts against the page.
        file.omitted = Some(Omitted::Restricted);
        return Ok(());
    };
    budget.files += 1;
    budget.bytes = budget.bytes.saturating_add(read);
    if old == new {
        return Ok(());
    }
    let (Some(old), Some(new)) = (lines(&old), lines(&new)) else {
        file.omitted = Some(Omitted::Binary);
        return Ok(());
    };
    let diff = unified(&old, &new, context);
    let count: u64 = diff
        .hunks()
        .iter()
        .map(|hunk| u64::from(hunk.before.end - hunk.before.start))
        .sum::<u64>()
        + diff.added();
    if count > limits.file_lines {
        file.omitted = Some(Omitted::TooManyLines);
        return Ok(());
    }
    if budget.lines.saturating_add(count) > limits.lines {
        full(file, budget, Omitted::PageLines);
        return Ok(());
    }
    budget.lines += count;
    file.hunks = hunks(&diff, &old, &new);
    file.added = u32::try_from(diff.added()).unwrap_or(u32::MAX);
    file.removed = u32::try_from(diff.removed()).unwrap_or(u32::MAX);
    Ok(())
}

/// Leaves out the hunks of `file` and of every file after it in the page, for `why`.
fn full(file: &mut FileDiff, budget: &mut Budget, why: Omitted) {
    budget.full = Some(why);
    file.omitted = Some(why);
}

/// The bytes of the side `side` of the file at `path`, read in the namespace of `path`
/// among `regions`: empty for a side that is absent; `None` if the repository refuses them
/// to the caller, who does not read the region.
///
/// # Errors
///
/// The other failures of the repository; [`DiffError::Missing`] if it lacks the contents.
async fn side_bytes<A: RepoApi>(
    api: &A,
    regions: &RegionMap,
    path: &RepoPath,
    side: Option<File>,
) -> Result<Option<Vec<u8>>, DiffError> {
    let Some(file) = side else {
        return Ok(Some(Vec::new()));
    };
    match content_in(api, &regions.namespace_of(path), file.content).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(ContentError::Failed(Error::Refused(Refusal::NotReader { .. }))) => Ok(None),
        Err(ContentError::Failed(error)) => Err(DiffError::Failed(error)),
        Err(ContentError::Missing) => Err(DiffError::Missing {
            path: path.clone(),
            content: file.content,
        }),
    }
}

/// The hunks of `diff`, between `old` and `new`, with their lines.
fn hunks(diff: &Unified<'_>, old: &Lines<'_>, new: &Lines<'_>) -> Vec<Hunk> {
    diff.hunks()
        .iter()
        .map(|hunk| {
            let mut lines = Vec::new();
            // The first line of the old side not taken yet.
            let mut at = hunk.before.start;
            for change in &hunk.changes {
                // The unchanged lines before the change are the same on both sides: they
                // are taken from the old one.
                for index in at..change.before.start {
                    push(&mut lines, LineKind::Unchanged, old.get(index));
                }
                for index in change.before.clone() {
                    push(&mut lines, LineKind::Removed, old.get(index));
                }
                for index in change.after.clone() {
                    push(&mut lines, LineKind::Added, new.get(index));
                }
                at = change.before.end;
            }
            for index in at..hunk.before.end {
                push(&mut lines, LineKind::Unchanged, old.get(index));
            }
            Hunk {
                before: hunk.before.clone(),
                after: hunk.after.clone(),
                lines,
            }
        })
        .collect()
}

/// Pushes `line` onto `lines` as a line of `kind`: nothing for a missing line, which a hunk
/// of the diff never asks for.
fn push(lines: &mut Vec<Line>, kind: LineKind, line: Option<&[u8]>) {
    let Some(line) = line else {
        return;
    };
    let (bytes, newline) = match line.strip_suffix(b"\n") {
        Some(bytes) => (bytes, true),
        None => (line, false),
    };
    lines.push(Line {
        kind,
        bytes: bytes.to_vec(),
        newline,
    });
}

/// The copies and moves the changeset `to`, which is `changeset`, records for the files of
/// `added`, which are in the order of paths: each path with the path it comes from, in the
/// changeset's first parent.
///
/// A list held in the changeset is read in memory. A sharded one is read from the place of
/// the first path on, as far as the last: about as many changes as `added` names, since a
/// changeset lists the files where it differs from its first parent.
///
/// # Errors
///
/// The failures of the repository.
async fn copies<A: RepoApi>(
    api: &A,
    to: ChangesetId,
    changeset: &Changeset,
    added: &[&RepoPath],
) -> Result<Vec<(RepoPath, RepoPath)>, Error> {
    let Some(&first) = changeset.parents.first() else {
        return Ok(Vec::new());
    };
    let recorded = |path: &RepoPath, change: &FileChange| match change {
        FileChange::Change {
            copy_from: Some((source, parent)),
            ..
        } if *parent == first => Some((path.clone(), source.clone())),
        _ => None,
    };
    let (Some(start), Some(last)) = (added.first(), added.last()) else {
        return Ok(Vec::new());
    };
    match &changeset.file_changes {
        FileChanges::Inline(changes) => Ok(added
            .iter()
            .filter_map(|path| changes.get(*path).and_then(|change| recorded(path, change)))
            .collect()),
        FileChanges::Sharded(_) => {
            let mut found = Vec::new();
            let mut after = before(start);
            loop {
                let page = api.file_changes(to, after.as_ref(), MAX_PAGE).await?;
                for (path, change) in &page.changes {
                    if added.binary_search(&path).is_ok()
                        && let Some(copy) = recorded(path, change)
                    {
                        found.push(copy);
                    }
                }
                match page.changes.last() {
                    Some((path, _)) if page.more && path < *last => after = Some(path.clone()),
                    _ => return Ok(found),
                }
            }
        }
    }
}
