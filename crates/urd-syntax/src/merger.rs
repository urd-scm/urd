//! The algorithm: three trees merged node by node (see the crate documentation).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use tree_sitter::{Node, Parser, Tree};

use crate::diff::{hash, lcs};
use crate::merge::{Chunk, Conflict, ConflictKind, Conflicted, Merged, NotHandled, Segment, Side};
use crate::{Limits, Table};

type Result<T> = std::result::Result<T, NotHandled>;

/// The three sides, in this order everywhere: base, ours, theirs.
const SIDES: [Side; 3] = [Side::Base, Side::Ours, Side::Theirs];

fn index(side: Side) -> usize {
    match side {
        Side::Base => 0,
        Side::Ours => 1,
        Side::Theirs => 2,
    }
}

/// The deepest the merge goes into nested nodes that both sides changed.
const MAX_DEPTH: usize = 256;

/// The most tokens of an element compared to find elements that look alike.
const MAX_TOKENS: usize = 256;

/// How alike two elements must be (in thousandths: twice the tokens in common over the
/// tokens of both) to be taken for one element changed, when other candidates are near.
const ALIKE: u32 = 300;

/// How alike two elements with different keys must be to be taken for one element
/// renamed.
const ALIKE_RENAMED: u32 = 500;

pub(crate) fn merge(
    grammar: &tree_sitter::Language,
    table: &Table<'_>,
    texts: [&[u8]; 3],
    limits: &Limits,
) -> Result<Merged> {
    if texts.iter().any(|text| text.len() > limits.max_bytes) {
        return Err(NotHandled::TooLarge);
    }
    let mut parser = Parser::new();
    parser
        .set_language(grammar)
        .map_err(|_| NotHandled::GrammarRefused)?;
    // The base parsed whole, each side again from it, reusing what they share.
    let mut work = 0;
    let mut trees: Vec<Tree> = Vec::with_capacity(3);
    for (side, text) in SIDES.into_iter().zip(texts) {
        let tree = match trees.first() {
            None => parser.parse(text, None),
            Some(base) => parse_after(&mut parser, base, texts[0], text, &mut work),
        }
        .ok_or(NotHandled::Unparsable(side))?;
        if tree.root_node().has_error()
            && unparsed(&tree, &mut work) * 1000 > text.len() * usize::from(limits.max_unparsed)
        {
            return Err(NotHandled::Unparsable(side));
        }
        trees.push(tree);
    }
    let kinds = Kinds::new(grammar, table);
    let mut merger = Merger {
        texts,
        kinds: &kinds,
        work,
        max_work: limits.max_work,
        path: Vec::new(),
    };
    let roots = [
        trees[0].root_node(),
        trees[1].root_node(),
        trees[2].root_node(),
    ];
    let whole = [0..texts[0].len(), 0..texts[1].len(), 0..texts[2].len()];
    let mut pieces = Vec::new();
    merger.both_changed(roots, &whole, &mut pieces)?;
    let chunks = render(&texts, pieces);
    if chunks
        .iter()
        .any(|chunk| matches!(chunk, Chunk::Conflict(_)))
    {
        return Ok(Merged::Conflicts(Conflicted::new(chunks)));
    }
    let result = match chunks.into_iter().next() {
        Some(Chunk::Text(text)) => text,
        _ => Vec::new(),
    };
    let tree = parse_after(&mut parser, &trees[1], texts[1], &result, &mut merger.work)
        .ok_or(NotHandled::ResultUnparsable)?;
    if tree.root_node().has_error() {
        // No error at all when neither side has one, whatever the parser made of it.
        if !trees[1].root_node().has_error() && !trees[2].root_node().has_error() {
            return Err(NotHandled::ResultUnparsable);
        }
        // Only errors that a side has too, the same on the same line: none the merge made.
        let mut sides = BTreeMap::new();
        for at in [1, 2] {
            errors(&trees[at], texts[at], &mut sides, &mut merger.work);
        }
        let mut in_result = BTreeMap::new();
        errors(&tree, &result, &mut in_result, &mut merger.work);
        if in_result
            .iter()
            .any(|(error, count)| sides.get(error).is_none_or(|sides| sides < count))
        {
            return Err(NotHandled::ResultUnparsable);
        }
    }
    merger.check_changes_kept(&result)?;
    Ok(Merged::Clean(result))
}

/// The nodes of a tree that the grammar couldn't parse, outermost first: an `ERROR` node,
/// or a token the parser had to suppose (a missing node, of no length), with nothing
/// below them. A token the grammar hides is no node, even supposed (in C, the line break
/// that ends a line of the preprocessor): the innermost node that holds such an error and
/// shows none below it stands for it, and `each` is told so.
fn for_each_error<'t>(tree: &'t Tree, work: &mut u64, mut each: impl FnMut(Node<'t>, Hidden)) {
    let root = tree.root_node();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        *work += 1;
        let mut error = node.is_error() || node.is_missing();
        if error {
            each(node, Hidden::No);
        } else if node.has_error() {
            let mut children = node.walk();
            *work += u64::from(node.child_count());
            if !node.children(&mut children).any(|child| child.has_error()) {
                each(node, Hidden::Within);
                error = true;
            }
        }
        // Into the node, if errors lie below; else on to the next one.
        if !error && node.has_error() && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.node() == root {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            cursor.goto_parent();
        }
    }
}

/// Whether an error [`for_each_error`] finds is the node itself, or a token hidden within it.
#[derive(Clone, Copy)]
enum Hidden {
    No,
    Within,
}

/// How many bytes of a parsed text lie in errors, a missing node counting one, and so a
/// hidden one (a missing token is all that a grammar can hide).
fn unparsed(tree: &Tree, work: &mut u64) -> usize {
    let mut bytes = 0;
    for_each_error(tree, work, |node, hidden| {
        bytes += match hidden {
            Hidden::No => (node.end_byte() - node.start_byte()).max(1),
            Hidden::Within => 1,
        };
    });
    bytes
}

/// Counts the errors of a parsed text, each told by its kind (the token missing, `ERROR`,
/// or the kind of the node that hides it), its text and the line it starts on.
fn errors(
    tree: &Tree,
    text: &[u8],
    counts: &mut BTreeMap<(u16, Vec<u8>, Vec<u8>), usize>,
    work: &mut u64,
) {
    for_each_error(tree, work, |node, _| {
        let (start, end) = (node.start_byte(), node.end_byte().max(node.start_byte()));
        let line_start = text[..start]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        let line_end = text[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(text.len(), |length| start + length);
        let key = (
            node.kind_id(),
            text[start..end].to_vec(),
            text[line_start..line_end].to_vec(),
        );
        *counts.entry(key).or_insert(0) += 1;
    });
}

/// Where the text of an element that starts at `start` and whose node ends at `end` ends:
/// before the spaces that end the node, which go to the text after the element, where every
/// side has them (a line comment may hold its line break, and a line of the C preprocessor
/// does). But when the node holds a line break, the blanks before it stay with the element:
/// they belong to its last token (the value of a C macro may end in blanks, which may stand
/// nowhere else on its line). `start` if the node holds spaces only.
fn element_end(text: &[u8], start: usize, end: usize) -> usize {
    let end = end.max(start);
    let mut written = end;
    while written > start && text[written - 1].is_ascii_whitespace() {
        written -= 1;
    }
    if written == start {
        return start;
    }
    text[written..end]
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')
        .map_or(written, |at| written + at)
}

/// A text without its spaces.
fn without_spaces(text: &[u8]) -> Vec<u8> {
    text.iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect()
}

/// How much of a text a pattern matches at its start, if it does: `*` stands for the
/// shortest text on one line that lets the rest match, and at the end of the pattern for
/// the rest of the line.
fn starts_like(text: &[u8], pattern: &str) -> Option<usize> {
    let mut parts = pattern.as_bytes().split(|&byte| byte == b'*');
    let first = parts.next().unwrap_or_default();
    let mut at = text.strip_prefix(first).map(|_| first.len())?;
    let line_end = |from: usize| {
        text[from..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(text.len(), |length| from + length)
    };
    for part in parts {
        let end = line_end(at);
        if part.is_empty() {
            // A `*` at the end of the pattern, or two in a row: the rest of the line.
            at = end;
            continue;
        }
        let found = text[at..end]
            .windows(part.len())
            .position(|window| window == part)?;
        at += found + part.len();
    }
    Some(at)
}

/// Adds the hashes of the tokens of a text (see [`for_each_token`]).
fn tokens_of(text: &[u8], tokens: &mut Vec<u64>) {
    for_each_token(text, |token| tokens.push(hash(2, token)));
}

/// Calls `each` with every token of a text, in order: runs of letters, digits, `_` and
/// bytes past ASCII, and every other byte that isn't a space, alone.
pub(crate) fn for_each_token(text: &[u8], mut each: impl FnMut(&[u8])) {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii();
    let mut at = 0;
    while at < text.len() {
        let byte = text[at];
        if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        if word(byte) {
            while at < text.len() && word(text[at]) {
                at += 1;
            }
        }
        each(&text[start..at]);
    }
}

/// Parses `text`, a new version of `old_text` (parsed as `old`), reusing the parts of the
/// tree that lie in lines both share: the tree is told of each run of changed lines.
fn parse_after(
    parser: &mut Parser,
    old: &Tree,
    old_text: &[u8],
    text: &[u8],
    work: &mut u64,
) -> Option<Tree> {
    let starts = |text: &[u8]| -> Vec<usize> {
        let mut starts = vec![0];
        starts.extend(
            text.iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'\n')
                .map(|(at, _)| at + 1)
                .filter(|&at| at < text.len()),
        );
        starts
    };
    let (old_starts, new_starts) = (starts(old_text), starts(text));
    let line = |text: &[u8], starts: &[usize], at: usize| -> (usize, usize) {
        (
            starts[at],
            starts.get(at + 1).copied().unwrap_or(text.len()),
        )
    };
    let hashes = |text: &[u8], starts: &[usize]| -> Vec<u64> {
        (0..starts.len())
            .map(|at| {
                let (from, to) = line(text, starts, at);
                hash(3, &text[from..to])
            })
            .collect()
    };
    let (old_lines, new_lines) = (hashes(old_text, &old_starts), hashes(text, &new_starts));
    let mut pairs = lcs(&old_lines, &new_lines, work);
    pairs.push((old_lines.len(), new_lines.len()));
    // The runs of lines between matched lines, as byte ranges of each text.
    let offset =
        |text: &[u8], starts: &[usize], at: usize| starts.get(at).copied().unwrap_or(text.len());
    let mut runs = Vec::new();
    let (mut old_at, mut new_at) = (0, 0);
    for (old_match, new_match) in pairs {
        if old_match > old_at || new_match > new_at {
            runs.push((
                offset(old_text, &old_starts, old_at),
                offset(old_text, &old_starts, old_match),
                offset(text, &new_starts, new_at),
                offset(text, &new_starts, new_match),
            ));
        }
        (old_at, new_at) = (old_match + 1, new_match + 1);
    }
    // Told from the last run to the first, each run's start is where the old text has it.
    let mut tree = old.clone();
    let point = |at: usize| -> tree_sitter::Point {
        let row = old_starts
            .partition_point(|&start| start <= at)
            .saturating_sub(1);
        tree_sitter::Point {
            row,
            column: at - old_starts[row],
        }
    };
    let advance = |from: tree_sitter::Point, span: &[u8]| -> tree_sitter::Point {
        let rows = span.split(|&byte| byte == b'\n').count() - 1;
        let tail = span.iter().rev().take_while(|&&byte| byte != b'\n').count();
        if rows == 0 {
            tree_sitter::Point {
                row: from.row,
                column: from.column + tail,
            }
        } else {
            tree_sitter::Point {
                row: from.row + rows,
                column: tail,
            }
        }
    };
    for &(old_start, old_end, new_start, new_end) in runs.iter().rev() {
        let start_position = point(old_start);
        tree.edit(&tree_sitter::InputEdit {
            start_byte: old_start,
            old_end_byte: old_end,
            new_end_byte: old_start + (new_end - new_start),
            start_position,
            old_end_position: advance(start_position, &old_text[old_start..old_end]),
            new_end_position: advance(start_position, &text[new_start..new_end]),
        });
    }
    *work += (old_lines.len() + new_lines.len()) as u64;
    parser.parse(text, Some(&tree))
}

/// The table, read once: by kind id.
struct Kinds<'t> {
    unordered: Vec<bool>,
    free: Vec<bool>,
    /// For each kind, the kinds of the lists in which it is free.
    free_in: Vec<Vec<u16>>,
    atomic: Vec<bool>,
    keyed_by_text: Vec<bool>,
    /// For each kind, the patterns that make an element of that kind free.
    free_by_text: Vec<&'t [&'t str]>,
    /// For each kind, the paths to the nodes whose text is its key, if the table says.
    keys: Vec<Option<Vec<Vec<Step<'t>>>>>,
    separators: Vec<Option<&'t str>>,
    /// Whether spaces carry meaning: a change of spacing is never dropped.
    layout_sensitive: bool,
    /// The fields that give an element's key by default: its own, then those it goes
    /// through.
    key_fields: Vec<u16>,
    through_fields: Vec<u16>,
}

/// A step on the path to a key: a field, the first named child, or the first named child
/// of a kind.
#[derive(Clone, Copy)]
enum Step<'t> {
    Field(u16),
    First,
    Kind(&'t str),
}

impl<'t> Kinds<'t> {
    fn new(grammar: &tree_sitter::Language, table: &Table<'t>) -> Self {
        let count = grammar.node_kind_count();
        // The ids of the named kinds of each name (a grammar may give one name to several).
        let ids_named = |wanted: &str| -> Vec<u16> {
            (0..count)
                .filter_map(|id| u16::try_from(id).ok())
                .filter(|&id| {
                    grammar.node_kind_is_named(id) && grammar.node_kind_for_id(id) == Some(wanted)
                })
                .collect()
        };
        let mut kinds = Kinds {
            unordered: vec![false; count],
            free: vec![false; count],
            free_in: vec![Vec::new(); count],
            atomic: vec![false; count],
            keyed_by_text: vec![false; count],
            free_by_text: vec![&[]; count],
            keys: vec![None; count],
            separators: vec![None; count],
            layout_sensitive: table.layout_sensitive,
            key_fields: ["name", "key"]
                .iter()
                .filter_map(|field| grammar.field_id_for_name(field))
                .map(u16::from)
                .collect(),
            through_fields: ["declarator", "declaration", "definition"]
                .iter()
                .filter_map(|field| grammar.field_id_for_name(field))
                .map(u16::from)
                .collect(),
        };
        for id in 0..count {
            let Ok(id16) = u16::try_from(id) else { break };
            if !grammar.node_kind_is_named(id16) {
                continue;
            }
            let Some(name) = grammar.node_kind_for_id(id16) else {
                continue;
            };
            kinds.unordered[id] = table.unordered.contains(&name);
            kinds.free[id] = table.free.contains(&name);
            for entry in table.free {
                if let Some((parent, kind)) = entry.split_once('/')
                    && kind == name
                {
                    kinds.free_in[id].extend(ids_named(parent));
                }
            }
            kinds.atomic[id] = table.atomic.contains(&name)
                || ["comment", "string", "heredoc", "regex"]
                    .iter()
                    .any(|part| name.contains(part));
            kinds.keyed_by_text[id] = table.keyed_by_text.contains(&name);
            if let Some((_, patterns)) = table.free_by_text.iter().find(|(kind, _)| *kind == name) {
                kinds.free_by_text[id] = patterns;
            }
            if let Some((_, paths)) = table.keys.iter().find(|(kind, _)| *kind == name) {
                let paths: Option<Vec<Vec<Step<'t>>>> = paths
                    .iter()
                    .map(|path| {
                        path.split('.')
                            .map(|step| {
                                if step == "@first" {
                                    Some(Step::First)
                                } else if let Some(kind) = step.strip_prefix(':') {
                                    Some(Step::Kind(kind))
                                } else {
                                    grammar
                                        .field_id_for_name(step)
                                        .map(|field| Step::Field(u16::from(field)))
                                }
                            })
                            .collect()
                    })
                    .collect();
                kinds.keys[id] = paths;
            }
            kinds.separators[id] = table
                .separators
                .iter()
                .find(|(kind, _)| *kind == name)
                .map(|(_, separator)| *separator);
        }
        kinds
    }

    fn get(list: &[bool], kind: u16) -> bool {
        list.get(usize::from(kind)).copied().unwrap_or(false)
    }
}

/// A named child of a node: an element of its list.
#[derive(Clone, Copy)]
struct Element<'t> {
    node: Node<'t>,
    /// Where its text starts and ends: the node's range, without the spaces that end it
    /// (but the blanks before a line break it holds: see [`element_end`]).
    start: usize,
    end: usize,
    kind: u16,
    /// The hash of its kind and text.
    hash: u64,
    /// The hash of its kind and key, if it has a key.
    key: Option<u64>,
    /// Whether it may stand in any order: its kind is free, or its text makes it free.
    free: bool,
}

/// The elements of a node in one version, with the range the node covers there.
struct List<'t> {
    side: Side,
    elements: Vec<Element<'t>>,
    start: usize,
    end: usize,
}

impl List<'_> {
    fn len(&self) -> usize {
        self.elements.len()
    }

    /// The text before element `at` (from the previous element, or the start), or after
    /// the last element when `at` is the length.
    fn slot(&self, at: usize) -> (usize, usize) {
        let from = match at.checked_sub(1) {
            Some(previous) => self.elements[previous].end,
            None => self.start,
        };
        let to = self
            .elements
            .get(at)
            .map_or(self.end, |element| element.start);
        (from.min(to), to)
    }
}

/// A piece of the merged file.
enum Piece {
    Span(Side, usize, usize),
    Owned(Vec<u8>),
    Conflict(Conflict),
}

/// What a base element became on one side.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Matched to this element of the side; `true` if their texts are equal.
    Kept(usize, bool),
    Deleted,
}

/// The matching of the base's elements with a side's.
struct Matching {
    forward: Vec<Fate>,
    /// For each element of the side, the base element it matches.
    backward: Vec<Option<usize>>,
}

/// An element of the merged list, to find the text between two of them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Id {
    Start,
    Base(usize),
    Ours(usize),
    Theirs(usize),
    End,
}

/// Where an element with a key comes from, on one side.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Added: the side's element at this position.
    Added(usize),
    /// The base element at this position, with another key.
    Renamed(usize),
}

/// An entry of the merged list.
struct Item {
    /// The ids before and after it, for the text around it.
    first: Id,
    last: Id,
    pieces: Vec<Piece>,
}

struct Merger<'a, 't> {
    texts: [&'a [u8]; 3],
    kinds: &'a Kinds<'t>,
    work: u64,
    max_work: u64,
    path: Vec<Segment>,
}

impl<'n> Merger<'_, '_> {
    fn charge(&mut self, steps: usize) -> Result<()> {
        self.work += steps as u64;
        if self.work > self.max_work {
            Err(NotHandled::TooMuchWork)
        } else {
            Ok(())
        }
    }

    fn text(&self, side: Side, start: usize, end: usize) -> &[u8] {
        &self.texts[index(side)][start..end]
    }

    fn node_text(&self, side: Side, node: Node<'_>) -> &[u8] {
        self.text(side, node.start_byte(), node.end_byte())
    }

    /// Merges three versions of one element: takes the side that changed it, or merges it
    /// if both did.
    fn merge_node(&mut self, elements: [Element<'n>; 3], out: &mut Vec<Piece>) -> Result<()> {
        let [base, ours, theirs] = elements;
        let texts = [
            self.text(Side::Base, base.start, base.end),
            self.text(Side::Ours, ours.start, ours.end),
            self.text(Side::Theirs, theirs.start, theirs.end),
        ];
        if texts[1] == texts[2] || texts[0] == texts[2] {
            out.push(Piece::Span(Side::Ours, ours.start, ours.end));
        } else if texts[0] == texts[1] {
            out.push(Piece::Span(Side::Theirs, theirs.start, theirs.end));
        } else if self.same_but_spacing([(Side::Ours, ours.node), (Side::Theirs, theirs.node)])?
            || self.same_but_spacing([(Side::Base, base.node), (Side::Theirs, theirs.node)])?
        {
            // The same code but for its spaces, or theirs only spaced again: ours, unless
            // spaces carry meaning.
            if self.kinds.layout_sensitive {
                self.spacing_conflict(elements, out);
            } else {
                out.push(Piece::Span(Side::Ours, ours.start, ours.end));
            }
        } else if self.same_but_spacing([(Side::Base, base.node), (Side::Ours, ours.node)])? {
            if self.kinds.layout_sensitive {
                self.spacing_conflict(elements, out);
            } else {
                out.push(Piece::Span(Side::Theirs, theirs.start, theirs.end));
            }
        } else {
            let ranges = elements.map(|element| element.start..element.end);
            self.both_changed(elements.map(|element| element.node), &ranges, out)?;
        }
        Ok(())
    }

    /// A node both sides changed, one of them (or both, alike) only in its spacing, in a
    /// language whose spaces carry meaning: a conflict over the whole node, at its path.
    fn spacing_conflict(&mut self, elements: [Element<'n>; 3], out: &mut Vec<Piece>) {
        let segment = self.segment(elements[0].node);
        self.path.push(segment);
        let ranges = elements.map(|element| element.start..element.end);
        out.push(self.conflict(ConflictKind::BothChanged, &ranges));
        self.path.pop();
    }

    /// Whether two nodes hold the same tokens (leaves of the same kinds and texts) in the
    /// same tree, whatever the spaces between them: a change of layout only.
    fn same_but_spacing(&mut self, nodes: [(Side, Node<'n>); 2]) -> Result<bool> {
        let [(side_a, a), (side_b, b)] = nodes;
        if a.kind_id() != b.kind_id() || a.descendant_count() != b.descendant_count() {
            return Ok(false);
        }
        // Tokens and text of their own the same in both: the same bytes but for spaces. A
        // look at the bytes first, which turns most nodes away without a walk.
        self.charge(a.end_byte() - a.start_byte() + b.end_byte() - b.start_byte())?;
        let (text_a, text_b) = (self.node_text(side_a, a), self.node_text(side_b, b));
        let not_space = |byte: &&u8| !byte.is_ascii_whitespace();
        if !text_a
            .iter()
            .filter(not_space)
            .eq(text_b.iter().filter(not_space))
        {
            return Ok(false);
        }
        self.charge(a.descendant_count())?;
        let (mut cursor_a, mut cursor_b) = (a.walk(), b.walk());
        loop {
            let (node_a, node_b) = (cursor_a.node(), cursor_b.node());
            if node_a.kind_id() != node_b.kind_id() || node_a.child_count() != node_b.child_count()
            {
                return Ok(false);
            }
            // A leaf, or a node with text of its own between its children (the content of a
            // string whose quotes are its children): its text must be the same.
            let whole = node_a.child_count() == 0
                || self.has_own_text(side_a, node_a)
                || self.has_own_text(side_b, node_b);
            if whole && self.node_text(side_a, node_a) != self.node_text(side_b, node_b) {
                return Ok(false);
            }
            // The next node in order, the same steps in both trees.
            if !whole && cursor_a.goto_first_child() {
                cursor_b.goto_first_child();
                continue;
            }
            loop {
                if cursor_a.node() == a {
                    return Ok(true);
                }
                if cursor_a.goto_next_sibling() {
                    cursor_b.goto_next_sibling();
                    break;
                }
                cursor_a.goto_parent();
                cursor_b.goto_parent();
            }
        }
    }

    /// Whether a node has text of its own, not spaces, outside its children.
    fn has_own_text(&self, side: Side, node: Node<'_>) -> bool {
        let written = |from: usize, to: usize| {
            from < to
                && self
                    .text(side, from, to)
                    .iter()
                    .any(|byte| !byte.is_ascii_whitespace())
        };
        let mut at = node.start_byte();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if written(at, child.start_byte()) {
                return true;
            }
            at = child.end_byte();
        }
        written(at, node.end_byte())
    }

    /// Merges a node both sides changed, covering these ranges of the three texts.
    fn both_changed(
        &mut self,
        nodes: [Node<'n>; 3],
        ranges: &[std::ops::Range<usize>; 3],
        out: &mut Vec<Piece>,
    ) -> Result<()> {
        let kind = nodes[0].kind_id();
        let segment = self.segment(nodes[0]);
        self.path.push(segment);
        let result = if self.path.len() > MAX_DEPTH {
            Err(NotHandled::TooMuchWork)
        } else if nodes[1].kind_id() != kind
            || nodes[2].kind_id() != kind
            || Kinds::get(&self.kinds.atomic, kind)
            || nodes.iter().any(Node::is_error)
        {
            out.push(self.conflict(ConflictKind::BothChanged, ranges));
            Ok(())
        } else {
            let lists = [0, 1, 2].map(|at| self.list(SIDES[at], nodes[at], &ranges[at]));
            if lists.iter().all(|list| list.elements.is_empty()) {
                out.push(self.conflict(ConflictKind::BothChanged, ranges));
                Ok(())
            } else {
                self.merge_list(kind, &lists, out)
            }
        };
        self.path.pop();
        result
    }

    /// A conflict over these ranges of the three texts, at the current path.
    fn conflict(&self, kind: ConflictKind, ranges: &[std::ops::Range<usize>; 3]) -> Piece {
        Piece::Conflict(Conflict {
            path: self.path.clone(),
            kind,
            base: self
                .text(Side::Base, ranges[0].start, ranges[0].end)
                .to_vec(),
            ours: self
                .text(Side::Ours, ranges[1].start, ranges[1].end)
                .to_vec(),
            theirs: self
                .text(Side::Theirs, ranges[2].start, ranges[2].end)
                .to_vec(),
        })
    }

    /// The segment of the path for a base node: its kind and its key.
    fn segment(&self, node: Node<'_>) -> Segment {
        let name = self.key_text(Side::Base, node).map(|key| {
            // On one line: each run of spaces as one space.
            let key = String::from_utf8_lossy(&key)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let mut cut: String = key.chars().take(80).collect();
            if cut.len() < key.len() {
                cut.push('…');
            }
            cut
        });
        Segment {
            kind: node.kind().to_owned(),
            name,
        }
    }

    /// The elements of a node: its named children.
    fn list(&self, side: Side, node: Node<'n>, range: &std::ops::Range<usize>) -> List<'n> {
        let mut elements = Vec::new();
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                // A node of spaces only, or of no text (a token the parser supposed), is
                // no element: its spaces are text between elements.
                let start = child.start_byte();
                let end = element_end(self.texts[index(side)], start, child.end_byte());
                if child.is_named() && end > start {
                    let kind = child.kind_id();
                    let element_text = self.text(side, start, end);
                    // The shortest match of a pattern that makes it free is its key.
                    let matched =
                        self.kinds
                            .free_by_text
                            .get(usize::from(kind))
                            .and_then(|patterns| {
                                patterns
                                    .iter()
                                    .filter_map(|pattern| starts_like(element_text, pattern))
                                    .min()
                            });
                    let by_text = matched.is_some();
                    let key = match matched {
                        Some(length) => Some(without_spaces(&element_text[..length])),
                        None => self.key_text(side, child),
                    };
                    elements.push(Element {
                        node: child,
                        start,
                        end,
                        kind,
                        hash: hash(u64::from(kind), element_text),
                        key: key.map(|key| hash(u64::from(kind) ^ 0x6b65_7973, &key)),
                        free: by_text
                            || Kinds::get(&self.kinds.free, kind)
                            || self
                                .kinds
                                .free_in
                                .get(usize::from(kind))
                                .is_some_and(|parents| parents.contains(&node.kind_id())),
                    });
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        List {
            side,
            elements,
            start: range.start,
            end: range.end,
        }
    }

    /// The key of an element as text: see [`Table`].
    fn key_text(&self, side: Side, node: Node<'_>) -> Option<Vec<u8>> {
        let kind = node.kind_id();
        if Kinds::get(&self.kinds.keyed_by_text, kind) {
            return Some(without_spaces(self.node_text(side, node)));
        }
        if let Some(Some(paths)) = self.kinds.keys.get(usize::from(kind)) {
            let mut key: Vec<u8> = Vec::new();
            let mut any = false;
            for path in paths {
                let mut at = Some(node);
                for step in path {
                    at = at.and_then(|node| match step {
                        Step::Field(field) => node.child_by_field_id(*field),
                        Step::First => node.named_child(0),
                        Step::Kind(kind) => {
                            let mut cursor = node.walk();
                            node.named_children(&mut cursor)
                                .find(|child| child.kind() == *kind)
                        }
                    });
                }
                if let Some(found) = at {
                    if any {
                        key.push(b' ');
                    }
                    key.extend_from_slice(self.node_text(side, found));
                    any = true;
                }
            }
            return any.then_some(key);
        }
        self.default_key(node, 0)
            .map(|found| self.node_text(side, found).to_vec())
    }

    /// The node whose text is an element's key by default: a `name` or `key` field, or the
    /// key of the node a `declarator`, `declaration` or `definition` field holds.
    fn default_key<'k>(&self, node: Node<'k>, depth: usize) -> Option<Node<'k>> {
        for &field in &self.kinds.key_fields {
            if let Some(found) = node.child_by_field_id(field) {
                return Some(found);
            }
        }
        if depth >= 4 {
            return None;
        }
        for &field in &self.kinds.through_fields {
            if let Some(found) = node.child_by_field_id(field) {
                if found.named_child_count() == 0 {
                    return Some(found);
                }
                return self.default_key(found, depth + 1);
            }
        }
        None
    }

    /// The tokens of an element: the hashes of its leaves (atomic nodes count as one
    /// leaf), sorted, at most [`MAX_TOKENS`] of them.
    fn tokens(&mut self, side: Side, node: Node<'_>) -> Result<Vec<u64>> {
        let mut tokens = Vec::new();
        let mut cursor = node.walk();
        let mut visited = 0usize;
        'walk: loop {
            let current = cursor.node();
            visited += 1;
            let leaf =
                current.child_count() == 0 || Kinds::get(&self.kinds.atomic, current.kind_id());
            if leaf {
                if current.is_named() && current.end_byte() > current.start_byte() {
                    tokens.push(hash(1, self.node_text(side, current)));
                    if tokens.len() >= MAX_TOKENS {
                        break;
                    }
                }
            } else if cursor.goto_first_child() {
                continue;
            }
            loop {
                if cursor.node() == node {
                    break 'walk;
                }
                if cursor.goto_next_sibling() {
                    break;
                }
                if !cursor.goto_parent() {
                    break 'walk;
                }
            }
        }
        self.charge(visited)?;
        tokens.sort_unstable();
        Ok(tokens)
    }

    /// How alike two elements are, in thousandths.
    fn alike(a: &[u64], b: &[u64]) -> u32 {
        if a.is_empty() || b.is_empty() {
            return 0;
        }
        let (mut i, mut j, mut common) = (0, 0, 0usize);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    common += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
        u32::try_from(common * 2000 / (a.len() + b.len())).unwrap_or(1000)
    }

    fn same_text(&self, base: &List<'_>, i: usize, side: &List<'_>, j: usize) -> bool {
        let (x, y) = (&base.elements[i], &side.elements[j]);
        x.kind == y.kind
            && self.text(base.side, x.start, x.end) == self.text(side.side, y.start, y.end)
    }

    /// Matches the base's elements with a side's (see the crate documentation).
    fn matching(&mut self, base: &List<'n>, side: &List<'n>) -> Result<Matching> {
        let (nb, ns) = (base.len(), side.len());
        let mut matching = Matching {
            forward: vec![Fate::Deleted; nb],
            backward: vec![None; ns],
        };
        let pair = |matching: &mut Matching, i: usize, j: usize, same: bool| {
            matching.forward[i] = Fate::Kept(j, same);
            matching.backward[j] = Some(i);
        };
        // 1. The longest common subsequence of identical elements.
        let hashes_base: Vec<u64> = base.elements.iter().map(|e| e.hash).collect();
        let hashes_side: Vec<u64> = side.elements.iter().map(|e| e.hash).collect();
        let mut anchors = Vec::new();
        for (i, j) in lcs(&hashes_base, &hashes_side, &mut self.work) {
            if self.same_text(base, i, side, j) {
                pair(&mut matching, i, j, true);
                anchors.push((i, j));
            }
        }
        self.charge(nb + ns)?;
        if anchors.len() == nb && nb == ns {
            return Ok(matching);
        }
        // 2. An identical element found once among the rest of each list: moved.
        let mut seen: BTreeMap<u64, [(u32, usize); 2]> = BTreeMap::new();
        for (i, element) in base.elements.iter().enumerate() {
            if matching.forward[i] == Fate::Deleted {
                let entry = seen.entry(element.hash).or_insert([(0, i), (0, 0)]);
                entry[0].0 += 1;
            }
        }
        for (j, element) in side.elements.iter().enumerate() {
            if matching.backward[j].is_none()
                && let Some(entry) = seen.get_mut(&element.hash)
            {
                entry[1] = (entry[1].0 + 1, j);
            }
        }
        for [(in_base, i), (in_side, j)] in seen.into_values() {
            if in_base == 1 && in_side == 1 && self.same_text(base, i, side, j) {
                pair(&mut matching, i, j, true);
            }
        }
        // 3. Elements of one kind with one key, found once among the rest of each list.
        let mut keyed: BTreeMap<u64, [(u32, usize); 2]> = BTreeMap::new();
        for i in 0..nb {
            if matching.forward[i] == Fate::Deleted
                && let Some(key) = base.elements[i].key
            {
                keyed.entry(key).or_insert([(0, i), (0, 0)])[0].0 += 1;
            }
        }
        for j in 0..ns {
            if matching.backward[j].is_none()
                && let Some(key) = side.elements[j].key
                && let Some(entry) = keyed.get_mut(&key)
            {
                entry[1] = (entry[1].0 + 1, j);
            }
        }
        for [(in_base, i), (in_side, j)] in keyed.into_values() {
            if in_base == 1 && in_side == 1 {
                let same = self.same_text(base, i, side, j);
                pair(&mut matching, i, j, same);
            }
        }
        // 4. Between the anchors of stage 1, elements of one kind that look alike.
        let mut previous: (usize, usize) = (0, 0);
        anchors.push((nb, ns));
        for (next_i, next_j) in anchors {
            let gap_base: Vec<usize> = (previous.0..next_i)
                .filter(|&i| matching.forward[i] == Fate::Deleted)
                .collect();
            let gap_side: Vec<usize> = (previous.1..next_j)
                .filter(|&j| matching.backward[j].is_none())
                .collect();
            if !gap_base.is_empty() && !gap_side.is_empty() {
                for (i, j) in self.pair_gap(base, side, &gap_base, &gap_side)? {
                    let same = self.same_text(base, i, side, j);
                    pair(&mut matching, i, j, same);
                }
            }
            previous = (next_i + 1, next_j + 1);
        }
        Ok(matching)
    }

    /// Pairs the elements of a gap that look alike, in order.
    fn pair_gap(
        &mut self,
        base: &List<'n>,
        side: &List<'n>,
        gap_base: &[usize],
        gap_side: &[usize],
    ) -> Result<Vec<(usize, usize)>> {
        let (m, n) = (gap_base.len(), gap_side.len());
        self.charge(m * n)?;
        // The score of a pair: how alike, if they may pair at all.
        // The tokens of each element weighed, computed once: base's, then the side's.
        let mut tokens: [BTreeMap<usize, Vec<u64>>; 2] = [BTreeMap::new(), BTreeMap::new()];
        let mut score =
            |merger: &mut Self, i: usize, j: usize, alone: bool| -> Result<Option<u32>> {
                let (x, y) = (&base.elements[i], &side.elements[j]);
                if x.kind != y.kind {
                    return Ok(None);
                }
                let keys = (x.key, y.key);
                let renamed = keys.0.is_some() && keys.1.is_some() && keys.0 != keys.1;
                let keyed = keys.0.is_some() || keys.1.is_some();
                if alone && !keyed {
                    return Ok(Some(1));
                }
                if let Entry::Vacant(entry) = tokens[0].entry(i) {
                    entry.insert(merger.tokens(base.side, x.node)?);
                }
                if let Entry::Vacant(entry) = tokens[1].entry(j) {
                    entry.insert(merger.tokens(side.side, y.node)?);
                }
                let alike = Self::alike(&tokens[0][&i], &tokens[1][&j]);
                let needed = if renamed && !alone {
                    ALIKE_RENAMED
                } else {
                    ALIKE
                };
                Ok((alike >= needed).then_some(alike + 1))
            };
        if m == 1 && n == 1 {
            return Ok(match score(self, gap_base[0], gap_side[0], true)? {
                Some(_) => vec![(gap_base[0], gap_side[0])],
                None => Vec::new(),
            });
        }
        if m * n > 2500 {
            // Too many to weigh every pair: in order, each with the next one that fits.
            let mut pairs = Vec::new();
            let mut from = 0;
            for &i in gap_base {
                for (offset, &j) in gap_side[from..].iter().enumerate() {
                    if score(self, i, j, false)?.is_some() {
                        pairs.push((i, j));
                        from += offset + 1;
                        break;
                    }
                }
            }
            return Ok(pairs);
        }
        // The pairs in order with the most pairs, then the most alike.
        let mut scores = vec![None; m * n];
        for (a, &i) in gap_base.iter().enumerate() {
            for (b, &j) in gap_side.iter().enumerate() {
                scores[a * n + b] = score(self, i, j, false)?;
            }
        }
        // best[a][b]: the best for gap_base[a..] and gap_side[b..].
        let mut best = vec![(0u32, 0u64); (m + 1) * (n + 1)];
        for a in (0..m).rev() {
            for b in (0..n).rev() {
                let skip = best[(a + 1) * (n + 1) + b].max(best[a * (n + 1) + b + 1]);
                let take = scores[a * n + b].map(|alike| {
                    let rest = best[(a + 1) * (n + 1) + b + 1];
                    (rest.0 + 1, rest.1 + u64::from(alike))
                });
                best[a * (n + 1) + b] = take.map_or(skip, |take| take.max(skip));
            }
        }
        let mut pairs = Vec::new();
        let (mut a, mut b) = (0, 0);
        while a < m && b < n {
            let here = best[a * (n + 1) + b];
            if let Some(alike) = scores[a * n + b] {
                let rest = best[(a + 1) * (n + 1) + b + 1];
                if (rest.0 + 1, rest.1 + u64::from(alike)) == here {
                    pairs.push((gap_base[a], gap_side[b]));
                    a += 1;
                    b += 1;
                    continue;
                }
            }
            if best[(a + 1) * (n + 1) + b] == here {
                a += 1;
            } else {
                b += 1;
            }
        }
        Ok(pairs)
    }

    /// Whether an element may stand next to others added at one place.
    fn is_free(unordered: bool, element: &Element<'_>) -> bool {
        unordered || element.free || element.node.is_extra()
    }

    /// Merges the lists of elements of one node, which both sides changed.
    #[allow(clippy::too_many_lines, reason = "one algorithm, in its order")]
    fn merge_list(&mut self, kind: u16, lists: &[List<'n>; 3], out: &mut Vec<Piece>) -> Result<()> {
        let [base, ours, theirs] = lists;
        let (nb, no, nt) = (base.len(), ours.len(), theirs.len());
        self.charge(nb + no + nt)?;
        let unordered = Kinds::get(&self.kinds.unordered, kind);
        let matched = [self.matching(base, ours)?, self.matching(base, theirs)?];

        // What becomes of each base element.
        let mut alive = vec![false; nb];
        let mut contents: Vec<Vec<Piece>> = Vec::with_capacity(nb);
        for i in 0..nb {
            let element = base.elements[i];
            let mut pieces = Vec::new();
            match (matched[0].forward[i], matched[1].forward[i]) {
                (Fate::Deleted, Fate::Deleted | Fate::Kept(_, true))
                | (Fate::Kept(_, true), Fate::Deleted) => {}
                (Fate::Deleted, Fate::Kept(k, false)) => {
                    alive[i] = true;
                    let theirs_element = theirs.elements[k];
                    pieces.push(self.element_conflict(
                        ConflictKind::DeletedChanged,
                        element,
                        [
                            (element.start, element.end),
                            (0, 0),
                            (theirs_element.start, theirs_element.end),
                        ],
                    ));
                }
                (Fate::Kept(j, false), Fate::Deleted) => {
                    alive[i] = true;
                    let ours_element = ours.elements[j];
                    pieces.push(self.element_conflict(
                        ConflictKind::ChangedDeleted,
                        element,
                        [
                            (element.start, element.end),
                            (ours_element.start, ours_element.end),
                            (0, 0),
                        ],
                    ));
                }
                (Fate::Kept(j, same_ours), Fate::Kept(k, same_theirs)) => {
                    alive[i] = true;
                    let (o, t) = (ours.elements[j], theirs.elements[k]);
                    if same_ours && same_theirs {
                        pieces.push(Piece::Span(Side::Base, element.start, element.end));
                    } else if same_ours {
                        pieces.push(Piece::Span(Side::Theirs, t.start, t.end));
                    } else if same_theirs {
                        pieces.push(Piece::Span(Side::Ours, o.start, o.end));
                    } else {
                        self.merge_node([element, o, t], &mut pieces)?;
                    }
                }
            }
            contents.push(pieces);
        }

        // The order of the base elements kept: the base's, or the order of the side that
        // moved some.
        let orders = [0, 1]
            .map(|at| -> Vec<usize> { matched[at].backward.iter().filter_map(|i| *i).collect() });
        let moved = orders.clone().map(|order| !order.is_sorted());
        let skeleton = match moved {
            [false, false] => (0..nb).filter(|&i| alive[i]).collect(),
            [true, false] => with_order(&orders[0], &alive),
            [false, true] => with_order(&orders[1], &alive),
            [true, true] => {
                let in_both =
                    |i: &usize| alive[*i] && orders[0].contains(i) && orders[1].contains(i);
                let common: [Vec<usize>; 2] =
                    [0, 1].map(|at| orders[at].iter().copied().filter(|i| in_both(i)).collect());
                if common[0] != common[1] && !unordered {
                    out.push(self.conflict(
                        ConflictKind::BothMoved,
                        &[
                            base.start..base.end,
                            ours.start..ours.end,
                            theirs.start..theirs.end,
                        ],
                    ));
                    return Ok(());
                }
                with_order(&orders[0], &alive)
            }
        };

        // What each side added, by the base element it follows (0: the start).
        let mut groups: [Vec<Vec<usize>>; 2] = [vec![Vec::new(); nb + 1], vec![Vec::new(); nb + 1]];
        for at in 0..2 {
            let mut anchor = 0;
            for (j, matched_to) in matched[at].backward.iter().enumerate() {
                match matched_to {
                    Some(i) if alive[*i] => anchor = i + 1,
                    Some(_) => {}
                    None => groups[at][anchor].push(j),
                }
            }
        }

        // An element both sides added at one place goes in once. Then, wherever they are,
        // elements with a key added by both sides identically go in once, and two
        // different elements with one key added (or renamed to) by both sides conflict.
        let mut dropped = vec![false; nt];
        let mut twinned = vec![false; no];
        for anchor in 0..=nb {
            for &k in &groups[1][anchor] {
                if let Some(&j) = groups[0][anchor]
                    .iter()
                    .find(|&&j| !twinned[j] && self.same_text(ours, j, theirs, k))
                {
                    twinned[j] = true;
                    dropped[k] = true;
                }
            }
        }
        // The same element without a key added by both sides at different places: once
        // where order doesn't matter; elsewhere, where it belongs is not known.
        let mut added_ours: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for group in &groups[0] {
            for &j in group {
                if !twinned[j] && ours.elements[j].key.is_none() {
                    added_ours.entry(ours.elements[j].hash).or_default().push(j);
                }
            }
        }
        for group in &groups[1] {
            for &k in group {
                let element = &theirs.elements[k];
                if dropped[k] || element.key.is_some() {
                    continue;
                }
                let Some(candidates) = added_ours.get(&element.hash) else {
                    continue;
                };
                let Some(&j) = candidates
                    .iter()
                    .find(|&&j| !twinned[j] && self.same_text(ours, j, theirs, k))
                else {
                    continue;
                };
                if !unordered {
                    out.push(self.conflict(
                        ConflictKind::BothAdded,
                        &[
                            base.start..base.end,
                            ours.start..ours.end,
                            theirs.start..theirs.end,
                        ],
                    ));
                    return Ok(());
                }
                twinned[j] = true;
                dropped[k] = true;
            }
        }
        let mut same_key: Vec<Option<usize>> = vec![None; no];
        let introduced =
            [0, 1].map(|at| Self::introduced(base, &lists[at + 1], &matched[at], unordered));
        for (key, ours_origins) in &introduced[0] {
            let Some(theirs_origins) = introduced[1].get(key) else {
                continue;
            };
            let theirs_origins: Vec<Origin> = theirs_origins
                .iter()
                .copied()
                .filter(|origin| !matches!(origin, Origin::Added(k) if dropped[*k]))
                .collect();
            let mut ours_left: Vec<Origin> = ours_origins
                .iter()
                .copied()
                .filter(|origin| !matches!(origin, Origin::Added(j) if twinned[*j]))
                .collect();
            let mut theirs_left: Vec<Origin> = Vec::new();
            for origin in theirs_origins {
                // The same addition, or the same element renamed by both: no clash.
                let twin = ours_left.iter().position(|&other| match (other, origin) {
                    (Origin::Added(j), Origin::Added(k)) => self.same_text(ours, j, theirs, k),
                    (Origin::Renamed(i), Origin::Renamed(other)) => i == other,
                    _ => false,
                });
                match twin {
                    Some(at) => {
                        if let Origin::Added(k) = origin {
                            dropped[k] = true;
                        }
                        ours_left.remove(at);
                    }
                    None => theirs_left.push(origin),
                }
            }
            match (ours_left.as_slice(), theirs_left.as_slice()) {
                ([], _) | (_, []) => {}
                ([Origin::Added(j)], [Origin::Added(k)]) => {
                    same_key[*j] = Some(*k);
                    dropped[*k] = true;
                }
                _ => {
                    out.push(self.conflict(
                        ConflictKind::SameKey,
                        &[
                            base.start..base.end,
                            ours.start..ours.end,
                            theirs.start..theirs.end,
                        ],
                    ));
                    return Ok(());
                }
            }
        }

        // The merged list.
        let mut items: Vec<Item> = Vec::new();
        let mut contents: Vec<Option<Vec<Piece>>> = contents.into_iter().map(Some).collect();
        let push_group = |merger: &Self, items: &mut Vec<Item>, anchor: usize| {
            let added_ours = &groups[0][anchor];
            let added_theirs: Vec<usize> = groups[1][anchor]
                .iter()
                .copied()
                .filter(|&k| !dropped[k])
                .collect();
            let item_of = |merger: &Self, side: Side, at: usize| -> Item {
                let list = if side == Side::Ours { ours } else { theirs };
                let element = list.elements[at];
                let id = if side == Side::Ours {
                    Id::Ours(at)
                } else {
                    Id::Theirs(at)
                };
                let piece = match (side, same_key.get(at).copied().flatten()) {
                    (Side::Ours, Some(k)) => {
                        let other = theirs.elements[k];
                        Piece::Conflict(Conflict {
                            path: merger.path.clone(),
                            kind: ConflictKind::SameKey,
                            base: Vec::new(),
                            ours: merger.text(Side::Ours, element.start, element.end).to_vec(),
                            theirs: merger.text(Side::Theirs, other.start, other.end).to_vec(),
                        })
                    }
                    _ => Piece::Span(side, element.start, element.end),
                };
                Item {
                    first: id,
                    last: id,
                    pieces: vec![piece],
                }
            };
            let all_theirs = &groups[1][anchor];
            if added_theirs.is_empty() {
                items.extend(added_ours.iter().map(|&j| item_of(merger, Side::Ours, j)));
            } else if added_ours.is_empty() {
                items.extend(
                    added_theirs
                        .iter()
                        .map(|&k| item_of(merger, Side::Theirs, k)),
                );
            } else if added_ours
                .iter()
                .map(|&j| &ours.elements[j])
                .chain(added_theirs.iter().map(|&k| &theirs.elements[k]))
                .all(|element| Self::is_free(unordered, element))
            {
                items.extend(added_ours.iter().map(|&j| item_of(merger, Side::Ours, j)));
                items.extend(
                    added_theirs
                        .iter()
                        .map(|&k| item_of(merger, Side::Theirs, k)),
                );
            } else {
                items.push(Item {
                    first: Id::Ours(added_ours[0]),
                    last: Id::Ours(added_ours[added_ours.len() - 1]),
                    pieces: vec![Piece::Conflict(Conflict {
                        path: merger.path.clone(),
                        kind: ConflictKind::BothAdded,
                        base: Vec::new(),
                        ours: merger.group_text(ours, added_ours),
                        theirs: merger.group_text(theirs, all_theirs),
                    })],
                });
            }
        };
        push_group(self, &mut items, 0);
        for &i in &skeleton {
            items.push(Item {
                first: Id::Base(i),
                last: Id::Base(i),
                pieces: contents[i].take().unwrap_or_default(),
            });
            push_group(self, &mut items, i + 1);
        }

        // The text around each item.
        let mut previous = Id::Start;
        for item in items {
            let slot = self.slot(kind, lists, &matched, previous, item.first)?;
            out.push(slot);
            out.extend(item.pieces);
            previous = item.last;
        }
        let slot = self.slot(kind, lists, &matched, previous, Id::End)?;
        out.push(slot);
        Ok(())
    }

    /// The keys a side brings into a list, with where each comes from: the elements it
    /// added and the base elements it gave another key, among those that may stand next
    /// to others.
    fn introduced(
        base: &List<'_>,
        side: &List<'_>,
        matching: &Matching,
        unordered: bool,
    ) -> BTreeMap<u64, Vec<Origin>> {
        let mut keys: BTreeMap<u64, Vec<Origin>> = BTreeMap::new();
        for (at, element) in side.elements.iter().enumerate() {
            let Some(key) = element.key else { continue };
            let origin = match matching.backward[at] {
                None => Origin::Added(at),
                Some(i) if Self::renamed(base, i, side, at) => Origin::Renamed(i),
                Some(_) => continue,
            };
            if Self::is_free(unordered, element) {
                keys.entry(key).or_default().push(origin);
            }
        }
        keys
    }

    /// Whether a side's element matched to a base element has another key than it.
    fn renamed(base: &List<'_>, i: usize, side: &List<'_>, at: usize) -> bool {
        let (before, after) = (&base.elements[i], &side.elements[at]);
        before.key != after.key
    }

    /// The text of a group of elements of one side, with the text between them.
    fn group_text(&self, list: &List<'_>, group: &[usize]) -> Vec<u8> {
        let mut text = Vec::new();
        for (position, &at) in group.iter().enumerate() {
            if position > 0 {
                let (from, to) = list.slot(at);
                text.extend_from_slice(self.text(list.side, from, to));
            }
            let element = &list.elements[at];
            text.extend_from_slice(self.text(list.side, element.start, element.end));
        }
        text
    }

    /// A conflict over one element: the three ranges, the base element's segment added
    /// to the path.
    fn element_conflict(
        &self,
        kind: ConflictKind,
        element: Element<'_>,
        ranges: [(usize, usize); 3],
    ) -> Piece {
        let mut path = self.path.clone();
        path.push(self.segment(element.node));
        Piece::Conflict(Conflict {
            path,
            kind,
            base: self.text(Side::Base, ranges[0].0, ranges[0].1).to_vec(),
            ours: self.text(Side::Ours, ranges[1].0, ranges[1].1).to_vec(),
            theirs: self.text(Side::Theirs, ranges[2].0, ranges[2].1).to_vec(),
        })
    }

    /// The text between two items of the merged list (see the crate documentation).
    fn slot(
        &self,
        kind: u16,
        lists: &[List<'_>; 3],
        matched: &[Matching; 2],
        previous: Id,
        next: Id,
    ) -> Result<Piece> {
        match (previous, next) {
            (Id::Start, Id::End) => {
                // An empty list: the text of a version where it is empty.
                let found =
                    [0, 1, 2].map(|side| (lists[side].len() == 0).then(|| lists[side].slot(0)));
                if found.iter().any(Option::is_some) {
                    return Ok(self.three_way(lists, found));
                }
                let base = &lists[0];
                let (open, close) = (base.slot(0), base.slot(base.len()));
                let mut text = self.text(Side::Base, open.0, open.1).to_vec();
                text.extend_from_slice(self.text(Side::Base, close.0, close.1));
                return Ok(Piece::Owned(text));
            }
            (Id::Start, _) | (_, Id::End) => {
                // The text that opens or closes the list belongs to the list, whatever
                // element is first or last: merged three ways. What closes it must not join
                // the last element if a line break ends that one on its side.
                let opening = previous == Id::Start;
                let found = [0, 1, 2].map(|side| {
                    let list = &lists[side];
                    (list.len() > 0).then(|| list.slot(if opening { 0 } else { list.len() }))
                });
                let piece = self.three_way(lists, found);
                return Ok(match located(lists, matched, previous) {
                    Some(last) if self.line_ends(last) => self.after_line_end(piece),
                    _ => piece,
                });
            }
            _ => {}
        }
        // The text between `previous` and `next` in a side, if they stand next to each
        // other there.
        let between = |side: usize| -> Option<(usize, usize)> {
            let after = position(matched, side, previous)? + 1;
            (position(matched, side, next) == Some(after)).then(|| lists[side].slot(after))
        };
        let found = [between(0), between(1), between(2)];
        if found.iter().any(Option::is_some) {
            return Ok(self.three_way(lists, found));
        }
        // No input has these two next to each other: a separator of the same list. Before
        // `next` on its side, after `previous` on its side, after `next`, before
        // `previous`: the first that lies between two elements.
        let mut separator = None;
        'search: for (id, before) in [
            (next, true),
            (previous, false),
            (next, false),
            (previous, true),
        ] {
            for &side in homes(id) {
                let Some(at) = position(matched, side, id) else {
                    continue;
                };
                let list = &lists[side];
                if before && at > 0 {
                    let (from, to) = list.slot(at);
                    separator = Some(self.text(SIDES[side], from, to));
                    break 'search;
                }
                if !before && at + 1 < list.len() {
                    let (from, to) = list.slot(at + 1);
                    separator = Some(self.text(SIDES[side], from, to));
                    break 'search;
                }
            }
        }
        let separator = separator
            .or_else(|| {
                self.kinds
                    .separators
                    .get(usize::from(kind))
                    .copied()
                    .flatten()
                    .map(str::as_bytes)
            })
            .ok_or(NotHandled::NoSeparator)?;
        let text = match (
            located(lists, matched, previous),
            located(lists, matched, next),
        ) {
            (Some(previous), Some(next)) => self.on_own_line(separator, previous, next),
            _ => separator.to_vec(),
        };
        Ok(Piece::Owned(text))
    }

    /// A separator found in another place put between `previous` and `next`, each as it
    /// stands on its side. What follows an element that a line break ends must not join it
    /// (see [`after_line_end`]), and an element that starts a line on its side starts one
    /// here too: a separator without a line break then gives its trailing blanks way to
    /// one, and to `next`'s indent (or `previous`'s, when `next` doesn't start a line on its
    /// side).
    fn on_own_line(
        &self,
        separator: &[u8],
        previous: (Side, Element<'_>),
        next: (Side, Element<'_>),
    ) -> Vec<u8> {
        let line_ends = self.line_ends(previous);
        let mut text = line_ends
            .then(|| after_line_end(separator))
            .flatten()
            .unwrap_or_else(|| separator.to_vec());
        let indent = self.indent(next);
        if !text.iter().any(|&byte| is_break(byte)) && (line_ends || indent.is_some()) {
            while text.last().is_some_and(|&byte| is_blank(byte)) {
                text.pop();
            }
            text.push(b'\n');
            text.extend_from_slice(indent.or_else(|| self.indent(previous)).unwrap_or_default());
        }
        text
    }

    /// Whether a line break ends an element on its side: its node holds one (a line of the
    /// C preprocessor does), or it is a comment followed there by one, or by the end of the
    /// file. What follows it must start a new line, or it would join the element.
    fn line_ends(&self, (side, element): (Side, Element<'_>)) -> bool {
        let after = &self.texts[index(side)][element.end..];
        let held = element.node.end_byte().saturating_sub(element.end);
        after[..held.min(after.len())]
            .iter()
            .any(|&byte| is_break(byte))
            || (element.node.is_extra()
                && after
                    .iter()
                    .find(|&&byte| !is_blank(byte))
                    .is_none_or(|&byte| is_break(byte)))
    }

    /// A piece of text put after an element that a line break ends, changed as
    /// [`after_line_end`] says.
    fn after_line_end(&self, piece: Piece) -> Piece {
        let changed = match &piece {
            Piece::Span(side, start, end) => after_line_end(self.text(*side, *start, *end)),
            Piece::Owned(text) => after_line_end(text),
            Piece::Conflict(_) => None,
        };
        changed.map_or(piece, Piece::Owned)
    }

    /// The blanks before an element on its side, if it starts a line there.
    fn indent(&self, (side, element): (Side, Element<'_>)) -> Option<&[u8]> {
        let text = self.texts[index(side)];
        let line_start = text[..element.start]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        let indent = &text[line_start..element.start];
        indent
            .iter()
            .all(|&byte| byte == b' ' || byte == b'\t')
            .then_some(indent)
    }

    /// Merges three versions of a text between elements, some missing: a missing side
    /// counts as unchanged when the base has it. Two sides that have it and the base
    /// doesn't agree if they differ in spaces only (if they are the same, where spaces carry
    /// meaning); otherwise they conflict.
    fn three_way(&self, lists: &[List<'_>; 3], found: [Option<(usize, usize)>; 3]) -> Piece {
        let text = |side: usize, range: (usize, usize)| self.text(SIDES[side], range.0, range.1);
        let span = |side: usize, range: (usize, usize)| Piece::Span(SIDES[side], range.0, range.1);
        let conflict = |base: &[u8], ours: &[u8], theirs: &[u8]| {
            Piece::Conflict(Conflict {
                path: self.path.clone(),
                kind: ConflictKind::BothChanged,
                base: base.to_vec(),
                ours: ours.to_vec(),
                theirs: theirs.to_vec(),
            })
        };
        let _ = lists;
        match found {
            [Some(b), Some(o), Some(t)] => {
                let (tb, to, tt) = (text(0, b), text(1, o), text(2, t));
                if to == tb || to == tt {
                    span(2, t)
                } else if tt == tb {
                    span(1, o)
                } else {
                    conflict(tb, to, tt)
                }
            }
            [None, Some(o), Some(t)] => {
                let (to, tt) = (text(1, o), text(2, t));
                let squeeze = |bytes: &[u8]| -> Vec<u8> {
                    bytes
                        .iter()
                        .copied()
                        .filter(|byte| !byte.is_ascii_whitespace())
                        .collect()
                };
                // Where spaces carry meaning, the same text only.
                if to == tt || (!self.kinds.layout_sensitive && squeeze(to) == squeeze(tt)) {
                    span(1, o)
                } else {
                    conflict(b"", to, tt)
                }
            }
            [_, Some(o), None] => span(1, o),
            [_, None, Some(t)] => span(2, t),
            [Some(b), None, None] => span(0, b),
            [None, None, None] => Piece::Owned(Vec::new()),
        }
    }

    /// Checks that the merged file keeps each side's changes, token by token (see the
    /// crate documentation), counting the tokens of each whole text: two nodes with no
    /// space between them may make one token.
    fn check_changes_kept(&mut self, merged: &[u8]) -> Result<()> {
        let texts = [self.texts[0], self.texts[1], self.texts[2], merged];
        let mut counts: Vec<Vec<u64>> = Vec::with_capacity(4);
        for text in texts {
            let mut tokens = Vec::new();
            tokens_of(text, &mut tokens);
            self.charge(tokens.len())?;
            counts.push(tokens);
        }
        for list in &mut counts {
            list.sort_unstable();
        }
        let mut cursors = [0usize; 4];
        loop {
            let Some(token) = (0..4)
                .filter_map(|at| counts[at].get(cursors[at]).copied())
                .min()
            else {
                return Ok(());
            };
            let mut how_many = [0i64; 4];
            for at in 0..4 {
                while counts[at].get(cursors[at]) == Some(&token) {
                    how_many[at] += 1;
                    cursors[at] += 1;
                }
            }
            let [base, ours, theirs, result] = how_many;
            let (low, high) = bounds(base, ours, theirs);
            if result < low || result > high {
                return Err(NotHandled::ChangeLost);
            }
        }
    }
}

/// The counts of one token a merge may have, given its counts in the base and the sides.
///
/// Each side keeps some of the base's occurrences (at most as many as it has) and adds the
/// rest of its own. An occurrence of the base stays only if both sides keep it, and what
/// the sides add stays, once at least for what both add. So the merge has at most `ours +
/// theirs` occurrences (everything counted as added), and at least the fewest that some
/// way of keeping and adding forces. This bound never refuses a merge that keeps every
/// change; it refuses one that drops what a side added, drops what neither side touched,
/// or repeats text.
pub(crate) fn bounds(base: i64, ours: i64, theirs: i64) -> (i64, i64) {
    // With m the larger of what the sides add, each adding as much as it can up to m:
    // f(m) = (what both must keep) + m. f is convex: its minimum is at a breakpoint.
    let surplus = ours + theirs - base;
    let lowest = (ours - base).max(theirs - base).max(0);
    let highest = ours.max(theirs);
    let f = |m: i64| (surplus - m.min(ours) - m.min(theirs)).max(0) + m;
    let low = [
        lowest,
        highest,
        ours,
        theirs,
        surplus.div_euclid(2),
        surplus.div_euclid(2) + 1,
        surplus - ours.min(theirs),
    ]
    .into_iter()
    .map(|m| f(m.clamp(lowest, highest)))
    .min()
    .unwrap_or(0);
    (low, ours + theirs)
}

/// A side's order of the base elements kept, with those it deleted but the merge keeps
/// (in conflict) put back after the element before them in the base.
fn with_order(order: &[usize], alive: &[bool]) -> Vec<usize> {
    let mut result: Vec<usize> = order.iter().copied().filter(|&i| alive[i]).collect();
    for (i, &is_alive) in alive.iter().enumerate() {
        if is_alive && !order.contains(&i) {
            let at = (0..i)
                .rev()
                .find_map(|before| result.iter().position(|&x| x == before))
                .map_or(0, |position| position + 1);
            result.insert(at, i);
        }
    }
    result
}

/// The position of an id in a side's list (0, 1, 2: base, ours, theirs), if it is there.
fn position(matched: &[Matching; 2], side: usize, id: Id) -> Option<usize> {
    match (side, id) {
        (0, Id::Base(i)) => Some(i),
        (1 | 2, Id::Base(i)) => match matched[side - 1].forward[i] {
            Fate::Kept(at, _) => Some(at),
            Fate::Deleted => None,
        },
        (1, Id::Ours(j)) => Some(j),
        (2, Id::Theirs(k)) => Some(k),
        _ => None,
    }
}

/// The sides where an id may stand, in the order they are looked at.
fn homes(id: Id) -> &'static [usize] {
    match id {
        Id::Base(_) => &[1, 2, 0],
        Id::Ours(_) => &[1],
        Id::Theirs(_) => &[2],
        Id::Start | Id::End => &[],
    }
}

/// The element an id stands for, on the first of its sides where it is.
fn located<'t>(
    lists: &[List<'t>; 3],
    matched: &[Matching; 2],
    id: Id,
) -> Option<(Side, Element<'t>)> {
    homes(id).iter().find_map(|&side| {
        position(matched, side, id).map(|at| (SIDES[side], lists[side].elements[at]))
    })
}

/// Whether a byte breaks a line.
fn is_break(byte: u8) -> bool {
    byte == b'\n' || byte == b'\r'
}

/// Whether a byte is a blank: a space or a tab.
fn is_blank(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

/// Text that follows an element that a line break ends, changed so as not to join it, if
/// it must change: without its blanks before its first line break (which would stand
/// between a line of the C preprocessor and its line break), or after a line break of its
/// own when other text comes first (which a line comment would swallow).
fn after_line_end(text: &[u8]) -> Option<Vec<u8>> {
    let cut = text
        .iter()
        .position(|&byte| is_break(byte))
        .unwrap_or(text.len());
    if text[..cut].iter().all(|&byte| is_blank(byte)) {
        (cut > 0).then(|| text[cut..].to_vec())
    } else {
        let mut changed = vec![b'\n'];
        changed.extend_from_slice(text);
        Some(changed)
    }
}

/// The merged file as chunks: text and conflicts, two texts never in a row.
fn render(texts: &[&[u8]; 3], pieces: Vec<Piece>) -> Vec<Chunk> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let push_text = |chunks: &mut Vec<Chunk>, bytes: &[u8]| {
        if bytes.is_empty() {
            return;
        }
        if let Some(Chunk::Text(text)) = chunks.last_mut() {
            text.extend_from_slice(bytes);
        } else {
            chunks.push(Chunk::Text(bytes.to_vec()));
        }
    };
    for piece in pieces {
        match piece {
            Piece::Span(side, start, end) => {
                push_text(&mut chunks, &texts[index(side)][start..end]);
            }
            Piece::Owned(bytes) => push_text(&mut chunks, &bytes),
            Piece::Conflict(conflict) => chunks.push(Chunk::Conflict(conflict)),
        }
    }
    chunks
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tree_sitter::Parser;

    use super::{bounds, errors, starts_like, unparsed};

    /// The bounds, by trying every way of keeping and adding.
    fn slowly(base: i64, ours: i64, theirs: i64) -> (i64, i64) {
        let mut low = i64::MAX;
        for kept_ours in 0..=base.min(ours) {
            for kept_theirs in 0..=base.min(theirs) {
                let kept_both = (kept_ours + kept_theirs - base).max(0);
                low = low.min(kept_both + (ours - kept_ours).max(theirs - kept_theirs));
            }
        }
        (low, ours + theirs)
    }

    #[test]
    fn patterns_match_the_start_of_a_text() {
        assert_eq!(starts_like(b"require 'json'", "require"), Some(7));
        assert_eq!(starts_like(b"required", "require "), None);
        assert_eq!(starts_like(b"require 'json'\nx", "require *"), Some(14));
        let local = b"local json = require('json')";
        assert_eq!(starts_like(local, "local * = require"), Some(20));
        assert_eq!(starts_like(local, "local * = require*"), Some(local.len()));
        assert_eq!(
            starts_like(b"local json = 1\nx = require('json')", "local * = require"),
            None
        );
        assert_eq!(starts_like(b"local json", "local * = require"), None);
        assert_eq!(starts_like(b"def parse(text) do", "def *("), Some(10));
        assert_eq!(starts_like(b"anything", "*"), Some(8));
        assert_eq!(starts_like(b"", ""), Some(0));
    }

    #[test]
    fn bounds_are_those_of_every_way() {
        for base in 0..9 {
            for ours in 0..9 {
                for theirs in 0..9 {
                    assert_eq!(
                        bounds(base, ours, theirs),
                        slowly(base, ours, theirs),
                        "{base} {ours} {theirs}"
                    );
                }
            }
        }
    }

    /// A token the parser supposed is an error, even one that no node shows: in C, the line
    /// break after the name of a macro, a token the grammar hides, which a blank before it
    /// pushes out of reach.
    #[test]
    fn errors_that_no_node_shows_are_found() {
        let Some(grammar) = crate::Language::C.grammar() else {
            return;
        };
        let mut parser = Parser::new();
        parser.set_language(&grammar).unwrap();
        let text = b"int a;\n#define X \n";
        let tree = parser.parse(text, None).unwrap();
        assert!(tree.root_node().has_error());
        let mut work = 0;
        let mut counts = BTreeMap::new();
        errors(&tree, text, &mut counts, &mut work);
        assert_eq!(counts.into_values().sum::<usize>(), 1);
        assert_eq!(unparsed(&tree, &mut work), 1);
    }
}
