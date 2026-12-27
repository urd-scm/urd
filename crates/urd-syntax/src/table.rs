//! What the merge needs to know of a language, beyond its grammar: plain data.

/// The node kinds of one grammar that the merge treats in a special way, by name.
///
/// A table is plain data: the names of node kinds as the grammar's `node-types.json` gives
/// them (named kinds only), and the names of fields. Names the grammar doesn't know are
/// ignored. A kind no list names is merged the default way: its named children form an
/// ordered list, and an element has no key unless it has a `name` or `key` field, or the
/// identity it would have through a `declarator`, `declaration` or `definition` field.
///
/// Kinds whose name contains `comment`, `string`, `heredoc` or `regex` are always atomic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Table<'a> {
    /// Kinds of nodes whose children may stand in any order: the items of a module, the
    /// members of a class, the keys of an object, the entries of a dependency table.
    /// Elements added by both sides at one place of such a list both go in, and both
    /// sides reordering it is not a conflict (ours' order wins).
    pub unordered: &'a [&'a str],
    /// Kinds of elements that may stand in any order wherever they are, though their list
    /// is ordered: function and class definitions, imports. Elements added at one place
    /// by both sides all go in when every one of them is free (comments are free).
    pub free: &'a [&'a str],
    /// Kinds of nodes merged whole: two different changes inside one of them conflict.
    pub atomic: &'a [&'a str],
    /// Kinds of elements whose key is their whole text, spaces aside: imports, includes.
    pub keyed_by_text: &'a [&'a str],
    /// Kinds of elements whose key is the text of these fields, joined (`"@first"` stands
    /// for the first named child): an `impl` block is known by its trait and its type.
    pub keys: &'a [(&'a str, &'a [&'a str])],
    /// The text to put between two elements added to a list of this kind when no input
    /// has two elements of that list next to each other.
    pub separators: &'a [(&'a str, &'a str)],
}
