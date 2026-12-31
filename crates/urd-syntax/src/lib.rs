//! Three-way merge of source files by their syntax trees.
//!
//! A line merge sees two edits on neighbouring lines as a conflict, even when one side adds
//! a method at the end of a class and the other adds another method at the same place, or
//! one side changes the first argument of a call and the other its second. This crate
//! parses the three versions of a file (the *base* and the two sides, *ours* and
//! *theirs*) with a tree-sitter grammar and merges them node by node, so that changes to
//! different nodes combine and only changes to one node in two ways conflict.
//!
//! It knows only bytes: bytes go in, a [`Merged`] comes out. It reads no file. The bytes
//! may come from anyone, so every function here accepts any input, never panics, and always
//! ends: a file too large, or a merge that needs too much work, is [`NotHandled`].
//!
//! # The result
//!
//! [`merge`]`(language, base, ours, theirs)` answers one of three things:
//!
//! - [`Merged::Clean`]: the merged file. It parses with the same grammar without an error
//!   that no side has (without error at all when the inputs have none: see *Parse
//!   errors* below), and it holds every change of each side (see *Safety* below).
//! - [`Merged::Conflicts`]: the merged file cut into resolved text and [`Conflict`]s that
//!   are left, each with the path of its node in the tree and its [`ConflictKind`].
//! - [`Merged::NotHandled`]: the merge is not for this crate, and the caller falls back to
//!   the line merge. The [`NotHandled`] says why: a language unknown or not built, an
//!   input that doesn't parse, a file too large, a result that would not parse.
//!
//! [`merge_path`] finds the language from the path first (see [`Language::from_path`]).
//!
//! # The algorithm
//!
//! Each node of the three trees is merged with its counterparts:
//!
//! 1. If both sides hold the same text, or one side holds the base's text, the merge takes
//!    the text that changed, whole. Nothing below that node is looked at. A side that only
//!    spaced the node again (the same tokens in the same tree) yields to the other side's
//!    change, and two sides that made the same change spaced differently give ours; unless
//!    spaces carry meaning in the language (indentation in Python or YAML: see
//!    [`Table::layout_sensitive`]), where both are a [`ConflictKind::BothChanged`] conflict.
//! 2. Otherwise both sides changed it. A node that has no named children, or whose kind is
//!    *atomic* (comments, strings, and the kinds a [`Table`] lists), or whose kind differs
//!    between the three versions, is a [`ConflictKind::BothChanged`] conflict.
//! 3. Otherwise its named children (the *elements* of the node) are merged as a list.
//!
//! ## Merging a list of elements
//!
//! The elements of the base are matched with the elements of each side, in stages: first
//! the longest common subsequence of identical elements (same kind, same text); then an
//! identical element found once on each side at another place (a move); then elements of
//! one kind with the same *key*, wherever they are (a function with the same name, a pair
//! with the same key: see [`Table`]); then, between the elements matched so far, elements
//! of one kind that look alike (most of their named tokens in common), in order.
//!
//! Each base element is then kept, changed or deleted by each side. Deleted by one side
//! and changed by the other is a conflict ([`ConflictKind::ChangedDeleted`] or
//! [`ConflictKind::DeletedChanged`]); changed by both is merged as a node, recursively.
//! Elements of a side that match nothing in the base are *added* by that side.
//!
//! The order of the result is the base's, or the order of the side that moved elements
//! (an element edited by the other side follows the move). Both sides moving elements in
//! different ways is a [`ConflictKind::BothMoved`] conflict, unless the list's order does
//! not matter. An element added by a side goes after the element it follows on that side.
//! When both sides add elements at the same place, an element both added identically goes
//! in once, and of the others:
//!
//! - in a list whose order does not matter (the [`Table`]'s `unordered` kinds, such as the
//!   items of a Rust module or the members of a class), or when every added element is of
//!   a kind that may stand in any order (the `free` kinds, such as function definitions
//!   and imports), both go in: ours first, then theirs;
//! - otherwise they conflict ([`ConflictKind::BothAdded`]).
//!
//! An element with a key added by both sides identically, even at different places, goes
//! in once. Both sides adding (or renaming to) two different elements with one key is a
//! [`ConflictKind::SameKey`] conflict: two functions with one name would not build. An
//! element without a key added by both sides identically at different places goes in once
//! where order does not matter; elsewhere it is a [`ConflictKind::BothAdded`] conflict,
//! since which place is right is not known, and twice would repeat it.
//!
//! ## Text
//!
//! The merged text is copied from the inputs, never printed again: elements come whole
//! from the side the merge took them from, and the text between two elements (spaces,
//! separators such as commas, keywords and operators) comes from an input in which these
//! two elements stand next to each other, merged three ways when all three have it. Two
//! elements that stand next to each other in no input (two elements added by different
//! sides at one place) are separated by the text that precedes the second one on its
//! side, or by another separator of the same list, or by the [`Table`]'s separator for
//! the list's kind; when the second one starts a line on its side, it starts one here
//! too, at the same indent. What follows an element that a line break ends on its side (a
//! line comment, a line of the C preprocessor), be it the next element or the text that
//! closes the list, starts a new line here too, so as not to join it. The spaces that end
//! an element's node go to the text after the element, where every side has them; but when
//! the node holds a line break, the blanks before it stay with the element, whose last
//! token they end.
//!
//! # Safety
//!
//! - A result that has a parse error no side has is [`NotHandled::ResultUnparsable`] (see
//!   *Parse errors* below: when the sides parse without error, the result must too, even
//!   where the error is a token the parser supposed that the grammar shows in no node).
//! - A clean result never drops a side's change: the algorithm takes every element a side
//!   added and every change a side made, and leaves a conflict where it can't. The result
//!   is checked once more, token by token (a token is a word, a run of letters, digits and
//!   `_`, or a sign): each token must appear a number of times that some way of keeping
//!   base occurrences and adding new ones on each side gives. So every token a side added that
//!   the base lacked is there, what neither side touched is there, and nothing is
//!   repeated. A result that fails this check is [`NotHandled::ChangeLost`].
//! - Each input is at most [`Limits::max_bytes`] long, and the merge stops past
//!   [`Limits::max_work`] steps.
//!
//! # Parse errors
//!
//! A grammar may fail on parts of a file that its compiler takes: in C, a macro after a
//! parameter (`int flags UNUSED`) or used as a loop (`for_each_item(item, list) { ... }`).
//! The parser marks such a part as an error and parses the rest. An input may have
//! errors in up to [`Limits::max_unparsed`] thousandths of its length; with more, it is
//! [`NotHandled::Unparsable`]. The merge leaves errors alone: an error node is taken whole
//! from the side that changed it and is a conflict if both did, and a token the parser
//! supposed is no element. The result may have parse errors only where a side has them:
//! each error of the result, told by its kind, its text and the whole line it starts
//! on, must be found as many times among the errors of ours and theirs together. So
//! the merge adds no error of its own.
//!
//! # Languages
//!
//! Each [`Language`] is plain data: a grammar handle (behind a cargo feature named after
//! the language, all on by default), the names and extensions it is known by, and a
//! [`Table`] of node kinds that the algorithm reads. [`merge_with`] takes any tree-sitter
//! grammar and any table, so a grammar loaded some other way can bring its own.
//!
//! # Files from anyone
//!
//! The grammars are C. A program that merges files it did not write (a server, a daemon
//! that merges what a server sends) merges them in [`sandbox`] workers: processes of the
//! program itself that a seccomp filter locks down, so that a file that hits a bug of a
//! grammar can reach nothing but the merge of that file.

mod diff;
mod language;
mod merge;
mod merger;
pub mod sandbox;
mod table;
mod tables;

pub use language::Language;
pub use merge::{Chunk, Conflict, ConflictKind, Conflicted, Merged, NotHandled, Segment, Side};
pub use table::Table;

/// The bounds of one merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The largest input, in bytes. A larger base, ours or theirs is
    /// [`NotHandled::TooLarge`].
    pub max_bytes: usize,
    /// The most steps the merge may take (one step for each element of a list it merges,
    /// each element it compares, each step of a diff). Past it, the merge is
    /// [`NotHandled::TooMuchWork`].
    pub max_work: u64,
    /// How much of an input may lie in parse errors, in thousandths of its length (a
    /// missing token counts one byte): an input with more is [`NotHandled::Unparsable`].
    /// 0 turns away any input with an error. See *Parse errors* in the crate documentation.
    pub max_unparsed: u16,
}

impl Default for Limits {
    /// 4 MiB per input, 20 million steps (a few hundred milliseconds at worst), and a
    /// tenth of an input in parse errors.
    fn default() -> Self {
        Self {
            max_bytes: 4 << 20,
            max_work: 20_000_000,
            max_unparsed: 100,
        }
    }
}

/// Merges `ours` and `theirs`, two versions of `base`, as source files in `language`.
///
/// See the [crate documentation](crate) for what it answers.
pub fn merge(language: Language, base: &[u8], ours: &[u8], theirs: &[u8]) -> Merged {
    match language.grammar() {
        Some(grammar) => merge_with(
            &grammar,
            language.table(),
            base,
            ours,
            theirs,
            &Limits::default(),
        ),
        None => trivial(base, ours, theirs)
            .unwrap_or(Merged::NotHandled(NotHandled::LanguageNotBuilt(language))),
    }
}

/// Merges `ours` and `theirs`, two versions of `base`, as source files of the language
/// that `path` names (see [`Language::from_path`]).
///
/// When the path could name several languages (a `.h` file may be C, C++ or Objective-C),
/// each is tried in turn and the first whose grammar parses the three inputs without
/// error answers; if none does, the first that parses them within
/// [`Limits::max_unparsed`]. A path that names no language is
/// [`NotHandled::UnknownLanguage`].
pub fn merge_path(path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Merged {
    if let Some(merged) = trivial(base, ours, theirs) {
        return merged;
    }
    by_path(
        path,
        |language, limits| match language.grammar() {
            Some(grammar) => merge_with(&grammar, language.table(), base, ours, theirs, limits),
            None => Merged::NotHandled(NotHandled::LanguageNotBuilt(language)),
        },
        |merged| match merged {
            Merged::NotHandled(why) => Some(*why),
            _ => None,
        },
    )
    .unwrap_or_else(Merged::NotHandled)
}

/// The candidates of [`merge_path`] tried in turn: `merge` merges as one language within
/// limits, and `not_handled` says why an answer is not handled, if it is not. The first
/// answer that is neither a language not built nor an input that doesn't parse answers;
/// else the reason of the first that is.
fn by_path<T>(
    path: &str,
    mut merge: impl FnMut(Language, &Limits) -> T,
    not_handled: impl Fn(&T) -> Option<NotHandled>,
) -> Result<T, NotHandled> {
    let candidates = Language::candidates_for_path(path);
    let strict = Limits {
        max_unparsed: 0,
        ..Limits::default()
    };
    let passes: &[Limits] = if candidates.len() > 1 {
        &[strict, Limits::default()]
    } else {
        &[Limits::default()]
    };
    let mut last = None;
    for limits in passes {
        for &language in candidates {
            let answer = merge(language, limits);
            match not_handled(&answer) {
                Some(why @ (NotHandled::Unparsable(_) | NotHandled::LanguageNotBuilt(_))) => {
                    last.get_or_insert(why);
                }
                _ => return Ok(answer),
            }
        }
    }
    Err(last.unwrap_or(NotHandled::UnknownLanguage))
}

/// Merges `ours` and `theirs`, two versions of `base`, with any tree-sitter grammar and
/// any table, within `limits`.
pub fn merge_with(
    grammar: &tree_sitter::Language,
    table: &Table<'_>,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    limits: &Limits,
) -> Merged {
    merge::merge(grammar, table, base, ours, theirs, limits)
}

/// The merges that need no grammar: both sides the same, or one side unchanged.
fn trivial(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Merged> {
    if ours == theirs || base == theirs {
        Some(Merged::Clean(ours.to_vec()))
    } else if base == ours {
        Some(Merged::Clean(theirs.to_vec()))
    } else {
        None
    }
}
