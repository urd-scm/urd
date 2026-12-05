//! The one place where the paths of the repository meet the paths of the system.
//!
//! A [`RepoPath`] has `/` between its names on every system. A system path is built from
//! one name by name, and never by joining strings; a name the system lists becomes a
//! [`Name`] here, or says why it can't. The text of a link's target is made here too.

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

use urd_types::path::{Name, PathError, RepoPath};

use crate::status::ProblemKind;

/// Whether `\` separates the names of a link's target, as on Windows.
const BACKSLASH_SEPARATES: bool = cfg!(windows);

/// The text of a link's target, as a repository keeps it: UTF-8, with `/` between names.
/// `None` if the target is not UTF-8.
///
/// On Windows, every `\` becomes `/`. Elsewhere `\` is an ordinary character of a name, and
/// stays.
pub(crate) fn link_text(target: &Path) -> Option<String> {
    text_of(target.as_os_str(), BACKSLASH_SEPARATES)
}

fn text_of(target: &OsStr, backslash_separates: bool) -> Option<String> {
    let text = target.to_str()?;
    Some(if backslash_separates {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    })
}

/// The name the system listed as `name`, as a [`Name`], or why it can't be one.
pub(crate) fn name_of(name: &OsStr) -> Result<Name, ProblemKind> {
    let text = name.to_str().ok_or(ProblemKind::NotUtf8)?;
    Name::new(text).map_err(ProblemKind::InvalidName)
}

/// The path of `name` in the directory `dir` (`None`: the root).
pub(crate) fn child(dir: Option<&RepoPath>, name: &Name) -> Result<RepoPath, PathError> {
    match dir {
        Some(dir) => dir.join(name),
        None => Ok(RepoPath::from(name.clone())),
    }
}

/// The system path of `path` in the working copy at `root`.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidInput`] if a name of `path` is not a single name for the system,
/// such as `a\b` or `c:` on Windows: no file of the working copy can have it.
pub(crate) fn system_path(root: &Path, path: &RepoPath) -> io::Result<PathBuf> {
    let mut out = root.to_path_buf();
    for name in path.components() {
        let mut parts = Path::new(name).components();
        match (parts.next(), parts.next()) {
            (Some(Component::Normal(part)), None) if part == OsStr::new(name) => out.push(part),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name:?} is not a single name on this system"),
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_target_keeps_its_backslashes_unless_they_separate_names() {
        let target = OsStr::new(r"a\b/c");
        assert_eq!(text_of(target, false).as_deref(), Some(r"a\b/c"));
        assert_eq!(text_of(target, true).as_deref(), Some("a/b/c"));
        assert_eq!(
            link_text(Path::new("../x/y")).as_deref(),
            Some("../x/y"),
            "a target with `/` alone is the same everywhere"
        );
    }

    #[test]
    fn names_become_names_or_say_why_not() {
        assert_eq!(
            name_of(OsStr::new("a.txt")),
            Ok(Name::new("a.txt").unwrap())
        );
        let long = "x".repeat(300);
        assert!(matches!(
            name_of(OsStr::new(&long)),
            Err(ProblemKind::InvalidName(PathError::NameTooLong { .. }))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_is_a_problem() {
        use std::os::unix::ffi::OsStrExt as _;
        assert_eq!(
            name_of(OsStr::from_bytes(b"caf\xe9")),
            Err(ProblemKind::NotUtf8)
        );
        assert_eq!(text_of(OsStr::from_bytes(b"\xff"), false), None);
    }

    #[test]
    fn paths_join_their_parents() {
        let a = Name::new("a").unwrap();
        let ab: RepoPath = "a/b".parse().unwrap();
        assert_eq!(child(None, &a).unwrap().as_str(), "a");
        assert_eq!(child(Some(&ab), &a).unwrap().as_str(), "a/b/a");
        let deep = RepoPath::new("d/".repeat(2047) + "d").unwrap();
        assert!(matches!(
            child(Some(&deep), &a),
            Err(PathError::TooLong { .. })
        ));
    }

    #[test]
    fn system_paths_are_built_name_by_name() {
        let root = Path::new("root");
        let path: RepoPath = "a/b c/d.txt".parse().unwrap();
        assert_eq!(
            system_path(root, &path).unwrap(),
            root.join("a").join("b c").join("d.txt")
        );
        // `\` and `:` are ordinary characters of a name on Unix, never on Windows.
        for odd in [r"a\b", "c:", "c:x"] {
            let found = system_path(root, &RepoPath::new(odd).unwrap());
            if cfg!(windows) {
                let error = found.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{odd}");
            } else {
                assert_eq!(found.unwrap(), root.join(odd));
            }
        }
    }
}
