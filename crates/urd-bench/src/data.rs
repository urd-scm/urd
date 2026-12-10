//! The data: a git repository and an urd repository with the same files and the same shape
//! of history, made once and copied for each run of the bench.
//!
//! The files are `files` small text files, [`FILES_PER_DIR`] to a directory. The history is
//! `history` changesets on one line: the first adds every file, the last changes
//! [`CHANGED`] of them, and those between change nothing. Every file's time is set a day in
//! the past, so that both tools may trust what they recorded of it: no file is newer than
//! what either wrote after reading it.
//!
//! The git history between the first and the last commit is made by `git fast-import`, and
//! the urd history through the engine's interface, in process: neither tool has a command
//! that makes ten thousand empty changes quickly.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_cli::repository::Location;
use urd_engine::{MAX_BATCH, MAX_CALL_BYTES, MAX_ITEMS, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::{Object, ObjectType};

use crate::Failure;
use crate::os::{self, Line};

/// The files in each directory.
pub const FILES_PER_DIR: usize = 50;

/// The files that the last changeset changes, and that the scenarios which change files
/// change.
pub const CHANGED: usize = 10;

/// The size and shape of the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// The files.
    pub files: usize,
    /// The changesets, at least 2: the first and the last.
    pub history: usize,
}

impl Shape {
    /// The name of the data of this shape.
    pub(crate) fn name(self) -> String {
        format!("f{}-h{}", self.files, self.history)
    }

    /// The path of file `index`, from the top.
    pub fn path(index: usize) -> String {
        format!(
            "d{:03}/f{:02}",
            index / FILES_PER_DIR,
            index % FILES_PER_DIR
        )
    }

    /// The files that the last changeset changes: spread over the tree.
    pub fn changed(self) -> Vec<usize> {
        let step = (self.files / CHANGED).max(1);
        (0..CHANGED.min(self.files)).map(|i| i * step).collect()
    }

    /// The files that the scenario `status-after-commit` changes: two in each of five
    /// directories spread over the tree, or fewer where the tree is small.
    pub fn paired(self) -> Vec<usize> {
        let dirs = self.files.div_ceil(FILES_PER_DIR);
        let step = (dirs / 5).max(1);
        (0..dirs.min(5))
            .flat_map(|i| {
                let first = i * step * FILES_PER_DIR;
                [first, first + 1]
            })
            .filter(|&index| index < self.files)
            .collect()
    }

    /// A file of the root, that no change touches: for `cat`.
    pub fn quiet_file(self) -> usize {
        self.files - 1
    }
}

/// What a file holds, at a moment of the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    /// As the first changeset adds it.
    First,
    /// As the last changeset leaves it: changed if it is one of [`Shape::changed`].
    Head,
    /// Changed in the working copy by a scenario, with `n` to tell two changes apart.
    Edited(u32),
}

/// The bytes of file `index` at `version`.
pub fn content(shape: Shape, index: usize, version: Version) -> Vec<u8> {
    let changed = shape.changed().contains(&index);
    let mut text = format!("file {}\n", Shape::path(index));
    for line in 0..8 {
        let _ = writeln!(text, "line {line} of a file that holds a few lines of text");
    }
    match version {
        Version::First => {}
        Version::Head if !changed => {}
        Version::Head => text.push_str("changed by the last changeset\n"),
        Version::Edited(n) => {
            let _ = writeln!(text, "edited in the working copy, {n}");
        }
    }
    text.into_bytes()
}

/// The identity both tools record.
pub const NAME: &str = "Bench";
/// The email both tools record.
pub const EMAIL: &str = "bench@example.com";

/// The message of the first changeset.
pub const FIRST_MESSAGE: &str = "first";
/// The message of the last changeset.
pub const LAST_MESSAGE: &str = "last";

/// The message of changeset `n` of the line between the first and the last, from 1.
pub fn line_message(n: usize) -> String {
    format!("empty {n}")
}

/// Where the data of a run is: the working copies of the two tools, and the home that both
/// see instead of the user's.
#[derive(Clone, Debug)]
pub struct Data {
    /// Its shape.
    pub shape: Shape,
    /// The git working copy, with its repository in `.git`.
    pub git: PathBuf,
    /// The urd working copy, with its repository in `.urd`.
    pub urd: PathBuf,
    /// The home that both tools see: their configurations, empty.
    pub home: PathBuf,
}

impl Data {
    fn at(root: &Path, shape: Shape) -> Self {
        Self {
            shape,
            git: root.join("git"),
            urd: root.join("urd"),
            home: root.join("home"),
        }
    }
}

/// The time every file is given: a day before `now`, in whole seconds.
fn settled_time(now: SystemTime) -> SystemTime {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .saturating_sub(24 * 3600);
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// The data of `shape` for a run, in `dir`: the data made once is reused when it was made
/// for the same shape, else made again; then it is copied, so that a run may change it.
///
/// # Errors
///
/// If the disk fails, or a tool fails while the data is made.
pub fn prepare(dir: &Path, shape: Shape, tools: &Tools) -> Result<Data, Failure> {
    if shape.history < 2 || shape.files < CHANGED {
        return Err(Failure::Usage(format!(
            "the data needs at least 2 changesets and {CHANGED} files"
        )));
    }
    let made = dir.join(format!("data-{}", shape.name()));
    let ready = made.join("ready");
    let expected = format!("{}\n", shape.name());
    let found = os::read(&ready).map_err(|error| Failure::io("read", &ready, error))?;
    if found.as_deref() != Some(expected.as_bytes()) {
        os::remove_tree(&made).map_err(|error| Failure::io("remove", &made, error))?;
        eprintln!("making the data in {}", made.display());
        make(&Data::at(&made, shape), tools)?;
        os::write(&ready, expected.as_bytes())
            .map_err(|error| Failure::io("write", &ready, error))?;
    }
    let run = dir.join(format!("run-{}", shape.name()));
    os::remove_tree(&run).map_err(|error| Failure::io("remove", &run, error))?;
    os::copy_tree(&made, &run).map_err(|error| Failure::io("copy", &made, error))?;
    let _ = os::remove_tree(&run.join("ready"));
    Ok(Data::at(&run, shape))
}

/// The two programs, and how each is isolated from the user's configuration.
#[derive(Clone, Debug)]
pub struct Tools {
    /// The `git` to run.
    pub git: PathBuf,
    /// The `urd` to run.
    pub urd: PathBuf,
}

impl Tools {
    /// A line of git: no configuration of the system or of the user, no attributes, no
    /// variable of git's own, and the C locale, so that its answers can be read.
    pub fn git(&self, data: &Data, cwd: &Path, args: &[&str]) -> Line {
        Line {
            program: self.git.clone(),
            args: args.iter().map(Into::into).collect(),
            cwd: cwd.to_path_buf(),
            set: vec![
                ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".into()),
                (
                    "GIT_CONFIG_GLOBAL".to_owned(),
                    data.home.join("gitconfig").into(),
                ),
                ("GIT_ATTR_NOSYSTEM".to_owned(), "1".into()),
                ("HOME".to_owned(), data.home.clone().into()),
                ("XDG_CONFIG_HOME".to_owned(), data.home.clone().into()),
                ("LC_ALL".to_owned(), "C".into()),
                ("TZ".to_owned(), "UTC".into()),
            ],
            hide: vec!["GIT_"],
        }
    }

    /// A line of urd: no configuration of the user, no variable of urd's own.
    pub fn urd(&self, data: &Data, cwd: &Path, args: &[&str]) -> Line {
        Line {
            program: self.urd.clone(),
            args: args.iter().map(Into::into).collect(),
            cwd: cwd.to_path_buf(),
            set: vec![
                ("URD_CONFIG".to_owned(), data.home.join("urd.toml").into()),
                ("HOME".to_owned(), data.home.clone().into()),
                ("XDG_CONFIG_HOME".to_owned(), data.home.clone().into()),
                ("LC_ALL".to_owned(), "C".into()),
                ("TZ".to_owned(), "UTC".into()),
            ],
            hide: vec!["URD_"],
        }
    }
}

/// Runs `line`, which must succeed.
///
/// # Errors
///
/// If it can't be started, or fails.
pub fn must(line: &Line) -> Result<os::Ran, Failure> {
    let ran = os::run(line).map_err(|error| Failure::Tool {
        line: line.shown(),
        why: error.to_string(),
    })?;
    if !ran.ok {
        return Err(Failure::Tool {
            line: line.shown(),
            why: format!("exit {:?}: {}", ran.code, ran.err_text().trim()),
        });
    }
    Ok(ran)
}

/// Writes file `index` at `version` in the working copy `top`, with the time `time`.
///
/// # Errors
///
/// If the disk fails.
pub fn write_file(
    top: &Path,
    shape: Shape,
    index: usize,
    version: Version,
    time: Option<SystemTime>,
) -> Result<(), Failure> {
    let path = top.join(Shape::path(index));
    os::write(&path, &content(shape, index, version))
        .map_err(|error| Failure::io("write", &path, error))?;
    if let Some(time) = time {
        os::set_modified(&path, time)
            .map_err(|error| Failure::io("set the time of", &path, error))?;
    }
    Ok(())
}

/// Makes the data in `data`.
fn make(data: &Data, tools: &Tools) -> Result<(), Failure> {
    let shape = data.shape;
    os::make_dir(&data.home).map_err(|error| Failure::io("make", &data.home, error))?;
    for name in ["gitconfig", "urd.toml"] {
        let path = data.home.join(name);
        os::write(&path, b"").map_err(|error| Failure::io("write", &path, error))?;
    }
    let settled = settled_time(os::wall_clock());
    for top in [&data.git, &data.urd] {
        for index in 0..shape.files {
            write_file(top, shape, index, Version::First, Some(settled))?;
        }
    }
    make_git(data, tools, settled)?;
    make_urd(data, tools, settled)
}

/// The git repository: the first commit, the line by `git fast-import`, the last commit, and
/// every object in one pack.
fn make_git(data: &Data, tools: &Tools, settled: SystemTime) -> Result<(), Failure> {
    let shape = data.shape;
    let git = |args: &[&str]| must(&tools.git(data, &data.git, args));
    git(&["init", "-q", "-b", "main"])?;
    git(&["config", "user.name", NAME])?;
    git(&["config", "user.email", EMAIL])?;
    git(&["add", "-A"])?;
    git(&["commit", "-q", "-m", FIRST_MESSAGE])?;
    let mut stream = String::new();
    for n in 1..=shape.history - 2 {
        let message = line_message(n);
        let _ = write!(
            stream,
            "commit refs/heads/main\ncommitter {NAME} <{EMAIL}> {} +0000\ndata {}\n{message}\n",
            1_700_000_000 + n,
            message.len() + 1
        );
        if n == 1 {
            stream.push_str("from refs/heads/main^0\n");
        }
        stream.push('\n');
    }
    if !stream.is_empty() {
        let line = tools.git(data, &data.git, &["fast-import", "--quiet"]);
        let ran = os::run_with_input(&line, stream.as_bytes()).map_err(|error| Failure::Tool {
            line: line.shown(),
            why: error.to_string(),
        })?;
        if !ran.ok {
            return Err(Failure::Tool {
                line: line.shown(),
                why: ran.err_text(),
            });
        }
        git(&["reset", "-q", "--soft", "main"])?;
    }
    let later = settled + Duration::from_secs(1);
    for index in shape.changed() {
        write_file(&data.git, shape, index, Version::Head, Some(later))?;
    }
    git(&["commit", "-q", "-a", "-m", LAST_MESSAGE])?;
    git(&["repack", "-a", "-d", "-q"])?;
    git(&["status", "--porcelain"])?;
    Ok(())
}

/// The urd repository: the first commit, the line through the engine, the last commit.
fn make_urd(data: &Data, tools: &Tools, settled: SystemTime) -> Result<(), Failure> {
    let shape = data.shape;
    let urd = |args: &[&str]| must(&tools.urd(data, &data.urd, args));
    urd(&["init"])?;
    let config = data.urd.join(".urd").join("config.toml");
    let identity = format!("[user]\nname = \"{NAME}\"\nemail = \"{EMAIL}\"\n");
    os::write(&config, identity.as_bytes())
        .map_err(|error| Failure::io("write", &config, error))?;
    urd(&["commit", "-m", FIRST_MESSAGE])?;
    line(&data.urd, shape.history - 2)?;
    let later = settled + Duration::from_secs(1);
    for index in shape.changed() {
        write_file(&data.urd, shape, index, Version::Head, Some(later))?;
    }
    urd(&["commit", "-m", LAST_MESSAGE])?;
    urd(&["status"])?;
    Ok(())
}

/// Runs `$work`, an expression that may use `$repo`, the urd repository whose working copy
/// is `$top`, opened in process; closes it after. A macro, as the type of the repository's
/// metadata store can't be named.
macro_rules! in_repo {
    ($top:expr, |$repo:ident| $work:expr) => {{
        let top: &Path = $top;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Failure::io("start a runtime for", top, error))?;
        runtime.block_on(async {
            let env = RealEnv::new();
            let location = Location::of_top(top.to_path_buf());
            let $repo = urd_cli::repo::open(&env, &location)
                .await
                .map_err(|failure| Failure::Urd(failure.to_string()))?;
            let done: Result<(), Failure> = $work;
            let closed = $repo.local.close().await;
            done?;
            closed.map_err(|error| Failure::Urd(error.to_string()))
        })
    }};
}

/// Makes a line of `n` changesets that change nothing on the head of the urd repository
/// whose working copy is `top`, through the engine; the head moves to the last.
fn line(top: &Path, n: usize) -> Result<(), Failure> {
    in_repo!(top, |repo| async {
        let name = WorkspaceName::default_workspace();
        let engine_failure = |error: urd_engine::Error| Failure::Urd(error.to_string());
        let mut head = repo
            .engine
            .workspace(&name)
            .await
            .map_err(engine_failure)?
            .and_then(|workspace| workspace.head);
        let mut batch = Vec::new();
        for i in 1..=n {
            let mut changeset = Changeset::new(
                Person {
                    name: NAME.to_owned(),
                    email: EMAIL.to_owned(),
                },
                Timestamp {
                    millis: 1_700_000_000_000 + i64::try_from(i).unwrap_or(0) * 1000,
                    offset_minutes: 0,
                },
            );
            changeset.parents = head.into_iter().collect();
            changeset.message = line_message(i);
            let bytes = changeset.to_bytes();
            head = Some(ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)));
            batch.push(bytes);
        }
        for chunk in batch.chunks(MAX_BATCH) {
            let version = repo
                .engine
                .workspace(&name)
                .await
                .map_err(engine_failure)?
                .map_or(0, |workspace| workspace.version);
            repo.engine
                .create_changesets(&name, chunk.to_vec(), version)
                .await
                .map_err(engine_failure)?;
        }
        Ok(())
    }
    .await)
}

/// Removes the index of the store of objects of the urd repository whose working copy is
/// `top`, from its metadata store: the next command scans every segment, and one that
/// opens the repository for writing writes the index again. No urd may run meanwhile.
///
/// # Errors
///
/// If the repository's metadata store is missing, or fails.
pub fn remove_index(top: &Path) -> Result<(), Failure> {
    let meta = top
        .join(urd_cli::repository::DIR_NAME)
        .join(urd_cli::repo::STORE_DIR)
        .join(urd_local::META_DIR);
    if !os::exists(&meta.join(urd_meta::LOCAL_FILE)) {
        return Err(Failure::Urd(format!(
            "no metadata store in {}",
            meta.display()
        )));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Failure::io("start a runtime for", &meta, error))?;
    let failed = |error: urd_meta::MetaError| Failure::Urd(error.to_string());
    runtime.block_on(async {
        let options = urd_meta::LocalOptions::default();
        let store = urd_meta::LocalMeta::open(RealEnv::new(), &meta, options)
            .await
            .map_err(failed)?;
        let index = urd_segstore::Index::new(store.clone(), urd_local::OBJECT_INDEX_PREFIX);
        let removed = index.remove().await;
        let closed = store.close().await;
        removed.and(closed).map_err(failed)
    })
}

/// The urd side of `data` with `megabytes` MiB more of objects in its store, made once in
/// `dir` and reused when it was made for the same shape and size.
///
/// # Errors
///
/// If the disk or the store fails.
pub fn padded(dir: &Path, data: &Data, megabytes: u64) -> Result<Data, Failure> {
    let root = dir.join(format!("pad{megabytes}-{}", data.shape.name()));
    let ready = root.join("ready");
    let padded = Data::at(&root, data.shape);
    if os::read(&ready)
        .map_err(|error| Failure::io("read", &ready, error))?
        .is_none()
    {
        os::remove_tree(&root).map_err(|error| Failure::io("remove", &root, error))?;
        os::make_dir(&root).map_err(|error| Failure::io("make", &root, error))?;
        os::copy_tree(&data.urd, &padded.urd)
            .map_err(|error| Failure::io("copy", &data.urd, error))?;
        os::copy_tree(&data.home, &padded.home)
            .map_err(|error| Failure::io("copy", &data.home, error))?;
        eprintln!(
            "putting {megabytes} MiB of contents in {}",
            padded.urd.display()
        );
        pad(&padded.urd, megabytes)?;
        os::write(&ready, b"").map_err(|error| Failure::io("write", &ready, error))?;
    }
    Ok(padded)
}

/// Puts `megabytes` MiB of contents that no changeset names in the urd repository whose
/// working copy is `top`, through the engine: a larger store of objects to open.
fn pad(top: &Path, megabytes: u64) -> Result<(), Failure> {
    const CONTENT: usize = 256 << 10;
    in_repo!(top, |repo| async {
        let total = usize::try_from(megabytes << 20).unwrap_or(usize::MAX);
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut batch: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0;
        let mut put = 0;
        while put < total {
            let mut content = vec![0; CONTENT.min(total - put)];
            for chunk in content.chunks_mut(8) {
                // A generator of the xorshift family: contents that do not compress.
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let len = chunk.len();
                chunk.copy_from_slice(&seed.to_le_bytes()[..len]);
            }
            put += content.len();
            bytes += content.len();
            batch.push(content);
            if batch.len() == MAX_ITEMS || (bytes + CONTENT) as u64 > MAX_CALL_BYTES || put >= total
            {
                repo.engine
                    .put_contents(std::mem::take(&mut batch))
                    .await
                    .map_err(|error| Failure::Urd(error.to_string()))?;
                bytes = 0;
            }
        }
        Ok(())
    }
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The directories of the files `indices`, each once.
    fn dirs(indices: &[usize]) -> Vec<String> {
        let mut dirs: Vec<String> = indices
            .iter()
            .map(|&index| Shape::path(index)[..4].to_owned())
            .collect();
        dirs.dedup();
        dirs
    }

    #[test]
    fn the_files_of_a_commit_in_five_directories_are_two_in_each() {
        let shape = Shape {
            files: 10_000,
            history: 2,
        };
        let paired = shape.paired();
        assert_eq!(paired.len(), 10);
        assert_eq!(dirs(&paired), ["d000", "d040", "d080", "d120", "d160"]);
        // A small tree: as many as it holds.
        let small = Shape {
            files: 120,
            history: 2,
        };
        assert_eq!(small.paired(), [0, 1, 50, 51, 100, 101]);
        let tiny = Shape {
            files: 1,
            history: 2,
        };
        assert_eq!(tiny.paired(), [0]);
    }
}
