//! Reading one file or link of the working copy, so that what is read is what was measured.
//!
//! Files change while they are read. A file is read like this: what is at its path, the
//! metadata of the open file, its bytes, then the metadata of the open file and of the path
//! again, in a second piece of blocking work so that the simulation lets other tasks run in
//! between. If anything moved, it is read again, a few times; if it never holds still, it
//! is a problem ([`ProblemKind::Busy`]). A link is read the same way: its metadata, its
//! target, its metadata again.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use urd_env::{EntryKind, Env, File, FileOf, FileSystemId, Fs, Metadata, OpenOptions};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::path::RepoPath;

use crate::cache::Stat;
use crate::local::{link_text, system_path};
use crate::state::{FileState, kind_of};
use crate::status::ProblemKind;

/// How many times a file is read before it counts as never holding still.
pub(crate) const READ_ATTEMPTS: u32 = 4;

/// Whether `error`, from looking up a path, says that nothing is there: the path is
/// missing, or a directory on the way to it is no longer one (it was replaced by a file
/// meanwhile).
fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// What reading the entry at a path found.
pub(crate) enum Found {
    /// It held still while it was read.
    Read(Reading),
    /// Nothing is at the path any more: it was removed meanwhile.
    Gone,
    /// It is now a directory, or something else that is neither a file nor a link.
    Became(EntryKind),
    /// It can't be tracked.
    Problem(ProblemKind),
}

/// A file or link that held still while it was read.
pub(crate) struct Reading {
    /// The bytes of a file, or the text of a link's target.
    pub(crate) bytes: Vec<u8>,
    /// Whether it is a link.
    pub(crate) link: bool,
    /// What it looked like while it was read.
    pub(crate) stat: Stat,
    /// Its executable bit, where the system keeps one.
    pub(crate) executable: Option<bool>,
    /// The file system it is on, where the system tells it.
    pub(crate) file_system: Option<FileSystemId>,
    /// The reading of the wall clock taken before its metadata was read.
    pub(crate) checked: SystemTime,
    /// How many times it was read again because it moved meanwhile.
    pub(crate) retries: u64,
}

/// What one reading found.
enum Once {
    Held {
        bytes: Vec<u8>,
        stat: Stat,
        executable: Option<bool>,
        file_system: Option<FileSystemId>,
    },
    /// It changed while it was read.
    Moved,
    /// It is now of this kind.
    Now(EntryKind),
    Gone,
    Problem(ProblemKind),
}

/// Reads the entry at `path`, which was last seen as `kind` (a file or a link).
pub(crate) async fn read<E: Env>(env: &E, path: &Path, mut kind: EntryKind) -> io::Result<Found> {
    let mut retries = 0;
    for _ in 0..READ_ATTEMPTS {
        let checked = env.now();
        let once = match kind {
            EntryKind::File => read_file_once(env, path).await?,
            EntryKind::Symlink => read_link_once(env, path).await?,
            other => return Ok(Found::Became(other)),
        };
        match once {
            Once::Held {
                bytes,
                stat,
                executable,
                file_system,
            } => {
                return Ok(Found::Read(Reading {
                    bytes,
                    link: kind == EntryKind::Symlink,
                    stat,
                    executable,
                    file_system,
                    checked,
                    retries,
                }));
            }
            Once::Moved => retries += 1,
            Once::Now(now @ (EntryKind::File | EntryKind::Symlink)) => {
                kind = now;
                retries += 1;
            }
            Once::Now(other) => return Ok(Found::Became(other)),
            Once::Gone => return Ok(Found::Gone),
            Once::Problem(problem) => return Ok(Found::Problem(problem)),
        }
    }
    Ok(Found::Problem(ProblemKind::Busy))
}

/// What the path holds after an open failed with `error`: the error itself if it is still a
/// file there.
fn after_failed_open<F: Fs>(fs: &F, path: &Path, error: io::Error) -> io::Result<Once> {
    match fs.metadata(path) {
        Err(gone) if is_gone(&gone) => Ok(Once::Gone),
        Ok(found) if found.kind != EntryKind::File => Ok(Once::Now(found.kind)),
        // Removed and made again between the two calls.
        Ok(_) if is_gone(&error) => Ok(Once::Moved),
        _ => Err(error),
    }
}

/// The metadata of `path`, or what replaces it if nothing is there or it is not `kind`.
fn expect_at<F: Fs>(fs: &F, path: &Path, kind: EntryKind) -> io::Result<Result<Metadata, Once>> {
    match fs.metadata(path) {
        Ok(found) if found.kind == kind => Ok(Ok(found)),
        Ok(found) => Ok(Err(Once::Now(found.kind))),
        Err(error) if is_gone(&error) => Ok(Err(Once::Gone)),
        Err(error) => Err(error),
    }
}

/// The first half of reading a file: the open file, its metadata, and its bytes.
enum Opened<T> {
    File {
        file: T,
        before: Metadata,
        bytes: Vec<u8>,
    },
    Not(Once),
}

/// Reads the file at `path` once: see the [module documentation](self).
async fn read_file_once<E: Env>(env: &E, path: &Path) -> io::Result<Once> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    let opened = env
        .blocking(move || -> io::Result<Opened<FileOf<E>>> {
            let here = match expect_at(&fs, &at, EntryKind::File)? {
                Ok(here) => here,
                Err(other) => return Ok(Opened::Not(other)),
            };
            if here.len > u64::from(MAX_PAYLOAD_LEN) {
                return Ok(Opened::Not(Once::Problem(ProblemKind::TooLarge {
                    size: here.len,
                })));
            }
            let file = match fs.open(&at, &OpenOptions::read_only()) {
                Ok(file) => file,
                Err(error) => return after_failed_open(&fs, &at, error).map(Opened::Not),
            };
            let before = file.metadata()?;
            if before.len > u64::from(MAX_PAYLOAD_LEN) {
                // It grew past the limit since: read it again.
                return Ok(Opened::Not(Once::Moved));
            }
            let bytes = read_up_to(&file, before.len)?;
            Ok(Opened::File {
                file,
                before,
                bytes,
            })
        })
        .await?;
    let (file, before, bytes) = match opened {
        Opened::File {
            file,
            before,
            bytes,
        } => (file, before, bytes),
        Opened::Not(once) => return Ok(once),
    };
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let after = file.metadata()?;
        drop(file);
        let here = match expect_at(&fs, &at, EntryKind::File)? {
            Ok(here) => here,
            Err(other) => return Ok(other),
        };
        let stat = Stat::from(&before);
        let held = Stat::from(&after) == stat
            && Stat::from(&here) == stat
            && bytes.len() as u64 == stat.len;
        Ok(if held {
            Once::Held {
                bytes,
                stat,
                executable: here.executable,
                file_system: before.file_system,
            }
        } else {
            Once::Moved
        })
    })
    .await
}

/// Up to `len` bytes of `file`, from its start: fewer if it ends first.
fn read_up_to<T: File>(file: &T, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let mut bytes = vec![0; len];
    let mut filled = 0;
    while filled < len {
        match file.read_at(&mut bytes[filled..], filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

/// Reads the link at `path` once: its metadata, its target, its metadata again.
async fn read_link_once<E: Env>(env: &E, path: &Path) -> io::Result<Once> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    let first = env
        .blocking(move || -> io::Result<Result<(Metadata, PathBuf), Once>> {
            let here = match expect_at(&fs, &at, EntryKind::Symlink)? {
                Ok(here) => here,
                Err(other) => return Ok(Err(other)),
            };
            match fs.read_link(&at) {
                Ok(target) => Ok(Ok((here, target))),
                Err(error) if is_gone(&error) => Ok(Err(Once::Gone)),
                // No longer a link: the next reading says what it is.
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(Err(Once::Moved)),
                Err(error) => Err(error),
            }
        })
        .await?;
    let (before, target) = match first {
        Ok(found) => found,
        Err(once) => return Ok(once),
    };
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let here = match expect_at(&fs, &at, EntryKind::Symlink)? {
            Ok(here) => here,
            Err(other) => return Ok(other),
        };
        let stat = Stat::from(&before);
        if Stat::from(&here) != stat {
            return Ok(Once::Moved);
        }
        Ok(match link_text(&target) {
            Some(text) => Once::Held {
                bytes: text.into_bytes(),
                stat,
                executable: None,
                file_system: before.file_system,
            },
            None => Once::Problem(ProblemKind::LinkTargetNotUtf8),
        })
    })
    .await
}

/// Why [`read_verified`] gave no bytes.
#[derive(Debug)]
pub enum VerifyError {
    /// The file is not what the status said any more: other content or kind, gone, or never
    /// holding still while it was read.
    Changed,
    /// The disk failed, or the path can't name a file on this system.
    Io(io::Error),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => f.write_str("the file changed since the status"),
            Self::Io(error) => write!(f, "can't read the file: {error}"),
        }
    }
}

impl std::error::Error for VerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Changed => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// The bytes of the file at `path` in the working copy at `root`, if it still holds
/// `expected`, as a status reported it: the bytes of a regular file, or the text of a link's
/// target. What a commit stores.
///
/// Its kind counts: a link is never followed, and the executable bit must agree where the
/// system keeps one (where it keeps none, the kind of `expected` stands). `links` says
/// whether the system makes links in the working copy, as the status's
/// [`Options::makes_links`](crate::Options::makes_links) does: where it makes none, a
/// regular file read for an `expected` link is that link, its bytes the target's text.
///
/// # Errors
///
/// [`VerifyError::Changed`] if the file changed, [`VerifyError::Io`] if the disk failed.
pub async fn read_verified<E: Env>(
    env: &E,
    root: &Path,
    path: &RepoPath,
    expected: &FileState,
    links: bool,
) -> Result<Vec<u8>, VerifyError> {
    let at = system_path(root, path).map_err(VerifyError::Io)?;
    let (fs, here) = (env.fs().clone(), at.clone());
    let kind = match env.blocking(move || fs.metadata(&here)).await {
        Ok(found) => found.kind,
        Err(error) if is_gone(&error) => return Err(VerifyError::Changed),
        Err(error) => return Err(VerifyError::Io(error)),
    };
    let Found::Read(reading) = read(env, &at, kind).await.map_err(VerifyError::Io)? else {
        return Err(VerifyError::Changed);
    };
    let kind = kind_of(reading.link, reading.executable, Some(expected.kind), links);
    if FileState::of(&reading.bytes, kind) == *expected {
        Ok(reading.bytes)
    } else {
        Err(VerifyError::Changed)
    }
}
