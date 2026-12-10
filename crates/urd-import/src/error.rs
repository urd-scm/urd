//! What can go wrong when a repository is read.
//!
//! Every failure is a value that says what happened and names what it is about: the
//! program, the path, the id, or the command of git and what git said. None is a hang or a
//! panic. Git's own words are kept as git wrote them, in the locale `C`; nothing is decided
//! from them but the difference between a path that is not a repository and a repository
//! that git refuses to read.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

use urd_git::oid::Oid;

/// Why a repository, or a part of it, could not be read.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The program of git was not found.
    GitNotFound {
        /// The program looked up, as it was given.
        program: OsString,
    },
    /// The program of git is older than the reader needs.
    GitTooOld {
        /// The program, as it was given.
        program: OsString,
        /// The version it gave, as it gave it after `git version`.
        found: String,
        /// The first version the reader works with.
        needed: &'static str,
    },
    /// The system refused to start git, to talk to it or to wait for it.
    Io {
        /// What was being done.
        doing: &'static str,
        /// The system's error.
        error: io::Error,
    },
    /// The path is not a git repository: neither the top of a working directory nor a
    /// repository of its own.
    NotARepository {
        /// The path given.
        path: PathBuf,
        /// What git said.
        message: String,
    },
    /// Git refuses to read the repository: for example, one owned by another user.
    Refused {
        /// The path given.
        path: PathBuf,
        /// What git said.
        message: String,
    },
    /// The repository is one this reader can't read whole.
    Unsupported {
        /// The path given.
        path: PathBuf,
        /// What it is about the repository.
        what: String,
    },
    /// An id given to a walk, or named by a tag or a commit on the way, is not in the
    /// repository.
    Missing(Oid),
    /// An object is not what the history needs: a tag or a commit that can't be read, a
    /// parent that is not a commit.
    Corrupt {
        /// The object.
        id: Oid,
        /// What is wrong with it.
        what: String,
    },
    /// The bytes given for an object do not hash to its id.
    HashMismatch {
        /// The id asked for.
        id: Oid,
        /// The id of the bytes given.
        found: Oid,
    },
    /// The bytes given for an object are half of a known collision attack on SHA-1: they
    /// have no id.
    CollisionAttack {
        /// The id asked for.
        id: Oid,
    },
    /// A command of git failed.
    Failed {
        /// The command (`cat-file`, `rev-list`, ...).
        command: &'static str,
        /// How it ended.
        status: ExitStatus,
        /// What it said.
        message: String,
    },
    /// A command of git ended in the middle of an answer.
    Cut {
        /// The command.
        command: &'static str,
        /// How it ended.
        status: ExitStatus,
        /// What it said.
        message: String,
    },
    /// An answer of git that does not read as the answer asked for.
    BadAnswer {
        /// The command.
        command: &'static str,
        /// What was wrong with it.
        what: String,
    },
    /// The reader stopped at an earlier error that left it unable to go on: open another.
    Stopped,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitNotFound { program } => {
                write!(f, "git was not found: no program {}", program.display())
            }
            Self::GitTooOld {
                program,
                found,
                needed,
            } => write!(
                f,
                "{} is git {found}: git {needed} or later is needed",
                program.display()
            ),
            Self::Io { doing, error } => write!(f, "{doing}: {error}"),
            Self::NotARepository { path, message } => {
                write!(f, "{} is not a git repository: {message}", path.display())
            }
            Self::Refused { path, message } => {
                write!(f, "git refuses to read {}: {message}", path.display())
            }
            Self::Unsupported { path, what } => {
                write!(f, "{} can't be read whole: {what}", path.display())
            }
            Self::Missing(id) => write!(f, "object {id} is not in the repository"),
            Self::Corrupt { id, what } => write!(f, "object {id} is corrupt: {what}"),
            Self::HashMismatch { id, found } => {
                write!(f, "object {id} was asked for, its bytes hash to {found}")
            }
            Self::CollisionAttack { id } => write!(
                f,
                "the bytes of object {id} are part of a collision attack on SHA-1"
            ),
            Self::Failed {
                command,
                status,
                message,
            } => write!(f, "git {command} failed ({status}): {message}"),
            Self::Cut {
                command,
                status,
                message,
            } => write!(
                f,
                "git {command} ended in the middle of an answer ({status}): {message}"
            ),
            Self::BadAnswer { command, what } => {
                write!(f, "git {command} gave an answer that does not read: {what}")
            }
            Self::Stopped => f.write_str("the reader stopped at an earlier error"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}
