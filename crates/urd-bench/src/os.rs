//! The bench's one door to the system: processes, the real clock, and the files it lays
//! out and copies.
//!
//! The rest of the workspace reaches the world only through `urd_env::Env`, so that a
//! simulation can stand in for it. The bench is the opposite: it exists to measure real
//! processes on a real disk, against a real clock, and nothing here ever runs in a
//! simulation. So the calls that `clippy.toml` forbids elsewhere are made here, and only
//! here, in this one module.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the bench times real processes on a real disk: this module is its door to them"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// A command line to run: the program, its arguments, where, and the variables it gets
/// besides those of the bench, less the ones it must not see.
#[derive(Clone, Debug)]
pub struct Line {
    /// The program.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// The directory it runs in.
    pub cwd: PathBuf,
    /// Variables set for it.
    pub set: Vec<(String, OsString)>,
    /// Prefixes of the names of variables it must not see, compared in upper case.
    pub hide: Vec<&'static str>,
}

impl Line {
    /// The line as a person would type it.
    pub fn shown(&self) -> String {
        let mut shown = self
            .program
            .file_name()
            .unwrap_or(self.program.as_os_str())
            .to_string_lossy()
            .into_owned();
        for arg in &self.args {
            shown.push(' ');
            shown.push_str(&arg.to_string_lossy());
        }
        shown
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if self.hide.iter().any(|prefix| upper.starts_with(prefix)) {
                command.env_remove(name);
            }
        }
        for (name, value) in &self.set {
            command.env(name, value);
        }
        command.args(&self.args).current_dir(&self.cwd);
        command
    }
}

/// What a process did, and how long it took.
#[derive(Clone, Debug)]
pub struct Ran {
    /// Whether it exited with 0.
    pub ok: bool,
    /// Its exit code, if it exited.
    pub code: Option<i32>,
    /// What it wrote on standard output.
    pub out: Vec<u8>,
    /// What it wrote on standard error.
    pub err: Vec<u8>,
    /// From its start to its end, as the bench saw it.
    pub wall: Duration,
    /// The processor time it took, in user space and in the system, if the system tells.
    pub cpu: Option<Cpu>,
}

impl Ran {
    /// Standard output as text, lossily.
    pub fn out_text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// Standard error as text, lossily.
    pub fn err_text(&self) -> String {
        String::from_utf8_lossy(&self.err).into_owned()
    }
}

/// Processor time, in user space and in the system.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    /// In user space.
    pub user: Duration,
    /// In the system, for the process.
    pub system: Duration,
}

/// Runs `line`, its input empty, its outputs read whole, and times it.
///
/// # Errors
///
/// If the program can't be started or waited for.
pub fn run(line: &Line) -> io::Result<Ran> {
    let before = children_cpu();
    let start = Instant::now();
    let child = spawn(line)?;
    let output = child.wait_with_output()?;
    let wall = start.elapsed();
    let cpu = match (before, children_cpu()) {
        (Some(before), Some(after)) => Some(Cpu {
            user: after.user.saturating_sub(before.user),
            system: after.system.saturating_sub(before.system),
        }),
        _ => None,
    };
    Ok(Ran {
        ok: output.status.success(),
        code: output.status.code(),
        out: output.stdout,
        err: output.stderr,
        wall,
        cpu,
    })
}

/// Runs `line` with `input` on its standard input, its outputs read whole. Not timed: it
/// makes data.
///
/// # Errors
///
/// If the program can't be started, fed or waited for.
pub fn run_with_input(line: &Line, input: &[u8]) -> io::Result<Ran> {
    let mut child = line
        .command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        io::Write::write_all(&mut stdin, input)?;
    }
    let output = child.wait_with_output()?;
    Ok(Ran {
        ok: output.status.success(),
        code: output.status.code(),
        out: output.stdout,
        err: output.stderr,
        wall: Duration::ZERO,
        cpu: None,
    })
}

/// Runs every line of `lines` at once, and times the whole: from the first start to the
/// last end. Gives what each did; their own times are not told apart.
///
/// # Errors
///
/// If a program can't be started or waited for.
pub fn run_together(lines: &[Line]) -> io::Result<(Vec<Ran>, Duration)> {
    let start = Instant::now();
    let children = lines.iter().map(spawn).collect::<io::Result<Vec<_>>>()?;
    let mut ran = Vec::with_capacity(children.len());
    for child in children {
        let output = child.wait_with_output()?;
        ran.push(Ran {
            ok: output.status.success(),
            code: output.status.code(),
            out: output.stdout,
            err: output.stderr,
            wall: start.elapsed(),
            cpu: None,
        });
    }
    Ok((ran, start.elapsed()))
}

/// Starts every line of `others` at once, then `line`, and gives what `line` did, timed from
/// its own start to its own end, and what the others did; their own times are not told
/// apart.
///
/// # Errors
///
/// If a program can't be started or waited for.
pub fn run_among(line: &Line, others: &[Line]) -> io::Result<(Ran, Vec<Ran>)> {
    let children = others.iter().map(spawn).collect::<io::Result<Vec<_>>>()?;
    let start = Instant::now();
    let output = spawn(line)?.wait_with_output()?;
    let wall = start.elapsed();
    let ran = Ran {
        ok: output.status.success(),
        code: output.status.code(),
        out: output.stdout,
        err: output.stderr,
        wall,
        cpu: None,
    };
    let mut rest = Vec::with_capacity(children.len());
    for child in children {
        let output = child.wait_with_output()?;
        rest.push(Ran {
            ok: output.status.success(),
            code: output.status.code(),
            out: output.stdout,
            err: output.stderr,
            wall: start.elapsed(),
            cpu: None,
        });
    }
    Ok((ran, rest))
}

fn spawn(line: &Line) -> io::Result<Child> {
    line.command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("can't start {}: {error}", line.program.display()),
            )
        })
}

/// The processor time of the children of this process that ended and were waited for, as
/// the system counts it: on Linux from `/proc/self/stat`, in ticks of 10 ms (the system's
/// fixed unit there); `None` elsewhere.
fn children_cpu() -> Option<Cpu> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    // The name, in parentheses, may hold spaces: the fields are counted after it.
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Fields 16 and 17 of the line (cutime, cstime) are the 14th and 15th after the name.
    let tick = Duration::from_millis(10);
    let user: u32 = fields.get(13)?.parse().ok()?;
    let system: u32 = fields.get(14)?.parse().ok()?;
    Some(Cpu {
        user: tick * user,
        system: tick * system,
    })
}

/// A moment of the real clock, to measure from.
pub fn now() -> Instant {
    Instant::now()
}

/// The time since `start`, by the real clock.
pub fn since(start: Instant) -> Duration {
    start.elapsed()
}

/// The time of the system's clock.
pub fn wall_clock() -> SystemTime {
    SystemTime::now()
}

/// Writes `bytes` to the file `path`, making its parents.
///
/// # Errors
///
/// If the disk fails.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)
}

/// The bytes of the file `path`, or `None` if it is missing.
///
/// # Errors
///
/// If the disk fails.
pub fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Sets the modification time of the file `path`.
///
/// # Errors
///
/// If the disk fails.
pub fn set_modified(path: &Path, time: SystemTime) -> io::Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(time)
}

/// Makes the directory `path` and its parents.
///
/// # Errors
///
/// If the disk fails.
pub fn make_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Whether something is at `path`.
pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Removes `path` and everything under it, if it is there.
///
/// # Errors
///
/// If the disk fails.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Copies the tree at `from` to `to`, which must not exist: directories, files with their
/// modification times and permissions, and links as links.
///
/// # Errors
///
/// If the disk fails.
pub fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            copy_link(&source, &target)?;
        } else {
            fs::copy(&source, &target)?;
            let metadata = fs::metadata(&source)?;
            let modified = metadata.modified()?;
            if metadata.permissions().readonly() {
                // Git's packs: their times matter to no one, and some systems refuse to
                // set the time of a file that can't be opened for writing.
                let _ = fs::File::open(&target).and_then(|file| file.set_modified(modified));
            } else {
                set_modified(&target, modified)?;
            }
        }
    }
    let modified = fs::metadata(from)?.modified()?;
    fs::File::open(to)
        .and_then(|dir| dir.set_modified(modified))
        // A directory can't be opened as a file on every system: its time does not matter.
        .or(Ok(()))
}

#[cfg(unix)]
fn copy_link(source: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, target)
}

#[cfg(not(unix))]
fn copy_link(source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::other(format!(
        "can't copy the link {}: the bench lays out no link",
        source.display()
    )))
}

/// What a file looks like without reading it: enough to tell that it was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// Its length.
    pub len: u64,
    /// Its modification time.
    pub modified: SystemTime,
}

/// How each file under `dir` looks, by path: what tells whether a command wrote in it.
/// Nothing, if `dir` is missing.
///
/// # Errors
///
/// If the disk fails.
pub fn looks(dir: &Path) -> io::Result<BTreeMap<PathBuf, Look>> {
    let mut found = BTreeMap::new();
    if !exists(dir) {
        return Ok(found);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for entry in fs::read_dir(&at)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                let look = Look {
                    len: metadata.len(),
                    modified: metadata.modified()?,
                };
                found.insert(entry.path(), look);
            }
        }
    }
    Ok(found)
}

/// The time it takes to write a small file in `dir` and read back its modification time,
/// as a status that takes the time of the file system's clock would: the median of `runs`.
///
/// # Errors
///
/// If the disk fails.
pub fn clock_mark(dir: &Path, runs: usize) -> io::Result<Duration> {
    let path = dir.join("clock-mark");
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        fs::write(&path, b"x")?;
        let _ = fs::metadata(&path)?.modified()?;
        times.push(start.elapsed());
    }
    fs::remove_file(&path)?;
    times.sort();
    Ok(times.get(times.len() / 2).copied().unwrap_or_default())
}

/// `path` from the working directory, if it is relative.
///
/// # Errors
///
/// If the working directory can't be read.
pub fn absolute(path: &Path) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

/// Where the executable of this process is.
///
/// # Errors
///
/// If the system can't tell.
pub fn current_exe() -> io::Result<PathBuf> {
    std::env::current_exe()
}
