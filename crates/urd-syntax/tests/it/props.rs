//! Properties of the merge, on generated Rust files.
//!
//! - Oracles: when the two sides change different functions of a module (edit, delete,
//!   add, and one side moving functions), or different statements of one function, the
//!   merge is clean and equals the file made by applying both sets of changes.
//! - Safety: whatever the two sides do to a file, a clean merge parses and keeps each
//!   side's changes: counting the words and signs of each version, the result's count of
//!   each is one that some way of keeping and adding occurrences gives (see `bounds`):
//!   what a side adds is there, what neither side touched is there, nothing is repeated.
//! - Any bytes: the merge never panics, and a clean merge of inputs that parse without
//!   error parses without error.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;

use proptest::prelude::*;
use urd_syntax::{Language, Merged, merge};

/// What a side does to one function of the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Keep,
    Edit,
    Delete,
}

/// The fates of one base function on our side and theirs: never both touching it, so
/// the merge has no conflict.
fn fates() -> impl Strategy<Value = (Fate, Fate)> {
    prop_oneof![
        3 => Just((Fate::Keep, Fate::Keep)),
        2 => Just((Fate::Edit, Fate::Keep)),
        2 => Just((Fate::Keep, Fate::Edit)),
        1 => Just((Fate::Delete, Fate::Keep)),
        1 => Just((Fate::Keep, Fate::Delete)),
        1 => Just((Fate::Delete, Fate::Delete)),
    ]
}

#[derive(Clone, Debug)]
struct ModuleCase {
    /// The fate of each base function on each side.
    fates: Vec<(Fate, Fate)>,
    /// Our order of the base functions, as a rotation of a slice of them: (from, to, by).
    moved: Option<(usize, usize, usize)>,
    /// The functions each side adds, by the base function they follow (`None`: first).
    ours_added: Vec<Option<usize>>,
    theirs_added: Vec<Option<usize>>,
}

fn module_case() -> impl Strategy<Value = ModuleCase> {
    prop::collection::vec(fates(), 1..12).prop_flat_map(|fates| {
        let n = fates.len();
        let anchor = prop::option::weighted(0.85, 0..n);
        (
            Just(fates),
            prop::option::weighted(0.4, (0..n, 0..n, 0..n)),
            prop::collection::vec(anchor.clone(), 0..4),
            prop::collection::vec(anchor, 0..4),
        )
            .prop_map(|(fates, moved, ours_added, theirs_added)| ModuleCase {
                fates,
                moved,
                ours_added,
                theirs_added,
            })
    })
}

fn base_fn(index: usize) -> String {
    format!(
        "fn item_{index}(x: u32) -> u32 {{\n    let y = x + {index};\n    combine(y, {index})\n}}"
    )
}

fn edited_fn(index: usize, ours: bool) -> String {
    if ours {
        format!(
            "fn item_{index}(x: u32) -> u32 {{\n    let y = x + {index};\n    combine(y, {index}) * 2\n}}"
        )
    } else {
        format!(
            "fn item_{index}(x: u32) -> u32 {{\n    let y = x.wrapping_add({index});\n    combine(y, {index})\n}}"
        )
    }
}

fn added_fn(side: &str, number: usize) -> String {
    format!("pub fn {side}_new_{number}() -> String {{\n    String::from(\"{side}\")\n}}")
}

fn render(items: &[String]) -> Vec<u8> {
    let mut text = items.join("\n\n");
    text.push('\n');
    text.into_bytes()
}

/// An entry of a side's file: a base function or one the side adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Base(usize),
    Added(usize),
}

impl ModuleCase {
    /// Whether a base function is still there after both sides.
    fn survives(&self, index: usize) -> bool {
        let (ours, theirs) = self.fates[index];
        ours != Fate::Delete && theirs != Fate::Delete
    }

    /// The anchor an addition really has: the base function it follows if both sides
    /// keep it, else the nearest kept one before it in the base.
    fn anchor(&self, anchor: Option<usize>) -> Option<usize> {
        let mut anchor = anchor;
        while let Some(index) = anchor {
            if self.survives(index) {
                return Some(index);
            }
            anchor = index.checked_sub(1);
        }
        None
    }

    /// Our order of the base functions.
    fn our_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.fates.len()).collect();
        if let Some((from, to, by)) = self.moved {
            let (low, high) = (from.min(to), from.max(to) + 1);
            let slice = &mut order[low..high];
            let by = by % slice.len();
            slice.rotate_left(by);
        }
        order
    }

    /// A side's file as entries: its order of the base functions it keeps, each followed
    /// by what it adds after it.
    fn entries(&self, ours: bool) -> Vec<Entry> {
        let order = if ours {
            self.our_order()
        } else {
            (0..self.fates.len()).collect()
        };
        let added = if ours {
            &self.ours_added
        } else {
            &self.theirs_added
        };
        let mut entries = Vec::new();
        let push_added = |entries: &mut Vec<Entry>, anchor: Option<usize>| {
            for (number, &at) in added.iter().enumerate() {
                if self.anchor(at) == anchor {
                    entries.push(Entry::Added(number));
                }
            }
        };
        push_added(&mut entries, None);
        for index in order {
            let fate = if ours {
                self.fates[index].0
            } else {
                self.fates[index].1
            };
            if fate != Fate::Delete {
                entries.push(Entry::Base(index));
            }
            if self.survives(index) {
                push_added(&mut entries, Some(index));
            }
        }
        entries
    }

    fn side(&self, ours: bool) -> Vec<u8> {
        let name = if ours { "ours" } else { "theirs" };
        let items: Vec<String> = self
            .entries(ours)
            .into_iter()
            .map(|entry| match entry {
                Entry::Base(index) => {
                    let fate = if ours {
                        self.fates[index].0
                    } else {
                        self.fates[index].1
                    };
                    if fate == Fate::Edit {
                        edited_fn(index, ours)
                    } else {
                        base_fn(index)
                    }
                }
                Entry::Added(number) => added_fn(name, number),
            })
            .collect();
        render(&items)
    }

    fn base(&self) -> Vec<u8> {
        render(&(0..self.fates.len()).map(base_fn).collect::<Vec<_>>())
    }

    /// The merge expected: our order, each surviving base function as the side that
    /// edited it made it, and at each place our additions, then theirs.
    fn expected(&self) -> Vec<u8> {
        let mut items = Vec::new();
        let push_added = |items: &mut Vec<String>, anchor: Option<usize>| {
            for (number, &at) in self.ours_added.iter().enumerate() {
                if self.anchor(at) == anchor {
                    items.push(added_fn("ours", number));
                }
            }
            for (number, &at) in self.theirs_added.iter().enumerate() {
                if self.anchor(at) == anchor {
                    items.push(added_fn("theirs", number));
                }
            }
        };
        push_added(&mut items, None);
        for index in self.our_order() {
            if !self.survives(index) {
                continue;
            }
            items.push(match self.fates[index] {
                (Fate::Edit, _) => edited_fn(index, true),
                (_, Fate::Edit) => edited_fn(index, false),
                _ => base_fn(index),
            });
            push_added(&mut items, Some(index));
        }
        render(&items)
    }
}

fn show(merged: &Merged) -> String {
    match merged {
        Merged::Clean(text) => String::from_utf8_lossy(text).into_owned(),
        other => format!("{other:?}"),
    }
}

/// The words (runs of letters, digits and `_`) and signs of a text, counted.
fn tokens(text: &[u8]) -> BTreeMap<Vec<u8>, i64> {
    let mut counts = BTreeMap::new();
    let mut index = 0;
    while index < text.len() {
        let byte = text[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let start = index;
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            while index < text.len() && (text[index].is_ascii_alphanumeric() || text[index] == b'_')
            {
                index += 1;
            }
        } else {
            index += 1;
        }
        *counts.entry(text[start..index].to_vec()).or_insert(0) += 1;
    }
    counts
}

/// The counts of a token a merge that keeps both sides' changes may have, given its counts
/// in the base and the sides: each side keeps some base occurrences (no more than it has)
/// and adds the rest; a base occurrence stays if both keep it; what a side adds stays,
/// once at least for what both add. Found by trying every way, slowly.
fn bounds(base: i64, ours: i64, theirs: i64) -> (i64, i64) {
    let mut low = i64::MAX;
    for kept_ours in 0..=base.min(ours) {
        for kept_theirs in 0..=base.min(theirs) {
            let (added_ours, added_theirs) = (ours - kept_ours, theirs - kept_theirs);
            let kept_both = (kept_ours + kept_theirs - base).max(0);
            low = low.min(kept_both + added_ours.max(added_theirs));
        }
    }
    (low, ours + theirs)
}

/// Checks that `merged` keeps the changes of each side (see the module's documentation).
fn keeps_both_sides(base: &[u8], ours: &[u8], theirs: &[u8], merged: &[u8]) -> Result<(), String> {
    let [base, ours, theirs, merged] = [base, ours, theirs, merged].map(tokens);
    let mut all: Vec<&Vec<u8>> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .chain(merged.keys())
        .collect();
    all.sort();
    all.dedup();
    let count =
        |map: &BTreeMap<Vec<u8>, i64>, token: &Vec<u8>| map.get(token).copied().unwrap_or(0);
    for token in all {
        let from = count(&base, token);
        let (d_ours, d_theirs, d_merged) = (
            count(&ours, token) - from,
            count(&theirs, token) - from,
            count(&merged, token) - from,
        );
        let (low, high) = bounds(from, from + d_ours, from + d_theirs);
        let (low, high) = (low - from, high - from);
        if d_merged < low || d_merged > high {
            return Err(format!(
                "token {:?}: ours {d_ours:+}, theirs {d_theirs:+}, merged {d_merged:+}",
                String::from_utf8_lossy(token)
            ));
        }
    }
    Ok(())
}

fn parses(text: &[u8]) -> bool {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&Language::Rust.grammar().unwrap())
        .unwrap();
    !parser.parse(text, None).unwrap().root_node().has_error()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Changes to different functions of a module combine, exactly.
    #[test]
    fn changes_to_different_functions_combine(case in module_case()) {
        let (base, ours, theirs) = (case.base(), case.side(true), case.side(false));
        let merged = merge(Language::Rust, &base, &ours, &theirs);
        let expected = case.expected();
        prop_assert!(
            merged == Merged::Clean(expected.clone()),
            "base:\n{}\nours:\n{}\ntheirs:\n{}\nexpected:\n{}\ngot:\n{}",
            String::from_utf8_lossy(&base),
            String::from_utf8_lossy(&ours),
            String::from_utf8_lossy(&theirs),
            String::from_utf8_lossy(&expected),
            show(&merged)
        );
    }

    /// Changes to different statements of one function combine, exactly, neighbours too.
    #[test]
    fn changes_to_different_statements_combine(
        statements in prop::collection::vec(prop_oneof![3 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8)], 1..16)
    ) {
        // 0: no side changes the statement, 1: ours does, 2: theirs does.
        let body = |side: u8| {
            let mut text = String::from("fn compute(input: u32) -> u32 {\n");
            for (index, &who) in statements.iter().enumerate() {
                let value = if who != 0 && (side == who || side == 3) { 100 + index } else { index };
                writeln!(text, "    let v{index} = step(input, {value});").unwrap();
            }
            text.push_str("    input\n}\n");
            text.into_bytes()
        };
        let merged = merge(Language::Rust, &body(0), &body(1), &body(2));
        prop_assert_eq!(show(&merged), show(&Merged::Clean(body(3))));
    }

    /// Whatever the sides do to a file line by line, a clean merge parses and keeps the
    /// changes of each side.
    #[test]
    fn clean_merges_keep_both_sides(
        lines in prop::collection::vec(0usize..LINES.len(), 1..10),
        ours_edits in prop::collection::vec((0usize..10, 0usize..LINES.len(), 0u8..3), 0..4),
        theirs_edits in prop::collection::vec((0usize..10, 0usize..LINES.len(), 0u8..3), 0..4),
    ) {
        let base: Vec<&str> = lines.iter().map(|&index| LINES[index]).collect();
        let edit = |edits: &[(usize, usize, u8)]| {
            let mut file = base.clone();
            for &(at, line, what) in edits {
                let at = at % (file.len() + 1);
                match what {
                    0 => file.insert(at, LINES[line]),
                    1 if at < file.len() => { file.remove(at); }
                    _ if at < file.len() => file[at] = LINES[line],
                    _ => file.push(LINES[line]),
                }
            }
            file
        };
        let text = |file: &[&str]| {
            let mut text = file.join("\n");
            text.push('\n');
            text.into_bytes()
        };
        let (base_text, ours, theirs) = (text(&base), text(&edit(&ours_edits)), text(&edit(&theirs_edits)));
        let merged = merge(Language::Rust, &base_text, &ours, &theirs);
        if let Merged::Clean(result) = &merged {
            prop_assert!(parses(result), "doesn't parse:\n{}", String::from_utf8_lossy(result));
            let kept = keeps_both_sides(&base_text, &ours, &theirs, result);
            prop_assert!(
                kept.is_ok(),
                "{}\nbase:\n{}\nours:\n{}\ntheirs:\n{}\nmerged:\n{}",
                kept.unwrap_err(),
                String::from_utf8_lossy(&base_text),
                String::from_utf8_lossy(&ours),
                String::from_utf8_lossy(&theirs),
                String::from_utf8_lossy(result)
            );
        }
        // Swapping the sides changes at most the order of what both add at one place.
        let swapped = merge(Language::Rust, &base_text, &theirs, &ours);
        prop_assert_eq!(
            std::mem::discriminant(&merged),
            std::mem::discriminant(&swapped),
            "{} / {}", show(&merged), show(&swapped)
        );
    }

    /// Any bytes: no panic, and a clean result of inputs that parse, parses.
    #[test]
    fn any_bytes(
        base in prop::collection::vec(prop::sample::select(PIECES.to_vec()), 0..24),
        ours in prop::collection::vec(prop::sample::select(PIECES.to_vec()), 0..24),
        theirs in prop::collection::vec(prop::sample::select(PIECES.to_vec()), 0..24),
    ) {
        let [base, ours, theirs] = [base, ours, theirs].map(|pieces| pieces.concat().into_bytes());
        if let Merged::Clean(result) = merge(Language::Rust, &base, &ours, &theirs)
            && base != ours
            && base != theirs
            && ours != theirs
            && parses(&base)
            && parses(&ours)
            && parses(&theirs)
        {
            prop_assert!(parses(&result));
        }
    }
}

/// Lines of Rust, each a whole item: the line edits of `clean_merges_keep_both_sides`
/// keep most files parsable.
const LINES: &[&str] = &[
    "use std::fmt;",
    "use std::io::{self, Read};",
    "fn one() -> u32 { 1 }",
    "fn two(x: u32) -> u32 { x + 2 }",
    "fn two(x: u32) -> u32 { x * 2 }",
    "struct Point { x: i32, y: i32 }",
    "struct Point { x: i32, y: i32, z: i32 }",
    "enum Mode { Fast, Slow }",
    "enum Mode { Fast, Slow, Idle }",
    "const LIMIT: usize = 10;",
    "const LIMIT: usize = 12;",
    "impl Point { fn origin() -> Self { Point { x: 0, y: 0 } } }",
    "impl Point { fn norm(&self) -> i32 { self.x.abs() + self.y.abs() } }",
    "// a comment",
    "/// A documented item.",
    "#[derive(Debug)]",
    "mod tests { fn check() { assert_eq!(1, 1); } }",
    "static NAME: &str = \"name\";",
    "fn three() -> u32 { let a = 1; let b = 2; a + b }",
    "fn three() -> u32 { let a = 1; let b = 5; a + b }",
];

/// Pieces of Rust, valid or not, for `any_bytes`.
const PIECES: &[&str] = &[
    "fn ",
    "a",
    "b",
    "(",
    ")",
    "{",
    "}",
    " ",
    "\n",
    ";",
    ",",
    "x: u32",
    "-> u32",
    "1",
    "+",
    "struct S",
    "use std::fmt;",
    "impl S ",
    "let y = 2;",
    "\"str\"",
    "// c\n",
    "#[test]",
    "<",
    ">",
    "\u{e9}",
    "\0",
    "\r\n",
    "enum E { A, B }",
    "match x { _ => 0 }",
];
