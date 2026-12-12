//! A git commit as a changeset, and the way back.
//!
//! An import records each git commit as one changeset. [`changeset`] makes it from the
//! commit, the changesets of its parents, and the [changes](crate::changes) of its tree
//! against its first parent's; [`convert`] reads those changes first. [`git_commit`] gives
//! the bytes of the git commit back from the changeset, so that an export gives **the same
//! commit id**, and an import is proved by ids both ways.
//!
//! The conversion is **deterministic**: the same commit, with the same parents' changesets
//! and the same [configuration](crate::config), always gives the same changeset, so the
//! same id. It reads nothing but the trees, and keeps no state between commits.
//!
//! # The changeset
//!
//! - **`parents`**: the parents' changesets, in the commit's order. A parent named twice
//!   (git reads such a commit) is kept once, at its first place.
//! - **`author`**, **`author_time`**: the author's name and email, read as UTF-8, bytes that
//!   are not replaced by U+FFFD; the time, git's seconds times 1,000, and the zone's offset
//!   in minutes, as git reads it.
//! - **`committer`**, **`commit_time`**: absent when git's committer line is the author
//!   line, byte for byte; both set otherwise.
//! - **`message`**: the message, read as UTF-8 as a name is.
//! - **`file_changes`**: the [`Change::File`]s, built with
//!   [`FileChangesBuilder`]: inline when they fit, else a sharded list whose nodes go to
//!   the sink given, as they are made. A content's id and size are asked of a function
//!   given, by the blob's id: the import answers from the store's alias of a git blob id,
//!   or by uploading the blob.
//! - No change id (git has none), no provenance, no signature.
//!
//! # What `extra` keeps
//!
//! Keys under `import.git.`, each value a canonical CBOR item, each present only when it
//! is needed, except the first:
//!
//! | Key | Value | Present |
//! |---|---|---|
//! | [`SHA1`] | bytes: the 20 of the commit's id | always |
//! | [`HEADERS`] | bytes: the headers after `committer` as written, each with its newline, continuation lines included | when there are any |
//! | [`AUTHOR`] | bytes: the author's line as written, after `author ` | when the line written from the fields is other bytes |
//! | [`COMMITTER`] | bytes: the committer's line as written | when the committer is set, and its line written from the fields is other bytes |
//! | [`MESSAGE`] | bytes: the message | when it is not UTF-8 |
//! | [`OUTSIDE`] | array: the [`Change::Outside`]s, below | when there are any |
//! | [`MODES`] | array: the [`Change::Mode`]s, below | when there are any |
//! | [`RAW`] | bytes: the whole commit | when the keys above and the fields can't give it back |
//!
//! `outside` holds `{0: path, 1: mode, 2: id}` for an entry put, `{0: path}` for one
//! removed: the path's bytes, the mode's text as git wrote it, the 20 bytes of the id.
//! `modes` holds `{0: path, 1: mode}` for a mode put, `{0: path}` for one removed: the
//! path and the mode as text. Both are changes against the first parent, sorted by path in
//! Urd's order of paths (a path's bytes compared with `/` read as 0), each path once.
//!
//! **`raw`** is the last resort. Once the other keys are made, the commit is written back
//! from the changeset as [`git_commit`] writes it: if that does not give its bytes, the
//! commit is kept whole in `raw`, and the keys it makes needless (`headers`, `author`,
//! `committer`, `message`) are left out. That is so for a commit whose first block of
//! headers (`tree`, `parent`s, `author`, `committer`) is out of order, short, or repeats
//! one of them; that writes an id in upper case, names a parent twice, or has no message
//! at all (not even an empty one); or that lacks a person's line. A header of the first
//! block that comes again after the committer is, for git, a header like any other there:
//! `headers` gives it back, and the whole commit is not needed.
//!
//! A committer whose line is missing is absent from the changeset, as there is nothing to
//! set; an author whose line is missing is an empty name and email at the time 0. Both
//! commits are kept whole.
//!
//! # What fails, and what keeps going
//!
//! By default, what can't be made exact fails the conversion, naming the commit: a name
//! Urd can't hold, a tree git calls broken (see [`changes`](crate::changes)), and a time
//! or a zone that does not fit Urd's fields (a time more than about 292 million years from
//! 1970, a zone of more than 546 hours). With the configuration that keeps going, the name
//! is kept outside Urd's tree, the broken tree is converted as well as it can be and listed
//! in [`Converted::broken`] (the commit can't be verified by its tree's id), and the time
//! takes the nearest value Urd's field holds, the line being kept in `author` or
//! `committer`.
//!
//! [`Change::File`]: crate::changes::Change::File
//! [`Change::Outside`]: crate::changes::Change::Outside
//! [`Change::Mode`]: crate::changes::Change::Mode
//! [`FileChangesBuilder`]: urd_types::changeset::FileChangesBuilder

use std::cmp::Ordering;
use std::fmt;

use urd_git::commit::Commit;
use urd_git::headed::Header;
use urd_git::oid::Oid;
use urd_types::cbor::{self, Value};
use urd_types::changeset::{
    BuiltFileChanges, Changeset, FileChange, FileChangesBuilder, Person, Timestamp,
};
use urd_types::id::{ChangesetId, ContentId, PatchId};
use urd_types::path::RepoPath;
use urd_types::shard::{BuildError, NewObject};

use crate::changes::{Broken, Change, ChangesError, Outside, Trees};
use crate::config::Config;
use crate::source::ObjectReader;

/// The key of the commit's id.
pub const SHA1: &str = "import.git.sha1";
/// The key of the headers after `committer`.
pub const HEADERS: &str = "import.git.headers";
/// The key of the author's line.
pub const AUTHOR: &str = "import.git.author";
/// The key of the committer's line.
pub const COMMITTER: &str = "import.git.committer";
/// The key of a message that is not UTF-8.
pub const MESSAGE: &str = "import.git.message";
/// The key of the changes of the entries kept outside Urd's tree.
pub const OUTSIDE: &str = "import.git.outside";
/// The key of the changes of the modes written otherwise than canonically.
pub const MODES: &str = "import.git.modes";
/// The key of the whole commit; in a tag's annotation, of the whole tag.
pub const RAW: &str = "import.git.raw";
/// The key, in a tag's annotation, of the tags a tag of a tag names in turn.
pub const INNER: &str = "import.git.inner";

/// A commit converted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// The changeset.
    pub changeset: Changeset,
    /// Its patch id, as its file changes were built.
    pub patch_id: PatchId,
    /// The broken trees met in the commit's tree, with the configuration that keeps going:
    /// if there are any, the commit can't be verified by its tree's id. Always empty by
    /// default, where a broken tree fails.
    pub broken: Vec<Broken>,
}

/// A parent of a commit, converted already.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Parent {
    /// The changeset it became.
    pub changeset: ChangesetId,
    /// The id of its tree.
    pub tree: Oid,
}

/// A person of a commit, or of a tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// The author.
    Author,
    /// The committer.
    Committer,
    /// The tagger of a tag.
    Tagger,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Author => "author",
            Self::Committer => "committer",
            Self::Tagger => "tagger",
        })
    }
}

/// Why a commit could not be converted: the commit, and what went wrong.
#[derive(Debug)]
pub struct ConvertError {
    /// The commit.
    pub commit: Oid,
    /// What went wrong.
    pub kind: ConvertErrorKind,
}

/// What went wrong in the conversion of a commit.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConvertErrorKind {
    /// The changes of its tree could not be given.
    Changes(ChangesError),
    /// It names no tree: git can't read it.
    NoTree,
    /// Not one changeset per parent was given.
    Parents {
        /// The changesets given.
        given: usize,
        /// The parents of the commit.
        needed: usize,
    },
    /// A time or a zone that does not fit Urd's fields, by default.
    Time {
        /// Whose.
        role: Role,
        /// The line, as written.
        line: Vec<u8>,
    },
    /// The id and size of a content could not be found.
    Content {
        /// The blob.
        id: Oid,
        /// Why.
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The file changes break a rule of changesets, or can't be built.
    FileChanges(BuildError),
    /// An entry kept outside Urd's tree, or a mode, given out of the order of paths, or
    /// twice.
    Order {
        /// Its path.
        path: Vec<u8>,
    },
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "commit {}: {}", self.commit, self.kind)
    }
}

impl fmt::Display for ConvertErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changes(error) => write!(f, "{error}"),
            Self::NoTree => f.write_str("it names no tree"),
            Self::Parents { given, needed } => {
                write!(f, "{given} changesets given for {needed} parents")
            }
            Self::Time { role, line } => write!(
                f,
                "the time of the {role} does not fit: `{}`",
                line.escape_ascii()
            ),
            Self::Content { id, error } => write!(f, "the content of the blob {id}: {error}"),
            Self::FileChanges(error) => write!(f, "{error}"),
            Self::Order { path } => write!(
                f,
                "`{}` is given out of the order of paths",
                path.escape_ascii()
            ),
        }
    }
}

impl std::error::Error for ConvertError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ConvertErrorKind::Changes(error) => Some(error),
            ConvertErrorKind::Content { error, .. } => Some(error.as_ref()),
            ConvertErrorKind::FileChanges(error) => Some(error),
            _ => None,
        }
    }
}

/// Why the git commit of a changeset can't be written.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GitCommitError {
    /// A key of `extra` does not hold what it should.
    Key(&'static str),
    /// A person can't be written as git writes one: a name or an email that holds `<`,
    /// `>`, a newline or a NUL, a name that ends with white space, or a zone of more than
    /// 99 hours and 59 minutes.
    Person(Role),
}

impl fmt::Display for GitCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(key) => write!(f, "the value of `{key}` does not read"),
            Self::Person(role) => write!(f, "the {role} can't be written as git writes one"),
        }
    }
}

impl std::error::Error for GitCommitError {}

/// Converts the commit `commit`, whose id is `id` and whose parents are `parents`, in its
/// order: reads the changes of its tree against its first parent's (against nothing for a
/// root) with `reader`, from `trees` where they hold them (see
/// [`changes`](crate::changes::changes)), then makes the changeset as [`changeset`] does.
///
/// # Errors
///
/// [`ConvertErrorKind::NoTree`] if the commit names no tree; otherwise as [`changeset`].
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what a commit becomes"
)]
pub fn convert<R, F, E, S>(
    reader: &mut R,
    trees: &mut Trees,
    commit: &Commit<'_>,
    id: Oid,
    parents: &[Parent],
    content: F,
    sink: S,
    config: Config,
) -> Result<Converted, ConvertError>
where
    R: ObjectReader,
    F: FnMut(Oid) -> Result<(ContentId, u64), E>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
    S: FnMut(NewObject),
{
    let Some(tree) = commit.tree() else {
        return Err(ConvertError {
            commit: id,
            kind: ConvertErrorKind::NoTree,
        });
    };
    let first = parents.first().map(|parent| parent.tree);
    let changes = crate::changes::changes(reader, trees, first, tree, config);
    let parents: Vec<ChangesetId> = parents.iter().map(|parent| parent.changeset).collect();
    changeset(commit, id, &parents, changes, content, sink, config)
}

/// The changeset of the commit `commit`, whose id is `id` (as the reader gave it, which
/// checked it), whose parents became the changesets `parents`, in order, and whose tree
/// changed from its first parent's by `changes`. See the [module documentation](self).
///
/// `content` gives the id and the size of the content of a blob, by the blob's id; `sink`
/// takes the nodes of a sharded list of file changes as they are made, the top one last.
///
/// # Errors
///
/// A [`ConvertError`] naming the commit: [`ConvertErrorKind::Parents`] if `parents` does not
/// hold one changeset per parent of the commit; [`ConvertErrorKind::Changes`] for an error
/// of `changes`; [`ConvertErrorKind::Time`] by default for a time that does not fit;
/// [`ConvertErrorKind::Content`] if `content` fails; [`ConvertErrorKind::FileChanges`] or
/// [`ConvertErrorKind::Order`] if the changes are not as [`changes`](crate::changes)
/// gives them.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what a commit becomes"
)]
pub fn changeset<I, F, E, S>(
    commit: &Commit<'_>,
    id: Oid,
    parents: &[ChangesetId],
    changes: I,
    content: F,
    sink: S,
    config: Config,
) -> Result<Converted, ConvertError>
where
    I: IntoIterator<Item = Result<Change, ChangesError>>,
    F: FnMut(Oid) -> Result<(ContentId, u64), E>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
    S: FnMut(NewObject),
{
    let fail = |kind| ConvertError { commit: id, kind };
    let (kept, kept_commits) = kept_parents(commit, parents).map_err(fail)?;
    let people = People::of(commit);
    let mut changeset = people.changeset(config).map_err(fail)?;
    changeset.parents.clone_from(&kept);
    let message = commit.message().unwrap_or_default();
    changeset.message = String::from_utf8_lossy(message).into_owned();

    let builder = FileChangesBuilder::new(&kept, sink);
    let taken = take(changes, content, builder).map_err(fail)?;
    changeset.file_changes = taken.built.file_changes;

    // What `extra` keeps.
    let extra = &mut changeset.extra;
    extra.insert(SHA1.to_owned(), encode_bytes(id.as_bytes()));
    let rest = commit.rest();
    if !rest.is_empty() {
        let mut bytes = Vec::new();
        for header in rest {
            bytes.extend_from_slice(header.name());
            bytes.push(b' ');
            bytes.extend_from_slice(header.text());
            bytes.push(b'\n');
        }
        extra.insert(HEADERS.to_owned(), encode_bytes(&bytes));
    }
    if let Some(line) = people.author
        && written(&changeset.author, changeset.author_time).as_deref() != Some(line)
    {
        extra.insert(AUTHOR.to_owned(), encode_bytes(line));
    }
    if let (Some(line), Some(committer), Some(time)) = (
        people.committer,
        &changeset.committer,
        changeset.commit_time,
    ) && written(committer, time).as_deref() != Some(line)
    {
        extra.insert(COMMITTER.to_owned(), encode_bytes(line));
    }
    if std::str::from_utf8(message).is_err() {
        extra.insert(MESSAGE.to_owned(), encode_bytes(message));
    }
    if !taken.outside.is_empty() {
        extra.insert(OUTSIDE.to_owned(), encode(&Value::Array(taken.outside)));
    }
    if !taken.modes.is_empty() {
        extra.insert(MODES.to_owned(), encode(&Value::Array(taken.modes)));
    }

    // The last resort: what the fields and the keys can't give back is kept whole.
    let bytes = commit.to_bytes();
    let exact = commit.tree().is_some_and(|tree| {
        git_commit(&changeset, tree, &kept_commits).is_ok_and(|back| back == bytes)
    });
    if !exact {
        let extra = &mut changeset.extra;
        for key in [HEADERS, AUTHOR, COMMITTER, MESSAGE] {
            extra.remove(key);
        }
        extra.insert(RAW.to_owned(), encode_bytes(&bytes));
    }
    Ok(Converted {
        changeset,
        patch_id: taken.built.patch_id,
        broken: taken.broken,
    })
}

/// The parents of `commit` as a changeset has them, and their commits: `parents`, one per
/// parent of the commit, with a parent named twice kept once, at its first place.
fn kept_parents(
    commit: &Commit<'_>,
    parents: &[ChangesetId],
) -> Result<(Vec<ChangesetId>, Vec<Oid>), ConvertErrorKind> {
    let commits = commit.parents();
    if parents.len() != commits.len() {
        return Err(ConvertErrorKind::Parents {
            given: parents.len(),
            needed: commits.len(),
        });
    }
    let mut kept: Vec<ChangesetId> = Vec::with_capacity(parents.len());
    let mut kept_commits: Vec<Oid> = Vec::with_capacity(parents.len());
    for (&parent, &commit) in parents.iter().zip(commits) {
        if !kept.contains(&parent) {
            kept.push(parent);
            kept_commits.push(commit);
        }
    }
    Ok((kept, kept_commits))
}

/// The lines of the people of a commit, from its first block of headers, where git reads
/// them: `None` where the block does not hold one.
pub(crate) struct People<'c> {
    pub(crate) author: Option<&'c [u8]>,
    pub(crate) committer: Option<&'c [u8]>,
}

impl<'c> People<'c> {
    pub(crate) fn of(commit: &'c Commit<'_>) -> Self {
        let headers = commit.headers();
        let block = usize::from(commit.tree().is_some()) + commit.parents().len();
        let author = commit
            .tree()
            .and(headers.get(block))
            .filter(|header| header.name() == b"author")
            .map(Header::text);
        let committer = author
            .and(headers.get(block + 1))
            .filter(|header| header.name() == b"committer")
            .map(Header::text);
        Self { author, committer }
    }

    /// A changeset of these people and nothing else: the committer and its time are set
    /// only if its line is not the author's.
    fn changeset(&self, config: Config) -> Result<Changeset, ConvertErrorKind> {
        let (author, author_time) = match self.author {
            Some(line) => person(line, Role::Author, config)?,
            None => (
                no_one(),
                Timestamp {
                    millis: 0,
                    offset_minutes: 0,
                },
            ),
        };
        let mut changeset = Changeset::new(author, author_time);
        if let Some(line) = self.committer
            && Some(line) != self.author
        {
            let (committer, commit_time) = person(line, Role::Committer, config)?;
            changeset.committer = Some(committer);
            changeset.commit_time = Some(commit_time);
        }
        Ok(changeset)
    }
}

/// The changes of a tree, taken: the file changes built, the items of [`OUTSIDE`] and
/// [`MODES`], and what was broken.
struct Taken {
    built: BuiltFileChanges,
    outside: Vec<Value>,
    modes: Vec<Value>,
    broken: Vec<Broken>,
}

/// Takes `changes`: each file to `builder`, its content from `content`, each entry kept
/// outside and each mode as an item, each broken tree as it is.
fn take<I, F, E, S>(
    changes: I,
    mut content: F,
    mut builder: FileChangesBuilder<S>,
) -> Result<Taken, ConvertErrorKind>
where
    I: IntoIterator<Item = Result<Change, ChangesError>>,
    F: FnMut(Oid) -> Result<(ContentId, u64), E>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
    S: FnMut(NewObject),
{
    let mut outside: Vec<Value> = Vec::new();
    let mut last_outside: Option<Vec<u8>> = None;
    let mut modes: Vec<Value> = Vec::new();
    let mut last_mode: Option<RepoPath> = None;
    let mut broken = Vec::new();
    for change in changes {
        match change.map_err(ConvertErrorKind::Changes)? {
            Change::File { path, new, .. } => {
                let change = match new {
                    Some(blob) => {
                        let (content, size) =
                            content(blob.id).map_err(|error| ConvertErrorKind::Content {
                                id: blob.id,
                                error: error.into(),
                            })?;
                        FileChange::Change {
                            content,
                            size,
                            kind: blob.kind,
                            copy_from: None,
                        }
                    }
                    None => FileChange::Delete,
                };
                builder
                    .push(path, change)
                    .map_err(ConvertErrorKind::FileChanges)?;
            }
            Change::Outside { path, now } => {
                if last_outside
                    .as_deref()
                    .is_some_and(|last| order(last, &path) != Ordering::Less)
                {
                    return Err(ConvertErrorKind::Order { path });
                }
                outside.push(outside_value(&path, now));
                last_outside = Some(path);
            }
            Change::Mode { path, now } => {
                if last_mode.as_ref().is_some_and(|last| *last >= path) {
                    let path = path.as_str().as_bytes().to_vec();
                    return Err(ConvertErrorKind::Order { path });
                }
                modes.push(mode_value(&path, now));
                last_mode = Some(path);
            }
            Change::Broken(found) => broken.push(found),
        }
    }
    let built = builder.finish().map_err(ConvertErrorKind::FileChanges)?;
    Ok(Taken {
        built,
        outside,
        modes,
        broken,
    })
}

/// A person whose line is missing: no name, no email.
fn no_one() -> Person {
    Person {
        name: String::new(),
        email: String::new(),
    }
}

/// The person and the time of the line `line`, of `role`, read as git reads it. A time or a
/// zone that does not fit Urd's fields fails, or with the configuration that keeps going,
/// takes the nearest value.
pub(crate) fn person(
    line: &[u8],
    role: Role,
    config: Config,
) -> Result<(Person, Timestamp), ConvertErrorKind> {
    let parts = Parts::read(line);
    let millis = parts.seconds.saturating_mul(1000);
    let fitted = i64::try_from(millis)
        .ok()
        .zip(i16::try_from(parts.minutes).ok());
    let time = match fitted {
        Some((millis, offset_minutes)) => Timestamp {
            millis,
            offset_minutes,
        },
        None if config.keep_going => Timestamp {
            millis: clamp(millis),
            offset_minutes: clamp(parts.minutes),
        },
        None => {
            return Err(ConvertErrorKind::Time {
                role,
                line: line.to_vec(),
            });
        }
    };
    let person = Person {
        name: String::from_utf8_lossy(parts.name).into_owned(),
        email: String::from_utf8_lossy(parts.email).into_owned(),
    };
    Ok((person, time))
}

/// `value`, or the nearest value of `T`.
fn clamp<T: TryFrom<i128> + Bounded>(value: i128) -> T {
    T::try_from(value).unwrap_or(if value < 0 { T::MIN } else { T::MAX })
}

/// The smallest and the largest values of an integer.
trait Bounded {
    const MIN: Self;
    const MAX: Self;
}

impl Bounded for i64 {
    const MIN: Self = i64::MIN;
    const MAX: Self = i64::MAX;
}

impl Bounded for i16 {
    const MIN: Self = i16::MIN;
    const MAX: Self = i16::MAX;
}

/// The parts of the line of a person, as git reads them.
struct Parts<'a> {
    name: &'a [u8],
    email: &'a [u8],
    /// The seconds; 0 if there are none.
    seconds: i128,
    /// The zone's offset in minutes east; 0 if there is none.
    minutes: i128,
}

impl<'a> Parts<'a> {
    /// Reads a line as git does: the name up to the first `<`, without the white space
    /// before it; the email up to the first `>` after it; after the last `>`, the seconds
    /// and the zone, if there are any. The numbers are those `urd-git` reads, where it
    /// reads the line.
    fn read(line: &'a [u8]) -> Self {
        let lt = line.iter().position(|&b| b == b'<');
        let name_end = lt.unwrap_or(line.len());
        let name = line[..name_end].trim_ascii_end();
        let after = lt.map_or(&line[line.len()..], |lt| &line[lt + 1..]);
        let email = after
            .iter()
            .position(|&b| b == b'>')
            .map_or(after, |gt| &after[..gt]);
        let (seconds, minutes) = if let Ok(person) = urd_git::person::Person::parse(line) {
            (
                i128::from(person.seconds()),
                i128::from(person.minutes_east()),
            )
        } else {
            Self::time(line)
        };
        Self {
            name,
            email,
            seconds,
            minutes,
        }
    }

    /// The seconds and the zone's minutes of a line that `urd-git` does not read: after its
    /// last `>`, the seconds, a `-` or not then digits, and the zone, a sign then digits,
    /// each after white space; 0 for what is not there.
    fn time(line: &[u8]) -> (i128, i128) {
        let rest = line
            .iter()
            .rposition(|&b| b == b'>')
            .map_or(&line[line.len()..], |gt| &line[gt + 1..]);
        let rest = rest.trim_ascii_start();
        let (seconds, rest) = match rest.split_first() {
            Some((b'-', digits)) => {
                let (seconds, rest) = number(digits);
                (-seconds, rest)
            }
            _ => number(rest),
        };
        let rest = rest.trim_ascii_start();
        let minutes = match rest.split_first() {
            Some((&sign @ (b'+' | b'-'), digits)) => {
                let (zone, _) = number(digits);
                let minutes = (zone / 100).saturating_mul(60).saturating_add(zone % 100);
                if sign == b'-' { -minutes } else { minutes }
            }
            _ => 0,
        };
        (seconds, minutes)
    }
}

/// The number of the digits that `bytes` start with, 0 if there are none, and what follows
/// them. A number too large for any field is given as a value too large for any.
fn number(bytes: &[u8]) -> (i128, &[u8]) {
    let len = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    let value = bytes[..len].iter().fold(0i128, |value, &digit| {
        value
            .saturating_mul(10)
            .saturating_add(i128::from(digit - b'0'))
    });
    (value, &bytes[len..])
}

/// The line git would write for `person` at `time`, if it can write one.
pub(crate) fn written(person: &Person, time: Timestamp) -> Option<Vec<u8>> {
    urd_git::person::Person::new(
        person.name.as_bytes(),
        person.email.as_bytes(),
        time.millis.div_euclid(1000),
        i32::from(time.offset_minutes),
    )
    .ok()
    .map(|person| person.as_bytes().to_vec())
}

/// Urd's order of paths, on their bytes: `/` read as 0.
fn order(a: &[u8], b: &[u8]) -> Ordering {
    let key = |&b: &u8| if b == b'/' { 0 } else { b };
    a.iter().map(key).cmp(b.iter().map(key))
}

/// An item of [`OUTSIDE`].
pub(crate) fn outside_value(path: &[u8], now: Option<Outside>) -> Value {
    let mut fields = vec![(0, Value::Bytes(path.to_vec()))];
    if let Some(now) = now {
        fields.push((1, Value::Text(now.mode)));
        fields.push((2, Value::Bytes(now.id.as_bytes().to_vec())));
    }
    Value::Map(fields)
}

/// An item of [`MODES`].
fn mode_value(path: &RepoPath, now: Option<String>) -> Value {
    let mut fields = vec![(0, Value::Text(path.as_str().to_owned()))];
    if let Some(mode) = now {
        fields.push((1, Value::Text(mode)));
    }
    Value::Map(fields)
}

/// The canonical CBOR of `value`, whose maps have their keys in order and which nests
/// three deep at most, so that it always encodes.
pub(crate) fn encode(value: &Value) -> Vec<u8> {
    cbor::encode(value).unwrap_or_default()
}

/// The canonical CBOR of the byte string `bytes`.
pub(crate) fn encode_bytes(bytes: &[u8]) -> Vec<u8> {
    encode(&Value::Bytes(bytes.to_vec()))
}

/// The byte string the key `key` of `changeset`'s `extra` holds, if it is there.
fn key_bytes(changeset: &Changeset, key: &'static str) -> Result<Option<Vec<u8>>, GitCommitError> {
    changeset
        .extra
        .get(key)
        .map(|value| match cbor::decode(value) {
            Ok(Value::Bytes(bytes)) => Ok(bytes),
            _ => Err(GitCommitError::Key(key)),
        })
        .transpose()
}

/// The bytes of the git commit that `changeset` stands for, whose tree is `tree` and whose
/// parents are the commits `parents`, in order. See the [module documentation](self).
///
/// With [`RAW`], its bytes. Otherwise the commit is written as git writes one: the tree,
/// the parents, the author and the committer from their keys or else from the fields (the
/// author for a committer that is absent), the headers of [`HEADERS`], an empty line, and
/// the message of [`MESSAGE`] or else the field.
///
/// # Errors
///
/// [`GitCommitError::Key`] if a key does not hold a byte string; [`GitCommitError::Person`]
/// if a person written from the fields is not one git writes.
pub fn git_commit(
    changeset: &Changeset,
    tree: Oid,
    parents: &[Oid],
) -> Result<Vec<u8>, GitCommitError> {
    if let Some(raw) = key_bytes(changeset, RAW)? {
        return Ok(raw);
    }
    let author = author_line(changeset)?;
    let committer = committer_line(changeset, &author)?;
    let headers = key_bytes(changeset, HEADERS)?.unwrap_or_default();
    let message = message_bytes(changeset)?;
    let mut out = Vec::with_capacity(
        (1 + parents.len()) * 48 + author.len() + committer.len() + headers.len() + message.len(),
    );
    out.extend_from_slice(format!("tree {tree}\n").as_bytes());
    for parent in parents {
        out.extend_from_slice(format!("parent {parent}\n").as_bytes());
    }
    out.extend_from_slice(b"author ");
    out.extend_from_slice(&author);
    out.extend_from_slice(b"\ncommitter ");
    out.extend_from_slice(&committer);
    out.push(b'\n');
    out.extend_from_slice(&headers);
    out.push(b'\n');
    out.extend_from_slice(&message);
    Ok(out)
}

/// The author's line of the commit `changeset` stands for, as [`git_commit`] writes it:
/// from [`AUTHOR`], else from the fields.
pub(crate) fn author_line(changeset: &Changeset) -> Result<Vec<u8>, GitCommitError> {
    match key_bytes(changeset, AUTHOR)? {
        Some(line) => Ok(line),
        None => written(&changeset.author, changeset.author_time)
            .ok_or(GitCommitError::Person(Role::Author)),
    }
}

/// The committer's line of the commit `changeset` stands for, as [`git_commit`] writes
/// it, `author` being the author's: from [`COMMITTER`], else the author's line when the
/// changeset has no committer, else from the fields.
pub(crate) fn committer_line(
    changeset: &Changeset,
    author: &[u8],
) -> Result<Vec<u8>, GitCommitError> {
    match key_bytes(changeset, COMMITTER)? {
        Some(line) => Ok(line),
        None if changeset.committer.is_none() && changeset.commit_time.is_none() => {
            Ok(author.to_vec())
        }
        None => written(
            changeset.committer.as_ref().unwrap_or(&changeset.author),
            changeset.commit_time.unwrap_or(changeset.author_time),
        )
        .ok_or(GitCommitError::Person(Role::Committer)),
    }
}

/// The message's bytes of the commit `changeset` stands for: from [`MESSAGE`], else the
/// field.
pub(crate) fn message_bytes(changeset: &Changeset) -> Result<Vec<u8>, GitCommitError> {
    Ok(match key_bytes(changeset, MESSAGE)? {
        Some(message) => message,
        None => changeset.message.as_bytes().to_vec(),
    })
}

/// The headers after `committer` of the commit `changeset` stands for, as written: from
/// [`HEADERS`]; empty when there are none.
pub(crate) fn header_bytes(changeset: &Changeset) -> Result<Vec<u8>, GitCommitError> {
    Ok(key_bytes(changeset, HEADERS)?.unwrap_or_default())
}

/// The whole commit [`RAW`] keeps, if it is kept.
pub(crate) fn raw_bytes(changeset: &Changeset) -> Result<Option<Vec<u8>>, GitCommitError> {
    key_bytes(changeset, RAW)
}

/// Why the annotation of a tag can't be made.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TagError {
    /// No tag was given.
    Empty,
    /// A tag does not read as one.
    Unreadable {
        /// The tag.
        tag: Oid,
    },
    /// The tagger's time or zone does not fit Urd's fields, by default.
    Time {
        /// The tag.
        tag: Oid,
        /// The tagger's line, as written.
        line: Vec<u8>,
    },
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("no tag was given"),
            Self::Unreadable { tag } => write!(f, "the tag {tag} does not read as a tag"),
            Self::Time { tag, line } => write!(
                f,
                "tag {tag}: the time of the tagger does not fit: `{}`",
                line.escape_ascii()
            ),
        }
    }
}

impl std::error::Error for TagError {}

/// The annotation of an annotated tag of git, `chain` holding its id and bytes, then those of
/// each tag it names in turn when it is a tag of a tag, down to the last tag before an object
/// that is not one.
///
/// - The **tagger**: the first header `tagger`, read as a commit's people are (a name or an
///   email that is not UTF-8 read lossily; a time that does not fit fails, or with the
///   configuration that keeps going takes the nearest value); none when the tag has no
///   such header, as git's oldest tags.
/// - The **message**: the tag's message read as UTF-8, bytes that are not replaced by
///   U+FFFD; empty when there is none.
/// - Its **`extra`**, values canonical CBOR: [`SHA1`], the 20 bytes of the tag's id;
///   [`RAW`], the tag's bytes whole, always, so that its signature and headers are given
///   back with no rule to get wrong; and for a tag of a tag only, [`INNER`], an array of the
///   bytes of the tags it names in turn, outermost first.
///
/// # Errors
///
/// [`TagError::Empty`] if `chain` is empty; [`TagError::Unreadable`] if the first tag does
/// not read as one; [`TagError::Time`] by default, for a time that does not fit.
pub fn annotation(
    chain: &[(Oid, Vec<u8>)],
    config: Config,
) -> Result<urd_engine::Annotation, TagError> {
    let Some(((id, bytes), inner)) = chain.split_first() else {
        return Err(TagError::Empty);
    };
    let tag = urd_git::tag::Tag::parse(bytes).map_err(|_| TagError::Unreadable { tag: *id })?;
    let tagger = match tag
        .headers()
        .iter()
        .find(|header| header.name() == b"tagger")
    {
        Some(header) => {
            let line = header.text();
            let (person, time) =
                person(line, Role::Tagger, config).map_err(|_| TagError::Time {
                    tag: *id,
                    line: line.to_vec(),
                })?;
            Some(urd_engine::Tagger { person, time })
        }
        None => None,
    };
    let mut extra = std::collections::BTreeMap::new();
    extra.insert(SHA1.to_owned(), encode_bytes(id.as_bytes()));
    extra.insert(RAW.to_owned(), encode_bytes(bytes));
    if !inner.is_empty() {
        let tags = inner
            .iter()
            .map(|(_, bytes)| Value::Bytes(bytes.clone()))
            .collect();
        extra.insert(INNER.to_owned(), encode(&Value::Array(tags)));
    }
    Ok(urd_engine::Annotation {
        tagger,
        message: String::from_utf8_lossy(tag.message().unwrap_or_default()).into_owned(),
        extra,
    })
}

/// The id of the git commit that `changeset` was imported from: [`SHA1`]; `None` if it was
/// not imported from git.
///
/// # Errors
///
/// [`GitCommitError::Key`] if the key does not hold 20 bytes.
pub fn git_id(changeset: &Changeset) -> Result<Option<Oid>, GitCommitError> {
    key_bytes(changeset, SHA1)?
        .map(|bytes| {
            <[u8; 20]>::try_from(bytes)
                .map(Oid::from_sha1)
                .map_err(|_| GitCommitError::Key(SHA1))
        })
        .transpose()
}
