//! `urd export`: refs and tags, and their history, written as a stream that `git
//! fast-import` reads (see `urd-import`'s `export`).
//!
//! **What it exports**: every ref and every tag, each ref as the branch of its own name; or,
//! with `--ref NAME[=BRANCH]` and `--tag NAME`, those given only, a ref as the branch given.
//! `--has CHANGESET=GIT-ID` says the target has that changeset already, as that commit:
//! neither it nor its ancestors are written.
//!
//! **The report comes first**, before any byte of the stream: what becomes of each commit,
//! ref and tag, and why a commit imported from git won't come back with the id it had. With
//! `--exact`, any such commit, ref or tag fails the command, `not-exact`, before anything
//! is written; the report is then made once more as the stream is written. With
//! `--report-only`, no stream at all. With `--report-file FILE`, each commit that differs
//! is written to `FILE`, one JSON object a line, as the report finds it.
//!
//! **Where the stream goes**: standard output, never when it is a terminal (`usage`); or
//! `--output FILE`, which is made, or emptied, at the stream's first byte. Neither is
//! synced: the stream is the input of another program, as `git fast-export`'s is.
//!
//! **For a person**, the report goes to standard error: the counts, the counts by reason,
//! the refs and tags that differ, and the first 20 commits that differ, with their reasons.
//! **For a program**, `--json`: the report as the document `urd.export.v1` on standard
//! output, so the stream must go to `--output`.
//!
//! The repository is opened for reading, with the other commands that read. Should a
//! changeset lack git's id of its tree, as one made in Urd does until an export derives it,
//! the export opens it for writing and starts again, before any byte is written: deriving
//! that id stores it.
//!
//! The files are written as standard output is, as the stream is made, a megabyte at a
//! time: the export writes its stream through a writer that can't wait.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tokio::time::Instant;
use urd_engine::{Oid, RefName, RepoApi};
use urd_env::{Env, File as _, FileOf, Fs as _, OpenOptions};
use urd_git::stream::{DateFormat, WriteError};
use urd_import::export::{self, CommitReport, Export, ExportError, Reason, Report};

use crate::cli::ExportArgs;
use crate::commands::commit::short;
use crate::commands::import::usage;
use crate::context::Context;
use crate::failure::{Details, Failure, optional_path_text};
use crate::output::{Document, Stop};
use crate::repo::{self, FAULT_HINT, engine_failure, refused_read_only};
use crate::repository::Location;
use crate::resolve::Resolver;

/// The most commits that differ the report for a person lists.
pub const FIRST_LISTED: usize = 20;

/// The bytes a file of the export is written in.
const CHUNK: usize = 1 << 20;

/// The document of `urd export`: its report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExportDocument {
    /// What becomes of the commits.
    pub commits: CommitsEntry,
    /// How many commits differ for each reason, the first of each.
    pub reasons: ReasonsEntry,
    /// What becomes of each ref.
    pub refs: Vec<RefEntry>,
    /// What becomes of each tag.
    pub tags: Vec<TagEntry>,
    /// The date format the stream declares: `raw` or `raw-permissive`.
    pub date_format: &'static str,
    /// What the export held at most.
    pub held: HeldEntry,
    /// The file of the stream; `None` without a stream.
    #[serde(serialize_with = "optional_path_text")]
    pub output: Option<PathBuf>,
    /// The time the export took, in milliseconds.
    pub time_ms: u64,
}

/// What becomes of the commits, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CommitsEntry {
    /// The changesets written as commits.
    pub exported: u64,
    /// Those imported from git that come back with the id they had.
    pub exact: u64,
    /// Those imported from git that come back with another.
    pub differ: u64,
    /// Those made in Urd.
    pub made: u64,
}

/// How many commits differ for each reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ReasonsEntry {
    /// The commit is irregular, and written as git writes.
    pub irregular: u64,
    /// A person's line is not carried as it was.
    pub person: u64,
    /// A header the stream has no command for.
    pub header: u64,
    /// A mode git wrote otherwise is written canonically.
    pub mode: u64,
    /// An entry of the tree is not written.
    pub entry: u64,
    /// The tree differs otherwise.
    pub tree: u64,
    /// A parent differs.
    pub parent: u64,
}

/// What becomes of a ref, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefEntry {
    /// Its name.
    pub name: String,
    /// The whole name of the branch of git it becomes.
    pub branch: String,
    /// The changeset it is at.
    pub changeset: String,
    /// The commit it was imported from, if it was.
    pub original: Option<String>,
    /// The id the branch will hold.
    pub id: String,
    /// Whether that is the id it was imported from.
    pub exact: bool,
}

/// What becomes of a tag, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TagEntry {
    /// Its name.
    pub name: String,
    /// The changeset it names.
    pub changeset: String,
    /// Whether it is annotated.
    pub annotated: bool,
    /// The id the reference held in git, if it was imported.
    pub original: Option<String>,
    /// The id it will hold.
    pub id: String,
    /// Whether that is the id it held.
    pub exact: bool,
    /// Why it differs, for a person, when it does.
    pub reason: Option<String>,
}

/// What an export held at most, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct HeldEntry {
    /// Changesets of the export, in order.
    pub order: usize,
    /// Changesets whose children were not all written.
    pub waiting: usize,
    /// Contents written, kept with their git blob ids.
    pub contents: usize,
    /// Directories whose git ids are kept.
    pub trees: usize,
}

impl Document for ExportDocument {
    const SCHEMA: &'static str = "urd.export.v1";
}

/// A line of `--report-file`: a commit that differs.
#[derive(Serialize)]
struct Line {
    /// The changeset.
    changeset: String,
    /// The commit it was imported from.
    original: Option<String>,
    /// The id git will give it.
    id: String,
    /// Why it differs, as a word: `irregular`, `person`, `header`, `mode`, `entry`, `tree`
    /// or `parent`.
    reason: Option<&'static str>,
    /// Why, for a person.
    detail: Option<String>,
}

/// Where the stream goes.
enum Target<'a> {
    /// Nowhere: the report only.
    Nowhere,
    /// To standard output.
    Out(&'a mut dyn io::Write),
    /// To a file.
    File(PathBuf),
}

/// What an export found.
struct Exported {
    report: Report,
    /// The first commits that differ.
    first: Vec<CommitReport>,
    time_ms: u64,
}

/// How an export ended, when it did not fail.
enum Outcome {
    /// Done: the stream written, if one was asked for.
    Done(Exported),
    /// `--exact` found what would come back with another id: nothing written.
    NotExact(Exported),
}

/// Runs `urd export` for a program: the stream to `--output`, the report as a document.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn document<E: Env>(
    args: &ExportArgs,
    context: &mut Context<E>,
) -> Result<ExportDocument, Failure> {
    let target = match &args.output {
        Some(path) => Target::File(context.cwd().join(path)),
        None if args.report_only => Target::Nowhere,
        None => {
            return Err(Failure::new(
                "with --json, the document goes to standard output: the stream needs --output",
                Some("give --output FILE, or --report-only".to_owned()),
                Details::Usage {
                    problem: "missing-argument",
                    argument: Some("--output".to_owned()),
                    value: None,
                    suggestions: Vec::new(),
                },
            ));
        }
    };
    let output = match &target {
        Target::File(path) => Some(path.clone()),
        _ => None,
    };
    match run(args, context, target).await {
        Ok(Outcome::Done(exported)) => Ok(document_of(&exported, output)),
        Ok(Outcome::NotExact(exported)) => Err(not_exact(&exported.report)),
        Err(Stop::Failed(failure)) => Err(failure),
        // Standard output carries no stream here: it is never gone.
        Err(Stop::Gone) => Err(Failure::new(
            "the reader of the stream went away",
            None,
            Details::Io {
                path: None,
                kind: "broken-pipe".to_owned(),
            },
        )),
    }
}

/// Runs `urd export` for a person: the stream to standard output or `--output`, the report
/// to `err`.
///
/// # Errors
///
/// See the [module documentation](self).
pub async fn text<E: Env>(
    args: &ExportArgs,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<(), Stop> {
    let target = match &args.output {
        Some(path) => Target::File(context.cwd().join(path)),
        None if args.report_only => Target::Nowhere,
        None if context.stdout_is_terminal() => {
            return Err(Failure::new(
                "standard output is a terminal: a stream is not written to one",
                Some(
                    "give --output FILE, send it to a file or a program, or give --report-only"
                        .to_owned(),
                ),
                Details::Usage {
                    problem: "terminal",
                    argument: None,
                    value: None,
                    suggestions: Vec::new(),
                },
            )
            .into());
        }
        None => Target::Out(out),
    };
    let output = match &target {
        Target::File(path) => format!("written to {}", path.display()),
        Target::Out(_) => "written to standard output".to_owned(),
        Target::Nowhere => "not written".to_owned(),
    };
    // There is nowhere to tell that standard error failed.
    match run(args, context, target).await? {
        Outcome::Done(exported) => {
            let _ = write_report(err, &exported, &output);
            Ok(())
        }
        Outcome::NotExact(exported) => {
            let _ = write_report(err, &exported, "not written");
            Err(not_exact(&exported.report).into())
        }
    }
}

/// Exports as `args` say to `target`.
async fn run<E: Env>(
    args: &ExportArgs,
    context: &mut Context<E>,
    mut target: Target<'_>,
) -> Result<Outcome, Stop> {
    let chosen = Chosen::of(args)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let report_file = args
        .report_file
        .as_ref()
        .map(|path| context.cwd().join(path));
    let start = Instant::now();
    let how = How {
        env: &env,
        location: &location,
        chosen: &chosen,
        args,
        report_file: report_file.as_deref(),
    };
    let opened = repo::open_reading(&env, &location).await?;
    let first = how.attempt(&opened.engine, &mut target).await;
    opened.close(context).await;
    let outcome = match first {
        Err(Attempt::ReadOnly) => {
            let opened = repo::open_deferred(&env, &location).await?;
            let second = how.attempt(&opened.engine, &mut target).await;
            let closed = opened.local.close().await;
            let outcome = match second {
                Ok(outcome) => outcome,
                Err(Attempt::Stop(stop)) => return Err(stop),
                Err(Attempt::ReadOnly) => {
                    return Err(Failure::new(
                        "the repository refused a write while open for writing",
                        Some(FAULT_HINT.to_owned()),
                        Details::DamagedRepository {
                            path: repo::store_dir(&location),
                        },
                    )
                    .into());
                }
            };
            closed.map_err(|error| {
                Failure::system(
                    format!("can't store what the export derived: {error}"),
                    &repo::store_dir(&location),
                    &error,
                )
            })?;
            outcome
        }
        Err(Attempt::Stop(stop)) => return Err(stop),
        Ok(outcome) => outcome,
    };
    let time_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(match outcome {
        Outcome::Done(exported) => Outcome::Done(Exported {
            time_ms,
            ..exported
        }),
        Outcome::NotExact(exported) => Outcome::NotExact(Exported {
            time_ms,
            ..exported
        }),
    })
}

/// Why an attempt stopped.
enum Attempt {
    /// The repository, open for reading only, refused to store a value derived on the way,
    /// before any byte was written: open it for writing, and attempt again.
    ReadOnly,
    /// It failed, or its reader went away.
    Stop(Stop),
}

impl From<Failure> for Attempt {
    fn from(failure: Failure) -> Self {
        Self::Stop(Stop::Failed(failure))
    }
}

/// What the command line chose, read and checked before the repository is opened.
struct Chosen {
    refs: Vec<(RefName, Option<urd_git::stream::RefName>)>,
    tags: Vec<RefName>,
    has: Vec<(String, Oid)>,
}

impl Chosen {
    /// What `args` choose.
    ///
    /// # Errors
    ///
    /// `usage` for a name that is no name, and a `--has` that does not read.
    fn of(args: &ExportArgs) -> Result<Self, Failure> {
        let ref_name = |text: &str, option: &str, value: &str| {
            RefName::new(text).map_err(|error| {
                usage(
                    format!("`{text}` is not a name of a ref or a tag: {error}"),
                    option,
                    value,
                )
            })
        };
        let mut refs = Vec::new();
        for value in &args.refs {
            let (name, branch) = match value.rsplit_once('=') {
                Some((name, branch)) => (name, Some(branch)),
                None => (value.as_str(), None),
            };
            let branch = branch
                .map(|branch| {
                    urd_git::stream::RefName::new(branch.as_bytes()).map_err(|_| {
                        usage(
                            format!("`{branch}` is not a name git takes for a branch"),
                            "--ref",
                            value,
                        )
                    })
                })
                .transpose()?;
            refs.push((ref_name(name, "--ref", value)?, branch));
        }
        let tags = args
            .tags
            .iter()
            .map(|tag| ref_name(tag, "--tag", tag))
            .collect::<Result<_, _>>()?;
        let mut has = Vec::new();
        for value in &args.has {
            let Some((revision, id)) = value.rsplit_once('=') else {
                return Err(usage(
                    format!("`{value}` is not CHANGESET=GIT-ID"),
                    "--has",
                    value,
                ));
            };
            let id = Oid::from_hex(id.as_bytes()).map_err(|_| {
                usage(
                    format!("`{id}` is not the id of a commit of git: 40 hex digits"),
                    "--has",
                    value,
                )
            })?;
            has.push((revision.to_owned(), id));
        }
        Ok(Self { refs, tags, has })
    }

    /// The export chosen: every ref and tag of `api` if none was named.
    async fn export<A: RepoApi>(&self, api: &A, location: &Location) -> Result<Export, Attempt> {
        let mut export = if self.refs.is_empty() && self.tags.is_empty() {
            Export::everything(api)
                .await
                .map_err(|error| api_failure(&error, location))?
        } else {
            let mut export = Export::new();
            for (name, branch) in &self.refs {
                export = match branch {
                    Some(branch) => export.with_ref_as(name.clone(), branch.clone()),
                    None => export.with_ref(name.clone()),
                };
            }
            for tag in &self.tags {
                export = export.with_tag(tag.clone());
            }
            export
        };
        let mut resolver = Resolver::new(api, location);
        for (revision, id) in &self.has {
            let changeset = resolver.parse(revision).await?;
            export = export.with_has(changeset, *id);
        }
        Ok(export)
    }
}

/// What an attempt needs besides the repository and the target.
struct How<'a, E> {
    env: &'a E,
    location: &'a Location,
    chosen: &'a Chosen,
    args: &'a ExportArgs,
    report_file: Option<&'a Path>,
}

impl<E: Env> How<'_, E> {
    /// One attempt of the export through `api`, to `target`.
    async fn attempt<A: RepoApi>(
        &self,
        api: &A,
        target: &mut Target<'_>,
    ) -> Result<Outcome, Attempt> {
        let export = self.chosen.export(api, self.location).await?;
        let mut lines = match self.report_file {
            Some(path) => Some(
                EnvFile::open(self.env, path)
                    .await
                    .map_err(|error| Failure::io("can't write", Some(path), &error))?,
            ),
            None => None,
        };
        let mut first: Vec<CommitReport> = Vec::new();
        let mut failed_line: Option<io::Error> = None;
        let mut each = |commit: &CommitReport| {
            if commit.original.is_none() || commit.is_exact() {
                return;
            }
            if first.len() < FIRST_LISTED {
                first.push(commit.clone());
            }
            if failed_line.is_none()
                && let Some(lines) = &mut lines
                && let Err(error) = write_line(lines, commit)
            {
                failed_line = Some(error);
            }
        };
        let (report, exact) = if self.args.exact || self.args.report_only {
            let report = export::report(api, &export, &mut each)
                .await
                .map_err(|error| export_failure(error, self.location))?;
            let (commits, refs, tags) = differ(&report);
            if self.args.exact && commits + refs + tags > 0 {
                (report, false)
            } else if self.args.report_only {
                (report, true)
            } else {
                // The report again, as the stream is written; its commits told already.
                let report = self.stream(api, &export, target, |_| {}).await?;
                (report, true)
            }
        } else {
            let report = self.stream(api, &export, target, &mut each).await?;
            (report, true)
        };
        if let Some(mut lines) = lines {
            let written = match failed_line {
                Some(error) => Err(error),
                None => lines.flush(),
            };
            if let (Err(error), Some(path)) = (written, self.report_file) {
                return Err(Failure::io("can't write", Some(path), &error).into());
            }
        }
        let exported = Exported {
            report,
            first,
            time_ms: 0,
        };
        Ok(if exact {
            Outcome::Done(exported)
        } else {
            Outcome::NotExact(exported)
        })
    }

    /// Writes the stream of `export` to `target`, its report's commits to `each`; gives the
    /// report.
    async fn stream<A: RepoApi>(
        &self,
        api: &A,
        export: &Export,
        target: &mut Target<'_>,
        each: impl FnMut(&CommitReport),
    ) -> Result<Report, Attempt> {
        let written = match target {
            Target::Nowhere => export::report(api, export, each).await,
            Target::Out(out) => flushed(
                export::export(
                    api,
                    export,
                    io::BufWriter::with_capacity(CHUNK, &mut **out),
                    each,
                )
                .await,
            ),
            Target::File(path) => flushed(
                export::export(api, export, EnvFile::<E>::later(self.env, path), each).await,
            ),
        };
        written.map_err(|error| match (&error, &*target) {
            (ExportError::Write(WriteError::Io(io)), Target::Out(_))
                if io.kind() == io::ErrorKind::BrokenPipe =>
            {
                Attempt::Stop(Stop::Gone)
            }
            _ => export_failure(error, self.location),
        })
    }
}

/// The report of a stream written, once what it was written to is flushed.
fn flushed<W: io::Write>(written: Result<(Report, W), ExportError>) -> Result<Report, ExportError> {
    let (report, mut out) = written?;
    out.flush()
        .map(|()| report)
        .map_err(|error| ExportError::Write(WriteError::Io(error)))
}

/// The commits, refs and tags imported from git that `report` says won't come back with
/// their ids.
fn differ(report: &Report) -> (u64, u64, u64) {
    let refs = report
        .refs
        .iter()
        .filter(|out| out.original.is_some() && !out.is_exact())
        .count() as u64;
    let tags = report
        .tags
        .iter()
        .filter(|tag| tag.original.is_some() && !tag.is_exact())
        .count() as u64;
    (report.commits.differ, refs, tags)
}

/// The failure of `--exact`, whose report is `report`.
fn not_exact(report: &Report) -> Failure {
    let (commits, refs, tags) = differ(report);
    Failure::new(
        format!(
            "{commits} commits, {refs} refs and {tags} tags would come back with other ids: \
             nothing was written"
        ),
        Some("the report says which and why; without --exact, the stream is written".to_owned()),
        Details::NotExact {
            commits,
            refs,
            tags,
        },
    )
}

/// Writes the line of `commit` to `lines`.
fn write_line(lines: &mut impl io::Write, commit: &CommitReport) -> io::Result<()> {
    let line = Line {
        changeset: commit.changeset.to_string(),
        original: commit.original.map(|id| id.to_string()),
        id: commit.id.to_string(),
        reason: commit.reason.as_ref().map(reason_word),
        detail: commit.reason.as_ref().map(ToString::to_string),
    };
    let mut bytes = serde_json::to_vec(&line).map_err(io::Error::from)?;
    bytes.push(b'\n');
    lines.write_all(&bytes)
}

/// A reason, as a word.
fn reason_word(reason: &Reason) -> &'static str {
    match reason {
        Reason::Irregular => "irregular",
        Reason::Person(_) => "person",
        Reason::Header(_) => "header",
        Reason::Mode { .. } => "mode",
        Reason::Entry { .. } => "entry",
        Reason::Tree => "tree",
        Reason::Parent(_) => "parent",
    }
}

/// The report for a person, the stream `output`.
fn write_report(err: &mut dyn io::Write, exported: &Exported, output: &str) -> io::Result<()> {
    let report = &exported.report;
    let commits = &report.commits;
    writeln!(
        err,
        "commits: {} exported: {} exact, {} differ, {} made in Urd",
        commits.exported, commits.exact, commits.differ, commits.made
    )?;
    let reasons = &report.reasons;
    let by: Vec<String> = [
        (reasons.irregular, "irregular"),
        (reasons.person, "person"),
        (reasons.header, "header"),
        (reasons.mode, "mode"),
        (reasons.entry, "entry"),
        (reasons.tree, "tree"),
        (reasons.parent, "parent"),
    ]
    .iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, word)| format!("{count} {word}"))
    .collect();
    if !by.is_empty() {
        writeln!(err, "by reason: {}", by.join(", "))?;
    }
    writeln!(
        err,
        "refs: {} exported, {} exact",
        report.refs.len(),
        report.refs.iter().filter(|out| out.is_exact()).count()
    )?;
    for out in &report.refs {
        if out.original.is_some() && !out.is_exact() {
            writeln!(
                err,
                "differs: ref {} ({}): {} will be {}",
                out.name,
                out.branch.escape_ascii(),
                out.original.map_or_else(String::new, |id| id.to_string()),
                out.id
            )?;
        }
    }
    writeln!(
        err,
        "tags: {} exported, {} exact",
        report.tags.len(),
        report.tags.iter().filter(|tag| tag.is_exact()).count()
    )?;
    for tag in &report.tags {
        if tag.original.is_some() && !tag.is_exact() {
            let why = tag
                .reason
                .as_ref()
                .map_or_else(String::new, |reason| format!(": {reason}"));
            writeln!(err, "differs: tag {}{why}", tag.name)?;
        }
    }
    if !exported.first.is_empty() {
        let more = if commits.differ > exported.first.len() as u64 {
            format!(", the first {}", exported.first.len())
        } else {
            String::new()
        };
        writeln!(err, "commits that differ{more}:")?;
        for commit in &exported.first {
            writeln!(
                err,
                "  {} -> {} ({}): {}",
                commit
                    .original
                    .map_or_else(String::new, |id| id.to_string()),
                commit.id,
                short(&commit.changeset),
                commit
                    .reason
                    .as_ref()
                    .map_or_else(String::new, ToString::to_string)
            )?;
        }
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "a time shown to a person, to the tenth of a second"
    )]
    let seconds = exported.time_ms as f64 / 1000.0;
    writeln!(err, "the stream: {output}; took {seconds:.1} s")
}

/// The document of `exported`, whose stream went to `output`.
fn document_of(exported: &Exported, output: Option<PathBuf>) -> ExportDocument {
    let report = &exported.report;
    let id = |id: Option<Oid>| id.map(|id| id.to_string());
    ExportDocument {
        commits: CommitsEntry {
            exported: report.commits.exported,
            exact: report.commits.exact,
            differ: report.commits.differ,
            made: report.commits.made,
        },
        reasons: ReasonsEntry {
            irregular: report.reasons.irregular,
            person: report.reasons.person,
            header: report.reasons.header,
            mode: report.reasons.mode,
            entry: report.reasons.entry,
            tree: report.reasons.tree,
            parent: report.reasons.parent,
        },
        refs: report
            .refs
            .iter()
            .map(|out| RefEntry {
                name: out.name.as_str().to_owned(),
                branch: String::from_utf8_lossy(&out.branch).into_owned(),
                changeset: out.changeset.to_string(),
                original: id(out.original),
                id: out.id.to_string(),
                exact: out.is_exact(),
            })
            .collect(),
        tags: report
            .tags
            .iter()
            .map(|tag| TagEntry {
                name: tag.name.as_str().to_owned(),
                changeset: tag.changeset.to_string(),
                annotated: tag.annotated,
                original: id(tag.original),
                id: tag.id.to_string(),
                exact: tag.is_exact(),
                reason: tag.reason.as_ref().map(ToString::to_string),
            })
            .collect(),
        date_format: match report.date_format {
            DateFormat::RawPermissive => "raw-permissive",
            _ => "raw",
        },
        held: HeldEntry {
            order: report.held.order,
            waiting: report.held.waiting,
            contents: report.held.contents,
            trees: report.held.trees,
        },
        output,
        time_ms: exported.time_ms,
    }
}

/// What a failure of a call of the repository at `location` is: a refusal to write in a
/// repository opened for reading is a sign to attempt again for writing.
fn api_failure(error: &urd_engine::Error, location: &Location) -> Attempt {
    if refused_read_only(error) {
        Attempt::ReadOnly
    } else {
        Attempt::from(engine_failure(error, location))
    }
}

/// What a failure of the export from the repository at `location` is.
fn export_failure(error: ExportError, location: &Location) -> Attempt {
    let export_failed = |message: String, problem: &'static str, changeset: Option<String>| {
        Failure::new(message, None, Details::ExportFailed { problem, changeset })
    };
    let failure = match error {
        ExportError::Api(error) => return api_failure(&error, location),
        ExportError::NoRef(name) => no_such(&name, "ref"),
        ExportError::NoTag(name) => no_such(&name, "tag"),
        error @ ExportError::Branches { .. } => Failure::new(
            error.to_string(),
            Some("name the branches apart with --ref NAME=BRANCH".to_owned()),
            Details::Usage {
                problem: "conflict",
                argument: Some("--ref".to_owned()),
                value: None,
                suggestions: Vec::new(),
            },
        ),
        error @ ExportError::Unknown { .. } => Failure::new(
            error.to_string(),
            Some("give the id of that commit in the target with --has".to_owned()),
            Details::Usage {
                problem: "missing-argument",
                argument: Some("--has".to_owned()),
                value: None,
                suggestions: Vec::new(),
            },
        ),
        ExportError::Damaged { changeset, what } => repo::damaged(
            &io::Error::other(format!("{changeset}: {what}")),
            repo::store_dir(location),
        ),
        ExportError::NoGitTree { changeset, why } => export_failed(
            format!("{changeset} has no tree of git: {why:?}"),
            "no-git-tree",
            Some(changeset.to_string()),
        ),
        ExportError::TooLarge { changeset } => export_failed(
            format!("{changeset}: a message or a signature longer than the stream holds"),
            "too-large",
            Some(changeset.to_string()),
        ),
        ExportError::Write(WriteError::Io(error)) => {
            Failure::io("can't write the stream", None, &error)
        }
        error => {
            let mut failure = export_failed(format!("the stream: {error}"), "stream", None);
            failure.hint = Some(FAULT_HINT.to_owned());
            failure
        }
    };
    Attempt::from(failure)
}

/// The failure of a ref or a tag, `kind`, that is not there.
fn no_such(name: &RefName, kind: &'static str) -> Failure {
    Failure::new(
        format!("there is no {kind} {name}"),
        None,
        Details::NoSuchReference {
            kind,
            name: name.as_str().to_owned(),
        },
    )
}

/// A file of the environment written as a stream, a megabyte at a time at its end: made, or
/// emptied, when it is opened, or at its first byte. It is written as standard output is,
/// from the task that makes what it holds, which can't wait for it; and never synced.
struct EnvFile<E: Env> {
    env: E,
    path: PathBuf,
    file: Option<FileOf<E>>,
    /// Where the next bytes go.
    at: u64,
    buffer: Vec<u8>,
}

impl<E: Env> EnvFile<E> {
    /// The file at `path`, made or emptied now.
    async fn open(env: &E, path: &Path) -> io::Result<Self> {
        let (fs, at) = (env.fs().clone(), path.to_path_buf());
        let file = env.blocking(move || fs.open(&at, &emptied())).await?;
        Ok(Self {
            file: Some(file),
            ..Self::later(env, path)
        })
    }

    /// The file at `path`, made or emptied at its first byte.
    fn later(env: &E, path: &Path) -> Self {
        Self {
            env: env.clone(),
            path: path.to_path_buf(),
            file: None,
            at: 0,
            buffer: Vec::with_capacity(CHUNK),
        }
    }

    /// Writes what the buffer holds, `more` after it.
    fn write_out(&mut self, more: &[u8]) -> io::Result<()> {
        if self.buffer.is_empty() && more.is_empty() {
            return Ok(());
        }
        let file = match self.file.take() {
            Some(file) => file,
            None => self.env.fs().open(&self.path, &emptied())?,
        };
        let written = [self.buffer.as_slice(), more]
            .into_iter()
            .try_for_each(|bytes| {
                file.write_all_at(bytes, self.at)?;
                self.at += bytes.len() as u64;
                Ok::<(), io::Error>(())
            });
        self.file = Some(file);
        self.buffer.clear();
        written
    }
}

/// How a file of the export is opened: made, or emptied.
fn emptied() -> OpenOptions {
    OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    }
}

impl<E: Env> io::Write for EnvFile<E> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.buffer.len() + bytes.len() > CHUNK {
            self.write_out(bytes)?;
        } else {
            self.buffer.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_out(&[])
    }
}
