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
    /// by both sides all go in when every one of them is free (comments are free). An
    /// entry `parent/kind` makes elements of `kind` free only in a list of `parent`: a
    /// declaration at the top of a C file, not one among the statements of a function.
    pub free: &'a [&'a str],
    /// Kinds of nodes merged whole: two different changes inside one of them conflict.
    pub atomic: &'a [&'a str],
    /// Kinds of elements whose key is their whole text, spaces aside: imports, includes.
    pub keyed_by_text: &'a [&'a str],
    /// Kinds of elements that are free when their text starts with one of these patterns:
    /// imports written as calls or commands, such as `require` in Ruby or `source` in a
    /// shell script. In a pattern, `*` stands for the shortest text on one line that lets
    /// the rest match, and at its end for the rest of the line. What the pattern matches,
    /// spaces aside, is the element's key (the shortest match when several patterns do):
    /// `require *` keys a `require` by its whole line, `def *(` an Elixir function by its
    /// name, so that both sides adding clauses to one function conflict.
    pub free_by_text: &'a [(&'a str, &'a [&'a str])],
    /// Kinds of elements whose key is the text of these paths, joined: a path is steps
    /// joined by `.`, each a field's name, `@first` (the first named child) or `:kind`
    /// (the first named child of that kind). An `impl` block is known by its trait and
    /// its type, a Kotlin function by its name and its parameters.
    pub keys: &'a [(&'a str, &'a [&'a str])],
    /// The text to put between two elements added to a list of this kind when no input
    /// has two elements of that list next to each other.
    pub separators: &'a [(&'a str, &'a str)],
    /// Whether the spaces between tokens carry meaning in this language: indentation that
    /// makes blocks (Python, YAML, Haskell), tabs that start a recipe (Makefiles). By
    /// default a node that one side only spaced again (re-indented, re-wrapped) and the
    /// other side changed takes the change and drops the new spacing; here that is a
    /// [`ConflictKind::BothChanged`](crate::ConflictKind::BothChanged) conflict, and so is
    /// a node both sides changed alike but spaced differently. And the text both sides put
    /// between two elements where the base had none must be the same on both sides byte
    /// for byte, not merely the same but for its spaces.
    pub layout_sensitive: bool,
}
