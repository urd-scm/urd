//! `urd import stream [FILE]`: the history a `fast-import` stream holds, from git or any
//! other system, imported into the repository (see `urd_import::stream`).
//!
//! In this order, each step stopping the command if it fails:
//!
//! 1. **The source** (`--source`, required): a name of a workspace's rule, under which the
//!    repository keeps which commit of the stream (its `original-oid`) became which
//!    changeset. A source imported from a repository of git is refused,
//!    `other-configuration`, before anything is written.
//! 2. **What is named.** `--ref BRANCH=NAME` and `--tag TAG=NAME` are read: a `NAME` that is
//!    not a name of Urd's is `usage`, before anything is read. Given once or more, only the
//!    branches (the tags) given are made; `--no-tags` makes none.
//! 3. **The marks to start from**, with `--import-marks FILE`: a file `--export-marks`
//!    wrote, in git's format with Urd's ids. One that can't be read is `io`, one that does
//!    not read as marks `invalid-marks`, with its line.
//! 4. **The import**, holding the repository's lock alone for its whole run, from `FILE`, or
//!    standard input if none is given; its writes made durable by the store's barrier after
//!    each batch of commits, then after the refs and tags. What the stream says that Urd
//!    can't take is `stream-refused`, naming the line and the command; nothing of its batch
//!    is mapped, and no ref or tag made. A branch or a tag given that the stream does not
//!    hold is `no-such-reference`, once the history is imported and before any ref.
//! 5. **The close**, which is a barrier too; then, with `--export-marks FILE`, the marks the
//!    stream ends with, written beside `FILE` and renamed over it, so that the next stream
//!    continues this one.
//!
//! **Progress**, when standard error is a terminal: a line there, written again in place at
//! most once a second, with the commits imported and the bytes of the stream read. It says a
//! batch is imported once the batch is durable.
//!
//! **A run stopped** by a signal, a crash or a power cut leaves what its last barrier made
//! durable; the same stream given again goes on from there, as if it had never stopped.
//!
//! **The answer**: for a person, the counts, the refs and tags made, moved or refused, what
//! was not named, and the time; for a program, the whole report (`urd.import-stream.v1`).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use urd_engine::RefName;
use urd_env::{Env, File as _, FileOf, Fs as _, OpenOptions};
use urd_git::stream::ReadErrorKind;
use urd_import::pipeline::Stage;
use urd_import::stream::{
    self, Given, MarksError, Names, Problem, StreamError, StreamImport, StreamProgress,
    StreamReport,
};
use urd_types::Hash;

use crate::cli::ImportStreamArgs;
use crate::commands::import::{
    RefEntry, StageEntry, TagEntry, UnnamedEntry, durability_failure, ref_entries, source_name,
    tag_entries, unnamed_entry, usage,
};
use crate::context::Context;
use crate::failure::{Details, Failure, optional_path_text};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_failure};
use crate::repository::Location;

/// The bytes read from the stream at once.
const BUFFER: usize = 1 << 20;

/// The answer of `urd import stream`: the report of the import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ImportedStream {
    /// The source imported under.
    pub source: String,
    /// The stream's file, as given; `None` for standard input.
    #[serde(serialize_with = "optional_path_text")]
    pub stream: Option<PathBuf>,
    /// What became of the commits.
    pub commits: StreamCommitsEntry,
    /// The contents the stream gave.
    pub contents: u64,
    /// What became of each ref, in the order of names.
    pub refs: Vec<RefEntry>,
    /// What became of each tag, in the order of names.
    pub tags: Vec<TagEntry>,
    /// The references of the stream not named, with why.
    pub unnamed: Vec<UnnamedEntry>,
    /// The marks, at the end.
    pub marks: MarksEntry,
    /// The time and size of each stage.
    pub stages: StreamStagesEntry,
    /// The commits of a batch.
    pub batch: usize,
    /// The batches made durable.
    pub batches: u64,
    /// The most each part of the import held at once.
    pub held: StreamHeldEntry,
}

/// What became of the commits of a stream, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StreamCommitsEntry {
    /// The commits of the stream.
    pub read: u64,
    /// Those put by this run.
    pub imported: u64,
    /// Those whose original id an earlier run mapped: not put again.
    pub skipped: u64,
    /// Those with an original id, mapped now.
    pub mapped: u64,
}

/// The marks, as a document writes them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MarksEntry {
    /// The marks the stream ends with.
    pub count: usize,
    /// The file they were read from, if one was given.
    #[serde(serialize_with = "optional_path_text")]
    pub imported: Option<PathBuf>,
    /// The file they were written to, if one was given.
    #[serde(serialize_with = "optional_path_text")]
    pub exported: Option<PathBuf>,
}

/// The time and size of each stage, as a document writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StreamStagesEntry {
    /// The whole import, in milliseconds.
    pub total_ms: u64,
    /// Reading the stream: commands and bytes.
    pub read: StageEntry,
    /// Storing contents, summed: contents and bytes.
    pub upload: StageEntry,
    /// Making changesets: commits and bytes.
    pub convert: StageEntry,
    /// Reading again trees no longer held: trees.
    pub reload: StageEntry,
    /// Putting changesets.
    pub put: StageEntry,
    /// Writing the map: entries.
    pub map: StageEntry,
    /// The barriers.
    pub barriers: StageEntry,
    /// Making and moving refs and tags.
    pub refs: StageEntry,
}

/// The most each part of the import held at once, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StreamHeldEntry {
    /// Marks.
    pub marks: u64,
    /// Trees of commits kept for their children.
    pub trees: u64,
    /// Bytes of contents read and not stored.
    pub content_bytes: u64,
    /// Bytes of changesets made and not put.
    pub batch_bytes: u64,
}

impl Document for ImportedStream {
    const SCHEMA: &'static str = "urd.import-stream.v1";
}

impl Answer for ImportedStream {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let commits = &self.commits;
        writeln!(
            out,
            "imported {} commits from {} (source {}): {} in the stream, {} imported before, {} \
             mapped",
            commits.imported,
            self.stream.as_ref().map_or_else(
                || "standard input".to_owned(),
                |path| path.display().to_string()
            ),
            self.source,
            commits.read,
            commits.skipped,
            commits.mapped
        )?;
        let count = |outcome: &str| self.refs.iter().filter(|r| r.outcome == outcome).count();
        writeln!(
            out,
            "refs: {} made, {} moved, {} already there, {} refused",
            count("made"),
            count("moved"),
            count("there"),
            count("refused")
        )?;
        for entry in self.refs.iter().filter(|entry| entry.outcome == "refused") {
            writeln!(
                out,
                "  refused {} ({}): {}",
                entry.name,
                entry.git,
                entry.message.as_deref().unwrap_or_default()
            )?;
        }
        let count = |outcome: &str| self.tags.iter().filter(|t| t.outcome == outcome).count();
        writeln!(
            out,
            "tags: {} made, {} already there, {} refused",
            count("made"),
            count("there"),
            count("refused")
        )?;
        for entry in self.tags.iter().filter(|entry| entry.outcome == "refused") {
            writeln!(
                out,
                "  refused {} ({}): {}",
                entry.name,
                entry.git,
                entry.message.as_deref().unwrap_or_default()
            )?;
        }
        for entry in &self.unnamed {
            if entry.reason == "not-branch-or-tag" {
                continue;
            }
            write!(out, "not named: {}: {}", entry.git, entry.message)?;
            match &entry.hint {
                Some(hint) => writeln!(out, ": {hint}")?,
                None => writeln!(out)?,
            }
        }
        if let Some(path) = &self.marks.exported {
            writeln!(
                out,
                "{} marks written to {}",
                self.marks.count,
                path.display()
            )?;
        }
        writeln!(out, "took {:.1} s", seconds(self.stages.total_ms))
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a time shown to a person, to the tenth of a second"
)]
fn seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}

/// Runs `urd import stream`, showing its progress on `err` when standard error is a
/// terminal.
///
/// # Errors
///
/// See the [module documentation](self) for each, in order; and the failures of finding,
/// opening and closing the repository.
pub async fn run<E: Env>(
    args: &ImportStreamArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<ImportedStream, Failure> {
    let source = source_name(&args.source)?;
    let refs = names(&args.refs, "--ref")?;
    let tags = if args.no_tags {
        Names::None
    } else {
        names(&args.tags, "--tag")?
    };
    let location = context.repository().await?;
    let env = context.env().clone();
    let cwd = context.cwd().to_path_buf();
    let mut import = StreamImport::new(source.clone())
        .with_refs(refs)
        .with_tags(tags);
    if let Some(path) = &args.import_marks {
        import = import.with_marks(read_marks(&env, &cwd.join(path), path).await?);
    }
    if args.export_marks.is_some() {
        import = import.exporting_marks();
    }
    let input: Box<dyn BufRead + Send> = match &args.file {
        Some(path) => {
            let file = open(&env, &cwd.join(path))
                .await
                .map_err(|error| Failure::io("can't read the stream", Some(path), &error))?;
            Box::new(BufReader::with_capacity(BUFFER, FileReader { file, at: 0 }))
        }
        None => Box::new(BufReader::with_capacity(BUFFER, context.input())),
    };

    let opened = repo::open_deferred(&env, &location).await?;
    let barrier = {
        let local = opened.local.clone();
        move || {
            let local = local.clone();
            async move { local.barrier().await }
        }
    };
    let (told, mut progress) = mpsc::unbounded_channel();
    let import = import.with_progress(move |progress: &StreamProgress| {
        // The command may have answered: nothing is left to tell.
        let _ = told.send(*progress);
    });
    let mut shown = Shown::new(err, context.stderr_is_terminal());
    let report = {
        let importing = stream::import_stream(&env, input, &opened.engine, barrier, import);
        tokio::pin!(importing);
        loop {
            tokio::select! {
                biased;
                done = &mut importing => break done,
                Some(progress) = progress.recv() => shown.show(&progress),
            }
        }
    };
    // What the import told as it ended: its last batch, which the barrier after the
    // references made durable.
    while let Ok(progress) = progress.try_recv() {
        shown.show(&progress);
    }
    shown.end();
    // Durable before it answers: the close is a barrier.
    let closed = opened.local.close().await;
    let report = match report {
        Ok(report) => {
            closed.map_err(|error| durability_failure(&error, &location))?;
            report
        }
        Err(error) => {
            if let Err(error) = closed {
                context.warn(format!(
                    "can't close the store {}: {error}",
                    repo::store_dir(&location).display()
                ));
            }
            return Err(stream_failure(error, &location));
        }
    };
    if let Some(path) = &args.export_marks {
        write_marks(&env, &cwd.join(path), &report.marks)
            .await
            .map_err(|error| Failure::io("can't write the marks", Some(path), &error))?;
    }
    Ok(answer(source.as_str(), args, &report))
}

/// The references `values` name, each `NAME[=URD-NAME]`, for the option `option`: every
/// one if none is given.
///
/// # Errors
///
/// `usage` for an `URD-NAME` that is not a name of Urd's, or a `NAME` this system can't
/// give.
fn names(values: &[OsString], option: &str) -> Result<Names, Failure> {
    if values.is_empty() {
        return Ok(Names::Proposed);
    }
    let mut given = Vec::with_capacity(values.len());
    for value in values {
        let text = value.to_string_lossy().into_owned();
        let bytes = os_bytes(value).ok_or_else(|| {
            usage(
                format!("`{text}` is not a name this system can give"),
                option,
                &text,
            )
        })?;
        // A name of Urd holds no `=`, and a branch of git may: the last `=` ends it.
        let (short, name) = match bytes.iter().rposition(|&byte| byte == b'=') {
            Some(at) => (bytes[..at].to_vec(), Some(bytes[at + 1..].to_vec())),
            None => (bytes, None),
        };
        let name = name
            .map(|name| {
                std::str::from_utf8(&name)
                    .ok()
                    .and_then(|name| RefName::new(name).ok())
                    .ok_or_else(|| {
                        usage(
                            format!(
                                "`{}` is not a name of a ref or a tag: lowercase letters, \
                                 digits, `.`, `_` and `-`, in names separated by `/`",
                                String::from_utf8_lossy(&name)
                            ),
                            option,
                            &text,
                        )
                    })
            })
            .transpose()?;
        given.push(Given { short, name });
    }
    Ok(Names::Given(given))
}

/// The bytes of an argument: any bytes on Unix, UTF-8 elsewhere.
#[cfg_attr(
    unix,
    allow(
        clippy::unnecessary_wraps,
        reason = "any bytes are an argument on Unix, not elsewhere"
    )
)]
fn os_bytes(value: &std::ffi::OsStr) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Some(value.as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        value.to_str().map(|text| text.as_bytes().to_vec())
    }
}

/// A file of the environment, read from its start; read only inside `Env::blocking`, where
/// the import reads the stream.
struct FileReader<F> {
    file: F,
    at: u64,
}

impl<F: urd_env::File> Read for FileReader<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read_at(buf, self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}

/// Opens the file at `path` for reading.
async fn open<E: Env>(env: &E, path: &Path) -> io::Result<FileOf<E>> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || fs.open(&at, &OpenOptions::read_only()))
        .await
}

/// The marks of the file at `path`, given as `given`.
///
/// # Errors
///
/// `io` if it can't be read; `invalid-marks` if it does not read as marks.
async fn read_marks<E: Env>(
    env: &E,
    path: &Path,
    given: &Path,
) -> Result<Vec<(urd_git::stream::Mark, Hash)>, Failure> {
    let file = open(env, path)
        .await
        .map_err(|error| Failure::io("can't read the marks", Some(given), &error))?;
    let read = env
        .blocking(move || stream::read_marks(BufReader::new(FileReader { file, at: 0 })))
        .await;
    read.map_err(|error| match error {
        MarksError::Io(error) => Failure::io("can't read the marks", Some(given), &error),
        MarksError::Line { line, problem } => Failure::new(
            format!("{}, line {line}: {problem}", given.display()),
            Some("give a file that `urd import stream --export-marks` wrote".to_owned()),
            Details::InvalidMarks {
                path: given.to_path_buf(),
                line,
            },
        ),
        other => Failure::io(
            "can't read the marks",
            Some(given),
            &io::Error::other(other.to_string()),
        ),
    })
}

/// Writes `marks` to the file at `path`: to a file beside it, synced, then renamed over it,
/// and the directory synced; so that a crash leaves the old marks or the new.
async fn write_marks<E: Env>(
    env: &E,
    path: &Path,
    marks: &[(urd_git::stream::Mark, Hash)],
) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(marks.len() * 72);
    stream::write_marks(&mut bytes, marks)?;
    let fs = env.fs().clone();
    let path = path.to_path_buf();
    env.blocking(move || {
        let mut beside = path.clone().into_os_string();
        beside.push(".lock");
        let beside = PathBuf::from(beside);
        let file = fs.open(
            &beside,
            &OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            },
        )?;
        file.write_all_at(&bytes, 0)?;
        file.sync_data()?;
        drop(file);
        fs.rename(&beside, &path)?;
        match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => fs.sync_dir(dir),
            _ => Ok(()),
        }
    })
    .await
}

/// Progress on standard error, when it is a terminal: one line, written again in place at
/// most once a second, and ended once the import is.
struct Shown<'a> {
    err: &'a mut dyn io::Write,
    terminal: bool,
    /// When a line was last written, in the time of the import.
    last: Option<Duration>,
    width: usize,
}

/// The least time between two lines of progress.
const EVERY: Duration = Duration::from_secs(1);

impl<'a> Shown<'a> {
    fn new(err: &'a mut dyn io::Write, terminal: bool) -> Self {
        Self {
            err,
            terminal,
            last: None,
            width: 0,
        }
    }

    fn show(&mut self, progress: &StreamProgress) {
        let soon = |last: Duration| progress.elapsed.saturating_sub(last) < EVERY;
        if !self.terminal || self.last.is_some_and(soon) {
            return;
        }
        let commits = &progress.commits;
        let mut line = format!(
            "imported {} commits ({} before), {} MiB of the stream read",
            commits.imported,
            commits.skipped,
            progress.read >> 20
        );
        let seconds = progress.elapsed.as_secs_f64();
        if seconds >= 1.0 {
            #[allow(
                clippy::cast_precision_loss,
                reason = "a rate shown to a person, as a whole number"
            )]
            let rate = (commits.imported + commits.skipped) as f64 / seconds;
            let _ = write!(line, ": {rate:.0} commits a second");
        }
        let pad = self.width.saturating_sub(line.len());
        self.width = line.len();
        // There is nowhere to tell that standard error failed.
        let _ = write!(self.err, "\r{line}{:pad$}", "");
        let _ = self.err.flush();
        self.last = Some(progress.elapsed);
    }

    fn end(&mut self) {
        if self.last.is_some() {
            let _ = writeln!(self.err);
            let _ = self.err.flush();
        }
    }
}

/// The answer of an import of a stream under `source`, as `args` asked.
fn answer(source: &str, args: &ImportStreamArgs, report: &StreamReport) -> ImportedStream {
    let stage = |stage: &Stage| StageEntry {
        time_ms: millis(stage.time),
        count: stage.count,
        bytes: stage.bytes,
    };
    let stages = &report.stages;
    ImportedStream {
        source: source.to_owned(),
        stream: args.file.clone(),
        commits: StreamCommitsEntry {
            read: report.commits.read,
            imported: report.commits.imported,
            skipped: report.commits.skipped,
            mapped: report.commits.mapped,
        },
        contents: report.contents,
        refs: ref_entries(&report.refs),
        tags: tag_entries(&report.tags),
        unnamed: report
            .unnamed
            .iter()
            .filter(|skipped| {
                let name = &skipped.reference.name;
                !(name.starts_with(b"refs/heads/") && !args.refs.is_empty()
                    || name.starts_with(b"refs/tags/") && (args.no_tags || !args.tags.is_empty()))
            })
            .map(unnamed_entry)
            .collect(),
        marks: MarksEntry {
            count: report.marks.len(),
            imported: args.import_marks.clone(),
            exported: args.export_marks.clone(),
        },
        stages: StreamStagesEntry {
            total_ms: millis(stages.total),
            read: stage(&stages.read),
            upload: stage(&stages.upload),
            convert: stage(&stages.convert),
            reload: stage(&stages.reload),
            put: stage(&stages.put),
            map: stage(&stages.map),
            barriers: stage(&stages.barriers),
            refs: stage(&stages.refs),
        },
        batch: report.batch,
        batches: report.batches,
        held: StreamHeldEntry {
            marks: report.held.marks,
            trees: report.held.trees,
            content_bytes: report.held.content_bytes,
            batch_bytes: report.held.batch_bytes,
        },
    }
}

/// `time` in whole milliseconds.
fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// The word that says what is wrong in a stream.
fn problem_word(problem: &Problem) -> &'static str {
    match problem {
        Problem::Read(error) => match error.kind() {
            ReadErrorKind::End { .. } | ReadErrorKind::NoDone => "cut-short",
            ReadErrorKind::Io(_) => "input",
            _ => "unreadable",
        },
        Problem::Input(_) => "input",
        Problem::CutShort => "cut-short",
        Problem::Feature(_) => "feature",
        Problem::Option(_) => "option",
        Problem::UnknownMark(_) => "unknown-mark",
        Problem::MarkKind { .. } => "mark-kind",
        Problem::NotHeld { .. } => "not-held",
        Problem::UnknownCommit { .. } => "unknown-commit",
        Problem::UnknownBlob(_) => "unknown-blob",
        Problem::Mode { .. } => "mode",
        Problem::Path { .. } => "path",
        Problem::NoSource(_) => "no-source",
        Problem::Notes => "notes",
        Problem::TooLarge { .. } => "too-large",
        Problem::TooManyMarks { .. } => "too-many-marks",
        Problem::Signatures(_) => "signatures",
        Problem::Time { .. } => "time",
        Problem::OriginalId { .. } => "original-id",
        Problem::MapConflict { .. } => "map-conflict",
        _ => "other",
    }
}

/// What a failure of the import of a stream into the repository at `location` is.
fn stream_failure(error: StreamError, location: &Location) -> Failure {
    let message = error.to_string();
    match error {
        StreamError::Configuration { source, recorded } => Failure::new(
            message,
            Some("import under another source, with --source <name>".to_owned()),
            Details::OtherConfiguration {
                source: source.as_str().to_owned(),
                recorded: recorded.to_string(),
            },
        ),
        StreamError::Refused(refusal) => Failure::new(
            message,
            Some(
                "what was imported before it stays, but its batch; no ref or tag was made"
                    .to_owned(),
            ),
            Details::StreamRefused {
                line: refusal.line,
                command: refusal.command,
                problem: problem_word(&refusal.problem),
            },
        ),
        StreamError::NoSuchReference { kind, name } => Failure::new(
            message,
            Some(format!(
                "the history is imported: give the {kind}es the stream holds, and run again"
            )),
            Details::NoSuchReference {
                kind,
                name: String::from_utf8_lossy(&name).into_owned(),
            },
        ),
        StreamError::NoName { kind, name } => {
            let shown = String::from_utf8_lossy(&name).into_owned();
            let option = if kind == "branch" { "--ref" } else { "--tag" };
            let mut failure = usage(message, option, &shown);
            failure.hint = Some(format!("name it with {option} {shown}=<name>"));
            failure
        }
        StreamError::SameName { kind, name } => {
            let option = if kind == "branch" { "--ref" } else { "--tag" };
            usage(message, option, name.as_str())
        }
        StreamError::Repository { doing, error } => {
            let mut failure = engine_failure(&error, location);
            failure.message = format!("{doing}: {}", failure.message);
            failure
        }
        StreamError::Barrier(error) => durability_failure(error.as_ref(), location),
        _ => Failure::new(
            message,
            None,
            Details::ImportFailed {
                problem: "stopped",
                commit: None,
            },
        ),
    }
}
