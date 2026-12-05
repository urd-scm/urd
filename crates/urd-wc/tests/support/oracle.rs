//! The comparison written in the tests: it reads every file, trusts nothing, and says what
//! a status must answer. It is written apart from the crate, and as plainly as possible.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use urd_env::{EntryKind, File, Fs, OpenOptions};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;
use urd_wc::{Change, FileState, Filter, MemBase};

/// What the disk holds under `root`: every file and link that a status must see, read in
/// full, given the base and the filter. To be called inside one piece of blocking work, so
/// that nothing changes meanwhile in the simulation.
pub(crate) fn truth<F: Fs>(
    fs: &F,
    root: &Path,
    base: &MemBase,
    filter: &dyn Filter,
    admin: &str,
) -> io::Result<BTreeMap<RepoPath, FileState>> {
    let files = base.files();
    let mut held: BTreeSet<RepoPath> = BTreeSet::new();
    for path in files.keys() {
        let mut up = Some(path.clone());
        while let Some(path) = up {
            up = path.parent();
            held.insert(path);
        }
    }
    let mut out = BTreeMap::new();
    walk(fs, root, None, &files, &held, filter, admin, &mut out)?;
    Ok(out)
}

#[allow(clippy::too_many_arguments, reason = "a plain recursive walk")]
fn walk<F: Fs>(
    fs: &F,
    dir: &Path,
    at: Option<&RepoPath>,
    files: &BTreeMap<RepoPath, FileState>,
    held: &BTreeSet<RepoPath>,
    filter: &dyn Filter,
    admin: &str,
    out: &mut BTreeMap<RepoPath, FileState>,
) -> io::Result<()> {
    for entry in fs.read_dir(dir)? {
        let name = entry.name.to_str().unwrap();
        if at.is_none() && name == admin {
            continue;
        }
        let path = match at {
            Some(at) => RepoPath::new(format!("{at}/{name}")).unwrap(),
            None => RepoPath::new(name).unwrap(),
        };
        let sys = dir.join(&entry.name);
        let found = fs.metadata(&sys)?;
        let is_dir = found.kind == EntryKind::Dir;
        if !held.contains(&path) && filter.excludes(&path, is_dir) {
            continue;
        }
        match found.kind {
            EntryKind::Dir => walk(fs, &sys, Some(&path), files, held, filter, admin, out)?,
            EntryKind::Symlink => {
                let target = fs.read_link(&sys)?;
                let text = target.to_str().unwrap();
                let text = if cfg!(windows) {
                    text.replace('\\', "/")
                } else {
                    text.to_owned()
                };
                out.insert(path, FileState::of(text.as_bytes(), FileKind::Symlink));
            }
            EntryKind::File => {
                let file = fs.open(&sys, &OpenOptions::read_only())?;
                let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
                file.read_exact_at(&mut bytes, 0)?;
                let base_kind = files.get(&path).map(|state| state.kind);
                let executable = found
                    .executable
                    .unwrap_or(base_kind == Some(FileKind::Executable));
                let kind = if executable {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                };
                out.insert(path, FileState::of(&bytes, kind));
            }
            EntryKind::Other => panic!("the tests make no special files here"),
        }
    }
    Ok(())
}

/// The changes from `base` to `truth`, in the order of paths.
pub(crate) fn changes(base: &MemBase, truth: &BTreeMap<RepoPath, FileState>) -> Vec<Change> {
    let files = base.files();
    let paths: BTreeSet<&RepoPath> = files.keys().chain(truth.keys()).collect();
    paths
        .into_iter()
        .filter_map(|path| match (files.get(path), truth.get(path)) {
            (Some(was), Some(now)) if was != now => Some(Change::Modified {
                path: path.clone(),
                was: *was,
                now: *now,
            }),
            (Some(was), None) => Some(Change::Removed {
                path: path.clone(),
                was: *was,
            }),
            (None, Some(now)) => Some(Change::Added {
                path: path.clone(),
                now: *now,
            }),
            _ => None,
        })
        .collect()
}
