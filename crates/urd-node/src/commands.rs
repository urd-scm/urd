//! The commands the merges of a working copy may run: a formatter, during a move of a
//! virtual working copy, in the daemon, and a command that makes a file again, after it,
//! in the command line (see [`urd_text::Commands`]).
//!
//! # What may run
//!
//! A command runs only if the user allows it whole in their own file of configuration
//! (`merge.commands`): its program, by name, and every argument, each equal to those of a
//! command the user's file writes. The command line finds each program on the user's path,
//! and gives the daemon the file it found ([`Allowed`]). A command the repository's
//! attributes file writes that the user did not allow never runs: not the same program with
//! other arguments, nor with one more, as the arguments of a common program can make it do
//! anything (an interpreter runs the code it is given, a copy reads any file); nor a
//! program named by a path, which a repository could point at a file of its own. Nothing
//! is matched by a pattern or a prefix.
//!
//! # How it runs
//!
//! Without a shell: the program, then the arguments as the attributes file gives them. In
//! the folder of the working copy, if one is given. With a time limit, past which it is
//! killed: [`FORMAT_LIMIT`] for a formatter, [`REGENERATE_LIMIT`] for a command that makes
//! a file again. A formatter reads the file on its standard input and writes it formatted
//! on its standard output, [`MAX_OUTPUT`] bytes at most; one that fails, writes more, or
//! runs out of time settles nothing. The last bytes of what a command writes on its
//! standard error are kept, to say why it failed.
//!
//! A process is never left behind: one past its limit is killed and waited for, and the
//! threads that feed it and read it end with it.
//!
//! The command line also runs the programs of OpenSSH here, to sign in to a server
//! ([`run_with_vars`]): with the variables of its call alone, never the process's own.
//!
//! The rest of Urd reaches the world through `urd_env::Env`, so that a simulation can stand
//! in for it; a command the user allows is a real process, which no simulation runs. So
//! the calls that `clippy.toml` forbids elsewhere, starting a process and a thread, reading
//! the clock and sleeping, are made here.

#![allow(
    clippy::disallowed_methods,
    reason = "this module starts the processes of the commands the user allows, which run \
              outside any simulation"
)]

use std::ffi::OsString;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use urd_text::Commands;

/// How long a formatter may run, for one file.
pub const FORMAT_LIMIT: Duration = Duration::from_secs(20);

/// How long a command that makes a file again may run.
pub const REGENERATE_LIMIT: Duration = Duration::from_secs(300);

/// The most bytes a formatter may write.
pub const MAX_OUTPUT: usize = 64 << 20;

/// How many bytes of a command's standard error are kept: the last ones.
const ERROR_KEPT: usize = 4 << 10;

/// The longest wait between two looks at whether a command ended.
const LONGEST_WAIT: Duration = Duration::from_millis(20);

/// The commands the user allows the merges to run: each a program, by its name, with its
/// arguments, and the file that runs the program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowed {
    commands: Vec<(urd_text::Command, PathBuf)>,
    dir: Option<PathBuf>,
}

impl Allowed {
    /// The commands `commands`, each with the file that runs its program. A program whose
    /// name holds a separator of paths, or is empty, and a file not given from the root,
    /// are left out.
    pub fn new(commands: impl IntoIterator<Item = (urd_text::Command, PathBuf)>) -> Self {
        let commands = commands
            .into_iter()
            .filter(|(command, path)| is_name(&command.program) && path.is_absolute())
            .collect();
        Self {
            commands,
            dir: None,
        }
    }

    /// The same programs, run in the folder `dir`.
    #[must_use]
    pub fn in_dir(mut self, dir: &Path) -> Self {
        self.dir = Some(dir.to_path_buf());
        self
    }

    /// The file that runs the program of `command`, if `command` is allowed: its program
    /// and each of its arguments equal to those of a command allowed, and as many.
    pub fn path(&self, command: &urd_text::Command) -> Option<&Path> {
        self.commands
            .iter()
            .find(|(allowed, _)| allowed == command)
            .map(|(_, path)| path.as_path())
    }

    /// Each command allowed, and the file that runs its program.
    pub fn commands(&self) -> impl Iterator<Item = (&urd_text::Command, &Path)> {
        self.commands
            .iter()
            .map(|(command, path)| (command, path.as_path()))
    }

    /// Whether no command is allowed.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Runs `command`, if it is allowed, without input, in the folder given, with the time
    /// limit `limit`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::PermissionDenied`] if it is not allowed; if it can't be started.
    pub fn run(&self, command: &urd_text::Command, limit: Duration) -> io::Result<Ran> {
        let program = self.path(command).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("`{command}` is not a command the user allows"),
            )
        })?;
        run(program, &command.args, self.dir.as_deref(), None, limit)
    }
}

impl Commands for Allowed {
    fn allows(&self, command: &urd_text::Command) -> bool {
        self.path(command).is_some()
    }

    fn format(&self, _path: &str, command: &urd_text::Command, input: &[u8]) -> Option<Vec<u8>> {
        let program = self.path(command)?;
        let ran = run(
            program,
            &command.args,
            self.dir.as_deref(),
            Some(input),
            FORMAT_LIMIT,
        )
        .ok()?;
        ran.ok.then_some(ran.out)
    }
}

/// Whether `name` names a program alone, not a file by its path.
pub fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// What a command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    /// Whether it ended in time, with success, and wrote no more than [`MAX_OUTPUT`].
    pub ok: bool,
    /// Whether it ran out of time, and was killed.
    pub timed_out: bool,
    /// What it wrote on its standard output.
    pub out: Vec<u8>,
    /// The last bytes it wrote on its standard error.
    pub err: Vec<u8>,
}

impl Ran {
    /// Why it failed, for a person: its time, or the last line of its standard error.
    pub fn why(&self) -> String {
        if self.timed_out {
            return "it ran out of time".to_owned();
        }
        let err = String::from_utf8_lossy(&self.err);
        match err.lines().rev().find(|line| !line.trim().is_empty()) {
            Some(line) => line.trim().to_owned(),
            None => "it failed".to_owned(),
        }
    }
}

/// Runs `program` with `args`, in `dir` if given, `input` on its standard input (or
/// none), killed past `limit`: see the [module documentation](self).
///
/// # Errors
///
/// If it can't be started or waited for.
pub fn run(
    program: &Path,
    args: &[String],
    dir: Option<&Path>,
    input: Option<&[u8]>,
    limit: Duration,
) -> io::Result<Ran> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    spawned(command, input, limit)
}

/// Runs `program` with `args`, without input, killed past `limit`, as [`run`] does, with
/// the variables `vars` alone: none of the process's own. For a program whose environment
/// must be the caller's, not the process's, as OpenSSH's, which finds the user's agent and
/// home there.
///
/// # Errors
///
/// If it can't be started or waited for.
pub fn run_with_vars(
    program: &Path,
    args: &[OsString],
    vars: &[(String, OsString)],
    limit: Duration,
) -> io::Result<Ran> {
    let mut command = Command::new(program);
    command.args(args).env_clear();
    for (name, value) in vars {
        command.env(name, value);
    }
    spawned(command, None, limit)
}

/// Runs `command`, `input` on its standard input (or none), killed past `limit`.
fn spawned(mut command: Command, input: Option<&[u8]>, limit: Duration) -> io::Result<Ran> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let mut child = command.spawn()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    std::thread::scope(|scope| {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A command that stops reading ends the write: its pipe is closed.
            scope.spawn(move || drop(stdin.write_all(input)));
        }
        let out = scope.spawn(move || stdout.map(|out| read_most(out, MAX_OUTPUT)));
        let err = scope.spawn(move || stderr.map(|err| read_tail(err, ERROR_KEPT)));
        let status = wait(&mut child, start, limit);
        let out = out.join().ok().flatten().unwrap_or((Vec::new(), false));
        let err = err.join().ok().flatten().unwrap_or_default();
        let status = status?;
        let (out, over) = out;
        Ok(Ran {
            ok: status.is_some_and(|status| status.success()) && !over,
            timed_out: status.is_none(),
            out,
            err,
        })
    })
}

/// Waits for `child`, started at `start`, to end: its status, or `None` if it ran past
/// `limit`, killed then.
fn wait(
    child: &mut std::process::Child,
    start: Instant,
    limit: Duration,
) -> io::Result<Option<ExitStatus>> {
    let mut step = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let spent = start.elapsed();
        if spent >= limit {
            // Killed, its pipes close, and the threads that use them end.
            let _ = child.kill();
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(step.min(limit.saturating_sub(spent)));
        step = (step * 2).min(LONGEST_WAIT);
    }
}

/// What `reader` gives, `most` bytes at most, and whether it gave more: then the rest is
/// read and let go, so that the writer never stops on a full pipe.
fn read_most(mut reader: impl Read, most: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut over = false;
    let mut chunk = vec![0; 64 << 10];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return (kept, over),
            Ok(n) if kept.len() + n <= most && !over => kept.extend_from_slice(&chunk[..n]),
            Ok(_) => over = true,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return (kept, true),
        }
    }
}

/// The last `kept` bytes of what `reader` gives.
fn read_tail(mut reader: impl Read, kept: usize) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut chunk = vec![0; 8 << 10];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => return tail,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > kept {
                    tail.drain(..tail.len() - kept);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn command(program: &str, args: &[&str]) -> urd_text::Command {
        urd_text::Command {
            program: program.to_owned(),
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
        }
    }

    /// The file of `name` on the path of the test.
    fn found(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    #[test]
    fn a_command_runs_only_if_allowed_whole_its_program_by_name() {
        let (Some(cat), Some(sh)) = (found("cat"), found("sh")) else {
            return;
        };
        let allowed = Allowed::new([
            (command("cat", &[]), cat.clone()),
            (command("sh", &["-c", "echo allowed"]), sh.clone()),
            (command("./cat", &[]), cat.clone()),
            (command("relative", &[]), PathBuf::from("bin/cat")),
        ]);
        assert_eq!(allowed.commands().count(), 2);
        // An exact match runs.
        assert!(allowed.allows(&command("cat", &[])));
        assert_eq!(
            allowed.format("f", &command("cat", &[]), b"a\tb\n"),
            Some(b"a\tb\n".to_vec())
        );
        let ran = allowed
            .run(&command("sh", &["-c", "echo allowed"]), FORMAT_LIMIT)
            .unwrap();
        assert_eq!(ran.out, b"allowed\n");
        // The same program with other arguments, or one more, is refused.
        for refused in [
            command("sh", &["-c", "id"]),
            command("sh", &["-c", "echo allowed", "x"]),
            command("sh", &["-c"]),
            command("sh", &[]),
            command("cat", &["/etc/passwd"]),
            command("./cat", &[]),
        ] {
            assert!(!allowed.allows(&refused), "{refused}");
            assert_eq!(allowed.format("f", &refused, b""), None, "{refused}");
            let error = allowed.run(&refused, FORMAT_LIMIT).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{refused}");
        }
    }

    #[test]
    fn a_command_past_its_limit_is_killed_and_one_that_fails_settles_nothing() {
        let (Some(sleep), Some(sh)) = (found("sleep"), found("sh")) else {
            return;
        };
        let ran = run(
            &sleep,
            &["5".to_owned()],
            None,
            None,
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(ran.timed_out && !ran.ok, "{ran:?}");
        assert_eq!(ran.why(), "it ran out of time");
        let script = "cat >/dev/null; echo partial; echo why it failed >&2; exit 3".to_owned();
        let ran = run(
            &sh,
            &["-c".to_owned(), script],
            None,
            Some(&b"x\n".repeat(1 << 20)),
            FORMAT_LIMIT,
        )
        .unwrap();
        assert!(!ran.ok && !ran.timed_out, "{ran:?}");
        assert_eq!(ran.out, b"partial\n");
        assert_eq!(ran.why(), "why it failed");
    }

    #[test]
    fn a_program_given_its_variables_sees_those_alone() {
        let Some(sh) = found("sh") else {
            return;
        };
        let vars = [("URD_GIVEN".to_owned(), OsString::from("given"))];
        let script = "echo \"$URD_GIVEN:${HOME-none}:${SSH_AUTH_SOCK-none}\"; cat";
        let args = ["-c".into(), script.into()];
        let ran = run_with_vars(&sh, &args, &vars, FORMAT_LIMIT).unwrap();
        // Neither the home nor the agent of the process, and nothing on standard input.
        assert!(ran.ok, "{ran:?}");
        assert_eq!(ran.out, b"given:none:none\n");
        // Past its limit, it is killed: a loop of the shell itself, as there is no path.
        let args = ["-c".into(), "while :; do :; done".into()];
        let ran = run_with_vars(&sh, &args, &[], Duration::from_millis(50)).unwrap();
        assert!(ran.timed_out && !ran.ok, "{ran:?}");
    }
}
