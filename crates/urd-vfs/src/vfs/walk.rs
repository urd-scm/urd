//! The status: the overlay's directories compared with the base, going down only where the
//! overlay owns a directory.
//!
//! Under the lock, the status takes a picture of the overlay's directories and of their
//! changed entries; outside it, it hashes the changed files whose hash isn't known, and
//! compares. A directory whose tree is the base's at its path differs from it only by its
//! deltas, so only those are compared; elsewhere (a directory moved, or made where the base
//! has none) every entry is. Where an unchanged directory of one side meets another, or
//! nothing, the trees are compared as trees, reading only what differs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use urd_env::{Env, FileOf};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{self, Entry as BaseEntry};

use crate::error::{Errno, VfsError};
use crate::overlay::Overlay;
use crate::request::ROOT;
use crate::source::Source;
use crate::status::{Change, FileInfo, Status};
use crate::vfs::Vfs;
use crate::vfs::state::{Body, Content, Listing, Pending, State, listed_in};

/// A changed entry, as the picture holds it.
enum Cur<F> {
    /// An entry of the tree removed.
    Absent,
    /// A changed file or link.
    File(FileSnap<F>),
    /// A directory the overlay owns.
    Dir(DirSnap<F>),
}

struct FileSnap<F> {
    ino: u64,
    kind: FileKind,
    size: u64,
    content: Known<F>,
}

enum Known<F> {
    Id(ContentId),
    /// To hash: the overlay's file, at this generation.
    Hash {
        file: Arc<F>,
        generation: u64,
    },
}

struct DirSnap<F> {
    original: Option<TreeId>,
    listing: Option<Arc<Listing>>,
    /// The listing still to make, after a move of the base.
    pending: Option<Pending>,
    deltas: Vec<(Name, Cur<F>)>,
}

/// A piece of work of the walk.
enum Job<'a, F> {
    Dir {
        path: Option<RepoPath>,
        dir: &'a DirSnap<F>,
        base: Option<TreeId>,
    },
    Trees {
        path: Option<RepoPath>,
        before: Option<TreeId>,
        after: Option<TreeId>,
    },
}

fn join(path: Option<&RepoPath>, name: &Name) -> Result<RepoPath, VfsError> {
    match path {
        None => Ok(RepoPath::from(name.clone())),
        Some(path) => path
            .join(name)
            .map_err(|error| VfsError::Corrupt(error.to_string())),
    }
}

fn base_info(entry: &BaseEntry) -> Option<FileInfo> {
    match *entry {
        BaseEntry::File {
            content,
            size,
            kind,
        } => Some(FileInfo {
            kind,
            content,
            size,
        }),
        BaseEntry::Dir { .. } | BaseEntry::Conflict { .. } => None,
    }
}

fn base_tree(entry: Option<&BaseEntry>) -> Option<TreeId> {
    match entry {
        Some(BaseEntry::Dir { tree, .. }) => Some(*tree),
        _ => None,
    }
}

fn find<'l>(listing: &'l Listing, name: &str) -> Option<&'l BaseEntry> {
    listing
        .binary_search_by(|(entry, _)| entry.as_str().cmp(name))
        .ok()
        .map(|index| &listing[index].1)
}

impl<F: urd_env::File> State<F> {
    /// The picture of the directory `ino`, owned by the overlay.
    fn picture(&self, ino: u64) -> DirSnap<F> {
        let Some(Body::Dir(body)) = self.nodes.get(&ino).map(|node| &node.body) else {
            return DirSnap {
                original: None,
                listing: None,
                pending: None,
                deltas: Vec::new(),
            };
        };
        let mut deltas = Vec::new();
        for (name, slot) in body.deltas.iter().flatten() {
            let cur = match slot {
                None => Cur::Absent,
                Some(child) => match self.nodes.get(child) {
                    None => continue,
                    Some(node) => match &node.body {
                        Body::Dir(_) => Cur::Dir(self.picture(*child)),
                        Body::File(file) => {
                            let kind = if node.perm & 0o100 == 0 {
                                FileKind::Regular
                            } else {
                                FileKind::Executable
                            };
                            let content = match (&file.hash, &file.content) {
                                (Some(id), _) | (None, Content::Base { id, .. }) => Known::Id(*id),
                                (None, Content::Overlay { file: handle, .. }) => Known::Hash {
                                    file: Arc::clone(handle),
                                    generation: file.generation,
                                },
                            };
                            Cur::File(FileSnap {
                                ino: *child,
                                kind,
                                size: file.content.size(),
                                content,
                            })
                        }
                        Body::Link(link) => {
                            let (content, size) = match (&link.target, link.base) {
                                (_, Some((id, size))) => (id, size),
                                (Some(target), None) => {
                                    (ContentId::of(target), target.len() as u64)
                                }
                                (None, None) => (ContentId::of(b""), 0),
                            };
                            Cur::File(FileSnap {
                                ino: *child,
                                kind: FileKind::Symlink,
                                size,
                                content: Known::Id(content),
                            })
                        }
                    },
                },
            };
            deltas.push((name.clone(), cur));
        }
        DirSnap {
            original: body.original,
            listing: body.listing.clone(),
            pending: body.pending.clone(),
            deltas,
        }
    }
}

/// The content id of the whole of `file`, read in pieces.
pub(super) fn hash_file<F: urd_env::File>(file: &F) -> Result<(ContentId, u64), Errno> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; 1 << 16];
    let mut offset = 0;
    loop {
        let read = file
            .read_at(&mut buf, offset)
            .map_err(|error| Errno::of_io(&error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        offset += read as u64;
    }
    let id = ContentId::from_hash(Hash::from_bytes(*hasher.finalize().as_bytes()));
    Ok((id, offset))
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    pub(super) async fn compute_status(&self) -> Result<Status, VfsError> {
        let (mut root, token, base) = {
            let mut state = self.lock();
            let token = state.journal.token();
            let base = match &state.nodes.get(&ROOT).map(|node| &node.body) {
                Some(Body::Dir(body)) => body.original,
                _ => None,
            };
            (state.picture(ROOT), token, base)
        };
        self.hash_files(&mut root)?;
        let mut changes: BTreeMap<RepoPath, Change> = BTreeMap::new();
        let mut jobs = vec![Job::Dir {
            path: None,
            dir: &root,
            base,
        }];
        while let Some(job) = jobs.pop() {
            match job {
                Job::Dir { path, dir, base } => {
                    self.compare_dir(path, dir, base, &mut jobs, &mut changes)
                        .await?;
                }
                Job::Trees {
                    path,
                    before,
                    after,
                } => {
                    self.compare_trees(path, before, after, &mut changes)
                        .await?;
                }
            }
        }
        Ok(Status {
            changes: changes.into_values().collect(),
            token,
        })
    }

    /// Hashes the changed files whose hash isn't known, and keeps each hash where nothing
    /// wrote to its file meanwhile.
    fn hash_files(&self, dir: &mut DirSnap<FileOf<E>>) -> Result<(), VfsError> {
        let mut found = Vec::new();
        for (_, cur) in &mut dir.deltas {
            match cur {
                Cur::Dir(sub) => self.hash_files(sub)?,
                Cur::File(snap) => {
                    if let Known::Hash { file, generation } = &snap.content {
                        let (id, size) = hash_file(file.as_ref())
                            .map_err(|errno| VfsError::Io(std::io::Error::other(errno.name())))?;
                        found.push((snap.ino, *generation, id));
                        snap.size = size;
                        snap.content = Known::Id(id);
                    }
                }
                Cur::Absent => {}
            }
        }
        if !found.is_empty() {
            let mut state = self.lock();
            for (ino, generation, id) in found {
                if let Some(Body::File(file)) = state.nodes.get_mut(&ino).map(|node| &mut node.body)
                    && file.generation == generation
                {
                    file.hash = Some(id);
                }
            }
        }
        Ok(())
    }

    async fn listing_of(&self, tree: Option<TreeId>) -> Result<Arc<Listing>, VfsError> {
        match tree {
            None => Ok(Arc::from(Vec::new())),
            Some(tree) => self
                .tree_listing(tree)
                .await
                .map_err(|errno| VfsError::Source(format!("the tree {tree}: {errno}"))),
        }
    }

    async fn compare_dir<'a>(
        &self,
        path: Option<RepoPath>,
        dir: &'a DirSnap<FileOf<E>>,
        base: Option<TreeId>,
        jobs: &mut Vec<Job<'a, FileOf<E>>>,
        changes: &mut BTreeMap<RepoPath, Change>,
    ) -> Result<(), VfsError> {
        let level = dir.original.is_some() && dir.original == base;
        if level && dir.listing.is_none() && dir.pending.is_some() {
            for (name, cur) in &dir.deltas {
                let path = join(path.as_ref(), name)?;
                let entry = listed_in(None, dir.pending.as_ref(), name.as_str())
                    .ok()
                    .flatten();
                compare(path, cur, entry.as_ref(), jobs, changes);
            }
            return Ok(());
        }
        let base_listing = match (&dir.listing, level) {
            (Some(listing), true) => Arc::clone(listing),
            _ => self.listing_of(base).await?,
        };
        if level {
            for (name, cur) in &dir.deltas {
                let path = join(path.as_ref(), name)?;
                compare(path, cur, find(&base_listing, name.as_str()), jobs, changes);
            }
            return Ok(());
        }
        let original = match &dir.listing {
            Some(listing) if dir.original.is_some() => Arc::clone(listing),
            _ => self.listing_of(dir.original).await?,
        };
        let deltas: BTreeMap<&Name, &Cur<FileOf<E>>> =
            dir.deltas.iter().map(|(name, cur)| (name, cur)).collect();
        let names: BTreeSet<&Name> = original
            .iter()
            .map(|(name, _)| name)
            .chain(base_listing.iter().map(|(name, _)| name))
            .chain(deltas.keys().copied())
            .collect();
        let unchanged: BTreeMap<&Name, &BaseEntry> =
            original.iter().map(|(name, entry)| (name, entry)).collect();
        for name in names {
            let base_entry = find(&base_listing, name.as_str());
            let child = join(path.as_ref(), name)?;
            match (deltas.get(name), unchanged.get(name)) {
                (Some(cur), _) => compare(child, cur, base_entry, jobs, changes),
                (None, Some(entry)) => compare_entries(child, entry, base_entry, jobs, changes),
                (None, None) => {
                    if let Some(base_entry) = base_entry {
                        removed(child, base_entry, jobs, changes);
                    }
                }
            }
        }
        Ok(())
    }

    async fn compare_trees(
        &self,
        path: Option<RepoPath>,
        before: Option<TreeId>,
        after: Option<TreeId>,
        changes: &mut BTreeMap<RepoPath, Change>,
    ) -> Result<(), VfsError> {
        let mut diff = tree::diff_files_async(before, after, self.nodes());
        while let Some(item) = diff.next().await {
            let (rel, change) = item.map_err(|error| VfsError::Source(error.to_string()))?;
            let full = match &path {
                None => rel,
                Some(path) => RepoPath::new(format!("{}/{}", path.as_str(), rel.as_str()))
                    .map_err(|error| VfsError::Corrupt(error.to_string()))?,
            };
            let info = |file: &tree::File| FileInfo {
                kind: file.kind,
                content: file.content,
                size: file.size,
            };
            let (before, after) = match &change {
                urd_types::shard::Change::Added(file) => (None, Some(info(file))),
                urd_types::shard::Change::Removed(file) => (Some(info(file)), None),
                urd_types::shard::Change::Changed { before, after } => {
                    (Some(info(before)), Some(info(after)))
                }
            };
            changes.insert(
                full.clone(),
                Change {
                    path: full,
                    before,
                    after,
                },
            );
        }
        Ok(())
    }
}

fn change(
    changes: &mut BTreeMap<RepoPath, Change>,
    path: RepoPath,
    before: Option<FileInfo>,
    after: Option<FileInfo>,
) {
    if before != after {
        changes.insert(
            path.clone(),
            Change {
                path,
                before,
                after,
            },
        );
    }
}

/// The base's entry `entry` at `path` is gone.
fn removed<F>(
    path: RepoPath,
    entry: &BaseEntry,
    jobs: &mut Vec<Job<'_, F>>,
    changes: &mut BTreeMap<RepoPath, Change>,
) {
    match entry {
        BaseEntry::File { .. } => change(changes, path, base_info(entry), None),
        // A listing leaves conflicts out (`tree_listing`): never met.
        BaseEntry::Conflict { .. } => {}
        BaseEntry::Dir { tree, .. } => jobs.push(Job::Trees {
            path: Some(path),
            before: Some(*tree),
            after: None,
        }),
    }
}

/// The changed entry `cur` at `path`, against the base's `base`.
fn compare<'a, F>(
    path: RepoPath,
    cur: &'a Cur<F>,
    base: Option<&BaseEntry>,
    jobs: &mut Vec<Job<'a, F>>,
    changes: &mut BTreeMap<RepoPath, Change>,
) {
    match cur {
        Cur::Absent => {
            if let Some(base) = base {
                removed(path, base, jobs, changes);
            }
        }
        Cur::File(snap) => {
            let Known::Id(content) = snap.content else {
                return;
            };
            let info = FileInfo {
                kind: snap.kind,
                content,
                size: snap.size,
            };
            match base {
                Some(BaseEntry::Dir { tree, .. }) => {
                    jobs.push(Job::Trees {
                        path: Some(path.clone()),
                        before: Some(*tree),
                        after: None,
                    });
                    change(changes, path, None, Some(info));
                }
                _ => change(changes, path, base.and_then(base_info), Some(info)),
            }
        }
        Cur::Dir(dir) => {
            if let Some(entry @ BaseEntry::File { .. }) = base {
                change(changes, path.clone(), base_info(entry), None);
            }
            jobs.push(Job::Dir {
                path: Some(path),
                dir,
                base: base_tree(base),
            });
        }
    }
}

/// The unchanged entry `entry` of a directory's tree at `path`, against the base's `base`.
fn compare_entries<F>(
    path: RepoPath,
    entry: &BaseEntry,
    base: Option<&BaseEntry>,
    jobs: &mut Vec<Job<'_, F>>,
    changes: &mut BTreeMap<RepoPath, Change>,
) {
    match (entry, base) {
        (BaseEntry::File { .. }, Some(BaseEntry::Dir { tree, .. })) => {
            jobs.push(Job::Trees {
                path: Some(path.clone()),
                before: Some(*tree),
                after: None,
            });
            change(changes, path, None, base_info(entry));
        }
        (BaseEntry::File { .. }, base) => {
            change(changes, path, base.and_then(base_info), base_info(entry));
        }
        // A listing leaves conflicts out (`tree_listing`): never met.
        (BaseEntry::Conflict { .. }, base) => {
            if let Some(base) = base {
                removed(path, base, jobs, changes);
            }
        }
        (BaseEntry::Dir { tree, .. }, base) => {
            if let Some(file @ BaseEntry::File { .. }) = base {
                change(changes, path.clone(), base_info(file), None);
            }
            let before = base_tree(base);
            if before != Some(*tree) {
                jobs.push(Job::Trees {
                    path: Some(path),
                    before,
                    after: Some(*tree),
                });
            }
        }
    }
}
