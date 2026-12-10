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
    truth_ignoring(fs, root, base, filter, admin, None)
}

/// The same, and what the base lacks is left out too where the files named `ignore` say,
/// in the directory that holds them or any below. They are read as lists of names, a line
/// each, blank lines and comments apart: so they must hold only names of files, without
/// any character a pattern reads otherwise, and with no directory of those names.
pub(crate) fn truth_ignoring<F: Fs>(
    fs: &F,
    root: &Path,
    base: &MemBase,
    filter: &dyn Filter,
    admin: &str,
    ignore: Option<&str>,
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
    let mut walk = Walk {
        files: &files,
        held: &held,
        filter,
        admin,
        ignore,
        ignored: Vec::new(),
    };
    walk.dir(fs, root, None, &mut out)?;
    Ok(out)
}

/// What a walk of the working copy needs as it goes down.
struct Walk<'a> {
    files: &'a BTreeMap<RepoPath, FileState>,
    held: &'a BTreeSet<RepoPath>,
    filter: &'a dyn Filter,
    admin: &'a str,
    ignore: Option<&'a str>,
    /// The names that the ignore files of the directories above leave out, and the one's of
    /// the directory walked.
    ignored: Vec<BTreeSet<String>>,
}

impl Walk<'_> {
    /// The names that the ignore file of `dir` leaves out, if it has one that applies.
    fn ignore_file<F: Fs>(&self, fs: &F, dir: &Path) -> io::Result<BTreeSet<String>> {
        let Some(name) = self.ignore else {
            return Ok(BTreeSet::new());
        };
        let path = dir.join(name);
        // A disk that fails is no answer: never taken for a file that is not there.
        match fs.metadata(&path) {
            Ok(found) if found.kind == EntryKind::File => {}
            Ok(_) => return Ok(BTreeSet::new()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(error) => return Err(error),
        }
        let file = fs.open(&path, &OpenOptions::read_only())?;
        let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
        file.read_exact_at(&mut bytes, 0)?;
        let text = String::from_utf8(bytes).unwrap();
        Ok(text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect())
    }

    fn dir<F: Fs>(
        &mut self,
        fs: &F,
        dir: &Path,
        at: Option<&RepoPath>,
        out: &mut BTreeMap<RepoPath, FileState>,
    ) -> io::Result<()> {
        let names = self.ignore_file(fs, dir)?;
        self.ignored.push(names);
        let walked = self.entries(fs, dir, at, out);
        self.ignored.pop();
        walked
    }

    fn entries<F: Fs>(
        &mut self,
        fs: &F,
        dir: &Path,
        at: Option<&RepoPath>,
        out: &mut BTreeMap<RepoPath, FileState>,
    ) -> io::Result<()> {
        let (files, held, filter, admin) = (self.files, self.held, self.filter, self.admin);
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
            let ignored = self.ignored.iter().any(|names| names.contains(name));
            if !held.contains(&path) && (filter.excludes(&path, is_dir) || ignored) {
                continue;
            }
            self.entry(fs, &sys, &path, &found, files, out)?;
        }
        Ok(())
    }

    fn entry<F: Fs>(
        &mut self,
        fs: &F,
        sys: &Path,
        path: &RepoPath,
        found: &urd_env::Metadata,
        files: &BTreeMap<RepoPath, FileState>,
        out: &mut BTreeMap<RepoPath, FileState>,
    ) -> io::Result<()> {
        let path = path.clone();
        match found.kind {
            EntryKind::Dir => self.dir(fs, sys, Some(&path), out)?,
            EntryKind::Symlink => {
                let target = fs.read_link(sys)?;
                let text = target.to_str().unwrap();
                let text = if cfg!(windows) {
                    text.replace('\\', "/")
                } else {
                    text.to_owned()
                };
                out.insert(path, FileState::of(text.as_bytes(), FileKind::Symlink));
            }
            EntryKind::File => {
                let file = fs.open(sys, &OpenOptions::read_only())?;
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
        Ok(())
    }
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
