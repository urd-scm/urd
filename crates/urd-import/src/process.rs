//! The processes of git: how they are started, what they are told, and how they end.
//!
//! The rest of Urd reaches the world through `urd_env::Env`, so that a simulation can stand
//! in for it. Reading a repository through git is the opposite: it is a real process on a
//! real disk, which no simulation runs (the import's tests use the repository in memory
//! instead). So the calls that `clippy.toml` forbids elsewhere, starting a process and a
//! thread, are made here, and only here.
//!
//! # What git sees
//!
//! Git reads configuration from the system and the user, and many variables of its own
//! from the environment. Any of them could change what it prints: replace references that
//! give other bytes for an id, a namespace that hides references, a directory of objects
//! from elsewhere, a locale that translates its messages. So every process of git is
//! started:
//!
//! - without any variable whose name begins with `GIT_`, whatever the caller's environment
//!   holds (a hook of git, for one, runs with `GIT_DIR` and others set);
//! - with no configuration of the system (`GIT_CONFIG_NOSYSTEM`) or the user
//!   (`GIT_CONFIG_GLOBAL` set to `/dev/null`, which git documents for this, on every
//!   system); the repository's own configuration is read, as it must be;
//! - without replace references (`GIT_NO_REPLACE_OBJECTS`): an object is read as it is
//!   stored, so its bytes hash to its id;
//! - without fetching what a partial clone lacks (`GIT_NO_LAZY_FETCH`), without prompting
//!   on a terminal (`GIT_TERMINAL_PROMPT=0`), and without the optional locks
//!   (`GIT_OPTIONAL_LOCKS=0`): reading writes nothing and asks no one;
//! - without advice in its messages (`GIT_ADVICE=0`), in the locale `C` (`LC_ALL`), so
//!   that what it says is the same everywhere;
//! - with `GIT_DIR` set to the repository once it is found, and in that directory.
//!
//! Git reads `GIT_NO_LAZY_FETCH` since 2.45.0, and in the security releases of May 2024
//! for older lines (2.39.4, 2.40.2, 2.41.1, 2.42.2, 2.43.4, 2.44.1). An older git of those
//! lines (2.39.0 to 2.39.3, 2.40.0 and 2.40.1, 2.41.0, 2.42.0 and 2.42.1, 2.43.0 to 2.43.3,
//! 2.44.0) fetches what a partial clone lacks when the reader asks for it, from the clone's
//! remote. The reader does not refuse those versions: distributions apply the fix to them
//! without changing the version, so the number does not tell.
//!
//! # How a process ends
//!
//! A process is never left behind. When its owner drops it, its input and output are
//! closed, it is killed, and waited for. Its standard error is read as it runs, by a thread
//! of its own, so that git never stops on a full pipe; the last bytes of it are kept, to
//! say what git said. That thread ends when the last process that holds the pipe ends, and
//! the drop waits for it too: so a process that git starts itself, and that inherits the
//! pipe, is waited for as well.
//!
//! That matters on Windows, where the `git.exe` found on the path is often a launcher that
//! starts the real git as its child, gives it its handles, and waits for it, in no job
//! object: killing the launcher leaves the real git running. That git ends on its own once
//! its input and output are closed: at the end of its input when it waits for a request,
//! on the closed pipe when it writes; a walk that computes before it writes ends when it
//! first writes. The drop returns once it has ended, since it holds the pipe of its
//! standard error until then. (The standard library starts children one at a time on
//! Windows, so no other child holds that pipe.)

#![allow(
    clippy::disallowed_methods,
    reason = "this module is the import's door to the processes of git, which run outside any simulation"
)]

use std::ffi::{OsStr, OsString};
use std::io::{self, BufReader, BufWriter, Read};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;

use crate::error::Error;

/// How many bytes of git's standard error are kept: the last ones.
const STDERR_KEPT: usize = 8 << 10;

/// The size of the buffer that reads git's standard output.
const READ_BUFFER: usize = 64 << 10;

/// The variables every process of git is given. See the [module documentation](self).
const VARIABLES: [(&str, &str); 8] = [
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_ADVICE", "0"),
    ("LC_ALL", "C"),
];

/// A command of git, told only what the [module documentation](self) says, its standard
/// input and output piped. `git_dir` is the repository, once it is known.
pub(crate) fn command(program: &OsStr, git_dir: Option<&Path>) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    command.envs(VARIABLES);
    if let Some(git_dir) = git_dir {
        command.env("GIT_DIR", git_dir).current_dir(git_dir);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A running process of git. Dropping it stops it and waits for it: see the [module
/// documentation](self).
#[derive(Debug)]
pub(crate) struct Process {
    /// The command of git, for messages.
    name: &'static str,
    child: Child,
    input: Option<BufWriter<ChildStdin>>,
    output: Option<BufReader<ChildStdout>>,
    errors: Option<JoinHandle<Vec<u8>>>,
    /// How it ended, once it was waited for.
    ended: Option<ExitStatus>,
}

impl Process {
    /// Starts `command`, which runs the command `name` of git, `program`.
    pub(crate) fn start(
        mut command: Command,
        name: &'static str,
        program: &OsStr,
    ) -> Result<Self, Error> {
        let mut child = command.spawn().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::GitNotFound {
                program: program.to_owned(),
            },
            _ => Error::Io {
                doing: "starting git",
                error,
            },
        })?;
        let input = child.stdin.take().map(BufWriter::new);
        let output = child
            .stdout
            .take()
            .map(|out| BufReader::with_capacity(READ_BUFFER, out));
        let errors = match child.stderr.take() {
            Some(stderr) => match collect(stderr) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    // Without a reader of its standard error, git could stop on a full
                    // pipe: stop it now.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Io {
                        doing: "starting a thread to read git's errors",
                        error,
                    });
                }
            },
            None => None,
        };
        Ok(Self {
            name,
            child,
            input,
            output,
            errors,
            ended: None,
        })
    }

    /// The command of git this process runs.
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// The id of the process, as the system gives it.
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    /// Its standard input, until it is closed.
    pub(crate) fn input(&mut self) -> Result<&mut BufWriter<ChildStdin>, Error> {
        self.input.as_mut().ok_or(Error::Stopped)
    }

    /// Closes its standard input, which tells git that nothing more is asked.
    pub(crate) fn close_input(&mut self) {
        self.input = None;
    }

    /// Its standard output.
    pub(crate) fn output(&mut self) -> Result<&mut BufReader<ChildStdout>, Error> {
        self.output.as_mut().ok_or(Error::Stopped)
    }

    /// Waits for the process to end on its own, after closing its input and its output,
    /// and gives how it ended and what it said.
    pub(crate) fn finish(&mut self) -> Result<(ExitStatus, String), Error> {
        self.input = None;
        self.output = None;
        if self.ended.is_none() {
            let status = self.child.wait().map_err(|error| Error::Io {
                doing: "waiting for git",
                error,
            })?;
            self.ended = Some(status);
        }
        let status = self.ended.ok_or(Error::Stopped)?;
        Ok((status, self.said()))
    }

    /// The error of git that ended in the middle of an answer, once it ended.
    pub(crate) fn cut(&mut self) -> Error {
        match self.finish() {
            Ok((status, message)) => Error::Cut {
                command: self.name,
                status,
                message,
            },
            Err(error) => error,
        }
    }

    /// The error for a failure to talk to git: if git ended, what it said; otherwise the
    /// system's error.
    pub(crate) fn broken(&mut self, doing: &'static str, error: io::Error) -> Error {
        // A pipe closed by git, or the end of its output, means it ended or is ending:
        // what it says then is the cause.
        if matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
        ) {
            return self.cut();
        }
        Error::Io { doing, error }
    }

    /// What git said on its standard error, its last bytes, once the thread reading it
    /// ended.
    fn said(&mut self) -> String {
        let bytes = self
            .errors
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing its input ends a process that waits for more; closing its output ends one
        // that writes. Killing it ends one that does neither, such as a walk that computes
        // its answer before it writes it.
        self.input = None;
        self.output = None;
        if self.ended.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Waits for every process that holds git's standard error, which is git and
        // whatever it started.
        let _ = self.said();
    }
}

/// Starts a thread that reads `stderr` to its end and gives its last [`STDERR_KEPT`]
/// bytes.
fn collect(mut stderr: impl Read + Send + 'static) -> io::Result<JoinHandle<Vec<u8>>> {
    std::thread::Builder::new()
        .name("git stderr".to_owned())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        kept.extend_from_slice(buffer.get(..n).unwrap_or_default());
                        if kept.len() > 2 * STDERR_KEPT {
                            kept.drain(..kept.len() - STDERR_KEPT);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            if kept.len() > STDERR_KEPT {
                kept.drain(..kept.len() - STDERR_KEPT);
            }
            kept
        })
}

/// The program `git`, looked up as the system looks up a program.
pub(crate) fn default_program() -> OsString {
    OsString::from("git")
}
