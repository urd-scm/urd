//! A history out of a repository, as a stream that `git fast-import` reads.
//!
//! The stream is the way out of Urd: to git, and to every other system, all of which
//! read it. [`export`] writes the refs and tags chosen, and every changeset they reach,
//! over the interface of a repository ([`RepoApi`]), with [`urd_git::stream::Writer`].
//! A history that came from git should come back with the ids it had: the stream gives
//! back what it can carry, and [`report`] says **before anything is written** which commits
//! won't, and why.
//!
//! # The stream
//!
//! - `feature done` first and `done` last, so that a stream cut short is refused rather
//!   than imported in part.
//! - Each changeset once, **parents first**, as a `commit` with a mark, its first parent
//!   as `from` and the others as `merge`, in their order. Every commit is made on one
//!   branch, the first ref's (else the first tag's reference), which is set to its own
//!   commit at the end; a root resets it first, so that git gives it no parent. Within a
//!   batch of changesets, a changeset comes right after its first parent where it can:
//!   each time the stream goes to another line of history, git loads another tree.
//! - Its people, `encoding`, signatures and message as the keys of an imported changeset
//!   give them back (see [`convert`](crate::convert)): the lines as they were where the
//!   stream carries them. A changeset made in Urd is written from its fields: the author
//!   for a committer it has none of, its times in seconds, its zones.
//! - Its file changes against its first parent, in the order of paths: `D` for a file
//!   removed (git removes a directory left empty), `M` for one written. **Each content is
//!   written once**, inline the first time, then named by its git blob id, which git finds
//!   among the objects it made. The changes of what an imported changeset keeps outside
//!   Urd's tree come in among them: a gitlink as `M 160000`, an entry Urd can't hold (a
//!   whole directory, a file at a path that is not UTF-8) only if the target has its
//!   object ([`Export::target_has`]); a removal before what is written at the same path.
//! - The refs, as `reset refs/heads/<branch>` with `from`; the tags, a lightweight one as
//!   `reset refs/tags/<name>`, an annotated one as `tag` from its bytes kept whole. A tag of
//!   a tag is written as git writes it: each tag it names in turn under its name, the
//!   innermost first.
//!
//! # What the stream can't carry
//!
//! `git fast-import` makes a commit of a tree, the parents, the author and committer lines
//! as given, then `encoding`, `gpgsig` and `gpgsig-sha256`, an empty line and the message
//! (see the private module `form`). So a commit comes back with another id when:
//!
//! - it was kept whole, being irregular: written in git's form;
//! - a person's line is not `name <email> seconds zone` with a space before `<`;
//! - it has a header the stream has no command for (`mergetag`, any other), a second
//!   signature of a kind, or its headers in another order;
//! - its tree holds a mode git wrote otherwise (`100664`): the stream writes the canonical
//!   one;
//! - its tree holds an entry the stream does not write: an empty directory (git keeps
//!   none), a mode git does not know, a name `git fast-import` refuses (`.git` as any file
//!   system sees it), an entry Urd can't hold whose object the target lacks, contents
//!   without a git blob id;
//! - a parent comes back with another id: so does every descendant.
//!
//! # The report
//!
//! For each commit, the id git will make, computed without git: the bytes of the commit
//! the stream implies are made and hashed. Its tree is the one the repository gives
//! ([`RepoApi::git_tree`]) when the stream writes it unchanged; otherwise it is computed
//! from Urd's tree, the git blob ids of its contents and what is kept outside it, each
//! directory with nothing kept below it kept by its id. A changeset made in Urd has no id
//! to keep: the report gives the one git will make. For each commit that differs, the first
//! reason ([`Reason`]); then the counts, the refs and the tags.
//!
//! # A target that has part of the history
//!
//! Given the changesets the target has, each with its commit's id there ([`Export::has`]),
//! the export writes nothing of them nor of their ancestors, and names them by those ids.
//! A parent it does not write must have its id given, or follow from one given: below a
//! changeset whose commit there has the id it had in git, every commit has the id it had.
//! The target's tree of such a commit is taken to be the one this export writes of it.
//!
//! # Memory
//!
//! Each of the two passes, the report then the stream, goes through the changesets in the
//! order [`RepoApi::history`] gives them, from its end: children come first there. So the
//! export holds, for the whole of it, **the order**: each changeset's id and its number of
//! children in the export, 36 bytes each (3.6 MB for 100,000 changesets). Besides, what it
//! holds is counted in [`Held`]:
//!
//! - the changesets whose children are still to come, each with its mark or its id and
//!   what its tree keeps outside Urd's tree (shared from one changeset to the next);
//! - the contents written, with their git blob ids, so that each is written once;
//! - the git ids of up to 65,536 directories, for the trees the stream changes;
//! - two batches of changesets (the one gone through, and the next, read meanwhile), one
//!   page of file changes or of a directory;
//! - the contents read ahead of the stream: up to 64 MiB, or one content if it is larger
//!   (a content is read whole, as the interface gives it, and is at most 64 MiB).

mod contents;
pub mod exact;
mod form;
pub(crate) mod join;
pub(crate) mod keys;
mod order;
mod predict;
mod report;
mod tree;
mod write;

use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use urd_engine::{NoGitTree, RefName, RepoApi};
use urd_git::oid::Oid;
use urd_git::stream::WriteError;
use urd_types::id::ChangesetId;

pub use report::{
    CommitReport, Commits, Held, Reason, Reasons, RefReport, Report, TagReason, TagReport,
    Uncarried,
};

/// What the target of an export has among the objects of git an entry kept outside Urd's
/// tree names: such an entry is written only if the target has its object.
pub type TargetHas = Arc<dyn Fn(Oid) -> bool + Send + Sync>;

/// What to export: which refs and tags, and what the target has already.
#[derive(Clone, Default)]
pub struct Export {
    /// The refs, each with the branch of git it becomes.
    pub refs: Vec<RefOut>,
    /// The tags.
    pub tags: Vec<RefName>,
    /// The changesets the target has, each with the id of its commit there: neither they
    /// nor their ancestors are written.
    pub has: Vec<(ChangesetId, Oid)>,
    /// Which objects the target has, for the entries kept outside Urd's tree; none if not
    /// given.
    pub target_has: Option<TargetHas>,
}

/// A ref to export, and the branch of git it becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefOut {
    /// The ref.
    pub name: RefName,
    /// The name of the branch, under `refs/heads/`: by default the ref's own.
    pub branch: urd_git::stream::RefName,
}

impl Export {
    /// An export of nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same export, with the ref `name` as the branch of the same name.
    #[must_use]
    pub fn with_ref(self, name: RefName) -> Self {
        let branch = branch_of(&name);
        self.with_ref_as(name, branch)
    }

    /// The same export, with the ref `name` as the branch `branch` (under `refs/heads/`):
    /// so `main` goes back to the name git gave it.
    #[must_use]
    pub fn with_ref_as(mut self, name: RefName, branch: urd_git::stream::RefName) -> Self {
        self.refs.push(RefOut { name, branch });
        self
    }

    /// The same export, with the tag `name`.
    #[must_use]
    pub fn with_tag(mut self, name: RefName) -> Self {
        self.tags.push(name);
        self
    }

    /// The same export, to a target that has `changeset` as the commit `commit`.
    #[must_use]
    pub fn with_has(mut self, changeset: ChangesetId, commit: Oid) -> Self {
        self.has.push((changeset, commit));
        self
    }

    /// The same export, to a target that has the objects for which `has` is true.
    #[must_use]
    pub fn with_target_has(mut self, has: TargetHas) -> Self {
        self.target_has = Some(has);
        self
    }

    /// An export of every ref and every tag of `api`, each ref as the branch of its name.
    ///
    /// # Errors
    ///
    /// The errors of [`RepoApi::refs`] and [`RepoApi::tags`].
    pub async fn everything<A: RepoApi>(api: &A) -> Result<Self, urd_engine::Error> {
        let mut export = Self::new();
        let mut after = None;
        loop {
            let page = api.refs(after.as_ref(), urd_engine::MAX_PAGE).await?;
            after = page.refs.last().map(|(name, _)| name.clone());
            for (name, _) in page.refs {
                export = export.with_ref(name);
            }
            if !page.more {
                break;
            }
        }
        let mut after = None;
        loop {
            let page = api.tags(after.as_ref(), urd_engine::MAX_PAGE).await?;
            after = page.tags.last().map(|(name, _)| name.clone());
            for (name, _) in page.tags {
                export = export.with_tag(name);
            }
            if !page.more {
                break;
            }
        }
        Ok(export)
    }
}

/// The branch of the name of `name`: a name of a ref is one of git's.
fn branch_of(name: &RefName) -> urd_git::stream::RefName {
    urd_git::stream::RefName::new(name.as_str().as_bytes()).unwrap_or_else(|_| unreachable_name())
}

/// A name of a ref is always a name of git's (its rules are stricter): this is never
/// reached.
#[allow(clippy::panic, reason = "a ref's name is always a name of git's")]
fn unreachable_name() -> urd_git::stream::RefName {
    panic!("a name of a ref that git refuses")
}

impl fmt::Debug for Export {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Export")
            .field("refs", &self.refs)
            .field("tags", &self.tags)
            .field("has", &self.has)
            .field("target_has", &self.target_has.as_ref().map(|_| "…"))
            .finish()
    }
}

/// Why an export failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExportError {
    /// The repository failed, or refused a question.
    Api(urd_engine::Error),
    /// There is no ref of that name.
    NoRef(RefName),
    /// There is no tag of that name.
    NoTag(RefName),
    /// Two refs become one branch of git, or one branch is a directory of another.
    Branches {
        /// The first.
        first: Vec<u8>,
        /// The second.
        second: Vec<u8>,
    },
    /// A changeset written names a parent the target has, as an ancestor of a changeset
    /// it has, without the id of its commit there: give it.
    Unknown {
        /// The changeset written.
        changeset: ChangesetId,
        /// The parent.
        parent: ChangesetId,
    },
    /// What a changeset or a tag holds can't be read: a key of `extra`, a content.
    Damaged {
        /// The changeset, or the changeset a tag names.
        changeset: ChangesetId,
        /// What is wrong.
        what: String,
    },
    /// The git tree of a changeset can't be made.
    NoGitTree {
        /// The changeset.
        changeset: ChangesetId,
        /// Why.
        why: NoGitTree,
    },
    /// A message or a signature longer than the stream holds.
    TooLarge {
        /// The changeset.
        changeset: ChangesetId,
    },
    /// The stream could not be written.
    Write(WriteError),
    /// The tree written of a changeset is not the tree the repository gives it
    /// ([`RepoApi::git_tree`]): nothing was given to git.
    TreeDiffers {
        /// The changeset.
        changeset: ChangesetId,
        /// The id of the tree the repository gives it.
        expected: Oid,
        /// The id of the tree written.
        written: Oid,
    },
    /// A process of git, in the repository written to, failed.
    Git(crate::error::Error),
    /// A file of the export could not be written or read.
    File {
        /// The file.
        path: PathBuf,
        /// The system's error.
        error: std::io::Error,
    },
    /// After the export, a reference of the repository written to is not at the id the
    /// export set it to.
    Moved {
        /// The whole name of the reference.
        reference: Vec<u8>,
        /// The id set.
        expected: Oid,
        /// The id it holds; `None` if it is not there.
        found: Option<Oid>,
    },
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(error) => write!(f, "the repository: {error}"),
            Self::NoRef(name) => write!(f, "there is no ref {name}"),
            Self::NoTag(name) => write!(f, "there is no tag {name}"),
            Self::Branches { first, second } => write!(
                f,
                "the branches `{}` and `{}` can't both be",
                first.escape_ascii(),
                second.escape_ascii()
            ),
            Self::Unknown { changeset, parent } => write!(
                f,
                "{changeset} names the parent {parent}, which the target has: its commit's id is not given"
            ),
            Self::Damaged { changeset, what } => write!(f, "{changeset}: {what}"),
            Self::NoGitTree { changeset, why } => {
                write!(f, "{changeset} has no git tree: {why:?}")
            }
            Self::TooLarge { changeset } => write!(
                f,
                "{changeset}: a message or a signature longer than the stream holds"
            ),
            Self::Write(error) => write!(f, "the stream: {error}"),
            Self::TreeDiffers {
                changeset,
                expected,
                written,
            } => write!(
                f,
                "{changeset}: the tree written of it, {written}, is not git's tree the \
                 repository gives it, {expected}; nothing was given to git"
            ),
            Self::Git(error) => write!(f, "{error}"),
            Self::File { path, error } => write!(f, "{}: {error}", path.display()),
            Self::Moved {
                reference,
                expected,
                found,
            } => match found {
                Some(found) => write!(
                    f,
                    "{} holds {found}, not {expected} as it was set to",
                    reference.escape_ascii()
                ),
                None => write!(
                    f,
                    "{} is not there, though it was set to {expected}",
                    reference.escape_ascii()
                ),
            },
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(error) => Some(error),
            Self::Write(error) => Some(error),
            Self::Git(error) => Some(error),
            Self::File { error, .. } => Some(error),
            _ => None,
        }
    }
}

impl From<crate::error::Error> for ExportError {
    fn from(error: crate::error::Error) -> Self {
        Self::Git(error)
    }
}

impl From<urd_engine::Error> for ExportError {
    fn from(error: urd_engine::Error) -> Self {
        Self::Api(error)
    }
}

impl From<WriteError> for ExportError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

/// The changesets read at once, in each pass.
const BATCH: usize = 512;

/// The directories whose git ids are kept, to compute the trees the stream changes.
const TREES: usize = 1 << 16;

/// The report of the export `export` of `api`, without writing it: each commit's to
/// `each`, parents first.
///
/// # Errors
///
/// An [`ExportError`].
pub async fn report<A: RepoApi>(
    api: &A,
    export: &Export,
    mut each: impl FnMut(&CommitReport),
) -> Result<Report, ExportError> {
    let scope = order::Scope::make(api, export).await?;
    Ok(predict::predict(api, export, &scope, &mut each)
        .await?
        .report)
}

/// Exports `export` of `api` to `out`, as a stream `git fast-import` reads; first makes
/// its report, each commit's to `each`. Gives the report and `out`, flushed.
///
/// # Errors
///
/// An [`ExportError`]. Every error but [`ExportError::Write`] and those of the repository
/// comes before anything is written.
pub async fn export<A: RepoApi, W: Write>(
    api: &A,
    export: &Export,
    out: W,
    mut each: impl FnMut(&CommitReport),
) -> Result<(Report, W), ExportError> {
    let scope = order::Scope::make(api, export).await?;
    let predicted = predict::predict(api, export, &scope, &mut each).await?;
    let (out, contents) = write::write(api, export, &scope, &predicted, out).await?;
    let mut report = predicted.report;
    report.held.contents = contents;
    Ok((report, out))
}
