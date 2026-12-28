//! Redirections: paths of a workspace that its mount shows as symbolic links to folders on
//! the local disk, so that what a program writes below one, as the output of a build, never
//! goes through the mount.
//!
//! The adapter answers a redirected path itself, whatever the core holds there or around
//! it: a link, whose node id it gives ([`LOWEST_LINK_INO`] and up, far above the core's),
//! listed in its folder's listing in place of any entry of that name, which nothing can be
//! made at, moved to or moved away from. A removal of the link, as `cargo clean` or `rm -rf`
//! makes, empties its folder instead: the folder is moved into the trash, and the link,
//! given a new node id, points at a new empty one. Its folder is made again when it is
//! missing and the link is looked up, as each walk through it does, or read.
//!
//! The paths are those of the repository: a link below the top is found by its folder's
//! path, looked up from the top when a name of a link below is asked for, so that it follows
//! the path whatever is made, moved or removed above it. Nothing of a redirected path enters
//! the core, so it is never in its status.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::SystemTime;

use urd_env::{Env, FileOf};
use urd_types::path::RepoPath;
use urd_vfs::{Overlay, ROOT, RequestFs as _, Source, Vfs};

/// The lowest node id of a link: far above any number the core gives, which counts up from
/// 1.
pub const LOWEST_LINK_INO: u64 = u64::MAX - (1 << 32);

/// The node id of the first link: they count down from it, below `.urd`'s.
const FIRST_LINK_INO: u64 = u64::MAX - 3;

/// The paths of a workspace its mount shows as links to folders on the local disk: shared
/// by the mount, which answers them, and the daemon, which adds and removes them while it
/// serves.
#[derive(Debug)]
pub struct Redirections {
    links: RwLock<BTreeMap<RepoPath, Link>>,
    /// The node id the next link takes.
    next: AtomicU64,
    /// Where an emptied folder goes before it is removed.
    trash: PathBuf,
    /// The time the links show.
    made: SystemTime,
    /// The redirected paths under which the working copy holds files, as the mount found
    /// them: hidden by the redirection, not lost.
    shadows: RwLock<std::collections::BTreeSet<RepoPath>>,
}

/// A redirected path, as the mount shows it.
#[derive(Clone, Debug)]
pub(crate) struct Link {
    /// The path.
    pub(crate) path: RepoPath,
    /// Its node id.
    pub(crate) ino: u64,
    /// The folder it points at.
    pub(crate) folder: PathBuf,
    /// Whether it was asked as a bind: the helper binds the folder on it.
    pub(crate) bind: bool,
    /// Whether the mount shows it as a folder, on which the helper binds (or is about to
    /// bind) the folder: a link otherwise.
    pub(crate) bound: bool,
}

impl Link {
    /// Its name, in its folder.
    pub(crate) fn name(&self) -> &[u8] {
        self.path.name().as_bytes()
    }

    /// Its target: the folder's path.
    pub(crate) fn target(&self) -> &[u8] {
        self.folder.as_os_str().as_bytes()
    }

    /// Whether it is at the top.
    pub(crate) fn at_top(&self) -> bool {
        self.path.parent().is_none()
    }
}

impl Redirections {
    /// No redirection yet; an emptied folder goes into `trash` (emptied in place for an
    /// empty path), and the links show the time `made`.
    pub fn new(trash: &Path, made: SystemTime) -> Self {
        Self {
            links: RwLock::new(BTreeMap::new()),
            next: AtomicU64::new(FIRST_LINK_INO),
            trash: trash.to_path_buf(),
            made,
            shadows: RwLock::default(),
        }
    }

    /// Notes that the working copy holds files at `path`, which its redirection hides, if
    /// `shadows`.
    pub fn set_shadows(&self, path: &RepoPath, shadows: bool) {
        let mut set = self.shadows.write().unwrap_or_else(PoisonError::into_inner);
        if shadows {
            set.insert(path.clone());
        } else {
            set.remove(path);
        }
    }

    /// Whether the working copy holds files at the redirected path `path`, as the mount
    /// found them.
    pub fn shadows(&self, path: &RepoPath) -> bool {
        self.shadows
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(path)
    }

    fn read(&self) -> RwLockReadGuard<'_, BTreeMap<RepoPath, Link>> {
        self.links.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, BTreeMap<RepoPath, Link>> {
        self.links.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn next_ino(&self) -> u64 {
        self.next
            .fetch_sub(1, Ordering::Relaxed)
            .max(LOWEST_LINK_INO)
    }

    /// Shows `path` as a link to `folder`: whether it was not shown yet. A folder that is not
    /// there is made when the link is read.
    pub fn add(&self, path: RepoPath, folder: PathBuf) -> bool {
        let mut links = self.write();
        if links.contains_key(&path) {
            return false;
        }
        let ino = self.next_ino();
        links.insert(
            path.clone(),
            Link {
                path,
                ino,
                folder,
                bind: false,
                bound: false,
            },
        );
        true
    }

    /// Shows `path` as an empty folder, on which the privileged helper binds `folder` once
    /// the mount is made (see [`unbind`](Self::unbind) for where it can't): whether it was
    /// not shown yet.
    pub fn add_bound(&self, path: RepoPath, folder: PathBuf) -> bool {
        let mut links = self.write();
        if links.contains_key(&path) {
            return false;
        }
        let ino = self.next_ino();
        links.insert(
            path.clone(),
            Link {
                path,
                ino,
                folder,
                bind: true,
                bound: true,
            },
        );
        true
    }

    /// Shows `path`, asked as a bind, as a link: the bind could not be made. Whether it was
    /// shown as a folder.
    pub fn unbind(&self, path: &RepoPath) -> bool {
        self.write()
            .get_mut(path)
            .is_some_and(|link| std::mem::replace(&mut link.bound, false))
    }

    /// Shows `path`, asked as a bind, as a folder again, for a new mount to bind.
    pub fn rebind(&self, path: &RepoPath) {
        if let Some(link) = self.write().get_mut(path).filter(|link| link.bind) {
            link.bound = true;
        }
    }

    /// Whether the mount shows `path` as a folder the helper binds.
    pub fn is_bound(&self, path: &RepoPath) -> bool {
        self.read().get(path).is_some_and(|link| link.bound)
    }

    /// Whether `path` was asked as a bind, whether or not it could be made.
    pub fn asked_bound(&self, path: &RepoPath) -> bool {
        self.read().get(path).is_some_and(|link| link.bind)
    }

    /// The paths asked as binds, with their folders, in the order of the paths.
    pub fn binds(&self) -> Vec<(RepoPath, PathBuf)> {
        self.read()
            .values()
            .filter(|link| link.bind)
            .map(|link| (link.path.clone(), link.folder.clone()))
            .collect()
    }

    /// Shows `path` as the core has it again: the folder it was a link to, if it was one.
    pub fn remove(&self, path: &RepoPath) -> Option<PathBuf> {
        self.write().remove(path).map(|link| link.folder)
    }

    /// The folder `path` is a link to, if it is one.
    pub fn folder(&self, path: &RepoPath) -> Option<PathBuf> {
        self.read().get(path).map(|link| link.folder.clone())
    }

    /// Every redirected path with its folder, in the order of the paths.
    pub fn list(&self) -> Vec<(RepoPath, PathBuf)> {
        self.read()
            .values()
            .map(|link| (link.path.clone(), link.folder.clone()))
            .collect()
    }

    /// A redirected path inside `path`, or above it, if one is: not `path` itself.
    pub fn overlapping(&self, path: &RepoPath) -> Option<RepoPath> {
        self.read()
            .keys()
            .find(|other| other.is_ancestor_of(path) || path.is_ancestor_of(other))
            .cloned()
    }

    /// Where an emptied folder goes before it is removed.
    pub fn trash(&self) -> &Path {
        &self.trash
    }

    /// The time the links show.
    pub(crate) fn made(&self) -> SystemTime {
        self.made
    }

    /// The link at the top named `name`, if one is.
    pub(crate) fn at_top(&self, name: &[u8]) -> Option<Link> {
        self.read()
            .values()
            .find(|link| link.at_top() && link.name() == name)
            .cloned()
    }

    /// The links below the top named `name`: one of them is the entry `name` of a folder if
    /// that folder is at its folder's path.
    pub(crate) fn named_below(&self, name: &[u8]) -> Vec<Link> {
        self.read()
            .values()
            .filter(|link| !link.at_top() && link.name() == name)
            .cloned()
            .collect()
    }

    /// The links at the top, in the order of their names.
    pub(crate) fn top_links(&self) -> Vec<Link> {
        self.read()
            .values()
            .filter(|link| link.at_top())
            .cloned()
            .collect()
    }

    /// The links below the top, in the order of their paths.
    pub(crate) fn below(&self) -> Vec<Link> {
        self.read()
            .values()
            .filter(|link| !link.at_top())
            .cloned()
            .collect()
    }

    /// Whether a link is below the top.
    pub(crate) fn any_below(&self) -> bool {
        self.read().values().any(|link| !link.at_top())
    }

    /// The link whose node id is `ino`, if one is.
    pub(crate) fn by_ino(&self, ino: u64) -> Option<Link> {
        self.read().values().find(|link| link.ino == ino).cloned()
    }

    /// The link at `path`, given a new node id: as a new link, once the old one was removed.
    pub(crate) fn renew(&self, path: &RepoPath) -> Option<Link> {
        let mut links = self.write();
        let link = links.get_mut(path)?;
        link.ino = self.next_ino();
        Some(link.clone())
    }
}

/// Whether `ino` is a node of a link.
pub(crate) fn is_link_ino(ino: u64) -> bool {
    (LOWEST_LINK_INO..=FIRST_LINK_INO).contains(&ino)
}

/// The node id of the folder at `path` in `vfs`, looked up from the top, if it is a folder
/// there; the root's for no path. Each lookup made on the way is given back.
pub(crate) async fn folder_at<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: Option<&RepoPath>,
) -> Option<u64> {
    let Some(path) = path else {
        return Some(ROOT);
    };
    let mut dir = ROOT;
    let mut looked = Vec::new();
    let mut found = true;
    for name in path.components() {
        match vfs.lookup(dir, name.as_bytes()).await {
            Ok(entry) if entry.attr.kind == urd_vfs::Kind::Dir => {
                dir = entry.attr.ino;
                looked.push(dir);
            }
            Ok(entry) => {
                looked.push(entry.attr.ino);
                found = false;
                break;
            }
            Err(_) => {
                found = false;
                break;
            }
        }
    }
    for ino in looked {
        vfs.forget(ino, 1);
    }
    found.then_some(dir)
}

/// Of `links`, the one whose folder is the folder `dir` of `vfs`, if one is.
pub(crate) async fn the_one_in<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    dir: u64,
    links: Vec<Link>,
) -> Option<Link> {
    for link in links {
        if folder_at(vfs, link.path.parent().as_ref()).await == Some(dir) {
            return Some(link);
        }
    }
    None
}

/// The links whose folder is `dir`, in the order of their names: at the top straight away,
/// below it by the paths of their folders.
pub(crate) async fn links_in<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    redirections: &Redirections,
    dir: u64,
) -> Vec<Link> {
    if dir == ROOT {
        return redirections.top_links();
    }
    if !redirections.any_below() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for link in redirections.below() {
        if folder_at(vfs, link.path.parent().as_ref()).await == Some(dir) {
            found.push(link);
        }
    }
    found.sort_by(|a, b| a.name().cmp(b.name()));
    found
}

/// The links whose folder is `dir`: `known` if given (see [`links_in`]).
pub(crate) async fn links_known_or_in<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    redirections: &Redirections,
    dir: u64,
    known: Option<Vec<Link>>,
) -> Vec<Link> {
    match known {
        Some(links) => links,
        None => links_in(vfs, redirections, dir).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    #[test]
    fn a_link_below_the_top_is_told_apart_and_a_link_removed_comes_back_as_a_new_node() {
        let redirections = Redirections::new(Path::new("/trash"), SystemTime::UNIX_EPOCH);
        assert!(!redirections.any_below());
        assert!(redirections.add(path("target"), PathBuf::from("/out/target")));
        assert!(
            !redirections.any_below(),
            "a link at the top is not below it"
        );
        assert!(redirections.add(path("crates/a/target"), PathBuf::from("/out/a")));
        assert!(redirections.any_below());
        assert!(redirections.remove(&path("target")).is_some());
        assert!(redirections.any_below(), "alone below the top");

        // Removed, as `rm -rf` removes it, the link is a new node, at the same folder.
        let old = redirections.below()[0].ino;
        let renewed = redirections.renew(&path("crates/a/target")).unwrap();
        assert_ne!(renewed.ino, old);
        assert!(is_link_ino(renewed.ino));
        assert_eq!(renewed.folder, PathBuf::from("/out/a"));
        assert!(redirections.by_ino(old).is_none());
        assert_eq!(
            redirections.by_ino(renewed.ino).map(|link| link.path),
            Some(path("crates/a/target"))
        );
        assert!(redirections.renew(&path("target")).is_none());
    }

    #[test]
    fn the_node_ids_of_links_are_far_above_any_the_core_gives() {
        assert!(is_link_ino(FIRST_LINK_INO));
        assert!(is_link_ino(LOWEST_LINK_INO));
        for ino in [ROOT, 1 << 32, 1 << 48, u64::MAX / 2, LOWEST_LINK_INO - 1] {
            assert!(!is_link_ino(ino), "{ino}");
        }
        assert!(!is_link_ino(FIRST_LINK_INO + 1), "the nodes of `.urd`");
    }
}
