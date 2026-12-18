//! `urd import git PATH`: the branches and tags of a repository of git, and their history,
//! imported into the repository (see `urd-import`).
//!
//! In this order, each step stopping the command if it fails:
//!
//! 1. **The source**: its name (`--source`, `git` if absent) is a name of a workspace's
//!    rule. Under it the repository keeps which commit became which changeset, and the
//!    hash of the import's configuration: the same source and configuration resume or
//!    continue an import, and another configuration is refused, `other-configuration`,
//!    before anything is written.
//! 2. **The repository of git**, opened through git itself: its references and its `HEAD`.
//! 3. **What is imported.** The branches and the tags the rules of names give (a branch
//!    `NAME` becomes the ref `NAME`, the branch `HEAD` names becomes `main`, a tag `NAME`
//!    the tag `NAME`); or, with `--ref`, the branches given only, and with `--tag`, the
//!    tags given only, each named as the rules name it, or as given after `=`. `--no-tags`
//!    imports none. A branch or tag given that is not there is `no-such-reference`, one
//!    with no name Urd can take and none given is `usage`: before anything is written.
//!    What the rules could not name is listed in the answer, with why and how to name it.
//! 4. **The import**, holding the repository's lock alone for its whole run, its writes
//!    made durable by the store's barrier after each batch of commits, and again after the
//!    refs and tags. Refs made by an import move forward only: a branch rewritten at the
//!    source is reported, and the ref stays.
//! 5. **The close**, which is a barrier too. Only then does the command answer.
//!
//! **Progress**, when standard error is a terminal: a line there, written again in place
//! at most once a second, with the commits walked, imported, skipped and verified, and the
//! rate. It says a batch is imported once the batch is durable.
//!
//! **A run stopped** by a signal, a crash or a power cut says nothing more: what its last
//! barrier made durable stays, and the same command run again goes on from there, as if it
//! had never stopped.
//!
//! **The answer**: for a person, the counts, the refs and tags made, moved or refused,
//! what was not named, the commits not verifiable or not verified, and the time; for a
//! program, the whole report of the import (`urd.import.v1`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use urd_engine::{Moves, RefName, SourceName};
use urd_env::Env;
use urd_import::config::Config;
use urd_import::error::Error as GitError;
use urd_import::git::GitRepository;
use urd_import::names::{Named, Proposal, Skipped, Unnamed, propose};
use urd_import::pipeline::{
    self, Import, ImportError, Progress, RefChoice, RefDone, RefOutcome, RefRefused, Report, Stage,
    TagDone, TagOutcome, TagRefused,
};
use urd_import::source::{Reference, Repository as _};

use crate::cli::ImportGitArgs;
use crate::commands::commit::short;
use crate::context::Context;
use crate::failure::{Details, Failure, path_text};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_failure};
use crate::repository::Location;

/// Where git keeps branches.
const BRANCHES: &[u8] = b"refs/heads/";

/// Where git keeps tags.
const TAGS: &[u8] = b"refs/tags/";

/// The most tags made that the answer for a person lists one by one.
const TAGS_LISTED: usize = 20;

/// The answer of `urd import git`: the report of the import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Imported {
    /// The source imported under.
    pub source: String,
    /// The repository of git, as git found it.
    #[serde(serialize_with = "path_text")]
    pub repository: PathBuf,
    /// The path given, for a person.
    #[serde(skip)]
    pub given: PathBuf,
    /// What became of the commits.
    pub commits: CommitsEntry,
    /// What became of each ref chosen, in the order of names.
    pub refs: Vec<RefEntry>,
    /// What became of each tag chosen, in the order of names.
    pub tags: Vec<TagEntry>,
    /// The references of git not named, with why.
    pub unnamed: Vec<UnnamedEntry>,
    /// The commits whose trees git calls broken.
    pub not_verifiable: Vec<NotVerifiableEntry>,
    /// The commits whose changesets do not give their trees.
    pub not_verified: Vec<NotVerifiedEntry>,
    /// The time and size of each stage.
    pub stages: StagesEntry,
    /// The readers of git at once.
    pub readers: usize,
    /// The commits of a batch.
    pub batch: usize,
    /// The batches made durable.
    pub batches: u64,
    /// The most each part of the import held at once.
    pub held: HeldEntry,
}

/// What became of the commits, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CommitsEntry {
    /// The commits the branches and tags chosen reach.
    pub walked: u64,
    /// Those imported by this run.
    pub imported: u64,
    /// Those imported already, by an earlier run: skipped.
    pub skipped: u64,
    /// Those imported by this run whose changesets give their trees.
    pub verified: u64,
}

/// What became of a ref, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefEntry {
    /// Its name.
    pub name: String,
    /// The whole name of the branch of git it follows.
    pub git: String,
    /// `made`, `moved`, `there` (already where it should be) or `refused`.
    pub outcome: &'static str,
    /// The changeset it is at, unless refused.
    pub at: Option<String>,
    /// Where it was, when moved.
    pub from: Option<String>,
    /// Why it was refused, as a word: `not-a-commit`, `not-forward`, `clash`, `moved` or
    /// `other`.
    pub reason: Option<&'static str>,
    /// Why it was refused, for a person.
    pub message: Option<String>,
}

/// What became of a tag, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TagEntry {
    /// Its name.
    pub name: String,
    /// The whole name of the tag of git it comes from.
    pub git: String,
    /// `made`, `there` (already there with the same value) or `refused`.
    pub outcome: &'static str,
    /// The changeset it names, unless refused.
    pub at: Option<String>,
    /// Why it was refused, as a word: `not-a-commit`, `exists`, `clash`, `too-large` or
    /// `other`.
    pub reason: Option<&'static str>,
    /// Why it was refused, for a person.
    pub message: Option<String>,
}

/// A reference of git not named, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnnamedEntry {
    /// Its whole name, with U+FFFD for what is not UTF-8.
    pub git: String,
    /// Why, as a word: `not-branch-or-tag`, `symbolic`, `not-utf8`, `invalid`, `taken`,
    /// `clash` or `other`.
    pub reason: &'static str,
    /// Why, for a person.
    pub message: String,
    /// How to import it, if it can be.
    pub hint: Option<String>,
}

/// A commit not verifiable, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NotVerifiableEntry {
    /// The commit.
    pub commit: String,
    /// What is broken in its tree, for a person.
    pub broken: Vec<String>,
}

/// A commit not verified, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NotVerifiedEntry {
    /// The commit.
    pub commit: String,
    /// Its tree.
    pub tree: String,
    /// Git's id of the tree of its changeset; `None` if it has none.
    pub found: Option<String>,
    /// Why the tree of its changeset has no git id, when it has none.
    pub why: Option<String>,
}

/// The time and size of each stage, as a document writes them. The stages run at once:
/// their times add up to more than the whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StagesEntry {
    /// The whole import, in milliseconds.
    pub total_ms: u64,
    /// The walk and the look-ups in the map: commits.
    pub walk: StageEntry,
    /// The readers of git, summed: objects and bytes.
    pub read: StageEntry,
    /// The look-ups of blobs among the contents stored: blobs.
    pub lookup: StageEntry,
    /// The conversion of commits: commits and bytes of changesets.
    pub convert: StageEntry,
    /// Storing contents, summed: contents and bytes.
    pub upload: StageEntry,
    /// Putting changesets.
    pub put: StageEntry,
    /// Verifying them by their trees.
    pub verify: StageEntry,
    /// Writing the map: entries.
    pub map: StageEntry,
    /// The barriers.
    pub barriers: StageEntry,
    /// Making and moving refs and tags.
    pub refs: StageEntry,
}

/// The time a stage took, how many things it did, and how many bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StageEntry {
    /// Its time, in milliseconds.
    pub time_ms: u64,
    /// How many things.
    pub count: u64,
    /// How many bytes.
    pub bytes: u64,
}

/// The most each part of the import held at once, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct HeldEntry {
    /// Changesets kept for their children.
    pub commits: u64,
    /// Contents of blobs kept by their ids.
    pub blobs: u64,
    /// Bytes of trees kept.
    pub trees: u64,
    /// Commits walked and not converted.
    pub queued: u64,
    /// Changes of commits read and not converted.
    pub changes: u64,
    /// Bytes of blobs read and not stored.
    pub blob_bytes: u64,
    /// Bytes of changesets converted and not put.
    pub batch_bytes: u64,
}

impl Document for Imported {
    const SCHEMA: &'static str = "urd.import.v1";
}

impl Answer for Imported {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let commits = &self.commits;
        writeln!(
            out,
            "imported {} commits from {} (source {}): {} walked, {} skipped, {} verified",
            commits.imported,
            self.given.display(),
            self.source,
            commits.walked,
            commits.skipped,
            commits.verified
        )?;
        self.write_refs(out)?;
        self.write_tags(out)?;
        self.write_others(out)?;
        writeln!(out, "took {:.1} s", millis_as_seconds(self.stages.total_ms))
    }
}

impl Imported {
    /// The refs, for a person: the counts, then each ref made, moved or refused.
    fn write_refs(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let count = |outcome: &str| self.refs.iter().filter(|r| r.outcome == outcome).count();
        writeln!(
            out,
            "refs: {}",
            counts(&[
                (count("made"), "made"),
                (count("moved"), "moved"),
                (count("there"), "already there"),
                (count("refused"), "refused"),
            ])
        )?;
        for entry in &self.refs {
            match entry.outcome {
                "made" => writeln!(
                    out,
                    "  made {} ({}) at {}",
                    entry.name,
                    entry.git,
                    shown(entry.at.as_deref())
                )?,
                "moved" => writeln!(
                    out,
                    "  moved {} ({}) from {} to {}",
                    entry.name,
                    entry.git,
                    shown(entry.from.as_deref()),
                    shown(entry.at.as_deref())
                )?,
                "refused" => writeln!(
                    out,
                    "  refused {} ({}): {}",
                    entry.name,
                    entry.git,
                    entry.message.as_deref().unwrap_or_default()
                )?,
                _ => {}
            }
        }
        Ok(())
    }

    /// The tags, for a person: the counts, then each tag refused, and each tag made
    /// when they are few.
    fn write_tags(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let count = |outcome: &str| self.tags.iter().filter(|t| t.outcome == outcome).count();
        writeln!(
            out,
            "tags: {}",
            counts(&[
                (count("made"), "made"),
                (count("there"), "already there"),
                (count("refused"), "refused"),
            ])
        )?;
        let list_made = count("made") <= TAGS_LISTED;
        for entry in &self.tags {
            match entry.outcome {
                "made" if list_made => writeln!(
                    out,
                    "  made {} ({}) at {}",
                    entry.name,
                    entry.git,
                    shown(entry.at.as_deref())
                )?,
                "refused" => writeln!(
                    out,
                    "  refused {} ({}): {}",
                    entry.name,
                    entry.git,
                    entry.message.as_deref().unwrap_or_default()
                )?,
                _ => {}
            }
        }
        Ok(())
    }

    /// What was not named, and the commits not verifiable or not verified, for a
    /// person.
    fn write_others(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let others = self
            .unnamed
            .iter()
            .filter(|entry| entry.reason == "not-branch-or-tag")
            .count();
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
        if others > 0 {
            writeln!(
                out,
                "not imported: {others} references that are neither branches nor tags"
            )?;
        }
        for entry in &self.not_verifiable {
            writeln!(
                out,
                "not verifiable: {}: {}",
                entry.commit,
                entry.broken.join("; ")
            )?;
        }
        for entry in &self.not_verified {
            writeln!(
                out,
                "not verified: {}: its tree is {}, its changeset's {}",
                entry.commit,
                entry.tree,
                entry.found.as_ref().map_or_else(
                    || format!("has none: {}", entry.why.as_deref().unwrap_or_default()),
                    |found| format!("is {found}")
                )
            )?;
        }
        Ok(())
    }
}

/// The counts that are not 0, each with its word, or `none`.
fn counts(counts: &[(usize, &str)]) -> String {
    let said: Vec<String> = counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect();
    if said.is_empty() {
        "none".to_owned()
    } else {
        said.join(", ")
    }
}

/// The first digits of a changeset's id written whole, for a person.
fn shown(id: Option<&str>) -> &str {
    id.map_or("", |id| id.get(..12).unwrap_or(id))
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a time shown to a person, to the tenth of a second"
)]
fn millis_as_seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}

/// Runs `urd import git`, showing its progress on `err` when standard error is a
/// terminal.
///
/// # Errors
///
/// See the [module documentation](self) for each, in order; and the failures of finding,
/// opening and closing the repository.
pub async fn run<E: Env>(
    args: &ImportGitArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Imported, Failure> {
    let source = source_name(&args.source)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let path = context.cwd().join(&args.path);
    let (git, references, head) = {
        let path = path.clone();
        env.blocking(move || {
            let git = GitRepository::open(&path)?;
            let references = git.references()?;
            let head = git.head()?;
            Ok::<_, GitError>((git, references, head))
        })
        .await
        .map_err(|error| git_failure(&error, &args.path))?
    };
    let proposal = propose(&references, &head);
    let chosen = choose(args, &references, &proposal)?;
    let repository = git.git_dir().to_path_buf();

    let opened = repo::open_deferred(&env, &location).await?;
    let barrier = {
        let local = opened.local.clone();
        move || {
            let local = local.clone();
            async move { local.barrier().await }
        }
    };
    let (told, mut progress) = mpsc::unbounded_channel();
    let import = Import::new(source.clone(), Config::default())
        .with_readers(args.readers)
        .with_progress(move |progress: &Progress| {
            // The command may have answered: nothing is left to tell.
            let _ = told.send(*progress);
        });
    let import = Import {
        refs: chosen.refs,
        tags: chosen.tags,
        ..import
    };
    let mut shown = Shown::new(err, context.stderr_is_terminal());
    let report = {
        let importing = pipeline::import(&env, git, &opened.engine, barrier, import);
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
            return Err(import_failure(error, &args.path, &location));
        }
    };
    Ok(answer(
        &source,
        repository,
        args.path.clone(),
        &report,
        chosen.unnamed,
    ))
}

/// The name of the source `text`.
///
/// # Errors
///
/// `usage` if it is not a name of a workspace's rule.
pub(crate) fn source_name(text: &str) -> Result<SourceName, Failure> {
    SourceName::new(text).map_err(|error| {
        usage(
            format!("the source `{text}` is not a name: {error}"),
            "--source",
            text,
        )
    })
}

/// A failure of the command line: its option `argument` given `value`.
pub(crate) fn usage(message: String, argument: &str, value: &str) -> Failure {
    Failure::new(
        message,
        None,
        Details::Usage {
            problem: "invalid-value",
            argument: Some(argument.to_owned()),
            value: Some(value.to_owned()),
            suggestions: Vec::new(),
        },
    )
}

/// What a run imports: the refs and tags, and what was not named that could be.
struct Chosen {
    refs: Vec<RefChoice>,
    tags: Vec<Named>,
    unnamed: Vec<UnnamedEntry>,
}

/// The refs and tags that `args` choose among `references`, named by `proposal` where it
/// names them: see step 3 of the [module documentation](self).
fn choose(
    args: &ImportGitArgs,
    references: &[Reference],
    proposal: &Proposal,
) -> Result<Chosen, Failure> {
    let refs: Vec<Named> = if args.refs.is_empty() {
        proposal.refs.clone()
    } else {
        given(&args.refs, BRANCHES, references, &proposal.refs)?
    };
    let tags: Vec<Named> = if args.no_tags {
        Vec::new()
    } else if args.tags.is_empty() {
        proposal.tags.clone()
    } else {
        given(&args.tags, TAGS, references, &proposal.tags)?
    };
    let unnamed = proposal
        .skipped
        .iter()
        .filter(|skipped| {
            let name = &skipped.reference.name;
            !(name.starts_with(BRANCHES) && !args.refs.is_empty()
                || name.starts_with(TAGS) && (args.no_tags || !args.tags.is_empty()))
        })
        .map(unnamed_entry)
        .collect();
    Ok(Chosen {
        refs: refs
            .into_iter()
            .map(|named| RefChoice {
                name: named.name,
                reference: named.reference,
                moves: Moves::Forward,
            })
            .collect(),
        tags,
        unnamed,
    })
}

/// The references named by `values`, each `NAME[=URD-NAME]` under `prefix`, found among
/// `references` and named as given, or as `named` names them, or by their own names.
fn given(
    values: &[std::ffi::OsString],
    prefix: &[u8],
    references: &[Reference],
    named: &[Named],
) -> Result<Vec<Named>, Failure> {
    let (option, kind) = if prefix == BRANCHES {
        ("--ref", "branch")
    } else {
        ("--tag", "tag")
    };
    let mut chosen: Vec<Named> = Vec::new();
    let mut taken = BTreeSet::new();
    for value in values {
        let text = value.to_string_lossy().into_owned();
        let bytes = os_bytes(value).ok_or_else(|| {
            usage(
                format!("`{text}` is not a name this system can give git"),
                option,
                &text,
            )
        })?;
        let (short, name) = match bytes.iter().rposition(|&byte| byte == b'=') {
            Some(at) => (&bytes[..at], Some(&bytes[at + 1..])),
            None => (&bytes[..], None),
        };
        let shown = String::from_utf8_lossy(short).into_owned();
        let whole: Vec<u8> = [prefix, short].concat();
        let Some(reference) = references.iter().find(|reference| reference.name == whole) else {
            return Err(Failure::new(
                format!(
                    "the repository of git has no {kind} {shown} ({})",
                    String::from_utf8_lossy(&whole)
                ),
                Some(format!(
                    "`git {}` lists them",
                    if kind == "branch" { "branch" } else { "tag" }
                )),
                Details::NoSuchReference { kind, name: shown },
            ));
        };
        if reference.symbolic.is_some() {
            return Err(usage(
                format!("the {kind} {shown} is symbolic: name the {kind} it names instead"),
                option,
                &text,
            ));
        }
        let name = match name {
            Some(name) => std::str::from_utf8(name)
                .ok()
                .and_then(|name| RefName::new(name).ok())
                .ok_or_else(|| {
                    usage(
                        format!(
                            "`{}` is not a name of a ref or a tag: lowercase letters, digits, \
                             `.`, `_` and `-`, in names separated by `/`",
                            String::from_utf8_lossy(name)
                        ),
                        option,
                        &text,
                    )
                })?,
            None => named
                .iter()
                .find(|named| named.reference.name == whole)
                .map(|named| named.name.clone())
                .or_else(|| {
                    std::str::from_utf8(short)
                        .ok()
                        .and_then(|short| RefName::new(short).ok())
                })
                .ok_or_else(|| {
                    usage(
                        format!(
                            "the {kind} {shown} has no name Urd can take: name it with \
                             {option} {shown}=<name>"
                        ),
                        option,
                        &text,
                    )
                })?,
        };
        if !taken.insert(name.as_str().to_owned()) {
            return Err(usage(
                format!("two {kind}es are named {name}"),
                option,
                &text,
            ));
        }
        chosen.push(Named {
            name,
            reference: reference.clone(),
        });
    }
    Ok(chosen)
}

/// The bytes of an argument, as git reads a name: any bytes on Unix, UTF-8 elsewhere.
#[cfg_attr(
    unix,
    allow(
        clippy::unnecessary_wraps,
        reason = "any bytes are an argument on Unix, not elsewhere"
    )
)]
fn os_bytes(value: &OsStr) -> Option<Vec<u8>> {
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

/// The entry of a reference not named, with how to name it if it can be.
pub(crate) fn unnamed_entry(skipped: &Skipped) -> UnnamedEntry {
    let name = &skipped.reference.name;
    let reason = match &skipped.why {
        Unnamed::NotBranchOrTag => "not-branch-or-tag",
        Unnamed::Symbolic => "symbolic",
        Unnamed::NotUtf8 => "not-utf8",
        Unnamed::Invalid(_) => "invalid",
        Unnamed::Taken { .. } => "taken",
        Unnamed::Clash { .. } => "clash",
        _ => "other",
    };
    let hint = match (reason, name.strip_prefix(BRANCHES), name.strip_prefix(TAGS)) {
        ("not-branch-or-tag" | "symbolic", _, _) => None,
        (_, Some(short), _) => Some(format!(
            "name it with --ref {}=<name>",
            String::from_utf8_lossy(short)
        )),
        (_, _, Some(short)) => Some(format!(
            "name it with --tag {}=<name>",
            String::from_utf8_lossy(short)
        )),
        _ => None,
    };
    UnnamedEntry {
        git: String::from_utf8_lossy(name).into_owned(),
        reason,
        message: skipped.why.to_string(),
        hint,
    }
}

/// Progress on standard error, when it is a terminal: one line, written again in place at
/// most once a second, and ended once the import is.
struct Shown<'a> {
    err: &'a mut dyn io::Write,
    terminal: bool,
    /// When a line was last written, in the time of the import: the command reads no clock
    /// of its own.
    last: Option<Duration>,
    /// The length of the line last written.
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

    /// Shows `progress`, unless it is too soon after the last.
    fn show(&mut self, progress: &Progress) {
        let soon = |last: Duration| progress.elapsed.saturating_sub(last) < EVERY;
        if !self.terminal || self.last.is_some_and(soon) {
            return;
        }
        let commits = &progress.commits;
        let mut line = format!(
            "walked {}{}, imported {}, skipped {}, verified {}",
            commits.walked,
            if progress.walked_all { "" } else { " so far" },
            commits.imported,
            commits.skipped,
            commits.verified
        );
        let seconds = progress.elapsed.as_secs_f64();
        if seconds >= 1.0 {
            #[allow(
                clippy::cast_precision_loss,
                reason = "a rate shown to a person, as a whole number"
            )]
            let rate = commits.imported as f64 / seconds;
            let _ = write!(line, ": {rate:.0} commits a second");
        }
        let pad = self.width.saturating_sub(line.len());
        self.width = line.len();
        // There is nowhere to tell that standard error failed.
        let _ = write!(self.err, "\r{line}{:pad$}", "");
        let _ = self.err.flush();
        self.last = Some(progress.elapsed);
    }

    /// Ends the line, if one was written.
    fn end(&mut self) {
        if self.last.is_some() {
            let _ = writeln!(self.err);
            let _ = self.err.flush();
        }
    }
}

/// The answer of an import from `repository`, given as `given`, under `source`.
fn answer(
    source: &SourceName,
    repository: PathBuf,
    given: PathBuf,
    report: &Report,
    unnamed: Vec<UnnamedEntry>,
) -> Imported {
    let refs = ref_entries(&report.refs);
    let tags = tag_entries(&report.tags);
    let commits = report.commits;
    Imported {
        source: source.as_str().to_owned(),
        repository,
        given,
        commits: CommitsEntry {
            walked: commits.walked,
            imported: commits.imported,
            skipped: commits.skipped,
            verified: commits.verified,
        },
        refs,
        tags,
        unnamed,
        not_verifiable: report
            .not_verifiable
            .iter()
            .map(|entry| NotVerifiableEntry {
                commit: entry.commit.to_string(),
                broken: entry.broken.iter().map(ToString::to_string).collect(),
            })
            .collect(),
        not_verified: report
            .not_verified
            .iter()
            .map(|entry| NotVerifiedEntry {
                commit: entry.commit.to_string(),
                tree: entry.tree.to_string(),
                found: entry.found.as_ref().ok().map(ToString::to_string),
                why: entry.found.as_ref().err().map(|why| format!("{why:?}")),
            })
            .collect(),
        stages: stages(report),
        readers: report.readers,
        batch: report.batch,
        batches: report.batches,
        held: HeldEntry {
            commits: report.held.commits,
            blobs: report.held.blobs,
            trees: report.held.trees,
            queued: report.held.queued,
            changes: report.held.changes,
            blob_bytes: report.held.blob_bytes,
            batch_bytes: report.held.batch_bytes,
        },
    }
}

/// What became of each ref of `done`, as a document writes it.
pub(crate) fn ref_entries(done: &[RefDone]) -> Vec<RefEntry> {
    let id = |changeset: &urd_types::id::ChangesetId| Some(changeset.to_string());
    done.iter()
        .map(|done| {
            let git = String::from_utf8_lossy(&done.git).into_owned();
            let name = done.name.as_str().to_owned();
            let (outcome, at, from, reason, message) = match &done.outcome {
                RefOutcome::Made { at } => ("made", id(at), None, None, None),
                RefOutcome::Moved { from, to } => ("moved", id(to), id(from), None, None),
                RefOutcome::There { at } => ("there", id(at), None, None, None),
                RefOutcome::Refused(why) => (
                    "refused",
                    None,
                    None,
                    Some(ref_reason(why)),
                    Some(ref_message(why)),
                ),
            };
            RefEntry {
                name,
                git,
                outcome,
                at,
                from,
                reason,
                message,
            }
        })
        .collect()
}

/// What became of each tag of `done`, as a document writes it.
pub(crate) fn tag_entries(done: &[TagDone]) -> Vec<TagEntry> {
    let id = |changeset: &urd_types::id::ChangesetId| Some(changeset.to_string());
    done.iter()
        .map(|done| {
            let (outcome, at, reason, message) = match &done.outcome {
                TagOutcome::Made { at } => ("made", id(at), None, None),
                TagOutcome::There { at } => ("there", id(at), None, None),
                TagOutcome::Refused(why) => (
                    "refused",
                    None,
                    Some(tag_reason(why)),
                    Some(tag_message(why)),
                ),
            };
            TagEntry {
                name: done.name.as_str().to_owned(),
                git: String::from_utf8_lossy(&done.git).into_owned(),
                outcome,
                at,
                reason,
                message,
            }
        })
        .collect()
}

/// The stages of `report`, as a document writes them.
fn stages(report: &Report) -> StagesEntry {
    let stage = |stage: &Stage| StageEntry {
        time_ms: millis(stage.time),
        count: stage.count,
        bytes: stage.bytes,
    };
    let stages = &report.stages;
    StagesEntry {
        total_ms: millis(stages.total),
        walk: stage(&stages.walk),
        read: stage(&stages.read),
        lookup: stage(&stages.lookup),
        convert: stage(&stages.convert),
        upload: stage(&stages.upload),
        put: stage(&stages.put),
        verify: stage(&stages.verify),
        map: stage(&stages.map),
        barriers: stage(&stages.barriers),
        refs: stage(&stages.refs),
    }
}

/// `time` in whole milliseconds.
fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

fn ref_reason(why: &RefRefused) -> &'static str {
    match why {
        RefRefused::NotACommit { .. } => "not-a-commit",
        RefRefused::NotForward { .. } => "not-forward",
        RefRefused::Clash { .. } => "clash",
        RefRefused::Moved { .. } => "moved",
        _ => "other",
    }
}

fn ref_message(why: &RefRefused) -> String {
    match why {
        RefRefused::NotACommit { kind } => format!("it names a {kind}, not a commit"),
        RefRefused::NotForward { head, to } => format!(
            "it is at {} and moves forward only, and {} does not descend from it: the branch \
             was rewritten in git",
            short(head),
            short(to)
        ),
        RefRefused::Clash { other } => {
            format!("its name would be a directory of the ref {other}, or below it")
        }
        RefRefused::Moved { .. } => "another command made or moved it meanwhile".to_owned(),
        other => format!("{other:?}"),
    }
}

fn tag_reason(why: &TagRefused) -> &'static str {
    match why {
        TagRefused::NotACommit { .. } => "not-a-commit",
        TagRefused::Exists { .. } => "exists",
        TagRefused::Clash { .. } => "clash",
        TagRefused::TooLarge { .. } => "too-large",
        _ => "other",
    }
}

fn tag_message(why: &TagRefused) -> String {
    match why {
        TagRefused::NotACommit { kind } => format!("it names a {kind}, not a commit"),
        TagRefused::Exists { there } => format!(
            "a tag of that name is there already, at {}: a tag never moves",
            short(&there.changeset)
        ),
        TagRefused::Clash { other } => {
            format!("its name would be a directory of the tag {other}, or below it")
        }
        TagRefused::TooLarge { len, max } => {
            format!("it takes {len} bytes, more than a tag may, {max}")
        }
        other => format!("{other:?}"),
    }
}

/// What a failure of git on the repository given as `path` is.
pub(crate) fn git_failure(error: &GitError, path: &Path) -> Failure {
    let problem = match error {
        GitError::NotARepository { .. } => {
            return Failure::new(
                format!("{}: {error}", path.display()),
                Some("give the top of a working directory of git, or a bare repository".to_owned()),
                Details::NotAGitRepository {
                    path: path.to_path_buf(),
                },
            );
        }
        GitError::GitNotFound { .. } => "not-found",
        GitError::GitTooOld { .. } => "too-old",
        GitError::Refused { .. } => "refused",
        GitError::Unsupported { .. } => "unsupported",
        GitError::Missing(_) => "missing",
        GitError::Corrupt { .. }
        | GitError::HashMismatch { .. }
        | GitError::CollisionAttack { .. } => "corrupt",
        GitError::BadAnswer { .. } => "bad-answer",
        GitError::Io { .. } => "io",
        _ => "failed",
    };
    let hint = match problem {
        "not-found" | "too-old" => Some("install git 2.39 or later".to_owned()),
        _ => None,
    };
    Failure::new(
        format!("git, on {}: {error}", path.display()),
        hint,
        Details::GitFailed {
            path: path.to_path_buf(),
            problem,
        },
    )
}

/// What a failure of the import from the repository of git given as `path`, into the
/// repository at `location`, is.
fn import_failure(error: ImportError, path: &Path, location: &Location) -> Failure {
    let message = error.to_string();
    let failed = |problem: &'static str, commit: Option<String>| {
        Failure::new(
            message.clone(),
            Some(
                "what was imported before it stays; the history holds what can't be imported \
                 as it is"
                    .to_owned(),
            ),
            Details::ImportFailed { problem, commit },
        )
    };
    match error {
        ImportError::Configuration { source, recorded } => Failure::new(
            format!(
                "the source {source} was imported with another configuration (its hash is \
                 {recorded}): nothing was written"
            ),
            Some("import under another source, with --source <name>".to_owned()),
            Details::OtherConfiguration {
                source: source.as_str().to_owned(),
                recorded: recorded.to_string(),
            },
        ),
        ImportError::Read(error) => git_failure(&error, path),
        ImportError::Convert(error) => failed("convert", Some(error.commit.to_string())),
        ImportError::Tag(_) => failed("tag", None),
        ImportError::Blob { commit, .. } => failed("blob", Some(commit.to_string())),
        ImportError::NotVerified { commit, .. } => failed("not-verified", Some(commit.to_string())),
        ImportError::Repository { doing, error } => {
            let mut failure = engine_failure(&error, location);
            failure.message = format!("{doing}: {}", failure.message);
            failure
        }
        ImportError::Barrier(error) => durability_failure(error.as_ref(), location),
        _ => failed("stopped", None),
    }
}

/// The failure of an import whose close, its last barrier, failed: `io`.
pub(crate) fn durability_failure(
    error: &(dyn std::error::Error + 'static),
    location: &Location,
) -> Failure {
    let mut failure = Failure::system(
        format!("can't make the import durable: {error}"),
        &repo::store_dir(location),
        error,
    );
    failure.hint =
        Some("run the import again: it goes on from the last batch made durable".to_owned());
    failure
}
