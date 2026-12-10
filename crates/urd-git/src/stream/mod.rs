//! The stream of `git fast-import`: a history as commands, read and written.
//!
//! The stream that `git fast-export` writes and `git fast-import` reads is how histories move
//! between version control systems: every system has an exporter that writes it, and git
//! reads it. A reader of the stream brings any of those histories in, and a writer gives any
//! history back to git. This module is the format and nothing else. [`Reader`] reads commands
//! from an [`io::BufRead`](std::io::BufRead), [`Writer`] writes them to an
//! [`io::Write`](std::io::Write); neither opens a file or starts a process. What a stream
//! means for a repository (marks resolved, file commands applied to trees, notes kept) is the
//! caller's.
//!
//! # Commands
//!
//! A stream is lines of commands, some followed by data ([`Command`]):
//!
//! ```text
//! blob                                  commit refs/heads/main
//! mark :1                               mark :2
//! original-oid <anything>               original-oid <anything>
//! data 6                                author A U Thor <a@x> 1700000000 +0100
//! hello                                 committer C O Mitter <c@x> 1700000100 -0500
//!                                       gpgsig sha1 openpgp
//! tag v1.0                              data <count>, the signature
//! mark :3                               encoding ISO-8859-1
//! from :2                               data <count>, the message
//! original-oid <anything>               from :1
//! tagger T A Gger <t@x> 1700000200 +0000  merge <40 hex digits>
//! data <count>, the message             M 100644 :1 path/of/file
//!                                       M 120000 inline "quoted \"path\""
//! reset refs/heads/topic                data <count>, the file
//! from refs/heads/main                  D path
//!                                       C source destination
//! alias                                 R source destination
//! mark :4                               deleteall
//! to :2                                 N :5 :2
//!
//! checkpoint    progress <text>    done    feature date-format=raw    option git quiet
//! ```
//!
//! The parts of a command are typed, and a part that the stream can't carry or that git would
//! refuse is refused when it is made, not when it is written: a [`Path`], a [`RefName`], a
//! person ([`Ident`]), a [`Mark`] from 1. A commit-ish ([`CommitIsh`]) keeps whether it was a
//! mark, a full id or another name.
//!
//! A commit's file commands follow it as commands of their own ([`Command::Change`]), so
//! that a commit of a million files, or of files given inline, is never held whole.
//!
//! # Data
//!
//! A data is `data <count>` then exactly that many bytes, or `data <<<delimiter>` then lines
//! up to a line that is the delimiter alone. Either may be followed by one line feed that is
//! not part of it: whether it was there is kept ([`Data::line_feed`]), so that the commands
//! read are the commands written.
//!
//! The data of a blob, and of a file or a note given inline, may be larger than memory: it is
//! given to the caller as a reader of exactly its bytes ([`Reader::data`]), which the caller
//! reads, or skips by asking for the next command. Whether the line feed followed it is
//! known once it is read ([`DataReader::finish`]), so the writer takes it after the bytes
//! ([`Writer::data`], then [`Writer::line_feed`]): a data is copied from a reader to a
//! writer without being held. Messages and signatures are held whole, up to [`MAX_HELD`]
//! bytes.
//!
//! # Memory
//!
//! Besides the buffer of the input, which is the caller's, the reader holds one line at a
//! time, of at most [`MAX_LINE`] bytes, in a buffer that may grow to twice that
//! ([`Reader::held`] says how much it holds). Whatever the size of the stream or of its
//! blobs, it holds no more. A message it gives away is the caller's.
//!
//! # The law
//!
//! A stream written by the [`Writer`] and read by the [`Reader`] gives the same commands, data
//! included. Every stream the writer writes is one `git fast-import` reads: the writer writes
//! only the forms git writes itself (`data <count>`, paths quoted where git quotes them), and
//! refuses what git would refuse in context (a file command outside a commit, a `feature`
//! after other commands, a date that is not of the stream's date format). What the format
//! says but git may still refuse is written as it is given: a feature or an option git does
//! not know, a name git refuses in a tree (`.git`, and on Windows the names its file system
//! can't hold), and the first form of `gpgsig`, which git reads only before 2.51.
//!
//! The reader and the writer do not promise the same bytes: a stream read and written again
//! may differ in its form (a delimited data written with a count, a path quoted where git
//! would not quote it, the optional line feeds after commands), never in its commands.
//!
//! # Refused
//!
//! The commands that ask `git fast-import` a question and read its answer (`get-mark`,
//! `cat-blob`, `ls`) are refused, with their line: a stream read from a file has no one to
//! answer. A stream that ends inside a command, a line or a data is refused, never read as a
//! shorter command. Every refusal says its line, counted from 1 as the lines of the whole
//! stream, data included ([`ReadError`]).
//!
//! # Where the reader parts from git
//!
//! - **Comments** (lines that start with `#`) mean nothing to git, which skips them wherever
//!   it reads a command line. So does the reader: they are not commands. (A comment counts as
//!   a command for the rule that `feature` and `option` come first, as in git.)
//! - **Stricter**, where git reads what no exporter writes: a mark, a count or a mode with
//!   something after its digits, a mode whose number git would cut to its last 16 bits, a
//!   raw date with spaces or a sign where git's `strtoul` would skip them, a NUL in a line, a
//!   last line with no line feed (git takes it; here it is a stream cut short), an empty path
//!   (which git reads as the root of the tree), a path not in the canonical form git's
//!   documentation asks for (no empty, `.` or `..` component). Names that git refuses in a
//!   tree (`.git`) are not checked here: that is the tree's (see
//!   [`tree::check`](crate::tree::check)).
//! - **The line after `alias`'s `to`**: the documentation of git says it may be an empty
//!   line; git reads and drops whatever line comes there. The reader takes an optional empty
//!   line, and the writer always writes one.
//! - **Dates**: in the stream's default date format, `raw`, a date is checked as git checks
//!   it (seconds, then a zone of at most `1400`). A stream that declares another format with
//!   `feature date-format` has its dates kept as text: `raw-permissive` is checked without
//!   the bound on the zone, `now` must be `now`, and `rfc2822` is not checked
//!   ([`Reader::date_format`] says which format the dates were read in).

mod parts;
mod read;
mod write;

pub use parts::{
    CommitIsh, Data, DataRef, DateFormat, Feature, HashAlgorithm, Ident, Mark, Modify, PartError,
    Path, RefName, Revision, Signature, SignatureFormat, Text,
};
pub use read::{DataReader, ReadError, ReadErrorKind, Reader};
pub use write::{WriteError, Writer};

/// The longest command line the reader takes, without its line feed, in bytes.
pub const MAX_LINE: usize = 1 << 20;

/// The largest message or signature the reader takes, in bytes. These are held whole.
pub const MAX_HELD: usize = 64 << 20;

/// One command of a stream. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `blob`: a file's contents, given next as a data ([`Reader::data`],
    /// [`Writer::data`]).
    Blob(Blob),
    /// `commit`: a commit on a branch. Its file commands follow as [`Command::Change`].
    Commit(Box<Commit>),
    /// A file command of the commit before it: `M`, `D`, `C`, `R`, `deleteall` or `N`. A file
    /// or a note given inline is followed by its data.
    Change(Change),
    /// `tag`: an annotated tag.
    Tag(Box<Tag>),
    /// `reset`: a branch made or moved, or a light tag.
    Reset(Reset),
    /// `alias`: a mark given to an object that exists.
    Alias(Alias),
    /// `checkpoint`: git is asked to write what it has so far.
    Checkpoint,
    /// `progress`: a line for git to print.
    Progress(Text),
    /// `done`: the end of the stream. Nothing after it is read.
    Done,
    /// `feature`: a feature git must have to read the stream, or a setting of the stream.
    Feature(Feature),
    /// `option`: an option of the importer, its text after `option `.
    Option(Text),
}

/// A `blob`, whose bytes follow as a data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blob {
    /// The mark that names it in later commands.
    pub mark: Option<Mark>,
    /// The name it had where it comes from: any text, which git ignores.
    pub original_oid: Option<Text>,
}

/// A `commit`, without its file commands, which follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// The branch the commit is made on.
    pub branch: RefName,
    /// The mark that names it in later commands.
    pub mark: Option<Mark>,
    /// The name it had where it comes from: any text, which git ignores.
    pub original_oid: Option<Text>,
    /// The author, if it is not the committer.
    pub author: Option<Ident>,
    /// The committer.
    pub committer: Ident,
    /// Its signatures, in order.
    pub signatures: Vec<Signature>,
    /// The name of the character set of the message, when it is not UTF-8.
    pub encoding: Option<Text>,
    /// The message.
    pub message: Data,
    /// The first parent, if it is not the branch's last commit.
    pub from: Option<CommitIsh>,
    /// The other parents, in order.
    pub merges: Vec<CommitIsh>,
}

/// A file command of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// `M`: a file, a link, a gitlink or a directory set at a path.
    Modify(Modify),
    /// `D`: the file or the directory at a path removed.
    Delete(Path),
    /// `C`: a file or a directory copied.
    Copy {
        /// What is copied.
        source: Path,
        /// Where it is copied to.
        destination: Path,
    },
    /// `R`: a file or a directory renamed.
    Rename {
        /// What is renamed.
        source: Path,
        /// Its new path.
        destination: Path,
    },
    /// `deleteall`: every file removed.
    DeleteAll,
    /// `N`: the note of a commit set, in a commit of a branch of notes.
    Note {
        /// The note's contents: a blob, or a data that follows.
        data: DataRef,
        /// The commit the note is about.
        commit: CommitIsh,
    },
}

/// A `tag`: an annotated tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// The name, without `refs/tags/`.
    pub name: RefName,
    /// The mark that names it in later commands.
    pub mark: Option<Mark>,
    /// What it tags.
    pub from: CommitIsh,
    /// The name it had where it comes from: any text, which git ignores.
    pub original_oid: Option<Text>,
    /// The tagger. Old tags have none.
    pub tagger: Option<Ident>,
    /// The message, with the signature of a signed tag at its end.
    pub message: Data,
}

/// A `reset`: a branch made, or moved to a commit, or a light tag (a branch under
/// `refs/tags/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reset {
    /// The branch.
    pub branch: RefName,
    /// Where it is moved to; without it, the branch starts empty.
    pub from: Option<CommitIsh>,
}

/// An `alias`: a mark given to an object that exists, without making one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    /// The mark.
    pub mark: Mark,
    /// The object it names.
    pub to: CommitIsh,
}
