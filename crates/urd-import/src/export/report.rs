//! What an export answers: the id git will give each commit, ref and tag, and why an id
//! differs from the one it had.

use std::fmt;

use urd_engine::RefName;
use urd_git::oid::Oid;
use urd_git::stream::DateFormat;
use urd_types::id::ChangesetId;

use crate::convert::Role;

/// What an export says, made before its stream is written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// What becomes of the commits.
    pub commits: Commits,
    /// How many commits differ for each reason, the first of each.
    pub reasons: Reasons,
    /// What becomes of each ref chosen, in the order given.
    pub refs: Vec<RefReport>,
    /// What becomes of each tag chosen, in the order given.
    pub tags: Vec<TagReport>,
    /// The date format the stream declares: `raw`, git's, unless a person's line needs
    /// `raw-permissive` (a zone of more than 14 hours) to come back as it was.
    pub date_format: DateFormat,
    /// What the export held at most.
    pub held: Held,
}

/// What becomes of the commits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Commits {
    /// The changesets written as commits: those the refs and tags chosen reach, but those
    /// the target has and their ancestors.
    pub exported: u64,
    /// Those imported from git that git will give the id they had.
    pub exact: u64,
    /// Those imported from git that git will give another id.
    pub differ: u64,
    /// Those made in Urd, which had no id: the report gives the one git will make.
    pub made: u64,
}

/// How many commits differ for each reason: each commit is counted once, for its first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reasons {
    /// [`Reason::Irregular`].
    pub irregular: u64,
    /// [`Reason::Person`].
    pub person: u64,
    /// [`Reason::Header`].
    pub header: u64,
    /// [`Reason::Mode`].
    pub mode: u64,
    /// [`Reason::Entry`].
    pub entry: u64,
    /// [`Reason::Tree`].
    pub tree: u64,
    /// [`Reason::Parent`].
    pub parent: u64,
}

impl Reasons {
    /// Counts `reason`.
    pub(crate) fn count(&mut self, reason: &Reason) {
        let count = match reason {
            Reason::Irregular => &mut self.irregular,
            Reason::Person(_) => &mut self.person,
            Reason::Header(_) => &mut self.header,
            Reason::Mode { .. } => &mut self.mode,
            Reason::Entry { .. } => &mut self.entry,
            Reason::Tree => &mut self.tree,
            Reason::Parent(_) => &mut self.parent,
        };
        *count += 1;
    }
}

/// What becomes of one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReport {
    /// The changeset.
    pub changeset: ChangesetId,
    /// The id of the commit it was imported from, if it was imported from git.
    pub original: Option<Oid>,
    /// The id `git fast-import` will give it.
    pub id: Oid,
    /// Why `id` is not `original`: the first reason. `None` when it is, or when the
    /// changeset was made in Urd.
    pub reason: Option<Reason>,
}

impl CommitReport {
    /// Whether git gives back the id the commit had.
    pub fn is_exact(&self) -> bool {
        self.original == Some(self.id)
    }
}

/// Why git will give a commit another id than the one it had: what the stream can't carry
/// of it, or of its parents.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The commit was kept whole, being irregular (its first headers out of order or
    /// repeated, an id in upper case, no message at all, a parent named twice): the stream
    /// writes it in the form git writes.
    Irregular,
    /// The line of this person is not one the stream carries as it was: no space before
    /// `<`, a name that starts with `<`, a `>` in a name or a `<` in an email, or a date
    /// that is not seconds and a zone.
    Person(Role),
    /// A header after the committer that the stream has no command for (`mergetag`, any
    /// other), or that it carries only once (`encoding`, `gpgsig`, `gpgsig-sha256`, in
    /// that order): its name.
    Header(Vec<u8>),
    /// A mode git wrote otherwise than canonically in the commit's tree: the stream writes
    /// the canonical one.
    Mode {
        /// The path of the entry.
        path: Vec<u8>,
        /// The mode as git wrote it.
        mode: String,
    },
    /// An entry of the commit's tree that the stream does not write.
    Entry {
        /// The path of the entry.
        path: Vec<u8>,
        /// Why it is not written.
        why: Uncarried,
    },
    /// The commit's tree differs for no reason above: its import could not give git's tree
    /// back (a tree git calls broken).
    Tree,
    /// A parent will have another id: the first such parent.
    Parent(ChangesetId),
}

/// Why the stream does not write an entry of a tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Uncarried {
    /// An entry Urd can't hold (a whole directory, a file at a path that is not UTF-8)
    /// whose object the target does not have: the stream can only name it.
    Missing {
        /// The mode, as git wrote it.
        mode: String,
        /// The object.
        id: Oid,
    },
    /// An empty directory: `git fast-import` keeps none.
    EmptyDirectory,
    /// A mode git does not know.
    UnknownMode(String),
    /// A name `git fast-import` refuses in a tree: `.git` as some file system sees it, a
    /// link named as a file git reads, a name too long.
    Name,
    /// A file whose contents have no git blob id: SHA-1's detection of collision attacks
    /// refuses their bytes, as git does.
    NoBlobId,
}

/// What becomes of a ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefReport {
    /// Its name.
    pub name: RefName,
    /// The whole name of the branch of git it becomes.
    pub branch: Vec<u8>,
    /// The changeset it is at.
    pub changeset: ChangesetId,
    /// The id of the commit the changeset was imported from, if it was.
    pub original: Option<Oid>,
    /// The id the branch will hold.
    pub id: Oid,
}

impl RefReport {
    /// Whether the branch holds the id it held.
    pub fn is_exact(&self) -> bool {
        self.original == Some(self.id)
    }
}

/// What becomes of a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagReport {
    /// Its name.
    pub name: RefName,
    /// The changeset it names.
    pub changeset: ChangesetId,
    /// Whether it is annotated: a tag object of git.
    pub annotated: bool,
    /// The id the reference `refs/tags/<name>` held, if the tag was imported from git: the
    /// tag object's for an annotated tag, the commit's for a lightweight one.
    pub original: Option<Oid>,
    /// The id it will hold.
    pub id: Oid,
    /// Why `id` is not `original`: the first reason. `None` when it is, or when the tag was
    /// made in Urd.
    pub reason: Option<TagReason>,
}

impl TagReport {
    /// Whether the reference holds the id it held.
    pub fn is_exact(&self) -> bool {
        self.original == Some(self.id)
    }
}

/// Why git will give a tag another id than the one it had.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TagReason {
    /// The tag object is irregular (its headers out of order or repeated, an id in upper
    /// case, no message at all): the stream writes it in the form git writes.
    Irregular,
    /// The tagger's line is not one the stream carries as it was.
    Tagger,
    /// A header the stream has no command for: its name.
    Header(Vec<u8>),
    /// The tag object holds another name than the tag's.
    Name,
    /// A tag of a tag: the stream writes each tag it names in turn under the outer name,
    /// as git does.
    TagOfTag,
    /// The commit it names will have another id.
    Commit,
}

/// What an export held at most, besides its batches of changesets and the contents read
/// ahead, both bounded (see [Memory](super#memory)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// The changesets of the export, in order: their ids and how many children each has
    /// in the export, held from the walk to the end.
    pub order: usize,
    /// The changesets whose children were not all written yet, with what those need of
    /// them: their ids, and what their trees keep.
    pub waiting: usize,
    /// The contents written, with their git blob ids, so that each is written once.
    pub contents: usize,
    /// The directories whose git ids are kept, to compute a tree the stream changes.
    pub trees: usize,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Irregular => f.write_str("the commit is irregular, and written as git writes"),
            Self::Person(role) => write!(f, "the line of the {role} is not carried as it was"),
            Self::Header(name) => write!(
                f,
                "the stream has no command for the header `{}`",
                name.escape_ascii()
            ),
            Self::Mode { path, mode } => write!(
                f,
                "the mode {mode} of `{}` is written canonically",
                path.escape_ascii()
            ),
            Self::Entry { path, why } => {
                write!(f, "`{}` is not written: {why}", path.escape_ascii())
            }
            Self::Tree => f.write_str("its tree differs"),
            Self::Parent(parent) => write!(f, "its parent {parent} differs"),
        }
    }
}

impl fmt::Display for Uncarried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { mode, id } => {
                write!(f, "the target does not have the object {id} (mode {mode})")
            }
            Self::EmptyDirectory => f.write_str("git keeps no empty directory"),
            Self::UnknownMode(mode) => write!(f, "git does not know the mode {mode}"),
            Self::Name => f.write_str("git refuses the name"),
            Self::NoBlobId => f.write_str("its contents have no git blob id"),
        }
    }
}

impl fmt::Display for TagReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Irregular => f.write_str("the tag is irregular, and written as git writes"),
            Self::Tagger => f.write_str("the line of the tagger is not carried as it was"),
            Self::Header(name) => write!(
                f,
                "the stream has no command for the header `{}`",
                name.escape_ascii()
            ),
            Self::Name => f.write_str("the tag object holds another name"),
            Self::TagOfTag => f.write_str("a tag of a tag is written under the outer name"),
            Self::Commit => f.write_str("the commit it names differs"),
        }
    }
}
