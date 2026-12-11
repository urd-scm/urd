//! What changed between a git commit's tree and its first parent's.
//!
//! A changeset says what changed against its first parent, file by file, in the order of
//! paths. [`changes`] gives that from two trees of git, reading them through a
//! [`ObjectReader`]: it walks both at once, directory by directory, and **opens only the
//! trees whose ids differ**. Two equal ids hold equal trees, to any depth, so an unchanged
//! directory is never read, however large; a blob is never read at all.
//!
//! # What it gives
//!
//! A stream of [`Change`]s, in **Urd's order of paths**: component by component, each
//! compared bytewise (a path's bytes compared with `/` read as 0). That is not git's order
//! of a tree, where a directory sorts as if its name ended with `/`: `a.b` comes before the
//! directory `a` in git, after everything in `a/` here. So the entries of each tree read are
//! sorted again by name.
//!
//! - [`Change::File`]: a file of Urd's tree added, changed (its content, its kind or both)
//!   or removed, with its blob id and kind on each side.
//! - [`Change::Outside`]: an entry of git's tree that Urd's tree does not hold, put or
//!   removed: a gitlink (a submodule), an entry whose mode means nothing git knows (git
//!   reads it as a gitlink), an empty directory, and, with the configuration that keeps
//!   going, an entry whose name or path Urd can't hold, as one entry even for a directory.
//! - [`Change::Mode`]: an entry of Urd's tree whose mode git wrote otherwise than
//!   canonically (`100664`, `040000`), with its text, or its return to the canonical mode.
//! - [`Change::Broken`]: with the configuration that keeps going, what was wrong in a tree
//!   git calls broken, and so what was left out.
//!
//! Each of the first three is a sequence of its own, in Urd's order of paths, each path at
//! most once: the file changes of a changeset, and the two lists a changeset imported from
//! git keeps in its `extra` (see [`convert`](crate::convert)).
//!
//! # Files and directories
//!
//! The changes follow the rules of changesets: no change below a path that is written.
//!
//! - A directory removed is the removal of each file below it.
//! - A file that becomes a directory is removed, then each file of the directory added.
//! - A directory that becomes a file is that file written, and nothing more for Urd's
//!   files: writing a path removes what was below it. The directory is still read, for
//!   what it held outside Urd's tree and for its modes, whose removals are always said.
//!
//! # Trees git calls broken
//!
//! A tree whose entries are out of git's order, that holds a name twice, an empty name or
//! a name with a `/`, or whose bytes do not read as a tree to their end, is one git refuses.
//! By default such a tree fails the walk ([`ChangesError::Broken`]). With the configuration
//! that keeps going, it is read as well as it can be: the entries are sorted again, the
//! first entry of a name is kept and the others left out, so are an empty name and a name
//! with a `/`, and the entries before bytes that do not read are kept. Each is said as a
//! [`Change::Broken`].
//!
//! Only the commit's own tree is checked so. The first parent's is read as the
//! configuration that keeps going reads it, without failing or saying anything: what it
//! held is what the first parent's conversion found, and its conversion said it.
//!
//! # Trees kept from one commit to the next
//!
//! Commits are converted parents first, and a commit's tree is most often the first
//! parent's of the commit converted next: each directory a commit changes would be read
//! twice, once as the commit's own, once as its child's first parent's. [`Trees`] keeps the
//! trees read, checked and sorted, up to a number of bytes, and the walk takes a tree from
//! there before it reads it. On the history of git itself, that is half of what is read.
//! What is kept changes what is read, never what is found.
//!
//! # Names Urd can't hold
//!
//! A name that is not UTF-8, longer than a name of Urd may be, `.` or `..`, or a path
//! longer than a path of Urd may be, can't be in Urd's tree. By default it fails the walk
//! ([`ChangesError::Name`]); with the configuration that keeps going, the entry is kept
//! outside Urd's tree, a directory whole.

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_git::oid::{Kind, Oid};
use urd_git::tree::{self, Entry, EntryKind, Irregularity, TreeError};
use urd_types::changeset::FileKind;
use urd_types::path::{Name, PathError, RepoPath};

use crate::config::Config;
use crate::error::Error;
use crate::source::ObjectReader;

/// The largest tree read, in bytes: a directory of millions of entries.
pub const TREE_LIMIT: u64 = 256 << 20;

/// The changes from the tree `old` (none for a root commit) to the tree `new`, read with
/// `reader` unless `trees` holds them, under `config`. See the [module
/// documentation](self).
///
/// Nothing is read before the first call of [`next`](Iterator::next).
pub fn changes<'r, R: ObjectReader>(
    reader: &'r mut R,
    trees: &'r mut Trees,
    old: Option<Oid>,
    new: Oid,
    config: Config,
) -> Changes<'r, R> {
    Changes {
        reader,
        trees,
        keep_going: config.keep_going,
        start: Some((old, new)),
        stack: Vec::new(),
        queue: VecDeque::new(),
        done: false,
    }
}

/// Trees read for earlier commits, kept to be walked again.
///
/// A commit's tree is most often the first parent's of the commit converted next, so each
/// directory a commit changes would be read twice: as the commit's own, then as its
/// child's first parent's. Kept here, it is read, checked and sorted once. What is kept is
/// at most the number of bytes given: the trees used longest ago go first. Holding nothing
/// ([`Trees::none`]) changes what is read, never what is found.
///
/// A clone shares what is kept with the trees it was cloned from, so that readers on
/// several threads find the trees any of them read.
#[derive(Clone, Debug, Default)]
pub struct Trees {
    kept: Arc<Mutex<Kept>>,
}

/// What [`Trees`] keep.
#[derive(Debug, Default)]
struct Kept {
    /// The most bytes held.
    limit: usize,
    /// The bytes held.
    held: usize,
    /// The time of the last use, counted in uses.
    clock: u64,
    /// The trees, each with the time it was last used.
    listings: BTreeMap<Oid, (u64, Arc<Listing>)>,
    /// The trees by the time they were last used.
    ages: BTreeMap<u64, Oid>,
}

impl Trees {
    /// Trees that hold at most `limit` bytes: the trees' own bytes, and their entries as
    /// they are sorted again.
    pub fn new(limit: usize) -> Self {
        Self {
            kept: Arc::new(Mutex::new(Kept {
                limit,
                ..Kept::default()
            })),
        }
    }

    /// Trees that hold nothing: every tree is read each time it is needed.
    pub fn none() -> Self {
        Self::new(0)
    }

    /// The bytes held now.
    pub fn held(&self) -> usize {
        self.lock().held
    }

    fn lock(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The tree `id`, if it is held; it is then the one used last.
    fn get(&mut self, id: Oid) -> Option<Arc<Listing>> {
        let mut kept = self.lock();
        let kept = &mut *kept;
        let (age, listing) = kept.listings.get_mut(&id)?;
        kept.ages.remove(age);
        kept.clock += 1;
        *age = kept.clock;
        kept.ages.insert(kept.clock, id);
        Some(Arc::clone(listing))
    }

    /// Keeps the tree `id`, and lets go of those used longest ago until what is held fits.
    fn put(&mut self, id: Oid, listing: &Arc<Listing>) {
        let mut kept = self.lock();
        let kept = &mut *kept;
        let size = listing.size();
        if size > kept.limit || kept.listings.contains_key(&id) {
            return;
        }
        kept.clock += 1;
        kept.listings.insert(id, (kept.clock, Arc::clone(listing)));
        kept.ages.insert(kept.clock, id);
        kept.held += size;
        while kept.held > kept.limit {
            let Some((_, oldest)) = kept.ages.pop_first() else {
                break;
            };
            if let Some((_, gone)) = kept.listings.remove(&oldest) {
                kept.held -= gone.size();
            }
        }
    }
}

/// One change of a tree against its first parent's. See the [module
/// documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A file of Urd's tree, added, changed or removed.
    File {
        /// Its path.
        path: RepoPath,
        /// What it was in the first parent's tree; `None` if it was not a file of Urd's
        /// tree there.
        old: Option<Blob>,
        /// What it is now; `None` if it is removed.
        new: Option<Blob>,
    },
    /// An entry of git's tree that Urd's tree does not hold, put or removed.
    Outside {
        /// The path's bytes from the root, its names separated by `/`.
        path: Vec<u8>,
        /// What the entry now is; `None` if it is removed.
        now: Option<Outside>,
    },
    /// An entry of Urd's tree whose mode git wrote otherwise than canonically.
    Mode {
        /// Its path.
        path: RepoPath,
        /// The mode's text as git wrote it; `None` when the entry goes back to the
        /// canonical mode or leaves the tree.
        now: Option<String>,
    },
    /// What was wrong in a tree git calls broken, read by the configuration that keeps
    /// going.
    Broken(Broken),
}

/// A file of Urd's tree, as git has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Blob {
    /// The id of its blob.
    pub id: Oid,
    /// Its kind.
    pub kind: FileKind,
}

/// An entry kept outside Urd's tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outside {
    /// Its mode, as git wrote it: `160000` for a gitlink, `40000` for a whole directory.
    pub mode: String,
    /// Its id: a commit's for a gitlink, a tree's or a blob's otherwise.
    pub id: Oid,
}

/// Something in a tree that git calls broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broken {
    /// The path of the tree: empty for the root.
    pub path: Vec<u8>,
    /// The tree.
    pub tree: Oid,
    /// What is wrong with it.
    pub what: Breakage,
}

/// What is wrong in a tree git calls broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Breakage {
    /// An entry out of git's order, with the name of an earlier one, with an empty name or
    /// a name with a `/`: the entry's name, and what `urd-git` says of it.
    Entry {
        /// The entry's name.
        name: Vec<u8>,
        /// What is wrong with it.
        irregularity: Irregularity,
    },
    /// The bytes do not read as a tree past an entry.
    Unreadable(TreeError),
}

/// Why a name can't be in Urd's tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unholdable {
    /// The name is not UTF-8.
    NotUtf8,
    /// The name or the path breaks a rule of Urd's paths.
    Path(PathError),
}

/// Why the changes of a tree can't be given.
#[derive(Debug)]
#[non_exhaustive]
pub enum ChangesError {
    /// The repository could not be read.
    Read(Error),
    /// A tree is not in the repository.
    Missing {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
    },
    /// An entry of a tree that names a tree names something else.
    NotATree {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
        /// What it is.
        kind: Kind,
    },
    /// A tree larger than [`TREE_LIMIT`].
    TooLarge {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
        /// Its size, in bytes.
        size: u64,
    },
    /// A tree git calls broken, by default.
    Broken(Broken),
    /// A name Urd can't hold, by default.
    Name {
        /// The path of the entry.
        path: Vec<u8>,
        /// Why it can't be held.
        why: Unholdable,
    },
}

/// The path `path`, for a message: its bytes, escaped where they are not printable ASCII.
pub(crate) struct Shown<'a>(pub(crate) &'a [u8]);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("the root")
        } else {
            write!(f, "`{}`", self.0.escape_ascii())
        }
    }
}

impl fmt::Display for Breakage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entry { name, irregularity } => {
                write!(f, "{irregularity} (`{}`)", name.escape_ascii())
            }
            Self::Unreadable(error) => write!(f, "{error}"),
        }
    }
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the tree {} at {} is broken: {}",
            self.tree,
            Shown(&self.path),
            self.what
        )
    }
}

impl fmt::Display for Unholdable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUtf8 => f.write_str("the name is not UTF-8"),
            Self::Path(error) => write!(f, "{error}"),
        }
    }
}

impl fmt::Display for ChangesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "{error}"),
            Self::Missing { path, id } => {
                write!(
                    f,
                    "the tree {id} at {} is not in the repository",
                    Shown(path)
                )
            }
            Self::NotATree { path, id, kind } => {
                write!(f, "{id} at {} is a {kind}, not a tree", Shown(path))
            }
            Self::TooLarge { path, id, size } => write!(
                f,
                "the tree {id} at {} has {size} bytes, more than {TREE_LIMIT}",
                Shown(path)
            ),
            Self::Broken(broken) => write!(f, "{broken}"),
            Self::Name { path, why } => {
                write!(f, "Urd can't hold the path {}: {why}", Shown(path))
            }
        }
    }
}

impl std::error::Error for ChangesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            _ => None,
        }
    }
}

/// The changes of a tree, read one directory at a time: see [`changes`].
///
/// It holds the two trees of each directory on the way from the root to the current one,
/// and the changes of one entry, and what its [`Trees`] keep: what it holds does not grow
/// with the number of files.
pub struct Changes<'r, R> {
    reader: &'r mut R,
    trees: &'r mut Trees,
    keep_going: bool,
    /// The two trees of the root, until they are read.
    start: Option<(Option<Oid>, Oid)>,
    /// The directories being walked, the root first.
    stack: Vec<Frame>,
    /// Changes found and not given yet.
    queue: VecDeque<Change>,
    /// Whether the walk ended, at its end or at an error.
    done: bool,
}

/// The id of the empty tree, which git's tree holds and Urd's can't.
const EMPTY_TREE: Oid = Oid::from_sha1([
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
]);

/// A directory being walked: its two trees, each sorted by name, merged as they are taken.
struct Frame {
    /// Its path; `None` for the root.
    path: Option<RepoPath>,
    /// Whether Urd's files below it change: not below a path that becomes a file.
    files: bool,
    /// The first parent's tree, and how many of its entries were taken.
    old: (Arc<Listing>, usize),
    /// The commit's tree, and how many of its entries were taken.
    new: (Arc<Listing>, usize),
}

/// The entries of one tree, sorted by name, with what git calls broken in it left out and
/// said apart.
#[derive(Debug, Default)]
struct Listing {
    bytes: Vec<u8>,
    entries: Vec<Raw>,
    /// What is broken in the tree, in the order `urd-git` says it.
    broken: Vec<Breakage>,
}

impl Listing {
    /// What the listing holds, in bytes.
    fn size(&self) -> usize {
        self.bytes.len() + self.entries.len() * size_of::<Raw>()
    }
}

/// An entry of a tree, as offsets in its bytes.
#[derive(Clone, Copy, Debug)]
struct Raw {
    /// Where its mode starts.
    start: usize,
    /// Where its mode ends, at the space before its name.
    mode_end: usize,
    /// Where its name ends, at the NUL before its id.
    name_end: usize,
    oid: Oid,
}

impl Raw {
    fn mode<'b>(&self, bytes: &'b [u8]) -> &'b [u8] {
        bytes.get(self.start..self.mode_end).unwrap_or_default()
    }

    fn name<'b>(&self, bytes: &'b [u8]) -> &'b [u8] {
        bytes
            .get(self.mode_end + 1..self.name_end)
            .unwrap_or_default()
    }
}

/// What an entry is, for Urd.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Class {
    /// A directory of Urd's tree, and the text of its mode if git wrote it otherwise.
    Dir { id: Oid, odd: Option<String> },
    /// A file of Urd's tree, and the text of its mode if git wrote it otherwise.
    File { blob: Blob, odd: Option<String> },
    /// An entry kept outside Urd's tree.
    Outside(Outside),
}

impl Class {
    fn file(&self) -> Option<Blob> {
        match self {
            Self::File { blob, .. } => Some(*blob),
            _ => None,
        }
    }

    fn dir(&self) -> Option<Oid> {
        match self {
            Self::Dir { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn outside(&self) -> Option<&Outside> {
        match self {
            Self::Outside(outside) => Some(outside),
            _ => None,
        }
    }

    fn odd(&self) -> Option<&String> {
        match self {
            Self::Dir { odd, .. } | Self::File { odd, .. } => odd.as_ref(),
            Self::Outside(_) => None,
        }
    }
}

/// The text of a mode: octal digits.
fn text(mode: &[u8]) -> String {
    mode.iter().copied().map(char::from).collect()
}

/// What the entry of mode `mode` and id `id` at `path` is, for Urd. `Err` if it would be
/// in Urd's tree, and Urd can't hold its path.
fn classify(
    mode: &[u8],
    id: Oid,
    path: &Result<RepoPath, Unholdable>,
) -> Result<Class, Unholdable> {
    let entry = Entry::new(mode, b"", id).ok();
    let kind = entry.and_then(|entry| entry.mode().kind());
    let odd = || {
        entry
            .filter(|entry| !entry.mode().is_canonical())
            .map(|_| text(mode))
    };
    let kind = match kind {
        Some(EntryKind::Directory) if id != EMPTY_TREE => None,
        Some(EntryKind::File) => Some(FileKind::Regular),
        Some(EntryKind::Executable) => Some(FileKind::Executable),
        Some(EntryKind::Symlink) => Some(FileKind::Symlink),
        // A gitlink; a mode git does not know, which it reads as one; an empty directory.
        _ => {
            return Ok(Class::Outside(Outside {
                mode: text(mode),
                id,
            }));
        }
    };
    if let Err(why) = path {
        return Err(*why);
    }
    Ok(match kind {
        None => Class::Dir { id, odd: odd() },
        Some(kind) => Class::File {
            blob: Blob { id, kind },
            odd: odd(),
        },
    })
}

/// The path of the entry `name` in the directory `parent`, if Urd can hold it.
fn child(parent: Option<&RepoPath>, name: &[u8]) -> Result<RepoPath, Unholdable> {
    let name = std::str::from_utf8(name).map_err(|_| Unholdable::NotUtf8)?;
    let name = Name::new(name).map_err(Unholdable::Path)?;
    match parent {
        None => Ok(RepoPath::from(name)),
        Some(parent) => parent.join(&name).map_err(Unholdable::Path),
    }
}

/// The bytes of the path of the entry `name` in the directory `parent`.
fn child_bytes(parent: Option<&RepoPath>, name: &[u8]) -> Vec<u8> {
    match parent {
        None => name.to_vec(),
        Some(parent) => {
            let parent = parent.as_str().as_bytes();
            let mut path = Vec::with_capacity(parent.len() + 1 + name.len());
            path.extend_from_slice(parent);
            path.push(b'/');
            path.extend_from_slice(name);
            path
        }
    }
}

/// The bytes of the path `path`; empty for the root.
fn path_bytes(path: Option<&RepoPath>) -> Vec<u8> {
    path.map_or_else(Vec::new, |path| path.as_str().as_bytes().to_vec())
}

/// Whether the mode `mode` is a directory's, as git's order sees it.
fn is_dir(mode: &[u8]) -> bool {
    Entry::new(mode, b"", EMPTY_TREE).is_ok_and(|entry| entry.is_dir())
}

/// The entries of the tree whose bytes are `bytes`, sorted by name, with what git calls
/// broken in it left out, and said.
fn list(bytes: Vec<u8>) -> Listing {
    let mut entries = Vec::new();
    let mut unreadable = None;
    let mut start = 0;
    for entry in tree::entries(&bytes) {
        match entry {
            Ok(entry) => {
                let mode_end = start + entry.mode().as_bytes().len();
                let name_end = mode_end + 1 + entry.name().len();
                entries.push(Raw {
                    start,
                    mode_end,
                    name_end,
                    oid: entry.oid(),
                });
                start = name_end + 1 + entry.oid().as_bytes().len();
            }
            Err(error) => unreadable = Some(error),
        }
    }
    // What git refuses: out of order, a name twice, an empty name, a name with a `/`. The
    // first is seen in the order of the bytes, the second once sorted by name.
    let mut broken = unreadable.is_some();
    for (at, raw) in entries.iter().enumerate() {
        let name = raw.name(&bytes);
        if name.is_empty() || name.contains(&b'/') {
            broken = true;
        }
        if let Some(before) = at.checked_sub(1).and_then(|at| entries.get(at)) {
            let before_name = before.name(&bytes);
            // Git's order is the order of the bytes, but where one name starts the other.
            // Two equal names are a name twice, seen below.
            let ordered = if name.starts_with(before_name) || before_name.starts_with(name) {
                before_name == name
                    || tree::compare(
                        before_name,
                        is_dir(before.mode(&bytes)),
                        name,
                        is_dir(raw.mode(&bytes)),
                    ) == Ordering::Less
            } else {
                before_name < name
            };
            broken |= !ordered;
        }
    }
    // Sorted by name, the first of a name first.
    entries.sort_by(|a, b| a.name(&bytes).cmp(b.name(&bytes)));
    if entries
        .windows(2)
        .any(|pair| pair[0].name(&bytes) == pair[1].name(&bytes))
    {
        broken = true;
    }
    let mut found = Vec::new();
    if broken {
        found = breakages(&bytes, unreadable);
        let mut previous: Option<Vec<u8>> = None;
        entries.retain(|raw| {
            let name = raw.name(&bytes);
            let keep =
                !name.is_empty() && !name.contains(&b'/') && previous.as_deref() != Some(name);
            previous = Some(name.to_vec());
            keep
        });
    }
    Listing {
        bytes,
        entries,
        broken: found,
    }
}

/// What git calls broken in the tree whose bytes are `bytes`: what `urd-git` says of its
/// entries that git refuses, in their order, then the bytes that do not read.
fn breakages(bytes: &[u8], unreadable: Option<TreeError>) -> Vec<Breakage> {
    let entries: Vec<Entry<'_>> = tree::entries(bytes).map_while(Result::ok).collect();
    let mut found: Vec<Breakage> = tree::check(&entries)
        .into_iter()
        .filter(|irregularity| {
            matches!(
                irregularity,
                Irregularity::Unordered { .. }
                    | Irregularity::Duplicate { .. }
                    | Irregularity::EmptyName { .. }
                    | Irregularity::Slash { .. }
            )
        })
        .map(|irregularity| Breakage::Entry {
            name: entries
                .get(irregularity.index())
                .map_or_else(Vec::new, |entry| entry.name().to_vec()),
            irregularity,
        })
        .collect();
    found.extend(unreadable.map(Breakage::Unreadable));
    found
}

impl Frame {
    /// The next entry of either tree, or of both when they have it, in the order of names.
    fn next_pair(&mut self) -> Option<(Option<Raw>, Option<Raw>)> {
        let (old_listing, old_at) = &mut self.old;
        let (new_listing, new_at) = &mut self.new;
        let old = old_listing.entries.get(*old_at).copied();
        let new = new_listing.entries.get(*new_at).copied();
        let order = match (old, new) {
            (None, None) => return None,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => old
                .name(&old_listing.bytes)
                .cmp(new.name(&new_listing.bytes)),
        };
        Some(match order {
            Ordering::Less => {
                *old_at += 1;
                (old, None)
            }
            Ordering::Greater => {
                *new_at += 1;
                (None, new)
            }
            Ordering::Equal => {
                *old_at += 1;
                *new_at += 1;
                (old, new)
            }
        })
    }
}

impl<R: ObjectReader> Changes<'_, R> {
    /// The trees `ids` of the directory at `path`, from the trees kept or else read, in
    /// order.
    fn trees(
        &mut self,
        path: Option<&RepoPath>,
        ids: &[Oid],
    ) -> Result<Vec<Arc<Listing>>, ChangesError> {
        let mut found: Vec<Option<Arc<Listing>>> =
            ids.iter().map(|&id| self.trees.get(id)).collect();
        let missing: Vec<Oid> = ids
            .iter()
            .zip(&found)
            .filter(|(_, held)| held.is_none())
            .map(|(&id, _)| id)
            .collect();
        if missing.is_empty() {
            return Ok(found.into_iter().flatten().collect());
        }
        let mut read: Vec<Arc<Listing>> = Vec::with_capacity(missing.len());
        for answer in self.reader.read_many(missing.iter().copied(), TREE_LIMIT) {
            let (id, object) = answer.map_err(ChangesError::Read)?;
            let path = || path_bytes(path);
            let object = object.ok_or_else(|| ChangesError::Missing { path: path(), id })?;
            if object.kind != Kind::Tree {
                return Err(ChangesError::NotATree {
                    path: path(),
                    id,
                    kind: object.kind,
                });
            }
            let bytes = object.bytes.ok_or_else(|| ChangesError::TooLarge {
                path: path(),
                id,
                size: object.size,
            })?;
            let listing = Arc::new(list(bytes));
            self.trees.put(id, &listing);
            read.push(listing);
        }
        if read.len() != missing.len() {
            return Err(ChangesError::Read(Error::Stopped));
        }
        let mut read = read.into_iter();
        for slot in &mut found {
            if slot.is_none() {
                *slot = read.next();
            }
        }
        Ok(found.into_iter().flatten().collect())
    }

    /// The trees `old` and `new` of the directory at `path`, made a frame. What is broken
    /// in `new` is said, or fails the walk by default; what is broken in `old` is not.
    fn enter(
        &mut self,
        path: Option<RepoPath>,
        files: bool,
        old: Option<Oid>,
        new: Option<Oid>,
    ) -> Result<(), ChangesError> {
        let ids: Vec<Oid> = old.into_iter().chain(new).collect();
        let mut trees = self.trees(path.as_ref(), &ids)?.into_iter();
        let mut take = |id: Option<Oid>| id.and_then(|_| trees.next()).unwrap_or_default();
        let (old_listing, new_listing) = (take(old), take(new));
        if let Some(tree) = new {
            let mut broken = new_listing.broken.iter().map(|what| Broken {
                path: path_bytes(path.as_ref()),
                tree,
                what: what.clone(),
            });
            if !self.keep_going
                && let Some(first) = broken.next()
            {
                return Err(ChangesError::Broken(first));
            }
            self.queue.extend(broken.map(Change::Broken));
        }
        self.stack.push(Frame {
            path,
            files,
            old: (old_listing, 0),
            new: (new_listing, 0),
        });
        Ok(())
    }

    /// Takes the next entry of the directory being walked, if there is one: its changes go
    /// to the queue, and its directory, if it must be walked, to the stack.
    fn step(&mut self) -> Result<(), ChangesError> {
        let Some(frame) = self.stack.last_mut() else {
            self.done = true;
            return Ok(());
        };
        let Some((old, new)) = frame.next_pair() else {
            self.stack.pop();
            return Ok(());
        };
        let (old_bytes, new_bytes) = (&frame.old.0.bytes, &frame.new.0.bytes);
        let name = match (old, new) {
            // Equal ids hold equal trees: nothing below changed.
            (Some(o), Some(n)) if o.oid == n.oid && o.mode(old_bytes) == n.mode(new_bytes) => {
                return Ok(());
            }
            (_, Some(n)) => n.name(new_bytes),
            (Some(o), None) => o.name(old_bytes),
            (None, None) => return Ok(()),
        };
        let parent = frame.path.as_ref();
        let path = child(parent, name);
        let outside = |mode: &[u8], id| {
            Class::Outside(Outside {
                mode: text(mode),
                id,
            })
        };
        // The first parent's tree as the configuration that keeps going reads it.
        let old_class = old.map(|o| {
            classify(o.mode(old_bytes), o.oid, &path)
                .unwrap_or_else(|_| outside(o.mode(old_bytes), o.oid))
        });
        let new_class = match new {
            Some(n) => Some(match classify(n.mode(new_bytes), n.oid, &path) {
                Ok(class) => class,
                Err(why) if !self.keep_going => {
                    return Err(ChangesError::Name {
                        path: child_bytes(parent, name),
                        why,
                    });
                }
                Err(_) => outside(n.mode(new_bytes), n.oid),
            }),
            None => None,
        };
        let raw_path = child_bytes(parent, name);
        let files = frame.files;

        let old_file = old_class.as_ref().and_then(Class::file);
        let new_file = new_class.as_ref().and_then(Class::file);
        if let Ok(path) = &path
            && files
            && old_file != new_file
        {
            self.queue.push_back(Change::File {
                path: path.clone(),
                old: old_file,
                new: new_file,
            });
        }
        let old_outside = old_class.as_ref().and_then(Class::outside);
        let new_outside = new_class.as_ref().and_then(Class::outside);
        if old_outside != new_outside {
            self.queue.push_back(Change::Outside {
                path: raw_path,
                now: new_outside.cloned(),
            });
        }
        let old_odd = old_class.as_ref().and_then(Class::odd);
        let new_odd = new_class.as_ref().and_then(Class::odd);
        if let Ok(path) = &path
            && old_odd != new_odd
        {
            self.queue.push_back(Change::Mode {
                path: path.clone(),
                now: new_odd.cloned(),
            });
        }
        let old_dir = old_class.as_ref().and_then(Class::dir);
        let new_dir = new_class.as_ref().and_then(Class::dir);
        if old_dir != new_dir
            && let Ok(path) = path
        {
            // Below a path that becomes a file, Urd's files go with the directory.
            let files = files && new_file.is_none();
            self.enter(Some(path), files, old_dir, new_dir)?;
        }
        Ok(())
    }
}

impl<R: ObjectReader> Iterator for Changes<'_, R> {
    type Item = Result<Change, ChangesError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(change) = self.queue.pop_front() {
                return Some(Ok(change));
            }
            if self.done {
                return None;
            }
            let stepped = match self.start.take() {
                // The same tree: nothing changed, and nothing is read.
                Some((old, new)) if old == Some(new) => {
                    self.done = true;
                    Ok(())
                }
                Some((old, new)) => self.enter(None, true, old, Some(new)),
                None => self.step(),
            };
            if let Err(error) = stepped {
                self.done = true;
                self.queue.clear();
                return Some(Err(error));
            }
        }
    }
}

impl<R: ObjectReader> std::iter::FusedIterator for Changes<'_, R> {}
