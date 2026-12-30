//! Git's trees of a changeset, as `git-tree-id` hashes them: Urd's tree, with what the
//! changeset keeps outside it (entries Urd can't hold, modes written otherwise), each
//! directory's bytes made and hashed, so that each can be written.
//!
//! A directory with nothing kept below it is the same tree of git wherever Urd's tree holds
//! it: its id is kept by the id of Urd's directory, a bounded number of them, and a later
//! changeset that holds it reads nothing of it. Only the directories where a changeset's
//! tree differs from those met before are listed: the root, and those its changes are in.
//! Of those, a file whose contents the directory held the last time it was walked has the
//! git blob id it had then, and was written or found then: it is neither looked up nor
//! offered again, so a directory of many files costs its listing, and what changed in it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;

use urd_derive::{Kept, KeptDamage};
use urd_engine::{ContentInfo, Error, MAX_ITEMS, MAX_LISTING, RepoApi};
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{EntryKind, compare};
use urd_store::{Namespace, RegionId};
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::Name;
use urd_types::tree::Entry;

use crate::export::ExportError;
use crate::export::tree::{entry_kind, mode_kind};
use crate::pipeline::lru::Recent;

/// What a changeset keeps outside Urd's tree, by the path of each entry in Urd's order of
/// paths: so that what is kept below a directory is a range.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tracked {
    kept: Kept,
    /// The entries kept outside: by key, the path, the mode as git wrote it, the id.
    outside: BTreeMap<Vec<u8>, (Vec<u8>, String, Oid)>,
    /// The modes written otherwise than canonically, by key.
    modes: BTreeMap<Vec<u8>, String>,
}

/// The key of a path in Urd's order of paths: its bytes, `/` read as 0, which no name holds.
fn key(path: &[u8]) -> Vec<u8> {
    path.iter()
        .map(|&b| if b == b'/' { 0 } else { b })
        .collect()
}

/// The keys of the paths below the directory at `dir` (every path, for the root).
fn below(dir: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    if dir.is_empty() {
        return (Bound::Unbounded, Bound::Unbounded);
    }
    let mut from = key(dir);
    let mut to = from.clone();
    from.push(0);
    to.push(1);
    (Bound::Included(from), Bound::Excluded(to))
}

impl Tracked {
    /// What `kept` keeps, by path.
    pub(crate) fn of(kept: Kept) -> Self {
        let outside = kept
            .outside()
            .map(|(path, mode, id)| (key(path), (path.to_vec(), mode.to_owned(), id)))
            .collect();
        let modes = kept
            .modes()
            .map(|(path, mode)| (key(path.as_bytes()), mode.to_owned()))
            .collect();
        Self {
            kept,
            outside,
            modes,
        }
    }

    /// What `changeset` keeps, this being what its first parent keeps.
    pub(crate) fn after(&self, changeset: &Changeset) -> Result<Self, KeptDamage> {
        Ok(Self::of(self.kept.after(changeset)?))
    }

    /// Whether anything is kept at a path below the directory at `dir`.
    fn anything_below(&self, dir: &[u8]) -> bool {
        self.outside.range(below(dir)).next().is_some()
            || self.modes.range(below(dir)).next().is_some()
    }

    /// The mode kept for the entry at `path`, if it means `kind`; else the one git writes
    /// for `kind`.
    fn mode(&self, path: &[u8], kind: EntryKind) -> Cow<'static, [u8]> {
        if !self.modes.is_empty()
            && let Some(mode) = self.modes.get(&key(path))
            && mode_kind(mode.as_bytes()) == Some(kind)
        {
            return Cow::Owned(mode.as_bytes().to_vec());
        }
        Cow::Borrowed(kind.mode())
    }
}

/// An object a changeset's tree names, to be written if the target lacks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Candidate {
    /// The contents of a file.
    Blob {
        /// Its git blob id.
        id: Oid,
        /// The contents.
        content: ContentId,
        /// Their size, if known.
        size: Option<u64>,
        /// The path of the file, as git's bytes.
        path: Vec<u8>,
    },
    /// A tree, with its bytes.
    Tree {
        /// Its id.
        id: Oid,
        /// Its bytes.
        bytes: Vec<u8>,
        /// The path of the directory, as git's bytes: empty for the root.
        path: Vec<u8>,
    },
    /// An entry kept outside Urd's tree, of a kind whose object a repository holds: written
    /// if Urd has it.
    Outside {
        /// Its id.
        id: Oid,
        /// Its path.
        path: Vec<u8>,
        /// Its mode, as git wrote it.
        mode: String,
        /// What it is.
        kind: EntryKind,
    },
    /// A commit, with its bytes.
    Commit {
        /// Its id.
        id: Oid,
        /// Its bytes.
        bytes: Vec<u8>,
    },
    /// A tag, with its bytes.
    Tag {
        /// Its id.
        id: Oid,
        /// Its bytes.
        bytes: Vec<u8>,
    },
}

impl Candidate {
    /// Its id.
    pub(crate) fn id(&self) -> Oid {
        match self {
            Self::Blob { id, .. }
            | Self::Tree { id, .. }
            | Self::Outside { id, .. }
            | Self::Commit { id, .. }
            | Self::Tag { id, .. } => *id,
        }
    }
}

/// The contents of the files of a directory as the walk last listed them, with their git
/// blob ids, in the order of the contents.
type Listed = Arc<Vec<(ContentId, Oid)>>;

/// The ids of directories and contents kept from one changeset to the next.
pub(crate) struct Trees {
    /// Git's id of each directory of Urd with nothing kept below it, met and written (or
    /// found in the target): a bounded number, those used last.
    dirs: Recent<TreeId, Oid>,
    /// The git blob id of contents met, a bounded number.
    blobs: Recent<ContentId, Option<Oid>>,
    /// The contents of the files of the directories walked last, by path, a bounded number:
    /// contents found there again have the same git blob id, and were written or found
    /// then.
    files: Recent<Vec<u8>, Listed>,
    /// The regions whose contents are read, besides the public namespace.
    regions: Vec<RegionId>,
}

impl Trees {
    /// Caches of at most `limit` directories and as many contents, and of the files of a
    /// sixteenth as many directories.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            dirs: Recent::new(limit),
            blobs: Recent::new(limit),
            files: Recent::new(limit / 16),
            regions: Vec::new(),
        }
    }

    /// The same, reading the contents of `regions` too, after the public namespace.
    pub(crate) fn with_regions(mut self, regions: Vec<RegionId>) -> Self {
        self.regions = regions;
        self
    }

    /// How many directories are kept.
    pub(crate) fn len(&self) -> usize {
        self.dirs.len()
    }

    /// Git's tree of the changeset `at`, whose root is `root` and which keeps `tracked`:
    /// its id. Each object it names that was not met before goes to `candidates`, each
    /// after those it names, but the contents in `known`, which the target or the pack
    /// being written holds already.
    pub(crate) async fn tree<A: RepoApi>(
        &mut self,
        api: &A,
        at: ChangesetId,
        root: TreeId,
        tracked: &Tracked,
        known: &BTreeSet<Oid>,
        candidates: &mut Vec<Candidate>,
    ) -> Result<Oid, ExportError> {
        let mut walk = Walk {
            api,
            trees: self,
            tracked,
            known,
            at,
            candidates,
        };
        directory(&mut walk, Vec::new(), Some(root)).await
    }
}

/// A walk of a changeset's tree.
struct Walk<'w, A> {
    api: &'w A,
    trees: &'w mut Trees,
    tracked: &'w Tracked,
    /// The objects the target or the pack being written holds.
    known: &'w BTreeSet<Oid>,
    at: ChangesetId,
    candidates: &'w mut Vec<Candidate>,
}

/// An entry of a tree being made: its mode, its name, its id, and whether git's order sees
/// a directory in it.
struct Made {
    mode: Cow<'static, [u8]>,
    name: Vec<u8>,
    id: Oid,
    dir: bool,
}

/// The path of `name` in the directory at `dir`.
fn child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        return name.to_vec();
    }
    [dir, b"/", name].concat()
}

/// Git's id of the directory at `path` of the walk's tree: Urd's directory `tree` (none for
/// a directory only entries kept outside make), with what is kept below it.
fn directory<'a, A: RepoApi>(
    walk: &'a mut Walk<'_, A>,
    path: Vec<u8>,
    tree: Option<TreeId>,
) -> Pin<Box<dyn Future<Output = Result<Oid, ExportError>> + Send + 'a>> {
    Box::pin(async move {
        let plain = tree.filter(|_| !walk.tracked.anything_below(&path));
        if let Some(tree) = plain
            && let Some(id) = walk.trees.dirs.get(&tree)
        {
            return Ok(id);
        }
        let mut made: Vec<Made> = Vec::new();
        if let Some(tree) = tree {
            let (files, dirs) = listed(walk.api, tree).await?;
            files_of(walk, &path, files, &mut made).await?;
            for (name, inner) in dirs {
                let name = name.into_string().into_bytes();
                let path_of = child(&path, &name);
                let id = directory(walk, path_of.clone(), Some(inner)).await?;
                made.push(Made {
                    mode: walk.tracked.mode(&path_of, EntryKind::Directory),
                    name,
                    id,
                    dir: true,
                });
            }
        }
        for name in kept_here(walk, &path, &mut made)? {
            let path_of = child(&path, &name);
            let id = directory(walk, path_of.clone(), None).await?;
            made.push(Made {
                mode: walk.tracked.mode(&path_of, EntryKind::Directory),
                name,
                id,
                dir: true,
            });
        }
        let bytes = write(made);
        let id = oid(Kind::Tree, &bytes).map_err(|_| {
            damaged(
                walk.at,
                format!(
                    "the tree of `{}` is refused by SHA-1's detection of collisions",
                    path.escape_ascii()
                ),
            )
        })?;
        walk.candidates.push(Candidate::Tree { id, bytes, path });
        if let Some(tree) = plain {
            walk.trees.dirs.insert(tree, id);
        }
        Ok(id)
    })
}

/// The entries of the files `files` of the directory at `path`, to `made`, and their
/// contents as candidates: but those known, and those the directory held the last time it
/// was walked.
async fn files_of<A: RepoApi>(
    walk: &mut Walk<'_, A>,
    path: &[u8],
    files: Vec<File>,
    made: &mut Vec<Made>,
) -> Result<(), ExportError> {
    let last = walk.trees.files.get(path);
    let same = same_as_last(last.as_deref().map(Vec::as_slice), &files);
    let missing: Vec<ContentId> = files
        .iter()
        .zip(&same)
        .filter(|(_, same)| same.is_none())
        .map(|((_, content, _, _), _)| *content)
        .collect();
    let mut ids = blob_ids(walk.api, walk.trees, &missing).await?.into_iter();
    let modes = !walk.tracked.modes.is_empty();
    let mut listed = Vec::with_capacity(files.len());
    for ((name, content, kind, size), same) in files.into_iter().zip(same) {
        let name = name.into_string().into_bytes();
        let Some(id) = same.or_else(|| ids.next().flatten()) else {
            return Err(damaged(
                walk.at,
                format!(
                    "the contents of `{}` have no git blob id",
                    child(path, &name).escape_ascii()
                ),
            ));
        };
        listed.push((content, id));
        let kind = entry_kind(kind);
        let written = if modes {
            walk.tracked.mode(&child(path, &name), kind)
        } else {
            Cow::Borrowed(kind.mode())
        };
        if same.is_none() && !walk.known.contains(&id) {
            walk.candidates.push(Candidate::Blob {
                id,
                content,
                size: Some(size),
                path: child(path, &name),
            });
        }
        made.push(Made {
            mode: written,
            name,
            id,
            dir: false,
        });
    }
    listed.sort_unstable_by_key(|(content, _)| *content);
    listed.dedup_by_key(|(content, _)| *content);
    walk.trees.files.insert(path.to_vec(), Arc::new(listed));
    Ok(())
}

/// For each of `files`, its git blob id if `last`, the contents of the files of the same
/// directory listed before, holds its contents.
fn same_as_last(last: Option<&[(ContentId, Oid)]>, files: &[File]) -> Vec<Option<Oid>> {
    let Some(last) = last else {
        return vec![None; files.len()];
    };
    files
        .iter()
        .map(|(_, content, _, _)| {
            let at = last.binary_search_by(|(held, _)| held.cmp(content)).ok()?;
            Some(last[at].1)
        })
        .collect()
}

/// The entries kept outside Urd's tree in the directory at `path`, whose entries of Urd's
/// tree are in `made`, to `made`, and their objects as candidates; gives the names of the
/// directories that only entries kept below them make.
fn kept_here<A>(
    walk: &mut Walk<'_, A>,
    path: &[u8],
    made: &mut Vec<Made>,
) -> Result<BTreeSet<Vec<u8>>, ExportError> {
    let skip = if path.is_empty() { 0 } else { path.len() + 1 };
    let mut only: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut outside = walk.tracked.outside.range(below(path)).peekable();
    if outside.peek().is_none() {
        return Ok(only);
    }
    // The names of Urd's directory, and whether each is a directory, in order.
    let mut names: Vec<(&[u8], bool)> = made
        .iter()
        .map(|made| (made.name.as_slice(), made.dir))
        .collect();
    names.sort_unstable();
    let get = |name: &[u8]| {
        let at = names.binary_search_by(|(held, _)| (*held).cmp(name)).ok()?;
        Some(names[at].1)
    };
    let mut kept = Vec::new();
    for (whole, mode, id) in outside.map(|(_, v)| v) {
        let rest = &whole[skip..];
        if let Some(slash) = rest.iter().position(|&b| b == b'/') {
            let first = &rest[..slash];
            match get(first) {
                // Below a directory of Urd's tree: its walk made it.
                Some(true) => {}
                Some(false) => return Err(clash(walk.at, whole)),
                None => {
                    only.insert(first.to_vec());
                }
            }
            continue;
        }
        if get(rest).is_some() {
            return Err(clash(walk.at, whole));
        }
        let kind = mode_kind(mode.as_bytes());
        if let Some(
            kind @ (EntryKind::File
            | EntryKind::Executable
            | EntryKind::Symlink
            | EntryKind::Directory),
        ) = kind
        {
            walk.candidates.push(Candidate::Outside {
                id: *id,
                path: whole.clone(),
                mode: mode.clone(),
                kind,
            });
        }
        kept.push(Made {
            dir: kind == Some(EntryKind::Directory),
            mode: Cow::Owned(mode.as_bytes().to_vec()),
            name: rest.to_vec(),
            id: *id,
        });
    }
    made.extend(kept);
    Ok(only)
}

/// The bytes of git's tree of `entries`, in git's order.
fn write(mut entries: Vec<Made>) -> Vec<u8> {
    // The names of a directory are distinct, none holds a `/`: git's order is total there.
    entries.sort_by(|a, b| compare(&a.name, a.dir, &b.name, b.dir));
    let mut bytes = Vec::with_capacity(
        entries
            .iter()
            .map(|entry| entry.mode.len() + entry.name.len() + 22)
            .sum(),
    );
    for entry in entries {
        bytes.extend_from_slice(&entry.mode);
        bytes.push(b' ');
        bytes.extend_from_slice(&entry.name);
        bytes.push(0);
        bytes.extend_from_slice(entry.id.as_bytes());
    }
    bytes
}

/// A file of a directory: its name, contents, kind and size.
type File = (Name, ContentId, FileKind, u64);

/// The files and the directories of Urd's directory `tree`, a page at a time.
async fn listed<A: RepoApi>(
    api: &A,
    tree: TreeId,
) -> Result<(Vec<File>, Vec<(Name, TreeId)>), ExportError> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut after: Option<Name> = None;
    loop {
        let listing = api.list_tree(tree, after.as_ref(), MAX_LISTING).await?;
        after = listing.entries.last().map(|(name, _)| name.clone());
        for (name, entry) in listing.entries {
            match entry {
                Entry::File {
                    content,
                    kind,
                    size,
                    ..
                } => files.push((name, content, kind, size)),
                Entry::Dir { tree, .. } => dirs.push((name, tree)),
                // Refused before, with the changeset's git tree.
                Entry::Conflict { .. } => {}
            }
        }
        if !listing.more {
            return Ok((files, dirs));
        }
    }
}

/// The git blob ids of `contents`, in their order: from those kept, else read, a page at a
/// time.
async fn blob_ids<A: RepoApi>(
    api: &A,
    trees: &mut Trees,
    contents: &[ContentId],
) -> Result<Vec<Option<Oid>>, ExportError> {
    let mut ids: Vec<Option<Option<Oid>>> = contents
        .iter()
        .map(|content| trees.blobs.get(content))
        .collect();
    let missing: Vec<ContentId> = contents
        .iter()
        .zip(&ids)
        .filter(|(_, id)| id.is_none())
        .map(|(content, _)| *content)
        .collect();
    let mut found = Vec::with_capacity(missing.len());
    for chunk in missing.chunks(MAX_ITEMS) {
        found.extend(infos_in(api, &trees.regions, chunk).await?);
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

/// The contents `id`: looked for in the public namespace, then in each of `regions`, in
/// their order; `None` if none holds them.
///
/// # Errors
///
/// The repository's.
pub(crate) async fn read_in<A: RepoApi>(
    api: &A,
    regions: &[RegionId],
    id: ContentId,
) -> Result<Option<Vec<u8>>, Error> {
    if let Some(bytes) = api.read_content(id).await? {
        return Ok(Some(bytes));
    }
    for region in regions {
        let ns = Namespace::Region(region.clone());
        if let Some(bytes) = api.read_content_in(&ns, id).await? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// What is known of each of the contents `ids`, at most [`MAX_ITEMS`]: looked for in the
/// public namespace, then those not found in each of `regions`, in their order.
///
/// # Errors
///
/// The repository's.
async fn infos_in<A: RepoApi>(
    api: &A,
    regions: &[RegionId],
    ids: &[ContentId],
) -> Result<Vec<Option<ContentInfo>>, Error> {
    let mut found = api.content_infos(ids).await?;
    for region in regions {
        let left: Vec<usize> = (0..found.len()).filter(|&i| found[i].is_none()).collect();
        if left.is_empty() {
            break;
        }
        let asked: Vec<ContentId> = left.iter().map(|&i| ids[i]).collect();
        let ns = Namespace::Region(region.clone());
        for (i, info) in left
            .into_iter()
            .zip(api.content_infos_in(&ns, &asked).await?)
        {
            found[i] = info;
        }
    }
    Ok(found)
}

/// The contents of each git blob of `blobs`, at most [`MAX_ITEMS`]: looked for in the
/// public namespace, then those not found in each of `regions`, in their order.
///
/// # Errors
///
/// The repository's.
pub(crate) async fn git_blobs_in<A: RepoApi>(
    api: &A,
    regions: &[RegionId],
    blobs: &[Oid],
) -> Result<Vec<Option<ContentId>>, Error> {
    let mut found = api.contents_of_git_blobs(blobs).await?;
    for region in regions {
        let left: Vec<usize> = (0..found.len()).filter(|&i| found[i].is_none()).collect();
        if left.is_empty() {
            break;
        }
        let asked: Vec<Oid> = left.iter().map(|&i| blobs[i]).collect();
        let ns = Namespace::Region(region.clone());
        let more = api.contents_of_git_blobs_in(&ns, &asked).await?;
        for (i, content) in left.into_iter().zip(more) {
            found[i] = content;
        }
    }
    Ok(found)
}

/// The error of what changeset `at` holds that can't be.
fn damaged(at: ChangesetId, what: String) -> ExportError {
    ExportError::Damaged {
        changeset: at,
        what,
    }
}

/// The error of an entry kept outside Urd's tree, at `path`, where Urd's tree holds a file.
fn clash(at: ChangesetId, path: &[u8]) -> ExportError {
    damaged(
        at,
        format!(
            "`{}` is kept outside Urd's tree where Urd's tree holds a file",
            path.escape_ascii()
        ),
    )
}
