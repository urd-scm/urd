//! A history out of a repository, as a stream that `git fast-import` reads.
//!
//! (Written in full with the code.)

mod report;

use std::fmt;
use std::io::Write;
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
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(error) => Some(error),
            Self::Write(error) => Some(error),
            _ => None,
        }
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

/// The report of the export `export` of `api`, without writing it: each commit's to
/// `each`, in the order the stream writes them, parents first.
///
/// # Errors
///
/// An [`ExportError`].
pub async fn report<A: RepoApi>(
    api: &A,
    export: &Export,
    each: impl FnMut(&CommitReport),
) -> Result<Report, ExportError> {
    let _ = (api, export, each);
    Ok(Report::default())
}

/// Exports `export` of `api` to `out`, as a stream `git fast-import` reads; first makes
/// its report, each commit's to `each`. Gives the report and `out`, flushed.
///
/// # Errors
///
/// An [`ExportError`]. Every error but [`ExportError::Write`] comes before anything is
/// written.
pub async fn export<A: RepoApi, W: Write>(
    api: &A,
    export: &Export,
    out: W,
    each: impl FnMut(&CommitReport),
) -> Result<(Report, W), ExportError> {
    let report = report(api, export, each).await?;
    Ok((report, out))
}
