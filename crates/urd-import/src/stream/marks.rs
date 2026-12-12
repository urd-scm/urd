//! Marks: the numbers a stream names its objects by, what each names in the repository, and
//! the file that carries them from one stream to the next.
//!
//! # The table
//!
//! A mark names a content (a `blob`, or a file given inline under a mark), a changeset (a
//! `commit`), or the changeset a `tag` peels to. The table holds every mark the stream sets,
//! for the length of the stream, since a later command may name any of them: what it holds
//! grows with what the stream declares, and a limit given refuses a stream past it.
//!
//! # The file
//!
//! `--export-marks` writes the table, and `--import-marks` reads it back, in git's format:
//! one line per mark, `:<number> <id>`, the id the 64 hexadecimal digits of the content or
//! the changeset in Urd (never a git id). So the importer's file holds the importer's ids,
//! as with git, where the exporter keeps a file of its own: a later stream names the objects
//! of an earlier one by their marks, and continues it.
//!
//! A mark read from a file is checked when it is used, not before: a changeset or a content
//! the repository does not hold is refused then, at the command that names it.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

use urd_git::stream::Mark;
use urd_types::Hash;
use urd_types::id::{ChangesetId, ContentId};

use super::tree::Outside;
use urd_types::path::RepoPath;

/// The entries a changeset keeps outside Urd's tree, by path.
pub(crate) type Kept = BTreeMap<RepoPath, Outside>;

/// What a mark names.
#[derive(Clone, Debug)]
pub(crate) enum Marked {
    /// A content, and its size.
    Content { id: ContentId, size: u64 },
    /// A changeset, and what it keeps outside Urd's tree, for a child to start from when its
    /// tree is no longer held.
    Commit {
        changeset: ChangesetId,
        kept: Arc<Kept>,
    },
    /// An annotated tag, by the changeset it peels to.
    Tag { changeset: ChangesetId },
    /// An id read from a file of marks, not looked at yet.
    Given(Hash),
}

impl Marked {
    /// The id the file of marks gives it.
    fn id(&self) -> Hash {
        match self {
            Self::Content { id, .. } => id.hash(),
            Self::Commit { changeset, .. } | Self::Tag { changeset } => changeset.hash(),
            Self::Given(hash) => *hash,
        }
    }
}

/// The marks a stream set, at most `limit` of them.
#[derive(Debug)]
pub(crate) struct Marks {
    table: BTreeMap<u64, Marked>,
    limit: usize,
}

/// A mark past the limit of the table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TooMany;

impl Marks {
    /// A table of at most `limit` marks, holding `given` first.
    pub(crate) fn new(limit: usize, given: &[(Mark, Hash)]) -> Self {
        Self {
            table: given
                .iter()
                .map(|&(mark, hash)| (mark.get(), Marked::Given(hash)))
                .collect(),
            limit,
        }
    }

    /// What `mark` names, if it is set.
    pub(crate) fn get(&self, mark: Mark) -> Option<&Marked> {
        self.table.get(&mark.get())
    }

    /// Sets `mark` to name `marked`, in place of what it named.
    ///
    /// # Errors
    ///
    /// [`TooMany`] if the table is full and `mark` is new.
    pub(crate) fn set(&mut self, mark: Mark, marked: Marked) -> Result<(), TooMany> {
        if self.table.len() >= self.limit && !self.table.contains_key(&mark.get()) {
            return Err(TooMany);
        }
        self.table.insert(mark.get(), marked);
        Ok(())
    }

    /// How many marks are set.
    pub(crate) fn len(&self) -> usize {
        self.table.len()
    }

    /// Every mark, in order, with the id of what it names.
    pub(crate) fn export(&self) -> Vec<(Mark, Hash)> {
        self.table
            .iter()
            .filter_map(|(&number, marked)| Some((Mark::new(number)?, marked.id())))
            .collect()
    }
}

/// Writes `marks` to `out` in git's format: `:<number> <id>` and a line feed each.
///
/// # Errors
///
/// What `out` gives.
pub fn write_marks(mut out: impl Write, marks: &[(Mark, Hash)]) -> io::Result<()> {
    for (mark, id) in marks {
        writeln!(out, "{mark} {id}")?;
    }
    out.flush()
}

/// Reads marks from `input`, in the format [`write_marks`] writes: each line `:<number>
/// <id>`, the number from 1, the id 64 lowercase hexadecimal digits.
///
/// # Errors
///
/// [`MarksError::Line`] for the first line that is not one, with its number;
/// [`MarksError::Io`] if `input` fails.
pub fn read_marks(mut input: impl BufRead) -> Result<Vec<(Mark, Hash)>, MarksError> {
    let mut marks = Vec::new();
    let mut line = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).map_err(MarksError::Io)? == 0 {
            return Ok(marks);
        }
        number += 1;
        let wrong = |problem| MarksError::Line {
            line: number,
            problem,
        };
        let Some(text) = line.strip_suffix(b"\n") else {
            return Err(wrong("a line not ended by a line feed"));
        };
        let Some(rest) = text.strip_prefix(b":") else {
            return Err(wrong("a line that does not start with `:`"));
        };
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| wrong("no space after the mark"))?;
        let (digits, id) = (&rest[..space], &rest[space + 1..]);
        let mark = std::str::from_utf8(digits)
            .ok()
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .and_then(Mark::new)
            .ok_or_else(|| wrong("a mark that is not a number from 1"))?;
        let id = std::str::from_utf8(id)
            .ok()
            .and_then(|id| id.parse::<Hash>().ok())
            .ok_or_else(|| wrong("an id that is not 64 lowercase hexadecimal digits"))?;
        marks.push((mark, id));
    }
}

/// Why a file of marks can't be read.
#[derive(Debug)]
#[non_exhaustive]
pub enum MarksError {
    /// It could not be read.
    Io(io::Error),
    /// A line is not a mark and an id.
    Line {
        /// The number of the line, from 1.
        line: u64,
        /// What is wrong.
        problem: &'static str,
    },
}

impl fmt::Display for MarksError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Line { line, problem } => write!(f, "line {line}: {problem}"),
        }
    }
}

impl std::error::Error for MarksError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Line { .. } => None,
        }
    }
}
