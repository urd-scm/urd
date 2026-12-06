//! Where the repository is: the directory `.urd` at the top of the working copy.
//!
//! This only finds the directory. Opening it is the work of the commands that need it.

use std::io;
use std::path::{Path, PathBuf};

use urd_env::{EntryKind, Env, Fs};

use crate::failure::{Details, Failure};

/// The name of the repository's directory, at the top of the working copy.
pub const DIR_NAME: &str = ".urd";

/// Where a repository is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// The top of the working copy: the directory that holds [`DIR_NAME`].
    pub top: PathBuf,
    /// The repository's directory: `top` joined with [`DIR_NAME`].
    pub dir: PathBuf,
}

impl Location {
    /// The repository whose working copy's top is `top`.
    pub fn of_top(top: PathBuf) -> Self {
        let dir = top.join(DIR_NAME);
        Self { top, dir }
    }
}

/// What named the place where a repository was looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The working directory, searched up to the root.
    WorkingDirectory,
    /// The option `-R`, `--repository`.
    Option,
    /// The variable `URD_REPOSITORY`.
    Variable,
}

impl Origin {
    /// How the `details` of `not-a-repository` name it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkingDirectory => "working-directory",
            Self::Option => "--repository",
            Self::Variable => "URD_REPOSITORY",
        }
    }
}

/// The repository of the working copy that holds `start`: from `start` up to the root,
/// the first directory that holds an entry [`DIR_NAME`] which is a directory, or a
/// symbolic link to one. An entry of that name that is something else is passed over.
///
/// Paths are taken as given: `start` is joined with the names it walks up, never resolved.
///
/// # Errors
///
/// `not-a-repository`, with `start`, if no directory up to the root holds one; `io` if
/// the disk fails.
pub async fn find<E: Env>(env: &E, start: &Path) -> Result<Location, Failure> {
    let fs = env.fs().clone();
    let from = start.to_path_buf();
    let found = env
        .blocking(move || -> Result<Option<PathBuf>, Failure> {
            let mut dir = Some(from.as_path());
            while let Some(here) = dir {
                if holds_repository(&fs, here)? {
                    return Ok(Some(here.to_path_buf()));
                }
                dir = here.parent();
            }
            Ok(None)
        })
        .await?;
    found
        .map(Location::of_top)
        .ok_or_else(|| not_a_repository(start, Origin::WorkingDirectory))
}

/// The repository whose working copy's top is `top`, named by `origin`: no search.
///
/// # Errors
///
/// `not-a-repository`, with `top`, if `top` holds no entry [`DIR_NAME`] that is a
/// directory or a link to one; `io` if the disk fails.
pub async fn at<E: Env>(env: &E, top: &Path, origin: Origin) -> Result<Location, Failure> {
    let fs = env.fs().clone();
    let here = top.to_path_buf();
    if env.blocking(move || holds_repository(&fs, &here)).await? {
        Ok(Location::of_top(top.to_path_buf()))
    } else {
        Err(not_a_repository(top, origin))
    }
}

/// Whether `dir` holds an entry [`DIR_NAME`] that is a directory or a link to one.
fn holds_repository<F: Fs>(fs: &F, dir: &Path) -> Result<bool, Failure> {
    let path = dir.join(DIR_NAME);
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    let kind = match fs.metadata(&path) {
        Ok(found) => found.kind,
        Err(error) if absent(&error) => return Ok(false),
        Err(error) => return Err(Failure::io("can't look at", Some(&path), &error)),
    };
    match kind {
        EntryKind::Dir => Ok(true),
        // Listing follows the link, and works only if it leads to a directory. A link that
        // leads nowhere, to a file, or round in a loop, is not a link to a directory; only
        // a directory that may not be read is a failure, rather than a reason to look
        // further up.
        EntryKind::Symlink => match fs.read_dir(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                Err(Failure::io("can't follow", Some(&path), &error))
            }
            Err(_) => Ok(false),
        },
        EntryKind::File | EntryKind::Other => Ok(false),
    }
}

/// The failure of a search from `start`, named by `origin`, that found nothing.
fn not_a_repository(start: &Path, origin: Origin) -> Failure {
    let (message, hint) = match origin {
        Origin::WorkingDirectory => (
            format!(
                "not in a repository: no {DIR_NAME} directory in {} or above it",
                start.display()
            ),
            "run the command in a working copy, or name its top with -R DIR".to_owned(),
        ),
        Origin::Option | Origin::Variable => (
            format!(
                "no repository at {}: it holds no {DIR_NAME} directory",
                start.display()
            ),
            format!(
                "{} names the top of a working copy: the directory that holds {DIR_NAME}",
                match origin {
                    Origin::Variable => "URD_REPOSITORY",
                    _ => "-R",
                }
            ),
        ),
    };
    Failure::new(
        message,
        Some(hint),
        Details::NotARepository {
            start: start.to_path_buf(),
            from: origin.as_str(),
        },
    )
}
