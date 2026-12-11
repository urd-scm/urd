//! A git repository read through `git` itself.
//!
//! Git reads every layout of repository it can make: loose objects, packs and their
//! indexes, alternates, reference tables, partial clones. Asking it, rather than reading its
//! files here, means the import never meets a layout it does not know. Each answer crosses
//! a pipe, and is checked here before it is given.
//!
//! # The commands
//!
//! - [`GitRepository::open_with`] runs `git rev-parse` once, in the path given: it finds the
//!   repository there, at the top of a working directory or as a repository of its own,
//!   and never in a directory above (`GIT_CEILING_DIRECTORIES`). Every later command runs
//!   with `GIT_DIR` set to what it found. It refuses a repository whose history git would
//!   not give as its objects hold it: ids that are not SHA-1, a shallow history, grafts.
//! - [`Repository::references`] runs `git for-each-ref`, its fields separated by zeros,
//!   read as bytes: a name of a reference need not be UTF-8.
//! - [`Repository::head`] runs `git symbolic-ref`, and `git rev-parse` if `HEAD` is
//!   detached.
//! - [`Repository::reader`] and [`Repository::unchecked_reader`] start `git cat-file
//!   --batch-command --buffer`, which runs as long as its reader.
//! - [`Repository::commits`] runs `git rev-list --topo-order --reverse --parents`, its
//!   ids on its standard input, and reads its answer as a stream of lines.
//!
//! What every process of git sees, and how it ends, is said in the crate's private module
//! of processes: in short, nothing of the caller's environment or configuration, and
//! never left running after its owner is dropped.
//!
//! # The window of requests
//!
//! A reader asks for objects ahead of their answers: up to 64 requests are in flight, and
//! more are asked, in one write, once half of them are answered, followed by a `flush` that
//! tells git to answer them. So git is never idle while the caller works on an answer, and
//! writes its answers in large pieces rather than one per object (git told to flush each
//! answer instead was 12% slower on many small objects; any window from 16 to 512 was as
//! fast as 64).
//!
//! The requests in flight are few enough that their bytes always fit in the pipe to git,
//! whatever the system (a pipe holds at least 4 KiB everywhere): writing them never waits
//! for git, so the reader can't wait for git while git waits for the reader, however large
//! the answers are.
//!
//! # The check
//!
//! Each object whose bytes are given is hashed again, with the detection of collision
//! attacks of `urd-git`, and compared with the id asked for. Git does not check what it
//! reads from its files: a loose object under the wrong name, or a pack that lies, would
//! otherwise import quietly. Only a reader opened with
//! [`Repository::unchecked_reader`], for a caller that checks in its own way, gives the
//! bytes without this (see [Checks](crate::source#checks)).

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use urd_git::oid::{Kind, Oid, oid};

use crate::error::Error;
use crate::peel;
use crate::process::{self, Process};
use crate::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

/// How many requests a reader has in flight at most. Each is 50 bytes, `contents` and an id:
/// 64 of them stay under the 4 KiB that a pipe holds on every system.
const WINDOW: usize = 64;

/// The oldest git the reader works with, as numbers and as text: `symbolic-ref --no-recurse`
/// came in 2.39, `cat-file --batch-command` in 2.36.
const OLDEST: ((u32, u32), &str) = ((2, 39), "2.39");

/// The longest header of an answer read: an id, a kind and a size take less than 80 bytes.
const HEADER_MAX: u64 = 256;

/// The longest line of a walk read: a commit and twenty-five thousand parents.
const LINE_MAX: u64 = 1 << 20;

/// The format of `git for-each-ref`: the id, the peeled id and its kind, the target of a
/// symbolic reference, the name, separated by zeros. The name is last, so that nothing in
/// it can move the fields before it.
///
/// Git peels a tag of a tag to its end here only since 2.44; before, one step only. The
/// kind of what it peeled to says whether it stopped at a tag, from which the reader goes
/// on.
const REFERENCE_FORMAT: &str =
    "--format=%(objectname)%00%(*objectname)%00%(*objecttype)%00%(symref)%00%(refname)";

/// A git repository on disk, read through `git`. See the [module documentation](self).
///
/// It is cheap to clone and to share between threads: each of its readers and walks runs a
/// process of git of its own.
#[derive(Clone, Debug)]
pub struct GitRepository {
    /// The program of git.
    program: OsString,
    /// The repository's directory, as git found it.
    git_dir: PathBuf,
}

impl GitRepository {
    /// Opens the repository at `path` with the program `git`, found as the system finds a
    /// program. See [`open_with`](Self::open_with).
    ///
    /// # Errors
    ///
    /// See [`open_with`](Self::open_with).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(process::default_program(), path)
    }

    /// Opens the repository at `path`, the top of a working directory or a repository of its
    /// own (such as a bare one), with the program `program`.
    ///
    /// # Errors
    ///
    /// - [`Error::GitNotFound`] if there is no program `program`;
    /// - [`Error::GitTooOld`] if it is a git older than 2.39;
    /// - [`Error::NotARepository`] if `path` is not a repository, or not the top of a
    ///   working directory;
    /// - [`Error::Refused`] if git refuses to read it, for example because another user owns
    ///   it, with what git said;
    /// - [`Error::Unsupported`] for a repository whose ids are not SHA-1, or a shallow one,
    ///   whose history is cut;
    /// - [`Error::Io`] if git can't be run.
    pub fn open_with(program: impl Into<OsString>, path: impl AsRef<Path>) -> Result<Self, Error> {
        let program = program.into();
        let path = path.as_ref();
        check_version(&program)?;
        let absolute = std::path::absolute(path).map_err(|error| Error::Io {
            doing: "finding the path of the repository",
            error,
        })?;
        let mut command = process::command(&program, None);
        command.arg("-C").arg(&absolute).args([
            "rev-parse",
            "--absolute-git-dir",
            "--show-object-format",
            "--is-shallow-repository",
            "--git-path",
            "info/grafts",
            "--is-inside-work-tree",
            "--show-prefix",
            "--git-dir",
        ]);
        // Git looks for a repository in the directory given, then in the ones above it:
        // never above here. (The list is cut at a separator, which a path may hold: what
        // git found is checked below.)
        if let Some(parent) = absolute.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        let output = run(command, &program)?;
        if !output.status.success() {
            let message = said(&output.stderr);
            return Err(
                if message.contains("not a git repository") || message.contains("cannot change to")
                {
                    Error::NotARepository {
                        path: path.to_owned(),
                        message,
                    }
                } else {
                    Error::Refused {
                        path: path.to_owned(),
                        message,
                    }
                },
            );
        }
        let git_dir = found(path, &absolute, &output.stdout)?;
        Ok(Self { program, git_dir })
    }

    /// The directory of the repository, as git found it: `.git` in a working directory, or
    /// the repository itself.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// A command of git on this repository.
    fn command(&self) -> Command {
        process::command(&self.program, Some(&self.git_dir))
    }

    /// Starts a reader of objects, which hashes what it gives if `check`.
    fn start_reader(&self, check: bool) -> Result<GitReader, Error> {
        let mut command = self.command();
        command.args(["cat-file", "--batch-command", "--buffer"]);
        Ok(GitReader {
            process: Process::start(command, "cat-file", &self.program)?,
            asked: VecDeque::with_capacity(WINDOW),
            stopped: false,
            check,
            header: Vec::with_capacity(128),
        })
    }

    /// Runs a command of git that reads nothing, and gives its output if it succeeded.
    fn run_ok(&self, name: &'static str, args: &[&str]) -> Result<Vec<u8>, Error> {
        let mut command = self.command();
        command.args(args);
        let output = run(command, &self.program)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(Error::Failed {
                command: name,
                status: output.status,
                message: said(&output.stderr),
            })
        }
    }
}

impl Repository for GitRepository {
    type Reader = GitReader;
    type Commits = GitCommits;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        let out = self.run_ok("for-each-ref", &["for-each-ref", REFERENCE_FORMAT])?;
        let bad = |what: &str| Error::BadAnswer {
            command: "for-each-ref",
            what: what.to_owned(),
        };
        let mut references = Vec::new();
        // A reader, opened for the first tag that git did not peel to its end.
        let mut reader = None;
        for line in lines(&out).map_err(|()| bad("a line without its end"))? {
            let mut fields = line.splitn(5, |&byte| byte == 0);
            let (Some(target), Some(peeled), Some(peeled_kind), Some(symbolic), Some(name)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                return Err(bad("a line without its five fields"));
            };
            let id = |hex: &[u8]| Oid::from_hex(hex).map_err(|_| bad("an id that does not read"));
            let mut peeled = if peeled.is_empty() {
                None
            } else {
                Some(id(peeled)?)
            };
            if let Some(tag) = peeled.filter(|_| peeled_kind == b"tag") {
                let reader = match &mut reader {
                    Some(reader) => reader,
                    None => reader.insert(self.reader()?),
                };
                peeled = peel::to_end(reader, tag)?;
            }
            references.push(Reference {
                name: name.to_vec(),
                target: id(target)?,
                peeled,
                symbolic: (!symbolic.is_empty()).then(|| symbolic.to_vec()),
            });
        }
        Ok(references)
    }

    fn head(&self) -> Result<Head, Error> {
        let mut command = self.command();
        command.args(["symbolic-ref", "-q", "--no-recurse", "HEAD"]);
        let output = run(command, &self.program)?;
        match output.status.code() {
            Some(0) => {
                let name = lines(&output.stdout)
                    .ok()
                    .and_then(|mut lines| lines.next())
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| Error::BadAnswer {
                        command: "symbolic-ref",
                        what: "no name".to_owned(),
                    })?;
                Ok(Head::Symbolic(name.to_vec()))
            }
            // Not a symbolic reference: it holds an id.
            Some(1) => {
                let out = self.run_ok("rev-parse", &["rev-parse", "-q", "--verify", "HEAD"])?;
                lines(&out)
                    .ok()
                    .and_then(|mut lines| lines.next())
                    .and_then(|hex| Oid::from_hex(hex).ok())
                    .map(Head::Detached)
                    .ok_or_else(|| Error::BadAnswer {
                        command: "rev-parse",
                        what: "no id for HEAD".to_owned(),
                    })
            }
            _ => Err(Error::Failed {
                command: "symbolic-ref",
                status: output.status,
                message: said(&output.stderr),
            }),
        }
    }

    fn reader(&self) -> Result<GitReader, Error> {
        self.start_reader(true)
    }

    fn unchecked_reader(&self) -> Result<GitReader, Error> {
        self.start_reader(false)
    }

    fn commits(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<GitCommits, Error> {
        let (reach, leave_out) = {
            let mut reader = self.reader()?;
            (
                peel::to_commits(&mut reader, reach)?,
                peel::to_commits(&mut reader, leave_out)?,
            )
        };
        let mut command = self.command();
        command.args([
            "rev-list",
            "--topo-order",
            "--reverse",
            "--parents",
            "--stdin",
        ]);
        let mut process = Process::start(command, "rev-list", &self.program)?;
        // Git reads all of its input before it writes anything: the whole list is written
        // first.
        let written = match process.input() {
            Ok(input) => write_revisions(input, &reach, &leave_out),
            Err(_) => Ok(()),
        };
        process.close_input();
        if let Err(error) = written {
            return Err(match process.finish() {
                Ok((status, message)) if !status.success() => Error::Failed {
                    command: "rev-list",
                    status,
                    message,
                },
                Ok(_) => Error::Io {
                    doing: "giving git the commits to walk",
                    error,
                },
                Err(error) => error,
            });
        }
        Ok(GitCommits {
            process,
            line: Vec::new(),
            done: false,
        })
    }
}

/// A reader of objects over `git cat-file`. See the [module documentation](self).
///
/// Dropping it stops its process and waits for it.
#[derive(Debug)]
pub struct GitReader {
    process: Process,
    /// The ids asked for and not answered yet, oldest first.
    asked: VecDeque<Oid>,
    /// Whether an error left the reader unable to go on.
    stopped: bool,
    /// Whether it hashes the bytes it gives: see [Checks](crate::source#checks).
    check: bool,
    /// The header of the answer being read.
    header: Vec<u8>,
}

impl GitReader {
    /// The id of the process of git behind this reader, as the system gives it.
    pub fn process_id(&self) -> u32 {
        self.process.id()
    }

    /// Asks for more of `ids`, if half the window or more is free: as many as the window
    /// holds, in one write.
    fn ask(&mut self, ids: &mut impl Iterator<Item = Oid>) -> Result<(), Error> {
        if self.asked.len() > WINDOW / 2 {
            return Ok(());
        }
        let written = (|| -> io::Result<()> {
            let Ok(input) = self.process.input() else {
                return Ok(());
            };
            let mut asked = false;
            while self.asked.len() < WINDOW {
                let Some(id) = ids.next() else {
                    break;
                };
                input.write_all(&request(id))?;
                self.asked.push_back(id);
                asked = true;
            }
            if asked {
                input.write_all(b"flush\n")?;
                input.flush()?;
            }
            Ok(())
        })();
        written.map_err(|error| self.process.broken("asking git for objects", error))
    }

    /// Reads the answer to the oldest request: the object, with its bytes if it is at most
    /// `limit` bytes long.
    fn answer(&mut self, limit: u64) -> Result<(Oid, Option<Object>), Error> {
        let id = self.asked.pop_front().ok_or(Error::Stopped)?;
        let command = self.process.name();
        let bad = |what: String| Error::BadAnswer { command, what };
        self.header.clear();
        let read = self
            .process
            .output()?
            .by_ref()
            .take(HEADER_MAX)
            .read_until(b'\n', &mut self.header);
        if let Err(error) = read {
            return Err(self.process.broken("reading git's answer", error));
        }
        let Some(header) = self.header.strip_suffix(b"\n") else {
            if self.header.len() as u64 == HEADER_MAX {
                return Err(bad("a header that does not end".to_owned()));
            }
            return Err(self.process.cut());
        };
        let fields: Vec<&[u8]> = header.split(|&byte| byte == b' ').collect();
        let answered = fields.first().and_then(|hex| Oid::from_hex(hex).ok());
        if answered != Some(id) {
            return Err(bad(format!(
                "{id} was asked for, the answer is about {}",
                String::from_utf8_lossy(fields.first().copied().unwrap_or_default())
            )));
        }
        let (kind, size) = match fields.as_slice() {
            [_, b"missing"] => return Ok((id, None)),
            [_, kind, size] => (
                Kind::from_name(kind).ok_or_else(|| {
                    bad(format!("{id}: the kind {}", String::from_utf8_lossy(kind)))
                })?,
                decimal(size).ok_or_else(|| {
                    bad(format!("{id}: the size {}", String::from_utf8_lossy(size)))
                })?,
            ),
            _ => {
                return Err(bad(format!(
                    "{id}: the header {}",
                    String::from_utf8_lossy(header)
                )));
            }
        };
        let bytes = if size > limit {
            self.skip(size)?;
            None
        } else {
            Some(self.bytes(size)?)
        };
        let mut end = [0];
        if let Err(error) = self.process.output()?.read_exact(&mut end) {
            return Err(self.process.broken("reading git's answer", error));
        }
        if end != *b"\n" {
            return Err(bad(format!("{id}: no line feed after its {size} bytes")));
        }
        if let Some(bytes) = bytes.as_ref().filter(|_| self.check) {
            match oid(kind, bytes) {
                Ok(found) if found == id => {}
                Ok(found) => return Err(Error::HashMismatch { id, found }),
                Err(_) => return Err(Error::CollisionAttack { id }),
            }
        }
        Ok((id, Some(Object { kind, size, bytes })))
    }

    /// Reads the `size` bytes of an object.
    fn bytes(&mut self, size: u64) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        let room = usize::try_from(size).map_err(|_| io::ErrorKind::OutOfMemory.into());
        if let Err(error) = room.and_then(|len| {
            bytes
                .try_reserve_exact(len)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
        }) {
            return Err(Error::Io {
                doing: "making room for an object",
                error,
            });
        }
        let read = self
            .process
            .output()?
            .by_ref()
            .take(size)
            .read_to_end(&mut bytes);
        match read {
            Ok(_) if bytes.len() as u64 == size => Ok(bytes),
            Ok(_) => Err(self.process.cut()),
            Err(error) => Err(self.process.broken("reading git's answer", error)),
        }
    }

    /// Reads past the `size` bytes of an object, without holding them.
    fn skip(&mut self, size: u64) -> Result<(), Error> {
        let skipped = io::copy(
            &mut self.process.output()?.by_ref().take(size),
            &mut io::sink(),
        );
        match skipped {
            Ok(skipped) if skipped == size => Ok(()),
            Ok(_) => Err(self.process.cut()),
            Err(error) => Err(self.process.broken("reading git's answer", error)),
        }
    }
}

impl ObjectReader for GitReader {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        // Whatever is still asked was asked by a reading left halfway: its answers come
        // first, and are dropped.
        let stale = self.asked.len();
        Many {
            reader: self,
            ids: ids.into_iter(),
            limit,
            stale,
            done: false,
        }
    }
}

/// The answers of [`GitReader::read_many`].
struct Many<'a, I> {
    reader: &'a mut GitReader,
    ids: I,
    limit: u64,
    /// How many answers of an earlier reading are still to be read and dropped.
    stale: usize,
    done: bool,
}

impl<I: Iterator<Item = Oid>> Many<'_, I> {
    fn step(&mut self) -> Result<Option<(Oid, Option<Object>)>, Error> {
        if self.reader.stopped {
            return Err(Error::Stopped);
        }
        while self.stale > 0 {
            self.stale -= 1;
            match self.reader.answer(0) {
                Ok(_) => {}
                Err(error) if about_one_object(&error) => {}
                Err(error) => return Err(error),
            }
        }
        self.reader.ask(&mut self.ids)?;
        if self.reader.asked.is_empty() {
            return Ok(None);
        }
        self.reader.answer(self.limit).map(Some)
    }
}

impl<I: Iterator<Item = Oid>> Iterator for Many<'_, I> {
    type Item = Result<(Oid, Option<Object>), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(answer)) => Some(Ok(answer)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                if !about_one_object(&error) {
                    self.reader.stopped = true;
                    self.done = true;
                }
                Some(Err(error))
            }
        }
    }
}

/// Whether `error` is about one object, after which a reader goes on.
fn about_one_object(error: &Error) -> bool {
    matches!(
        error,
        Error::HashMismatch { .. } | Error::CollisionAttack { .. }
    )
}

/// The commits of a walk over `git rev-list`, read as git writes them. See
/// [`Repository::commits`].
///
/// Dropping it stops its process and waits for it.
#[derive(Debug)]
pub struct GitCommits {
    process: Process,
    /// The line being read.
    line: Vec<u8>,
    done: bool,
}

impl GitCommits {
    /// The id of the process of git behind this walk, as the system gives it.
    pub fn process_id(&self) -> u32 {
        self.process.id()
    }

    fn step(&mut self) -> Option<Result<CommitParents, Error>> {
        self.line.clear();
        let output = match self.process.output() {
            Ok(output) => output,
            Err(error) => return Some(Err(error)),
        };
        let read = output
            .by_ref()
            .take(LINE_MAX)
            .read_until(b'\n', &mut self.line);
        match read {
            Err(error) => {
                return Some(Err(self
                    .process
                    .broken("reading the commits from git", error)));
            }
            // The end: git says whether the walk was whole.
            Ok(0) => {
                return match self.process.finish() {
                    Ok((status, _)) if status.success() => None,
                    Ok((status, message)) => Some(Err(Error::Failed {
                        command: "rev-list",
                        status,
                        message,
                    })),
                    Err(error) => Some(Err(error)),
                };
            }
            Ok(_) => {}
        }
        let Some(line) = self.line.strip_suffix(b"\n") else {
            if self.line.len() as u64 == LINE_MAX {
                return Some(Err(Error::BadAnswer {
                    command: "rev-list",
                    what: "a line that does not end".to_owned(),
                }));
            }
            return Some(Err(self.process.cut()));
        };
        let ids: Result<Vec<Oid>, _> = line
            .split(|&byte| byte == b' ')
            .map(Oid::from_hex)
            .collect();
        match ids.ok().and_then(|ids| {
            ids.split_first()
                .map(|(id, parents)| (*id, parents.to_vec()))
        }) {
            Some((id, parents)) => Some(Ok(CommitParents { id, parents })),
            None => Some(Err(Error::BadAnswer {
                command: "rev-list",
                what: format!("the line {}", String::from_utf8_lossy(line)),
            })),
        }
    }
}

impl Iterator for GitCommits {
    type Item = Result<CommitParents, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = self.step();
        if !matches!(item, Some(Ok(_))) {
            self.done = true;
        }
        item
    }
}

/// Runs `command`, its input empty, and gives its output.
fn run(mut command: Command, program: &OsStr) -> Result<Output, Error> {
    command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::GitNotFound {
                program: program.to_owned(),
            },
            _ => Error::Io {
                doing: "running git",
                error,
            },
        })
}

/// What git said on its standard error.
fn said(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).trim().to_owned()
}

/// The lines of `out`, each of which ends with a line feed; `Err` if the last does not.
fn lines(out: &[u8]) -> Result<impl Iterator<Item = &[u8]>, ()> {
    let Some(body) = out.strip_suffix(b"\n") else {
        return if out.is_empty() {
            Ok(None.into_iter().flatten())
        } else {
            Err(())
        };
    };
    Ok(Some(body.split(|&byte| byte == b'\n'))
        .into_iter()
        .flatten())
}

/// Whether there is a file, a directory or a link at `path`.
#[allow(
    clippy::disallowed_methods,
    reason = "the one file of the repository read here and not through git: git gives no answer about its grafts"
)]
fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// A path that git printed; `None` where paths are text and it is not.
#[cfg_attr(
    unix,
    allow(
        clippy::unnecessary_wraps,
        reason = "any bytes are a path on Unix, not elsewhere"
    )
)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Some(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    // Git prints paths in UTF-8 elsewhere.
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

/// The request for the bytes of the object `id`: `contents <id>` and a line feed.
fn request(id: Oid) -> [u8; 50] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut line = *b"contents 0000000000000000000000000000000000000000\n";
    for (at, byte) in id.as_bytes().iter().enumerate() {
        line[9 + 2 * at] = DIGITS[usize::from(byte >> 4)];
        line[10 + 2 * at] = DIGITS[usize::from(byte & 15)];
    }
    line
}

/// Writes the ids to walk for `git rev-list --stdin`: those to reach as they are, those to
/// leave out after a `^`.
fn write_revisions(input: &mut impl io::Write, reach: &[Oid], leave_out: &[Oid]) -> io::Result<()> {
    for id in reach {
        writeln!(input, "{id}")?;
    }
    for id in leave_out {
        writeln!(input, "^{id}")?;
    }
    input.flush()
}

/// The git directory that `git rev-parse`, run in `absolute` (the path `path` made
/// absolute) by [`GitRepository::open_with`], says it found, once checked: that it is at
/// the path itself, that its ids are SHA-1, that it is not shallow and has no grafts.
fn found(path: &Path, absolute: &Path, out: &[u8]) -> Result<PathBuf, Error> {
    let bad = |what: &str| Error::BadAnswer {
        command: "rev-parse",
        what: what.to_owned(),
    };
    let lines: Vec<&[u8]> = out.split(|&byte| byte == b'\n').collect();
    let [
        git_dir,
        format,
        shallow,
        grafts,
        in_work_tree,
        prefix,
        relative,
        ..,
    ] = lines.as_slice()
    else {
        return Err(bad("fewer lines than asked for"));
    };
    let git_dir = Some(*git_dir)
        .filter(|line| !line.is_empty())
        .and_then(path_from_bytes)
        .ok_or_else(|| bad("no directory"))?;
    // The repository is at the path itself: the top of a working directory, or a git
    // directory itself; not a directory inside either.
    let at_the_path = match *in_work_tree {
        b"true" => prefix.is_empty(),
        b"false" => *relative == b".",
        _ => return Err(bad("no answer to whether it is in a working directory")),
    };
    if !at_the_path {
        return Err(Error::NotARepository {
            path: path.to_owned(),
            message: format!(
                "it is inside the repository {}, not at its top",
                git_dir.display()
            ),
        });
    }
    if *format != b"sha1" {
        return Err(Error::Unsupported {
            path: path.to_owned(),
            what: format!("its ids are {}, not sha1", String::from_utf8_lossy(format)),
        });
    }
    match *shallow {
        b"false" => {}
        b"true" => {
            return Err(Error::Unsupported {
                path: path.to_owned(),
                what: "it is shallow: its history is cut".to_owned(),
            });
        }
        _ => return Err(bad("no answer to whether it is shallow")),
    }
    // Git gives a commit the parents its grafts say, not those it holds, even without
    // replace references: such a history is not the one its objects hold.
    let grafts = Some(*grafts)
        .filter(|line| !line.is_empty())
        .and_then(path_from_bytes)
        .ok_or_else(|| bad("no path of the grafts"))?;
    if exists(&absolute.join(grafts)).map_err(|error| Error::Io {
        doing: "looking for the grafts of the repository",
        error,
    })? {
        return Err(Error::Unsupported {
            path: path.to_owned(),
            what: "it has grafts (info/grafts): git would walk parents its commits do not hold"
                .to_owned(),
        });
    }
    Ok(git_dir)
}

/// Checks that `program` is a git the reader works with: [`OLDEST`] or later.
fn check_version(program: &OsStr) -> Result<(), Error> {
    let mut command = process::command(program, None);
    command.arg("version");
    let output = run(command, program)?;
    if !output.status.success() {
        return Err(Error::Failed {
            command: "version",
            status: output.status,
            message: said(&output.stderr),
        });
    }
    let (version, found) = version(&output.stdout).ok_or_else(|| Error::BadAnswer {
        command: "version",
        what: format!(
            "the version {}",
            String::from_utf8_lossy(&output.stdout).trim()
        ),
    })?;
    if version < OLDEST.0 {
        return Err(Error::GitTooOld {
            program: program.to_owned(),
            found,
            needed: OLDEST.1,
        });
    }
    Ok(())
}

/// The version that `git version` gave, as its first two numbers, and as git wrote it
/// after `git version`: `2.39.5`, `2.45.0.windows.1`, `2.50.1 (Apple Git-155)`.
fn version(out: &[u8]) -> Option<((u32, u32), String)> {
    let text = std::str::from_utf8(out)
        .ok()?
        .lines()
        .next()?
        .strip_prefix("git version ")?
        .trim();
    let mut numbers = text.split_whitespace().next()?.split('.');
    let mut number = || {
        numbers
            .next()
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u32>().ok())
    };
    Some(((number()?, number()?), text.to_owned()))
}

/// A number in decimal digits, nothing else, that fits in 64 bits.
fn decimal(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u64, |value, &digit| {
        if digit.is_ascii_digit() {
            value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_names_the_id() {
        let id = Oid::from_hex(b"0123456789abcdef0123456789abcdef01234567").unwrap();
        assert_eq!(
            &request(id),
            b"contents 0123456789abcdef0123456789abcdef01234567\n"
        );
    }

    #[test]
    fn a_size_is_decimal_digits_only() {
        assert_eq!(decimal(b"0"), Some(0));
        assert_eq!(decimal(b"1234"), Some(1234));
        assert_eq!(decimal(b"18446744073709551615"), Some(u64::MAX));
        for not in [
            &b""[..],
            b"+1",
            b"-1",
            b"1 ",
            b"0x10",
            b"18446744073709551616",
        ] {
            assert_eq!(decimal(not), None, "{}", String::from_utf8_lossy(not));
        }
    }

    #[test]
    fn a_version_is_its_first_two_numbers() {
        for (said, expected) in [
            ("git version 2.39.5\n", Some((2, 39))),
            ("git version 2.45.0.windows.1\n", Some((2, 45))),
            ("git version 2.43.0.vfs.0.0\n", Some((2, 43))),
            ("git version 2.50.1 (Apple Git-155)\n", Some((2, 50))),
            ("git version 3.0\n", Some((3, 0))),
            ("git version 2.47.GIT\n", Some((2, 47))),
            ("git version 2\n", None),
            ("git version 2.x\n", None),
            ("git version +2.39\n", None),
            ("version 2.39.0\n", None),
            ("", None),
        ] {
            assert_eq!(version(said.as_bytes()).map(|(v, _)| v), expected, "{said}");
        }
        assert_eq!(
            version(b"git version 2.50.1 (Apple Git-155)\n").map(|(_, text)| text),
            Some("2.50.1 (Apple Git-155)".to_owned())
        );
    }

    #[test]
    fn lines_end_with_a_line_feed() {
        assert_eq!(lines(b"").unwrap().count(), 0);
        assert_eq!(lines(b"a\nb\n").unwrap().collect::<Vec<_>>(), [b"a", b"b"]);
        assert_eq!(lines(b"\n").unwrap().collect::<Vec<_>>(), [b""]);
        assert!(lines(b"a\nb").is_err());
    }
}
