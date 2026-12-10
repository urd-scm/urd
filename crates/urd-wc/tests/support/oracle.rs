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

/// The rules of ignore files that [`truth_with`] follows, in a form the trial's files keep
/// to: each line of a file is blank, a comment, or a plain name, maybe with `!` before it, a
/// `/` before it (anchored at the file's directory), and a `/` after it (directories only);
/// or a path of plain names, anchored at the file's directory. No wildcard, no escape.
#[derive(Clone, Debug, Default)]
pub(crate) struct Rules {
    /// The names of the ignore files of each directory, the first deciding first.
    pub(crate) names: Vec<String>,
    /// The texts of the files outside the tree, the first deciding first, from the root.
    pub(crate) outside: Vec<String>,
    /// Git's rules: a directory holding `.git` is a repository, and `.git` at the root is
    /// left out.
    pub(crate) git: bool,
}

/// One line of an ignore file, as [`Rules`] allows.
#[derive(Clone, Debug)]
struct Line {
    negative: bool,
    dir_only: bool,
    /// Matched against the path from the file's directory, rather than the name alone.
    anchored: bool,
    pattern: String,
}

/// The lines of an ignore file that holds `text`.
fn lines(text: &str) -> Vec<Line> {
    text.split('\n')
        .filter_map(|line| {
            // A NUL ends a line's pattern, as in git.
            let line = line.split('\0').next().unwrap_or("");
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (negative, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            let pattern = if anchored {
                line.strip_prefix('/').unwrap_or(line)
            } else {
                line
            };
            (!pattern.is_empty()).then(|| Line {
                negative,
                dir_only,
                anchored,
                pattern: pattern.to_owned(),
            })
        })
        .collect()
}

/// What the lines of one file say of `path`, from the file's directory `dir` (`None`: the
/// root): the last line that matches decides.
fn says(lines: &[Line], dir: Option<&RepoPath>, path: &RepoPath, is_dir: bool) -> Option<bool> {
    let relative = match dir {
        None => path.as_str(),
        Some(dir) => path
            .as_str()
            .strip_prefix(dir.as_str())
            .and_then(|rest| rest.strip_prefix('/'))?,
    };
    lines
        .iter()
        .rev()
        .filter(|line| is_dir || !line.dir_only)
        .find(|line| {
            if line.anchored {
                relative == line.pattern
            } else {
                path.name() == line.pattern
            }
        })
        .map(|line| !line.negative)
}

/// What a status must see of the working copy under `root`, given the base and the filter,
/// following `rules`: every file and link it must report, read in full, and the directories
/// that hold a repository of their own and that nothing leaves out, which it must report as
/// problems. To be called inside one piece of blocking work.
///
/// A path the base lacks is left out if the filter leaves it out, or a directory above it
/// that the base holds is left out by the ignore files, or the ignore files leave it out:
/// those of its directory and of each above, the deepest first, each directory's in the
/// order of `rules.names`, then the files outside the tree. A directory below the root that
/// holds `admin` (a directory or a link), or with git's rules `.git` (a directory, a file or a
/// link), is a repository: never entered.
pub(crate) fn truth_with<F: Fs>(
    fs: &F,
    root: &Path,
    base: &MemBase,
    filter: &dyn Filter,
    admin: &str,
    rules: &Rules,
) -> io::Result<(BTreeMap<RepoPath, FileState>, BTreeSet<RepoPath>)> {
    let files = base.files();
    let mut held: BTreeSet<RepoPath> = BTreeSet::new();
    for path in files.keys() {
        let mut up = Some(path.clone());
        while let Some(path) = up {
            up = path.parent();
            held.insert(path);
        }
    }
    let outside: Vec<Vec<Line>> = rules.outside.iter().map(|text| lines(text)).collect();
    let mut walk = RulesWalk {
        files: &files,
        held: &held,
        filter,
        admin,
        rules,
        outside,
        levels: Vec::new(),
        out: BTreeMap::new(),
        nested: BTreeSet::new(),
    };
    walk.dir(fs, root, None, false)?;
    Ok((walk.out, walk.nested))
}

/// A walk of [`truth_with`].
struct RulesWalk<'a> {
    files: &'a BTreeMap<RepoPath, FileState>,
    held: &'a BTreeSet<RepoPath>,
    filter: &'a dyn Filter,
    admin: &'a str,
    rules: &'a Rules,
    outside: Vec<Vec<Line>>,
    /// The ignore files that apply, by directory, the root's first: each directory's in the
    /// order of `rules.names`.
    levels: Vec<(Option<RepoPath>, Vec<Vec<Line>>)>,
    out: BTreeMap<RepoPath, FileState>,
    nested: BTreeSet<RepoPath>,
}

impl RulesWalk<'_> {
    /// What the ignore files say of `path`: the deepest directory's first, then the files
    /// outside the tree.
    fn decide(&self, path: &RepoPath, is_dir: bool) -> Option<bool> {
        for (dir, files) in self.levels.iter().rev() {
            for lines in files {
                if let Some(decision) = says(lines, dir.as_ref(), path, is_dir) {
                    return Some(decision);
                }
            }
        }
        self.outside
            .iter()
            .find_map(|lines| says(lines, None, path, is_dir))
    }

    /// The lines of the ignore file `name` of the directory `dir`, if it is a regular file.
    fn ignore_file<F: Fs>(fs: &F, dir: &Path, name: &str) -> io::Result<Option<Vec<Line>>> {
        let path = dir.join(name);
        match fs.metadata(&path) {
            Ok(found) if found.kind == EntryKind::File => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = fs.open(&path, &OpenOptions::read_only())?;
        let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
        file.read_exact_at(&mut bytes, 0)?;
        Ok(Some(lines(&String::from_utf8(bytes).unwrap())))
    }

    /// Whether the directory `sys` holds a repository of its own.
    fn holds_repository<F: Fs>(&self, fs: &F, sys: &Path) -> io::Result<bool> {
        let kind = |name: &str| match fs.metadata(&sys.join(name)) {
            Ok(found) => Ok(Some(found.kind)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        if matches!(kind(self.admin)?, Some(EntryKind::Dir | EntryKind::Symlink)) {
            return Ok(true);
        }
        Ok(self.rules.git
            && matches!(
                kind(".git")?,
                Some(EntryKind::Dir | EntryKind::File | EntryKind::Symlink)
            ))
    }

    /// Walks the directory `sys`, at `at`; `everything` if everything below it that the base
    /// lacks is left out.
    fn dir<F: Fs>(
        &mut self,
        fs: &F,
        sys: &Path,
        at: Option<&RepoPath>,
        everything: bool,
    ) -> io::Result<()> {
        let mut files = Vec::new();
        if !everything {
            for name in &self.rules.names {
                if let Some(lines) = Self::ignore_file(fs, sys, name)? {
                    files.push(lines);
                }
            }
        }
        self.levels.push((at.cloned(), files));
        let walked = self.entries(fs, sys, at, everything);
        self.levels.pop();
        walked
    }

    fn entries<F: Fs>(
        &mut self,
        fs: &F,
        sys: &Path,
        at: Option<&RepoPath>,
        everything: bool,
    ) -> io::Result<()> {
        for entry in fs.read_dir(sys)? {
            let name = entry.name.to_str().unwrap();
            if at.is_none() && (name == self.admin || self.rules.git && name == ".git") {
                continue;
            }
            let path = match at {
                Some(at) => RepoPath::new(format!("{at}/{name}")).unwrap(),
                None => RepoPath::new(name).unwrap(),
            };
            let sys = sys.join(&entry.name);
            let found = fs.metadata(&sys)?;
            let is_dir = found.kind == EntryKind::Dir;
            let held = self.held.contains(&path);
            if !held
                && (everything
                    || self.filter.excludes(&path, is_dir)
                    || self.decide(&path, is_dir) == Some(true))
            {
                continue;
            }
            match found.kind {
                EntryKind::Dir => {
                    // Below a directory the base holds anything at (a directory, or a file
                    // it replaced) that the ignore files leave out, everything the base lacks
                    // is left out; and such a directory where the base has no directory is
                    // not entered at all.
                    let below = everything || held && self.decide(&path, true) == Some(true);
                    let held_dir = self.files.keys().any(|file| {
                        file.as_str()
                            .strip_prefix(path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                    });
                    if below && !held_dir {
                        continue;
                    }
                    if self.holds_repository(fs, &sys)? {
                        self.nested.insert(path);
                        continue;
                    }
                    self.dir(fs, &sys, Some(&path), below)?;
                }
                EntryKind::Symlink => {
                    let target = fs.read_link(&sys)?;
                    let text = target.to_str().unwrap();
                    let text = if cfg!(windows) {
                        text.replace('\\', "/")
                    } else {
                        text.to_owned()
                    };
                    self.out
                        .insert(path, FileState::of(text.as_bytes(), FileKind::Symlink));
                }
                EntryKind::File => {
                    let file = fs.open(&sys, &OpenOptions::read_only())?;
                    let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
                    file.read_exact_at(&mut bytes, 0)?;
                    let base_kind = self.files.get(&path).map(|state| state.kind);
                    let executable = found
                        .executable
                        .unwrap_or(base_kind == Some(FileKind::Executable));
                    let kind = if executable {
                        FileKind::Executable
                    } else {
                        FileKind::Regular
                    };
                    self.out.insert(path, FileState::of(&bytes, kind));
                }
                EntryKind::Other => panic!("the tests make no special files here"),
            }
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
