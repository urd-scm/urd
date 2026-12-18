//! The import of a `fast-import` stream: a history from any system that writes one.
//!
//! The stream is the interchange format of version control: Subversion, Mercurial,
//! Perforce, CVS, Bazaar, Fossil and Darcs all have an exporter that writes it, and so does
//! git. [`import_stream`] reads one ([`urd_git::stream::Reader`]) and records its history in
//! a repository of Urd, over its interface ([`RepoApi`]), as the import of a git repository
//! ([`pipeline`](crate::pipeline)) records one: in bounded memory, in batches each made
//! durable by one barrier while the next is put, the map written once its changesets are
//! durable, refs and tags last.
//!
//! # What each command becomes
//!
//! - **`blob`**, and a file given **inline**: a content, put once and named by its id;
//!   under its mark, if it has one.
//! - **`commit`**: a changeset. Its parents are its `from` (else the last commit of its
//!   branch, in this stream) and its `merge`s, in order, a parent named twice kept once. Its
//!   file commands (`M`, `D`, `C`, `R`, `deleteall`) are applied to the tree of its branch,
//!   as git applies them, and its file changes are what then differs from its first
//!   parent's tree: a file written as it was changes nothing. An `M` names its contents by a
//!   mark, by the git blob id of a content the repository holds, or inline.
//! - **Modes**: `100644`, `100755` and `120000` are Urd's three kinds of file. A gitlink
//!   (`160000`, by its id) is kept outside Urd's tree, as an imported commit of git keeps
//!   one (`import.git.outside`); a directory (`040000`) only as git takes the empty tree,
//!   which removes the path. Anything else is refused.
//! - **People, times and headers** are read as the import of git reads the commit git's
//!   import of the same stream makes (see [`convert`](crate::convert)): the author (the
//!   committer if there is none), a committer only when its line is not the author's, the
//!   times in milliseconds with their zones; and in `extra`, the lines a person's fields
//!   can't give back (`import.git.author`, `import.git.committer`), a message that is not
//!   UTF-8 (`import.git.message`), and the `encoding` and the signatures as the headers git
//!   writes for them (`import.git.headers`), so that an export writes them back. Nothing
//!   else: a stream's commit has no id of git's to keep, so no `import.git.sha1`.
//! - **`reset`** moves a branch, or starts it anew; **`tag`** makes an annotated tag, at
//!   the changeset it peels to, with its tagger and its message (a tag of a tag is peeled);
//!   **`alias`** gives a mark to what another names.
//! - **References**, once the history is durable: each branch (`refs/heads/NAME`) a ref, each
//!   tag (`refs/tags/NAME`) a tag, named as [`names::propose`](crate::names::propose) names a
//!   repository's references (a stream has no `HEAD`), or as the caller names them. A ref
//!   moves forward only; a tag is made once. What can't be named, and a branch or a tag of
//!   something other than a commit, is reported, not refused.
//! - **`original-oid`**: the commit's id where it comes from, mapped to its changeset under
//!   the source: 40 or 64 hexadecimal digits as the bytes they spell (a commit of git's, as
//!   `urd import verify git` looks it up), anything else as it is written, up to
//!   [`SourceId::MAX_LEN`] bytes. A commit without one has nothing to map.
//! - **`feature`** and **`option`**: those Urd honours (`done`, `date-format` `raw` and
//!   `raw-permissive`, `alias`; `import-marks` and `export-marks` when the caller gives
//!   marks, whose files are the caller's; the options of git that change only git's output
//!   or packing; an option for another system than git, which git skips too) and a refusal,
//!   named, for the others. `checkpoint` and `progress` change nothing here.
//!
//! # Refusals
//!
//! What the stream says that Urd can't hold, or that names what is not there, is refused
//! with the line the command starts at and the command ([`Refusal`]): a mark used before it
//! is set, a commit that is not there, a mode, a path that is not one of Urd's, a stream
//! cut short, a feature or an option not honoured. A refusal stops the import before the
//! batch of the command is mapped, and before any ref or tag.
//!
//! # Marks
//!
//! Every mark the stream sets is held for its length, up to a limit
//! ([`StreamLimits::marks`]). An import may be given marks to start from, read with
//! [`read_marks`], and gives back the marks it ends with ([`StreamReport::marks`]), to
//! write with [`write_marks`]: so a stream continues the one before it. The ids are Urd's.
//!
//! # Resuming
//!
//! Contents and changesets are named by the hash of their bytes, and the map is set once:
//! a stream given again writes nothing twice. A commit whose original id is mapped already
//! is not put again. An import stopped anywhere (a crash, a stream cut short, a refusal)
//! leaves what its last barrier made durable: its contents, its changesets, and the map of
//! the batches before the last it made durable, never a ref. The next run of the whole
//! stream reads it again from its start, makes the same changesets, finds those it mapped,
//! and puts the rest, then the refs and the tags.
//!
//! As in the import of a repository of git, a batch is put while the barrier of the batch
//! before it runs, and a batch's map is written once its barrier has returned, and made
//! durable by the next: at most two batches are in flight, and their changesets are what a
//! crash may make the next run write again.
//!
//! # Memory
//!
//! The import holds the marks; the trees of the last commit of each branch and of the
//! commits used last, up to [`StreamLimits::trees`], which share every directory they did
//! not change (a change copies the directories on its path only, each a sorted list of
//! sixteen-byte entries); the batches in flight; and a bounded part of the stream read
//! ahead. A commit whose tree is no longer held reads it again from the repository, once
//! that commit's changeset is put.

mod contents;
mod finish;
mod make;
mod marks;
mod parse;
mod refs;
mod shared;
mod tree;

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io::BufRead;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_engine::{MAX_ENTRIES, RefName, Refusal as EngineRefusal, RepoApi, SourceId, SourceName};
use urd_env::Env;
use urd_git::oid::Oid;
use urd_git::stream::{HashAlgorithm, Mark, ReadError};
use urd_types::cbor::{self, Value};
use urd_types::id::ChangesetId;
use urd_types::{Domain, Hash};

use crate::names::Skipped;
use crate::pipeline::{Barrier, BarrierError, RefDone, Stage, TagDone};

pub use marks::{MarksError, read_marks, write_marks};

/// The commits of a batch by default: the most one write of the map holds.
pub const DEFAULT_BATCH: usize = MAX_ENTRIES;

/// What an import of a stream does: under which source, which references it makes, from
/// which marks, and how.
#[derive(Clone, Debug)]
pub struct StreamImport {
    /// The source, under which the map of original ids is kept.
    pub source: SourceName,
    /// Which branches become refs.
    pub refs: Names,
    /// Which tags become tags.
    pub tags: Names,
    /// The marks to start from, as [`read_marks`] gives them.
    pub marks: Vec<(Mark, Hash)>,
    /// Whether the caller reads the marks to start from (`--import-marks`): a stream's
    /// `feature import-marks` is then honoured, the caller's file used.
    pub importing_marks: bool,
    /// Whether the caller writes the marks it ends with (`--export-marks`): a stream's
    /// `feature export-marks` is then honoured, the caller's file used.
    pub exporting_marks: bool,
    /// The commits of a batch, made durable together: 1 to [`MAX_ENTRIES`].
    pub batch: usize,
    /// What is held.
    pub limits: StreamLimits,
    /// What is told how far the import has got, if anything is.
    pub progress: Option<OnStreamProgress>,
}

/// Which references of a stream become refs, or tags, and their names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Names {
    /// Every one, named as [`names::propose`](crate::names::propose) names them.
    #[default]
    Proposed,
    /// Those given only, each by its name after `refs/heads/` or `refs/tags/`, named as
    /// given, or as the rules name it.
    Given(Vec<Given>),
    /// None.
    None,
}

/// A reference given by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Given {
    /// Its name after `refs/heads/` or `refs/tags/`, as bytes.
    pub short: Vec<u8>,
    /// The name of the ref or the tag it becomes; by the rules if `None`.
    pub name: Option<RefName>,
}

/// What an import of a stream holds besides the batches in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLimits {
    /// The marks the stream may set: past it, the stream is refused.
    pub marks: usize,
    /// The trees of commits kept for their children, besides the last of each branch.
    pub trees: usize,
    /// The contents named by their git blob ids kept, to look up fewer.
    pub blobs: usize,
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self {
            marks: 1 << 24,
            trees: 2048,
            blobs: 1 << 16,
        }
    }
}

impl StreamImport {
    /// An import under `source`, of every branch and tag as the rules name them, in batches
    /// of [`DEFAULT_BATCH`], with the default limits.
    pub fn new(source: SourceName) -> Self {
        Self {
            source,
            refs: Names::Proposed,
            tags: Names::Proposed,
            marks: Vec::new(),
            importing_marks: false,
            exporting_marks: false,
            batch: DEFAULT_BATCH,
            limits: StreamLimits::default(),
            progress: None,
        }
    }

    /// The same import, starting from `marks`, which the caller read (`--import-marks`).
    #[must_use]
    pub fn with_marks(mut self, marks: Vec<(Mark, Hash)>) -> Self {
        self.marks = marks;
        self.importing_marks = true;
        self
    }

    /// The same import, the caller writing the marks it ends with (`--export-marks`).
    #[must_use]
    pub fn exporting_marks(mut self) -> Self {
        self.exporting_marks = true;
        self
    }

    /// The same import, of the branches `refs`.
    #[must_use]
    pub fn with_refs(mut self, refs: Names) -> Self {
        self.refs = refs;
        self
    }

    /// The same import, of the tags `tags`.
    #[must_use]
    pub fn with_tags(mut self, tags: Names) -> Self {
        self.tags = tags;
        self
    }

    /// The same import, in batches of `batch` commits.
    #[must_use]
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch;
        self
    }

    /// The same import, with `limits`.
    #[must_use]
    pub fn with_limits(mut self, limits: StreamLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The same import, telling `tell` how far it has got after each batch, once the barrier
    /// that makes its map durable has returned (the next batch's, or for the last batch the
    /// one after the references): what it says is imported is durable.
    #[must_use]
    pub fn with_progress(mut self, tell: impl Fn(&StreamProgress) + Send + Sync + 'static) -> Self {
        self.progress = Some(OnStreamProgress(Arc::new(tell)));
        self
    }
}

/// How far an import of a stream has got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamProgress {
    /// The commits so far, in the batches made durable.
    pub commits: StreamCommits,
    /// The batches made durable.
    pub batches: u64,
    /// The bytes of the stream read so far.
    pub read: u64,
    /// The time since the import started.
    pub elapsed: Duration,
}

/// What is told how far an import of a stream has got: a function, called on a task of the
/// import. It should return at once.
#[derive(Clone)]
pub struct OnStreamProgress(Arc<dyn Fn(&StreamProgress) + Send + Sync>);

impl OnStreamProgress {
    /// Tells `progress`.
    pub(crate) fn tell(&self, progress: &StreamProgress) {
        (self.0)(progress);
    }
}

impl fmt::Debug for OnStreamProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnStreamProgress(…)")
    }
}

/// What an import of a stream did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamReport {
    /// What became of the commits.
    pub commits: StreamCommits,
    /// The contents the stream gave: its blobs and its files given inline.
    pub contents: u64,
    /// What became of each ref, in the order of names.
    pub refs: Vec<RefDone>,
    /// What became of each tag, in the order of names.
    pub tags: Vec<TagDone>,
    /// The references of the stream not named, with why.
    pub unnamed: Vec<Skipped>,
    /// Every mark, at the end, with the id of what it names in Urd: to write with
    /// [`write_marks`] for the next stream.
    pub marks: Vec<(Mark, Hash)>,
    /// The time and size of each stage.
    pub stages: StreamStages,
    /// The commits of a batch.
    pub batch: usize,
    /// The batches made durable.
    pub batches: u64,
    /// The most each part held at once.
    pub held: StreamHeld,
}

/// What became of the commits of a stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamCommits {
    /// The commits of the stream.
    pub read: u64,
    /// Those put by this import and made durable.
    pub imported: u64,
    /// Those whose original id was mapped already, by an earlier import: not put again.
    pub skipped: u64,
    /// Those with an original id, mapped now (by this import or an earlier one).
    pub mapped: u64,
}

/// The time and size of each stage. The stages run at once: their times add up to more
/// than the whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamStages {
    /// The whole import.
    pub total: Duration,
    /// Reading the stream: commands, and bytes.
    pub read: Stage,
    /// Storing contents, summed over the stores at once: contents and bytes.
    pub upload: Stage,
    /// Making changesets of commits: commits, and bytes of changesets.
    pub convert: Stage,
    /// Reading trees no longer held from the repository: trees.
    pub reload: Stage,
    /// Putting changesets: changesets.
    pub put: Stage,
    /// Writing the map: entries.
    pub map: Stage,
    /// Making what was written durable: barriers.
    pub barriers: Stage,
    /// Making and moving refs and tags: references.
    pub refs: Stage,
}

/// The most each part of an import of a stream held at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamHeld {
    /// Marks.
    pub marks: u64,
    /// Trees of commits kept for their children, besides the branches'.
    pub trees: u64,
    /// Bytes of contents read from the stream and not stored.
    pub content_bytes: u64,
    /// Bytes of changesets made and not put.
    pub batch_bytes: u64,
}

/// Why an import of a stream failed. What it made durable before stays; the same stream
/// given again goes on from there.
#[derive(Debug)]
#[non_exhaustive]
pub enum StreamError {
    /// The source is declared with another configuration (by an import of git under the
    /// same name): nothing was written.
    Configuration {
        /// The source.
        source: SourceName,
        /// The hash it was declared with.
        recorded: Hash,
    },
    /// The stream says what Urd can't take.
    Refused(Refusal),
    /// A branch or a tag given by name is not a reference of the stream: the history is
    /// imported, and no ref or tag made.
    NoSuchReference {
        /// `branch` or `tag`.
        kind: &'static str,
        /// Its name after `refs/heads/` or `refs/tags/`.
        name: Vec<u8>,
    },
    /// A branch or a tag given by name has no name Urd can take, and was given none: the
    /// history is imported, and no ref or tag made.
    NoName {
        /// `branch` or `tag`.
        kind: &'static str,
        /// Its name after `refs/heads/` or `refs/tags/`.
        name: Vec<u8>,
    },
    /// Two branches or two tags given by name are given one name.
    SameName {
        /// `branch` or `tag`.
        kind: &'static str,
        /// The name.
        name: RefName,
    },
    /// A call of the repository failed.
    Repository {
        /// What was being done.
        doing: &'static str,
        /// The error.
        error: urd_engine::Error,
    },
    /// What was written could not be made durable.
    Barrier(BarrierError),
    /// A task of the import stopped without its answer: it panicked, or its runtime is
    /// going away.
    Stopped(String),
}

/// What the stream says that the import refuses: where, in which command, and what.
#[derive(Debug)]
pub struct Refusal {
    /// The line the command starts at, from 1, counted over the whole stream.
    pub line: u64,
    /// The command: `commit`, `M`, `feature`…; `None` where the stream can't be read as
    /// commands.
    pub command: Option<&'static str>,
    /// What is wrong.
    pub problem: Problem,
}

/// What is wrong in a command of a stream.
#[derive(Debug)]
#[non_exhaustive]
pub enum Problem {
    /// The stream can't be read: it is not a stream there, it is cut short, or its input
    /// failed.
    Read(ReadError),
    /// The input failed.
    Input(std::io::Error),
    /// The stream ends without `done`, which an option asked for.
    CutShort,
    /// A feature Urd does not honour, as written after `feature `.
    Feature(Vec<u8>),
    /// An option Urd does not honour, as written after `option `.
    Option(Vec<u8>),
    /// A mark used before it is set.
    UnknownMark(Mark),
    /// A mark that names something else than the command needs.
    MarkKind {
        /// The mark.
        mark: Mark,
        /// What the command needs: `a content`, `a commit`.
        expected: &'static str,
    },
    /// A mark read from a file of marks that names nothing the repository holds.
    NotHeld {
        /// The mark.
        mark: Mark,
        /// The id it names.
        id: Hash,
        /// What the command needs.
        expected: &'static str,
    },
    /// A commit named in `part` (`from`, `merge`, `to`) that is not there: no branch of the
    /// stream, and no commit mapped under the source.
    UnknownCommit {
        /// Where it is named.
        part: &'static str,
        /// How it is named.
        name: Vec<u8>,
    },
    /// A file's contents named by a git blob id that no content of the repository has.
    UnknownBlob(Oid),
    /// A mode Urd can't hold, or a gitlink given otherwise than by its id.
    Mode {
        /// What it is.
        what: &'static str,
    },
    /// A path that is not one of Urd's.
    Path {
        /// Its bytes.
        path: Vec<u8>,
        /// Why.
        why: String,
    },
    /// A copy or a rename of a path the tree does not hold.
    NoSource(Vec<u8>),
    /// A note (`N`): Urd keeps no notes.
    Notes,
    /// A content larger than a content may be.
    TooLarge {
        /// Its size, in bytes.
        size: u64,
    },
    /// More marks than the limit given.
    TooManyMarks {
        /// The limit.
        limit: usize,
    },
    /// A second signature of one algorithm: git keeps one, and so would drop the other.
    Signatures(HashAlgorithm),
    /// A time or a zone of a person that does not fit Urd's fields.
    Time {
        /// The person's line.
        line: Vec<u8>,
    },
    /// An `original-oid` longer than an id of a source may be.
    OriginalId {
        /// Its length.
        len: usize,
    },
    /// An `original-oid` mapped already to another changeset: the stream is not the one
    /// imported under the source before.
    MapConflict {
        /// The id.
        id: SourceId,
        /// The changeset it is mapped to.
        mapped: ChangesetId,
        /// The changeset the stream makes of it.
        made: ChangesetId,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Problem::Read(error) = &self.problem {
            // The reader's error says its line.
            return write!(f, "the stream, {error}");
        }
        write!(f, "the stream, line {}", self.line)?;
        if let Some(command) = self.command {
            write!(f, ", `{command}`")?;
        }
        write!(f, ": {}", self.problem)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = |bytes: &[u8]| bytes.escape_ascii().to_string();
        match self {
            Self::Read(error) => write!(f, "{error}"),
            Self::Input(error) => write!(f, "the input failed: {error}"),
            Self::CutShort => f.write_str("the stream ends without `done`, which it asked for"),
            Self::Feature(feature) => {
                write!(f, "the feature `{}` is not one Urd honours", text(feature))
            }
            Self::Option(option) => {
                write!(f, "the option `{}` is not one Urd honours", text(option))
            }
            Self::UnknownMark(mark) => write!(f, "the mark {mark} is used before it is set"),
            Self::MarkKind { mark, expected } => {
                write!(f, "the mark {mark} does not name {expected}")
            }
            Self::NotHeld { mark, id, expected } => write!(
                f,
                "the mark {mark}, given as {id}, names {expected} the repository does not hold"
            ),
            Self::UnknownCommit { part, name } => write!(
                f,
                "its `{part}` names `{}`, which is no commit of the stream and no commit \
                 mapped under the source",
                text(name)
            ),
            Self::UnknownBlob(id) => write!(
                f,
                "the blob {id} is no content of the repository: give it in the stream"
            ),
            Self::Mode { what } => write!(f, "{what}: Urd can't hold it"),
            Self::Path { path, why } => {
                write!(f, "`{}` is not a path of Urd's: {why}", text(path))
            }
            Self::NoSource(path) => write!(f, "`{}` is not in the tree", text(path)),
            Self::Notes => f.write_str("a note: Urd keeps no notes"),
            Self::TooLarge { size } => write!(
                f,
                "a content of {size} bytes, more than a content may have, {}",
                urd_engine::MAX_CALL_BYTES
            ),
            Self::TooManyMarks { limit } => write!(f, "more than {limit} marks"),
            Self::Signatures(algorithm) => write!(
                f,
                "a second signature of {}: git keeps one",
                algorithm.name()
            ),
            Self::Time { line } => {
                write!(f, "the time of `{}` does not fit Urd's fields", text(line))
            }
            Self::OriginalId { len } => write!(
                f,
                "an `original-oid` of {len} bytes, more than an id of a source may have, {}",
                SourceId::MAX_LEN
            ),
            Self::MapConflict { id, mapped, made } => write!(
                f,
                "the original id {id} is mapped to {mapped}, and the stream makes {made} of \
                 it: it is not the stream imported under the source before"
            ),
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        match self {
            Self::Configuration { source, recorded } => write!(
                f,
                "the source {source} was imported with another configuration (its hash is \
                 {recorded}): nothing was written"
            ),
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::NoSuchReference { kind, name } => write!(
                f,
                "the stream has no {kind} {}: the history is imported, and no ref or tag made",
                shown(name)
            ),
            Self::NoName { kind, name } => write!(
                f,
                "the {kind} {} has no name Urd can take: the history is imported, and no ref \
                 or tag made",
                shown(name)
            ),
            Self::SameName { kind, name } => write!(f, "two {kind}es are named {name}"),
            Self::Repository { doing, error } => write!(f, "{doing}: {error}"),
            Self::Barrier(error) => write!(f, "making what was written durable: {error}"),
            Self::Stopped(why) => write!(f, "a task of the import stopped: {why}"),
        }
    }
}

impl StdError for StreamError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Refused(Refusal {
                problem: Problem::Read(error),
                ..
            }) => Some(error),
            Self::Repository { error, .. } => Some(error),
            Self::Barrier(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Why a stage of the import ended without its work done.
#[derive(Debug)]
pub(crate) enum Stop {
    /// It failed.
    Failed(StreamError),
    /// A stage next to it stopped: the failure that stopped that one is the cause.
    Aborted,
}

impl From<StreamError> for Stop {
    fn from(error: StreamError) -> Self {
        Self::Failed(error)
    }
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::Failed(StreamError::Refused(refusal))
    }
}

/// A failure of a call of the repository while `doing`.
pub(crate) fn repository(doing: &'static str) -> impl FnOnce(urd_engine::Error) -> Stop {
    move |error| Stop::Failed(StreamError::Repository { doing, error })
}

/// The hash of the configuration an import of a stream declares its source with: the BLAKE3
/// hash of the canonical CBOR map `{0: "stream"}`, so that a source of git and one of a
/// stream are never the same.
pub fn configuration() -> Hash {
    let bytes =
        cbor::encode(&Value::Map(vec![(0, Value::Text("stream".to_owned()))])).unwrap_or_default();
    Hash::of(Domain::Content, &bytes)
}

/// The capacity of the queues between the stages, in chunks of the stream.
const QUEUED: usize = 2;

/// Imports the stream `input` into `api`, as `import` says, `barrier` making what is written
/// durable at the end of each batch and after the references; reads the stream on `env`'s
/// blocking threads. See the [module documentation](self).
///
/// It must run inside a tokio runtime: it spawns its stages as tasks.
///
/// # Errors
///
/// - [`StreamError::Configuration`] if the source is declared with another configuration,
///   before anything is written;
/// - [`StreamError::Refused`] for what the stream says that Urd can't take, with its line;
/// - [`StreamError::NoSuchReference`], [`StreamError::NoName`] and
///   [`StreamError::SameName`] for a branch or a tag given by name that can't be made, once
///   the history is imported and before any ref or tag is;
/// - [`StreamError::Repository`] if a call of `api` fails, [`StreamError::Barrier`] if
///   `barrier` does, [`StreamError::Stopped`] if a task of the import panics.
pub async fn import_stream<E, R, A, B>(
    env: &E,
    input: R,
    api: &A,
    barrier: B,
    import: StreamImport,
) -> Result<StreamReport, StreamError>
where
    E: Env,
    R: BufRead + Send + 'static,
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    let start = Instant::now();
    let batch = import.batch.clamp(1, MAX_ENTRIES);
    match api.declare_source(&import.source, configuration()).await {
        Ok(()) => {}
        Err(urd_engine::Error::Refused(EngineRefusal::SourceDeclared { recorded, .. })) => {
            return Err(StreamError::Configuration {
                source: import.source,
                recorded,
            });
        }
        Err(error) => {
            return Err(StreamError::Repository {
                doing: "declaring the source",
                error,
            });
        }
    }
    let shared = Arc::new(shared::Shared::new(batch, start, import.progress.clone()));
    let barrier = Arc::new(barrier);
    let parser = parse::Parser::new(
        input,
        parse::Honoured {
            import_marks: import.importing_marks,
            export_marks: import.exporting_marks,
        },
    );
    let ended = run(env, parser, api, &import, batch, &barrier, &shared).await?;

    let refs_start = Instant::now();
    let (refs, tags, unnamed) = refs::references(api, &import, ended.refs).await?;
    let barrier_start = Instant::now();
    barrier.barrier().await.map_err(StreamError::Barrier)?;
    // It made the last batch's map durable.
    shared.end_durable();
    let mut report = shared.report();
    report.stages.barriers.add(barrier_start.elapsed(), 1, 0);
    report.stages.refs.add(
        barrier_start.duration_since(refs_start),
        (refs.len() + tags.len()) as u64,
        0,
    );
    report.refs = refs;
    report.tags = tags;
    report.unnamed = unnamed;
    report.marks = ended.marks;
    report.stages.total = start.elapsed();
    Ok(report)
}

/// Runs the stages, from the reading of the stream to the finish of its last batch, each a
/// task, joined by bounded queues; gives what the conversion ended with, or the first
/// failure, once every stage ended.
async fn run<E, R, A, B>(
    env: &E,
    parser: parse::Parser<R>,
    api: &A,
    import: &StreamImport,
    batch: usize,
    barrier: &Arc<B>,
    shared: &Arc<shared::Shared>,
) -> Result<make::Ended, StreamError>
where
    E: Env,
    R: BufRead + Send + 'static,
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    let (parsed, to_store) = mpsc::channel(QUEUED);
    let (stored, to_make) = mpsc::channel(QUEUED);
    let (made, to_finish) = mpsc::channel(1);
    let mut stages: JoinSet<Result<Option<make::Ended>, Stop>> = JoinSet::new();
    stages.spawn(nothing(parse::parsing(
        env.clone(),
        parser,
        parsed,
        Arc::clone(shared),
    )));
    stages.spawn(nothing(contents::contents(
        api.clone(),
        to_store,
        stored,
        Arc::clone(shared),
    )));
    let maker = make::Make::new(api.clone(), import, batch, Arc::clone(shared));
    stages.spawn(async move { maker.run(to_make, made).await.map(Some) });
    stages.spawn(nothing(finish::finish(
        api.clone(),
        import.source.clone(),
        Arc::clone(barrier),
        to_finish,
        Arc::clone(shared),
    )));
    let mut failed: Option<StreamError> = None;
    let mut aborted = false;
    let mut ended = None;
    while let Some(joined) = stages.join_next().await {
        let error = match joined {
            Ok(Ok(Some(end))) => {
                ended = Some(end);
                continue;
            }
            Ok(Ok(None)) => continue,
            Ok(Err(Stop::Aborted)) => {
                aborted = true;
                continue;
            }
            Ok(Err(Stop::Failed(error))) => error,
            Err(error) if error.is_cancelled() => continue,
            Err(error) => StreamError::Stopped(error.to_string()),
        };
        if failed.is_none() {
            failed = Some(error);
            stages.abort_all();
        }
    }
    if let Some(error) = failed {
        return Err(error);
    }
    let Some(ended) = ended.filter(|_| !aborted) else {
        return Err(StreamError::Stopped(
            "a stage stopped with no failure to say why".to_owned(),
        ));
    };

    Ok(ended)
}

/// A stage that gives nothing at its end, as one that may.
async fn nothing(
    stage: impl Future<Output = Result<(), Stop>>,
) -> Result<Option<make::Ended>, Stop> {
    stage.await.map(|()| None)
}

/// The id of the source an `original-oid` gives: the bytes 40 or 64 hexadecimal digits
/// spell, else the text as it is.
///
/// # Errors
///
/// [`Problem::OriginalId`] if it is longer than an id of a source may be.
pub(crate) fn source_id(text: &[u8]) -> Result<SourceId, Problem> {
    let hex = (text.len() == 40 || text.len() == 64) && text.iter().all(u8::is_ascii_hexdigit);
    let bytes = if hex {
        text.chunks(2)
            .map(|pair| {
                let digit = |b: u8| match b {
                    b'0'..=b'9' => b - b'0',
                    b'a'..=b'f' => b - b'a' + 10,
                    _ => b - b'A' + 10,
                };
                digit(pair[0]) << 4 | digit(pair[1])
            })
            .collect()
    } else {
        text.to_vec()
    };
    let len = bytes.len();
    SourceId::new(bytes).map_err(|_| Problem::OriginalId { len })
}
