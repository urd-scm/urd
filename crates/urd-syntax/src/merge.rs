//! The merge of three syntax trees.

use crate::{Language, Limits, Table};

/// The result of a merge: see the [crate documentation](crate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merged {
    /// The merged file: it parses without an error that no side has, and holds each side's
    /// changes.
    Clean(Vec<u8>),
    /// The merged file with the conflicts that are left.
    Conflicts(Conflicted),
    /// The merge is not for this crate: the caller falls back to the line merge.
    NotHandled(NotHandled),
}

/// A merge with conflicts: the merged file, cut into resolved text and conflicts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflicted {
    chunks: Vec<Chunk>,
}

impl Conflicted {
    /// The chunks of the merged file, in order: resolved text and conflicts. Two text
    /// chunks never follow each other.
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// The conflicts, in order.
    pub fn conflicts(&self) -> impl Iterator<Item = &Conflict> {
        self.chunks.iter().filter_map(|chunk| match chunk {
            Chunk::Conflict(conflict) => Some(conflict),
            Chunk::Text(_) => None,
        })
    }

    pub(crate) fn new(chunks: Vec<Chunk>) -> Self {
        Self { chunks }
    }
}

/// A part of a merged file with conflicts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chunk {
    /// Resolved text.
    Text(Vec<u8>),
    /// A conflict left.
    Conflict(Conflict),
}

/// A conflict the merge leaves: the three versions of one node, or of one place in a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// The node, from the root of the tree down: the node in conflict for
    /// [`ConflictKind::BothChanged`], [`ConflictKind::ChangedDeleted`] and
    /// [`ConflictKind::DeletedChanged`], the node whose list of elements is in conflict for
    /// the others.
    pub path: Vec<Segment>,
    /// What the two sides did.
    pub kind: ConflictKind,
    /// The base's text: empty for elements both sides added.
    pub base: Vec<u8>,
    /// Ours' text: empty for an element ours deleted.
    pub ours: Vec<u8>,
    /// Theirs' text: empty for an element theirs deleted.
    pub theirs: Vec<u8>,
}

impl Conflict {
    /// The path as text: the segments joined by ` > `, such as
    /// `source_file > impl_item Parser > declaration_list > function_item parse`.
    pub fn path_text(&self) -> String {
        let mut text = String::new();
        for (index, segment) in self.path.iter().enumerate() {
            if index > 0 {
                text.push_str(" > ");
            }
            text.push_str(&segment.kind);
            if let Some(name) = &segment.name {
                text.push(' ');
                text.push_str(name);
            }
        }
        text
    }
}

/// A node on the path to a conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// The kind of the node, as the grammar names it, such as `function_item`.
    pub kind: String,
    /// The node's key in the base, if it has one: the name of a function, the key of a
    /// pair (see [`Table`]), on one line, cut to 80 characters.
    pub name: Option<String>,
}

/// What the two sides did to a node in conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConflictKind {
    /// Both sides changed one node in different ways.
    BothChanged,
    /// Ours changed an element that theirs deleted.
    ChangedDeleted,
    /// Ours deleted an element that theirs changed.
    DeletedChanged,
    /// Both sides added different elements at one place of a list whose order matters.
    BothAdded,
    /// Both sides moved the elements of a list whose order matters, in different ways.
    BothMoved,
    /// Both sides added (or renamed to) different elements with one key.
    SameKey,
}

/// One of the three inputs of a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// The common ancestor.
    Base,
    /// Our side.
    Ours,
    /// Their side.
    Theirs,
}

/// Why a merge is not for this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotHandled {
    /// The path names no language this crate knows.
    UnknownLanguage,
    /// The language's grammar is not built in (its cargo feature is off).
    LanguageNotBuilt(Language),
    /// An input is larger than [`Limits::max_bytes`].
    TooLarge,
    /// The merge needed more than [`Limits::max_work`] steps.
    TooMuchWork,
    /// The grammar can't parse this input, or finds errors in more of it than
    /// [`Limits::max_unparsed`] allows.
    Unparsable(Side),
    /// The merged file would have a parse error that no side has.
    ResultUnparsable,
    /// The merged file would not hold each side's changes (see the crate documentation).
    ChangeLost,
    /// Two elements added next to each other need a separator that no input has.
    NoSeparator,
    /// This tree-sitter can't use the grammar (its ABI version is too old or too new).
    GrammarRefused,
}

pub(crate) fn merge(
    grammar: &tree_sitter::Language,
    table: &Table<'_>,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    limits: &Limits,
) -> Merged {
    if let Some(merged) = crate::trivial(base, ours, theirs) {
        return merged;
    }
    match crate::merger::merge(grammar, table, [base, ours, theirs], limits) {
        Ok(merged) => merged,
        Err(why) => Merged::NotHandled(why),
    }
}
