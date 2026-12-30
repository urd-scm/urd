//! The tree of a commit as the stream writes it: Urd's tree, with the entries kept outside
//! it that the stream carries, every mode canonical, and without what git refuses.
//!
//! Most of the time that is the tree the commit had, whose id the repository gives
//! ([`RepoApi::git_tree`]). When it is not (a mode written otherwise, an entry the stream
//! can't carry, a name git refuses), its id is computed here, from Urd's tree and the git
//! blob ids of its contents: each directory with nothing kept outside below it is kept by
//! its id, so that a later commit lists only the directories where it differs.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use urd_derive::Kept;
use urd_engine::{MAX_ITEMS, MAX_LISTING, RepoApi};
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{Entry as GitEntry, EntryKind, Irregularity, check, order, write};
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

use super::report::Uncarried;
use super::{ExportError, TargetHas};
use crate::pipeline::lru::Lru;

/// The id of the empty tree.
pub(crate) fn empty_tree() -> Oid {
    oid(Kind::Tree, b"").unwrap_or_else(|_| Oid::from_sha1([0; 20]))
}

/// The kind of entry of git a file of Urd is.
pub(crate) fn entry_kind(kind: FileKind) -> EntryKind {
    match kind {
        FileKind::Regular => EntryKind::File,
        FileKind::Executable => EntryKind::Executable,
        FileKind::Symlink => EntryKind::Symlink,
    }
}

/// What the mode `mode`, as git wrote it, means; `None` if it means nothing git knows.
pub(crate) fn mode_kind(mode: &[u8]) -> Option<EntryKind> {
    GitEntry::new(mode, b"x", Oid::from_sha1([1; 20]))
        .ok()?
        .mode()
        .kind()
}

/// Whether `git fast-import` refuses `name` for an entry of `kind`: an empty name, one with
/// a `/` or a NUL, `.` and `..`, `.git` as any file system sees it, a link named as the
/// file of submodules; and the null id. (A name `.git` as only macOS sees it is refused by
/// git only there: it is refused here everywhere, so that a stream reads on every system.)
pub(crate) fn refused_name(name: &[u8], kind: EntryKind, id: Oid) -> bool {
    // Every name refused holds a `.` or a `~`, or is empty, or holds a `/` or a NUL.
    if !name.is_empty()
        && !id.is_null()
        && !name.iter().any(|&b| matches!(b, b'.' | b'~' | b'/' | 0))
    {
        return false;
    }
    let Ok(entry) = GitEntry::new(kind.mode(), name, id) else {
        return true;
    };
    check(&[entry])
        .iter()
        .any(|irregularity| match irregularity {
            Irregularity::EmptyName { .. }
            | Irregularity::Slash { .. }
            | Irregularity::Dot { .. }
            | Irregularity::DotDot { .. }
            | Irregularity::DotGit { .. }
            | Irregularity::NullId { .. } => true,
            // Git refuses a link only for the file of submodules, the others it warns of.
            Irregularity::SpecialSymlink { .. } => {
                let ascii: Vec<u8> = name
                    .iter()
                    .filter(|b| b.is_ascii())
                    .map(u8::to_ascii_lowercase)
                    .collect();
                ascii.windows(6).any(|w| w == b"gitmod" || w == b"gi7eba")
            }
            _ => false,
        })
}

/// Whether `git fast-import` refuses the path `path` for an entry of `kind`: a name of it
/// refused, those above as directories.
pub(crate) fn refused_path(path: &[u8], kind: EntryKind) -> bool {
    let mut names = path.split(|&b| b == b'/').peekable();
    while let Some(name) = names.next() {
        let kind = if names.peek().is_some() {
            EntryKind::Directory
        } else {
            kind
        };
        if refused_name(name, kind, Oid::from_sha1([1; 20])) {
            return true;
        }
    }
    false
}

/// What the stream writes of an entry kept outside Urd's tree at `path`, of the mode
/// `mode` as git wrote it and the object `id`: the kind it writes, or why it does not.
/// A gitlink names a commit of another repository, which `git fast-import` takes as it
/// is; any other entry names an object the target must have.
pub(crate) fn outside_entry(
    path: &[u8],
    mode: &str,
    id: Oid,
    has: Option<&TargetHas>,
) -> Result<EntryKind, Uncarried> {
    let Some(kind) = mode_kind(mode.as_bytes()) else {
        return Err(Uncarried::UnknownMode(mode.to_owned()));
    };
    if refused_path(path, kind) || id.is_null() {
        return Err(Uncarried::Name);
    }
    match kind {
        EntryKind::Gitlink => Ok(kind),
        EntryKind::Directory if id == empty_tree() => Err(Uncarried::EmptyDirectory),
        _ if has.is_some_and(|has| has(id)) => Ok(kind),
        _ => Err(Uncarried::Missing {
            mode: mode.to_owned(),
            id,
        }),
    }
}

/// Why the tree the stream writes of a changeset is not the tree it had: the first entry
/// kept outside that the stream does not carry, or carries with a canonical mode; `None`
/// if it carries all as they were.
pub(crate) fn kept_differs(kept: &Kept, has: Option<&TargetHas>) -> Option<(Vec<u8>, Why)> {
    // A mode comes before an entry, as the report gives reasons.
    if let Some((path, mode)) = kept.modes().next() {
        return Some((path.as_bytes().to_vec(), Why::Mode(mode.to_owned())));
    }
    let mut entry: Option<(Vec<u8>, Why)> = None;
    for (path, mode, id) in kept.outside() {
        match outside_entry(path, mode, id, has) {
            Ok(kind) if kind.mode() == mode.as_bytes() => {}
            Ok(_) => return Some((path.to_vec(), Why::Mode(mode.to_owned()))),
            Err(uncarried) => {
                entry.get_or_insert_with(|| (path.to_vec(), Why::Entry(uncarried)));
            }
        }
    }
    entry
}

/// Why an entry of a tree differs from the one the commit had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// Its mode, as git wrote it, is written canonically.
    Mode(String),
    /// It is not written.
    Entry(Uncarried),
}

/// The paths of Urd's tree of a changeset that the stream does not write, as names git
/// refuses: each the highest such path, a file or a directory. Kept along the first
/// parents, from the file changes; it may hold a path no longer there (a directory whose
/// files all went one by one), which only makes the tree computed rather than read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Refused(BTreeSet<RepoPath>);

impl Refused {
    /// Whether the tree holds no name git refuses.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The first path held.
    pub(crate) fn first(&self) -> Option<&RepoPath> {
        self.0.first()
    }

    /// After the file at `path` is written as a file of `kind`: what was at it or below it
    /// went; the path is held if a name of it is refused.
    pub(crate) fn on_change(&mut self, path: &RepoPath, kind: FileKind) {
        self.remove_below(path);
        if self.0.contains(path) || self.has_above(path) {
            return;
        }
        if let Some(refused) = highest_refused(path, entry_kind(kind)) {
            self.0.insert(refused);
        }
    }

    /// After the file at `path` is removed.
    pub(crate) fn on_delete(&mut self, path: &RepoPath) {
        self.0.remove(path);
    }

    /// Holds `path`, a highest path refused, found in a walk.
    pub(crate) fn insert(&mut self, path: RepoPath) {
        self.0.insert(path);
    }

    fn has_above(&self, path: &RepoPath) -> bool {
        let text = path.as_str();
        text.match_indices('/')
            .any(|(at, _)| RepoPath::new(&text[..at]).is_ok_and(|above| self.0.contains(&above)))
    }

    fn remove_below(&mut self, path: &RepoPath) {
        let below = format!("{}/", path.as_str());
        self.0
            .retain(|held| held != path && !held.as_str().starts_with(&below));
    }
}

/// The highest path of `path` whose name git refuses, the names above it as directories.
fn highest_refused(path: &RepoPath, kind: EntryKind) -> Option<RepoPath> {
    let text = path.as_str();
    let mut start = 0;
    for (at, name) in text.split('/').map(|name| {
        let at = start;
        start += name.len() + 1;
        (at, name)
    }) {
        let end = at + name.len();
        let this = if end == text.len() {
            kind
        } else {
            EntryKind::Directory
        };
        if refused_name(name.as_bytes(), this, Oid::from_sha1([1; 20])) {
            return RepoPath::new(&text[..end]).ok();
        }
    }
    None
}

/// The paths git refuses in the tree of `at`, each the highest such path: a walk of the
/// whole tree, for a changeset whose first parents are not in the export.
pub(crate) async fn refused_in<A: RepoApi>(
    api: &A,
    at: ChangesetId,
) -> Result<Refused, ExportError> {
    let mut refused = Refused::default();
    let mut stack: Vec<(Option<RepoPath>, TreeId)> = vec![(None, api.root_tree(at).await?)];
    while let Some((path, tree)) = stack.pop() {
        let mut after: Option<Name> = None;
        loop {
            let listing = api.list_tree(tree, after.as_ref(), MAX_LISTING).await?;
            for (name, entry) in &listing.entries {
                let child = match &path {
                    Some(path) => match path.join(name) {
                        Ok(child) => child,
                        Err(_) => continue,
                    },
                    None => RepoPath::from(name.clone()),
                };
                let kind = match entry {
                    Entry::File { kind, .. } => entry_kind(*kind),
                    Entry::Dir { .. } => EntryKind::Directory,
                    // Refused with the changeset's git tree.
                    Entry::Conflict { .. } => continue,
                };
                if refused_name(name.as_str().as_bytes(), kind, Oid::from_sha1([1; 20])) {
                    refused.insert(child);
                } else if let Entry::Dir { tree, .. } = entry {
                    stack.push((Some(child), *tree));
                }
            }
            after = listing.entries.last().map(|(name, _)| name.clone());
            if !listing.more {
                break;
            }
        }
    }
    Ok(refused)
}

/// The git ids of directories as the stream writes them, by the id of Urd's directory:
/// for those with nothing kept outside below them. `None` for one the stream writes
/// nothing of.
pub(crate) struct Trees {
    cache: Lru<TreeId, Option<Oid>>,
    /// The git blob ids of contents read, a few.
    blobs: Lru<ContentId, Option<Oid>>,
}

impl Trees {
    /// A cache of at most `limit` directories.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            cache: Lru::new(limit),
            blobs: Lru::new(limit),
        }
    }

    /// How many directories are kept.
    pub(crate) fn len(&self) -> usize {
        self.cache.len()
    }
}

/// An entry kept outside Urd's tree that the stream writes: its path, its kind, its id.
type Leaf = (Vec<u8>, EntryKind, Oid);

/// The id of the tree the stream writes of the changeset `at`, whose entries kept outside
/// Urd's tree are `kept`.
pub(crate) async fn stream_tree<A: RepoApi>(
    api: &A,
    at: ChangesetId,
    kept: &Kept,
    has: Option<&TargetHas>,
    trees: &mut Trees,
) -> Result<Oid, ExportError> {
    let root = api.root_tree(at).await?;
    let leaves: Vec<Leaf> = kept
        .outside()
        .filter_map(|(path, mode, id)| {
            outside_entry(path, mode, id, has)
                .ok()
                .map(|kind| (path.to_vec(), kind, id))
        })
        .collect();
    let id = directory(api, Some(root), &leaves, trees, at).await?;
    Ok(id.unwrap_or_else(empty_tree))
}

/// The id of the directory the stream writes of Urd's directory `tree` (none for one only
/// entries kept outside make), with `leaves` below it, their paths from it; `None` if it
/// writes nothing of it.
fn directory<'a, A: RepoApi>(
    api: &'a A,
    tree: Option<TreeId>,
    leaves: &'a [Leaf],
    trees: &'a mut Trees,
    at: ChangesetId,
) -> Pin<Box<dyn Future<Output = Result<Option<Oid>, ExportError>> + Send + 'a>> {
    Box::pin(async move {
        if leaves.is_empty()
            && let Some(tree) = tree
            && let Some(id) = trees.cache.get(&tree)
        {
            return Ok(id);
        }
        let mut entries: Vec<(EntryKind, Vec<u8>, Oid)> = Vec::new();
        let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(tree) = tree {
            let (files, dirs) = listed(api, tree).await?;
            let ids = blob_ids(api, &files, trees).await?;
            for ((name, _, kind), id) in files.iter().zip(ids) {
                let kind = entry_kind(*kind);
                let name = name.as_str().as_bytes();
                names.insert(name.to_vec());
                let Some(id) = id else { continue };
                if refused_name(name, kind, id) {
                    continue;
                }
                entries.push((kind, name.to_vec(), id));
            }
            for (name, dir) in dirs {
                let name = name.as_str().as_bytes().to_vec();
                names.insert(name.clone());
                if refused_name(&name, EntryKind::Directory, Oid::from_sha1([1; 20])) {
                    continue;
                }
                let below = below(leaves, &name);
                if let Some(id) = directory(api, Some(dir), &below, trees, at).await? {
                    entries.push((EntryKind::Directory, name, id));
                }
            }
        }
        // The entries kept outside: those here, then the directories only they make.
        let mut only: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (path, kind, id) in leaves {
            match path.iter().position(|&b| b == b'/') {
                None => {
                    if names.contains(path) {
                        return Err(ExportError::Damaged {
                            changeset: at,
                            what: format!(
                                "`{}` is kept outside Urd's tree and in it",
                                path.escape_ascii()
                            ),
                        });
                    }
                    entries.push((*kind, path.clone(), *id));
                }
                Some(slash) => {
                    let name = &path[..slash];
                    if !names.contains(name) {
                        only.insert(name.to_vec());
                    }
                }
            }
        }
        for name in only {
            let below = below(leaves, &name);
            if let Some(id) = directory(api, None, &below, trees, at).await? {
                entries.push((EntryKind::Directory, name, id));
            }
        }
        let id = if entries.is_empty() {
            None
        } else {
            let mut sorted: Vec<GitEntry<'_>> = entries
                .iter()
                .filter_map(|(kind, name, id)| GitEntry::new(kind.mode(), name, *id).ok())
                .collect();
            sorted.sort_by(|a, b| order(a, b).then_with(|| a.name().cmp(b.name())));
            Some(
                oid(Kind::Tree, &write(&sorted)).map_err(|_| ExportError::Damaged {
                    changeset: at,
                    what: "a tree refused by SHA-1's detection of collisions".to_owned(),
                })?,
            )
        };
        if leaves.is_empty()
            && let Some(tree) = tree
        {
            trees.cache.insert(tree, id);
        }
        Ok(id)
    })
}

/// The files and the directories of Urd's directory `tree`, a page at a time.
async fn listed<A: RepoApi>(
    api: &A,
    tree: TreeId,
) -> Result<(Vec<(Name, ContentId, FileKind)>, Vec<(Name, TreeId)>), ExportError> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut after: Option<Name> = None;
    loop {
        let listing = api.list_tree(tree, after.as_ref(), MAX_LISTING).await?;
        for (name, entry) in &listing.entries {
            match entry {
                Entry::File { content, kind, .. } => files.push((name.clone(), *content, *kind)),
                Entry::Dir { tree, .. } => dirs.push((name.clone(), *tree)),
                // Refused before, with the changeset's git tree.
                Entry::Conflict { .. } => {}
            }
        }
        after = listing.entries.last().map(|(name, _)| name.clone());
        if !listing.more {
            return Ok((files, dirs));
        }
    }
}

/// The leaves below the directory `name`, their paths from it.
fn below(leaves: &[Leaf], name: &[u8]) -> Vec<Leaf> {
    leaves
        .iter()
        .filter_map(|(path, kind, id)| {
            let rest = path.strip_prefix(name)?.strip_prefix(b"/")?;
            Some((rest.to_vec(), *kind, *id))
        })
        .collect()
}

/// The git blob ids of the contents of `files`, in their order: from those kept, else
/// read, a page at a time.
async fn blob_ids<A: RepoApi>(
    api: &A,
    files: &[(Name, ContentId, FileKind)],
    trees: &mut Trees,
) -> Result<Vec<Option<Oid>>, ExportError> {
    let mut ids: Vec<Option<Option<Oid>>> = files
        .iter()
        .map(|(_, content, _)| trees.blobs.get(content))
        .collect();
    let missing: Vec<ContentId> = files
        .iter()
        .zip(&ids)
        .filter(|(_, id)| id.is_none())
        .map(|((_, content, _), _)| *content)
        .collect();
    let mut found = Vec::with_capacity(missing.len());
    for chunk in missing.chunks(MAX_ITEMS) {
        found.extend(api.content_infos(chunk).await?);
    }
    let mut found = missing.into_iter().zip(found);
    for id in &mut ids {
        if id.is_none()
            && let Some((content, info)) = found.next()
        {
            let git = info.and_then(|info| info.git);
            trees.blobs.insert(content, git);
            *id = Some(git);
        }
    }
    Ok(ids.into_iter().map(Option::flatten).collect())
}
