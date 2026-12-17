//! The repository of git an exact export writes to, through git itself: made if missing,
//! its references read, which objects it has asked, a pack given to `git index-pack`, its
//! references set by one `git update-ref`.
//!
//! Every call here blocks on a process of git, as the reader of a repository does (see the
//! crate's private module of processes): the export runs them in `Env::blocking`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use urd_git::oid::Oid;
use urd_git::pack::{Checksum, HEADER_LEN, header};

use crate::error::Error;
use crate::git::GitRepository;
use crate::process::{self, Process};
use crate::source::{Reference, Repository as _};

/// How many ids are asked of git at once: each line is 41 bytes, so that the requests in
/// flight always fit in the pipe to git (4 KiB on every system), and writing them never
/// waits for git while git waits for the reader.
const ASKED: usize = 64;

/// The bytes of the temporary pack read at once, to give it to git.
const CHUNK: usize = 1 << 20;

/// The repository written to.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    /// The program of git.
    program: OsString,
    /// The repository, as git found it.
    repo: GitRepository,
}

impl Target {
    /// The repository at `path`, made bare if nothing is there, with `initial` as the branch
    /// its `HEAD` names when it is made; and whether it was made.
    pub(crate) fn open_or_make(
        program: &OsString,
        path: &Path,
        missing: bool,
        initial: Option<&[u8]>,
    ) -> Result<(Self, bool), Error> {
        if missing {
            let mut command = process::command(program, None);
            command.args(["init", "-q", "--bare"]);
            if let Some(branch) = initial {
                let mut option = OsString::from("--initial-branch=");
                option.push(String::from_utf8_lossy(branch).as_ref());
                command.arg(option);
            }
            command.arg(path);
            run_ok(command, "init", program)?;
        }
        let repo = GitRepository::open_with(program.clone(), path)?;
        Ok((
            Self {
                program: program.clone(),
                repo,
            },
            missing,
        ))
    }

    /// The directory of the repository.
    pub(crate) fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    /// Its references under `refs/`.
    pub(crate) fn references(&self) -> Result<Vec<Reference>, Error> {
        self.repo.references()
    }

    /// Whether it holds any object, or borrows from another repository's.
    pub(crate) fn has_objects(&self) -> Result<bool, Error> {
        let mut command = process::command(&self.program, Some(self.git_dir()));
        command.args(["count-objects", "-v"]);
        let out = run_ok(command, "count-objects", &self.program)?;
        for line in out.split(|&b| b == b'\n') {
            let Some((name, value)) = line.split_once_str(b": ") else {
                continue;
            };
            let nonzero = value.iter().any(|&b| (b'1'..=b'9').contains(&b));
            match name {
                b"count" | b"in-pack" if nonzero => return Ok(true),
                b"alternate" => return Ok(true),
                _ => {}
            }
        }
        Ok(false)
    }

    /// A process that says which objects the repository has.
    pub(crate) fn present(&self) -> Result<Present, Error> {
        let mut command = process::command(&self.program, Some(self.git_dir()));
        command.args(["cat-file", "--batch-check=%(objectname)"]);
        Ok(Present {
            process: Process::start(command, "cat-file", &self.program)?,
        })
    }

    /// Gives git the pack whose `count` entries, without its header and its trailer, the
    /// file `file` holds in its first `len` bytes: `git index-pack --stdin --fix-thin`
    /// reads the header, the entries and the trailer, checks them, and keeps the pack.
    pub(crate) fn index_pack<F: urd_env::File>(
        &self,
        file: &F,
        len: u64,
        count: u32,
    ) -> Result<[u8; 20], Error> {
        let mut command = process::command(&self.program, Some(self.git_dir()));
        command.args(["index-pack", "--stdin", "--fix-thin"]);
        let mut process = Process::start(command, "index-pack", &self.program)?;
        let mut checksum = Checksum::new();
        let written = give(&mut process, file, len, count, &mut checksum);
        let trailer = match written {
            Ok(trailer) => trailer,
            Err(error) => return Err(process.broken("giving git the pack", error)),
        };
        process.close_input();
        let mut said = Vec::new();
        if let Ok(output) = process.output() {
            let _ = output.read_to_end(&mut said);
        }
        let (status, message) = process.finish()?;
        if !status.success() {
            return Err(Error::Failed {
                command: "index-pack",
                status,
                message,
            });
        }
        // `pack` or `keep`, a tab, and the pack's checksum: its trailer.
        let hex = Oid::from_sha1(trailer).to_string();
        let line = said.strip_suffix(b"\n").unwrap_or(&said);
        let answered = line
            .split(|&b| b == b'\t')
            .nth(1)
            .is_some_and(|checksum| checksum == hex.as_bytes());
        if !answered {
            return Err(Error::BadAnswer {
                command: "index-pack",
                what: format!(
                    "`{}` for the pack {hex}",
                    String::from_utf8_lossy(line).trim()
                ),
            });
        }
        Ok(trailer)
    }

    /// Sets each reference of `updates`, by whole name, to its id, if it holds the id given
    /// with it (or is not there, for `None`): all of them, or none, in one transaction of
    /// `git update-ref --stdin`.
    pub(crate) fn update_refs(&self, updates: &[(Vec<u8>, Oid, Option<Oid>)]) -> Result<(), Error> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut command = process::command(&self.program, Some(self.git_dir()));
        command.args(["update-ref", "-m", "export from urd", "--stdin", "-z"]);
        let mut process = Process::start(command, "update-ref", &self.program)?;
        let mut input = Vec::new();
        for (name, new, old) in updates {
            input.extend_from_slice(b"update ");
            input.extend_from_slice(name);
            input.push(0);
            input.extend_from_slice(new.to_string().as_bytes());
            input.push(0);
            input.extend_from_slice(
                old.unwrap_or(Oid::from_sha1([0; 20]))
                    .to_string()
                    .as_bytes(),
            );
            input.push(0);
        }
        let written = process.input().and_then(|stdin| {
            stdin
                .write_all(&input)
                .and_then(|()| stdin.flush())
                .map_err(|error| Error::Io {
                    doing: "giving git the references to set",
                    error,
                })
        });
        if let Err(error) = written {
            return Err(match error {
                Error::Io { error, doing } => process.broken(doing, error),
                error => error,
            });
        }
        process.close_input();
        let (status, message) = process.finish()?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Failed {
                command: "update-ref",
                status,
                message,
            })
        }
    }
}

/// Writes the pack to git: its header, the `len` bytes of entries of `file`, its trailer;
/// gives the trailer.
fn give<F: urd_env::File>(
    process: &mut Process,
    file: &F,
    len: u64,
    count: u32,
    checksum: &mut Checksum,
) -> std::io::Result<[u8; 20]> {
    let input = process
        .input()
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
    let head = header(count);
    checksum.update(&head);
    input.write_all(&head[..HEADER_LEN])?;
    let mut buffer = vec![0; CHUNK];
    let mut at = 0;
    while at < len {
        let want = usize::try_from((len - at).min(CHUNK as u64)).unwrap_or(CHUNK);
        let read = file.read_at(&mut buffer[..want], at)?;
        if read == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        let piece = &buffer[..read];
        checksum.update(piece);
        input.write_all(piece)?;
        at += read as u64;
    }
    let trailer = std::mem::take(checksum)
        .finish()
        .map_err(std::io::Error::other)?;
    input.write_all(&trailer)?;
    input.flush()?;
    Ok(trailer)
}

/// A process of `git cat-file --batch-check` in the repository written to: which of some
/// objects it has.
#[derive(Debug)]
pub(crate) struct Present {
    process: Process,
}

impl Present {
    /// Whether the repository has each of `ids`, in their order.
    pub(crate) fn ask(&mut self, ids: &[Oid]) -> Result<Vec<bool>, Error> {
        let mut answers = Vec::with_capacity(ids.len());
        let mut line = Vec::with_capacity(64);
        for chunk in ids.chunks(ASKED) {
            let mut request = Vec::with_capacity(chunk.len() * 41);
            for id in chunk {
                request.extend_from_slice(id.to_string().as_bytes());
                request.push(b'\n');
            }
            let written = self.process.input().and_then(|input| {
                input
                    .write_all(&request)
                    .and_then(|()| input.flush())
                    .map_err(|error| Error::Io {
                        doing: "asking git which objects it has",
                        error,
                    })
            });
            if let Err(error) = written {
                return Err(match error {
                    Error::Io { error, doing } => self.process.broken(doing, error),
                    error => error,
                });
            }
            for id in chunk {
                line.clear();
                let read = self
                    .process
                    .output()?
                    .read_until(b'\n', &mut line)
                    .map_err(|error| Error::Io {
                        doing: "reading which objects git has",
                        error,
                    });
                match read {
                    Ok(0) => return Err(self.process.cut()),
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
                let answer = line.strip_suffix(b"\n").unwrap_or(&line);
                let hex = id.to_string();
                let has = if answer == hex.as_bytes() {
                    true
                } else if answer.strip_suffix(b" missing") == Some(hex.as_bytes()) {
                    false
                } else {
                    return Err(Error::BadAnswer {
                        command: "cat-file",
                        what: format!("`{}` for {hex}", String::from_utf8_lossy(answer)),
                    });
                };
                answers.push(has);
            }
        }
        Ok(answers)
    }
}

/// Runs `command`, the command `name` of git `program`, which reads nothing; gives its
/// output if it succeeded.
fn run_ok(
    mut command: std::process::Command,
    name: &'static str,
    program: &OsString,
) -> Result<Vec<u8>, Error> {
    command.stdin(std::process::Stdio::null());
    let output = command.output().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Error::GitNotFound {
            program: program.clone(),
        },
        _ => Error::Io {
            doing: "running git",
            error,
        },
    })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(Error::Failed {
            command: name,
            status: output.status,
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// The references of `references` by whole name, each with the id it holds.
pub(crate) fn by_name(references: &[Reference]) -> BTreeMap<Vec<u8>, Oid> {
    references
        .iter()
        .filter(|reference| reference.symbolic.is_none())
        .map(|reference| (reference.name.clone(), reference.target))
        .collect()
}

/// Bytes split at the first `separator`.
trait SplitOnce {
    fn split_once_str(&self, separator: &[u8]) -> Option<(&[u8], &[u8])>;
}

impl SplitOnce for [u8] {
    fn split_once_str(&self, separator: &[u8]) -> Option<(&[u8], &[u8])> {
        let at = self
            .windows(separator.len())
            .position(|window| window == separator)?;
        Some((&self[..at], &self[at + separator.len()..]))
    }
}

/// The path of a new temporary pack in the repository `git_dir`, named so that git takes it
/// for a temporary file of its own and removes it if it is left behind: `tmp_pack_`, then
/// `suffix`.
pub(crate) fn temporary_pack(git_dir: &Path, suffix: &str) -> PathBuf {
    git_dir
        .join("objects")
        .join("pack")
        .join(format!("tmp_pack_urd_{suffix}"))
}
