//! Git's files, for a working copy that is a git checkout: where git keeps the checkout's
//! repository, its own exclusions, and the user's global ignore file, as git's
//! configuration names it.
//!
//! A repository made in a git checkout follows git's ignore rules (the key `ignore.git`, see
//! [`config`](crate::config)): a status reads `.gitignore` after `.urdignore` in each
//! directory (`urd-wc` does that), then the patterns of two files outside the tree, which
//! this module finds and reads at every status, so that they are never copies that drift:
//!
//! 1. **git's own exclusions**: `info/exclude` in the repository's common directory. That is
//!    `.git` at the top of the working copy, a directory; or the directory that a `.git`
//!    file names (`gitdir: PATH`, as git's worktrees and submodules have), and from there
//!    the one its file `commondir` names, if it has one;
//! 2. **the user's global file**: the one git's configuration names (`core.excludesFile`),
//!    else `$XDG_CONFIG_HOME/git/ignore`, else `$HOME/.config/git/ignore`.
//!
//! A missing file holds no pattern. One that can't be applied, not UTF-8 or larger than
//! 1 MiB, fails the status (`invalid-config`), rather than letting files show up that git's
//! rules leave out: as a problem of a status it would need a path of the working copy, which
//! the global file has not.
//!
//! **No process is started**: git is never asked. Where git's configuration is, and what
//! of it is read:
//!
//! - the system's file: `$GIT_CONFIG_SYSTEM`, else `/etc/gitconfig` on the systems of the
//!   Unix family; none on Windows, where its place depends on where git is installed; none
//!   at all if `$GIT_CONFIG_NOSYSTEM` is true;
//! - the user's: `$GIT_CONFIG_GLOBAL` alone if it is set, else
//!   `$XDG_CONFIG_HOME/git/config` (`$HOME/.config/git/config` without that variable), then
//!   `$HOME/.gitconfig`;
//! - the repository's: `config` in its common directory;
//! - in each, the files it includes (`include.path`), from the directory of the file that
//!   includes them, ten deep at most.
//!
//! The last value of `core.excludesFile` wins, as in git. Not read: conditional includes
//! (`includeIf`), a worktree's own file (`config.worktree`), and what git takes from its
//! command line or its variables (`-c`, `GIT_CONFIG_COUNT`). The value is a path: `~/` is
//! the home (`$HOME`, else `%USERPROFILE%` on Windows), a relative path is from the top of
//! the working copy, where git runs, and an empty value names no file: then git reads no
//! global file at all, not even the default one. `~user/` and `%(prefix)/` name nothing here.
//! A line of git's configuration that does not parse is a warning, and the values of its
//! file before it count.
//!
//! Paths read from git's files are taken name by name: `..` goes up one name, without
//! asking the disk, so a link on the way is not followed back.

mod configuration;

use std::io;
use std::path::{Component, Path, PathBuf};

use urd_env::{EntryKind, Env, File, Fs, OpenOptions};
use urd_wc::GitRules;
use urd_wc::ignore::{MAX_LEN, Patterns};

use crate::context::{System, Vars};
use crate::failure::Failure;
use crate::repository::DIR_NAME;

/// The name of git's directory, or of the file that names it, at the top of a checkout.
pub const GIT_DIR: &str = ".git";

/// Which ignore rules a status follows: Urd's files alone, or git's rules too, with the
/// variables that say where git's files are. And, as they are the rules of the same disk,
/// whether the system makes links in the working copy (`checkout.links`): where it makes
/// none, a status, a commit and a diff take a file where the base has a link for that link
/// (see [`urd_wc::Options::without_links`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IgnoreRules {
    git: Option<Vars>,
    without_links: bool,
}

impl IgnoreRules {
    /// Urd's ignore files alone: `.urdignore`.
    pub fn urd() -> Self {
        Self::default()
    }

    /// Git's rules too, finding git's files through `vars`.
    pub fn git(vars: Vars) -> Self {
        Self {
            git: Some(vars),
            without_links: false,
        }
    }

    /// The same rules, in a working copy where the system makes no links.
    #[must_use]
    pub fn without_links(mut self) -> Self {
        self.without_links = true;
        self
    }

    /// Whether git's rules are followed.
    pub fn follows_git(&self) -> bool {
        self.git.is_some()
    }

    /// Whether the system makes links in the working copy: see
    /// [`IgnoreRules::without_links`].
    pub fn makes_links(&self) -> bool {
        !self.without_links
    }

    /// `options` for a status of the working copy at `top` that follows these rules: with
    /// git's rules, git's files outside the tree read now; without links where the system
    /// makes none. Warnings go to `warnings`.
    ///
    /// # Errors
    ///
    /// `invalid-config` if one of git's files can't be applied; `io` if one can't be read.
    pub async fn options<E: Env>(
        &self,
        env: &E,
        top: &Path,
        options: urd_wc::Options,
        warnings: &mut Vec<String>,
    ) -> Result<urd_wc::Options, Failure> {
        let options = if self.without_links {
            options.without_links()
        } else {
            options
        };
        let Some(vars) = &self.git else {
            return Ok(options);
        };
        let rules = rules(env, vars, top, warnings).await?;
        Ok(options.with_git_rules(rules))
    }
}

/// Git's files outside the tree of a checkout, as [`outside_files`] finds them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outside {
    /// Git's own exclusions: `info/exclude` in the common directory, if `.git` leads to one.
    pub exclude: Option<PathBuf>,
    /// The user's global file, if git's configuration or the variables name one.
    pub global: Option<PathBuf>,
}

/// Whether the directory `top` holds an entry [`GIT_DIR`]: a directory, a file or a link.
/// Blocking work.
///
/// # Errors
///
/// If the system can't tell.
pub fn holds_git<F: Fs>(fs: &F, top: &Path) -> io::Result<bool> {
    match fs.metadata(&top.join(GIT_DIR)) {
        Ok(found) => Ok(matches!(
            found.kind,
            EntryKind::Dir | EntryKind::File | EntryKind::Symlink
        )),
        Err(error) if absent(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `error` says that nothing is at a path.
fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Git's files outside the tree of the checkout at `top`, with `vars` saying where the
/// user's are. Blocking work. What can't be read of git's configuration, or of a `.git`
/// file, is a warning in `warnings`.
pub fn outside_files<F: Fs>(
    fs: &F,
    vars: &Vars,
    top: &Path,
    warnings: &mut Vec<String>,
) -> Outside {
    let common = common_dir(fs, top, warnings);
    let home = home(vars, top);
    let mut files = Vec::new();
    if !vars.get("GIT_CONFIG_NOSYSTEM").is_some_and(is_true) {
        match vars.get("GIT_CONFIG_SYSTEM") {
            Some(file) => files.push(top.join(file)),
            None if vars.system() == System::Unix => files.push(PathBuf::from("/etc/gitconfig")),
            None => {}
        }
    }
    if let Some(file) = vars.get("GIT_CONFIG_GLOBAL") {
        files.push(top.join(file));
    } else {
        files.extend(xdg_file(vars, home.as_deref(), top, "config"));
        files.extend(home.as_ref().map(|home| home.join(".gitconfig")));
    }
    files.extend(common.as_ref().map(|common| common.join("config")));
    let global = match configuration::excludes_file(fs, &files, home.as_deref(), warnings) {
        Some(value) => pathname(&value, home.as_deref(), top),
        None => xdg_file(vars, home.as_deref(), top, "ignore"),
    };
    Outside {
        exclude: common.map(|common| common.join("info").join("exclude")),
        global,
    }
}

/// Git's file `name` under the user's directory of configuration: `$XDG_CONFIG_HOME/git`,
/// else `$HOME/.config/git`. A relative variable is from `top`, where git runs.
fn xdg_file(vars: &Vars, home: Option<&Path>, top: &Path, name: &str) -> Option<PathBuf> {
    let dir = match vars.get("XDG_CONFIG_HOME") {
        Some(dir) => top.join(dir),
        None => home?.join(".config"),
    };
    Some(dir.join("git").join(name))
}

/// The user's home: `$HOME`, else on Windows `%USERPROFILE%`; from `top`, where git runs,
/// if it is relative.
fn home(vars: &Vars, top: &Path) -> Option<PathBuf> {
    vars.get("HOME")
        .or_else(|| {
            (vars.system() == System::Windows)
                .then(|| vars.get("USERPROFILE"))
                .flatten()
        })
        .map(|home| top.join(home))
}

/// Whether a variable of git's that holds a truth value says true, as git reads it.
fn is_true(value: &std::ffi::OsStr) -> bool {
    let value = value.to_string_lossy().to_ascii_lowercase();
    !matches!(value.as_str(), "" | "false" | "no" | "off" | "0")
}

/// The path that git's configuration gives as `value`, from `base` if it is relative: `~/`
/// is `home`. `None` for an empty value, and for what can't be expanded here.
fn pathname(value: &str, home: Option<&Path>, base: &Path) -> Option<PathBuf> {
    let path = if value.is_empty() {
        return None;
    } else if value == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home?.join(rest)
    } else if value.starts_with('~') || value.starts_with("%(prefix)/") {
        return None;
    } else {
        base.join(value)
    };
    Some(by_names(&path))
}

/// `path` with `.` dropped and each `..` taking off the name before it, without asking the
/// disk. At the root, `..` is the root.
fn by_names(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other),
        }
    }
    out
}

/// The common directory of the git repository of the checkout at `top`: `.git` if it is a
/// directory, else the one a `.git` file names; then the one its `commondir` names, if any.
/// `None` without `.git`; a `.git` that names nothing is a warning too.
fn common_dir<F: Fs>(fs: &F, top: &Path, warnings: &mut Vec<String>) -> Option<PathBuf> {
    let dot_git = top.join(GIT_DIR);
    let git_dir = match fs.metadata(&dot_git) {
        Ok(found) if found.kind == EntryKind::File => {
            let named = read_small(fs, &dot_git)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .and_then(|text| {
                    let line = text.lines().next()?.trim_end_matches(['\r', '\n']);
                    line.strip_prefix("gitdir: ").map(str::to_owned)
                });
            let Some(named) = named else {
                warnings.push(format!(
                    "{} does not name git's directory (`gitdir: PATH`): git's own exclusions \
                     are not read",
                    dot_git.display()
                ));
                return None;
            };
            by_names(&top.join(named))
        }
        Ok(found) if matches!(found.kind, EntryKind::Dir | EntryKind::Symlink) => dot_git,
        _ => return None,
    };
    let commondir = git_dir.join("commondir");
    match read_small(fs, &commondir) {
        Ok(Some(bytes)) => {
            let text = String::from_utf8_lossy(&bytes);
            let named = text.lines().next().unwrap_or("").trim_end();
            Some(by_names(&git_dir.join(named)))
        }
        _ => Some(git_dir),
    }
}

/// The bytes of the small file at `path`, if it is there: up to [`MAX_LEN`] and one byte
/// more, so that a larger file is told.
fn read_small<F: Fs>(fs: &F, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if absent(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.len()?.min(MAX_LEN + 1);
    let mut bytes = vec![0; usize::try_from(len).unwrap_or(0)];
    let mut at = 0;
    while at < bytes.len() {
        match file.read_at(&mut bytes[at..], at as u64) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(at);
    Ok(Some(bytes))
}

/// Git's rules for a status of the checkout at `top`: the patterns of its exclusions, then
/// of the user's global file, read now, in one piece of blocking work.
///
/// # Errors
///
/// `invalid-config` if a file is larger than [`MAX_LEN`] or not UTF-8; `io` if one can't be
/// read.
pub async fn rules<E: Env>(
    env: &E,
    vars: &Vars,
    top: &Path,
    warnings: &mut Vec<String>,
) -> Result<GitRules, Failure> {
    let (fs, vars, top) = (env.fs().clone(), vars.clone(), top.to_path_buf());
    let (rules, found) = env
        .blocking(move || {
            let mut warnings = Vec::new();
            let outside = outside_files(&fs, &vars, &top, &mut warnings);
            let mut rules = GitRules::new();
            for file in [outside.exclude, outside.global].into_iter().flatten() {
                rules = rules.with_patterns(patterns(&fs, &file)?);
            }
            Ok::<_, Failure>((rules, warnings))
        })
        .await?;
    warnings.extend(found);
    Ok(rules)
}

/// The patterns of git's ignore file at `path`: none if it is missing.
fn patterns<F: Fs>(fs: &F, path: &Path) -> Result<Patterns, Failure> {
    let bytes = match read_small(fs, path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Patterns::default()),
        Err(error) => return Err(Failure::io("can't read", Some(path), &error)),
    };
    let cannot = |at: Option<(usize, usize)>, why: &str| {
        let mut failure = crate::config::invalid_config(path, at, None, why);
        failure.hint = Some(format!(
            "fix it, or stop following git's ignore rules: `ignore.git = false` in {DIR_NAME}/{}",
            crate::config::FILE_NAME
        ));
        failure
    };
    if bytes.len() as u64 > MAX_LEN {
        return Err(cannot(
            None,
            &format!("git's ignore file is larger than {MAX_LEN} bytes"),
        ));
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => Ok(Patterns::parse(text)),
        Err(error) => {
            let valid = &bytes[..error.valid_up_to()];
            let at = crate::config::line_column(&String::from_utf8_lossy(valid), valid.len());
            Err(cannot(Some(at), "git's ignore file is not UTF-8 text"))
        }
    }
}

/// The file of git's own exclusions of the checkout at `top`, if `.git` leads to git's
/// directory. Blocking work; a `.git` that names nothing is a warning.
pub fn exclude_file<F: Fs>(fs: &F, top: &Path, warnings: &mut Vec<String>) -> Option<PathBuf> {
    common_dir(fs, top, warnings).map(|common| common.join("info").join("exclude"))
}

/// The line that leaves out Urd's directory at the top of a checkout, in git's exclusions.
pub fn exclusion() -> String {
    format!("/{DIR_NAME}/")
}

/// Adds [`exclusion`] to git's exclusions at `exclude`, made if missing with its directory,
/// unless a line equal to it is there: whether it added it. Durable when it returns.
/// Blocking work.
///
/// # Errors
///
/// `io` if the disk fails.
pub fn exclude_urd<F: Fs>(fs: &F, exclude: &Path) -> Result<bool, Failure> {
    let line = exclusion();
    let before = read_small(fs, exclude)
        .map_err(|error| Failure::io("can't read", Some(exclude), &error))?;
    let before = before.unwrap_or_default();
    let there = before
        .split(|&byte| byte == b'\n')
        .any(|text| text.strip_suffix(b"\r").unwrap_or(text) == line.as_bytes());
    if there {
        return Ok(false);
    }
    let io = |what: &str, at: &Path| {
        let at = at.to_path_buf();
        let what = what.to_owned();
        move |error: io::Error| Failure::io(&what, Some(&at), &error)
    };
    // The directories to sync: those made, and the one above the highest of them.
    let info = exclude.parent().unwrap_or(exclude);
    let mut synced = Vec::new();
    let mut dir = Some(info);
    while let Some(here) = dir {
        synced.push(here.to_path_buf());
        match fs.metadata(here) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => dir = here.parent(),
            Err(error) => return Err(Failure::io("can't look at", Some(here), &error)),
        }
    }
    fs.create_dir_all(info).map_err(io("can't make", info))?;
    let file = fs
        .open(exclude, &OpenOptions::create())
        .map_err(io("can't write", exclude))?;
    let len = file.len().map_err(io("can't read", exclude))?;
    let mut bytes = Vec::new();
    if len > 0 && before.last() != Some(&b'\n') {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    file.write_all_at(&bytes, len)
        .and_then(|()| file.sync_data())
        .map_err(io("can't write", exclude))?;
    if len == 0 {
        for dir in synced.iter().rev() {
            fs.sync_dir(dir).map_err(io("can't sync", dir))?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_taken_name_by_name() {
        let cases = [
            ("/a/b/../c", "/a/c"),
            ("/a/./b", "/a/b"),
            ("/a/b/c/../..", "/a"),
            ("/..", "/"),
            ("a/../../b", "../b"),
        ];
        for (given, expected) in cases {
            assert_eq!(
                by_names(Path::new(given)),
                PathBuf::from(expected),
                "{given}"
            );
        }
    }

    #[test]
    fn a_truth_value_of_git_s() {
        for value in ["1", "true", "YES", "on", "2"] {
            assert!(is_true(std::ffi::OsStr::new(value)), "{value}");
        }
        for value in ["", "0", "false", "No", "off"] {
            assert!(!is_true(std::ffi::OsStr::new(value)), "{value}");
        }
    }

    #[test]
    fn a_path_of_git_s_configuration() {
        let (home, base) = (Path::new("/h"), Path::new("/w"));
        assert_eq!(pathname("", Some(home), base), None);
        assert_eq!(pathname("~", Some(home), base), Some(PathBuf::from("/h")));
        assert_eq!(pathname("~/x", Some(home), base), Some(home.join("x")));
        assert_eq!(pathname("~/x", None, base), None);
        assert_eq!(pathname("~ann/x", Some(home), base), None);
        assert_eq!(pathname("%(prefix)/x", Some(home), base), None);
        assert_eq!(pathname("x/y", Some(home), base), Some(base.join("x/y")));
    }
}
