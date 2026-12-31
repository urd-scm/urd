//! Lines: a line comment or a line of the C preprocessor ends at its line break, so what
//! the merge puts after one must start a new line, and must not slip between it and its
//! line break; a clean merge parses (fresh, without a tree to reuse) when the inputs do.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::{Language, Limits, Merged, NotHandled, Table, merge, merge_with};

/// Whether a file parses without error with the language's grammar, from scratch.
pub(crate) fn parses(language: Language, file: &[u8]) -> bool {
    let grammar = language.grammar().expect("a grammar of this build");
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar)
        .expect("a grammar of this build");
    parser
        .parse(file, None)
        .is_some_and(|tree| !tree.root_node().has_error())
}

/// Merges both ways round in C, and expects each result clean and parsing.
fn clean_both_ways(base: &[u8], ours: &[u8], theirs: &[u8], merged: [&[u8]; 2]) {
    for (ours, theirs, merged) in [(ours, theirs, merged[0]), (theirs, ours, merged[1])] {
        assert!(parses(Language::C, ours) && parses(Language::C, theirs));
        assert_eq!(
            merge(Language::C, base, ours, theirs),
            Merged::Clean(merged.to_vec()),
            "{:?}",
            String::from_utf8_lossy(merged)
        );
        assert!(parses(Language::C, merged));
    }
}

/// Ours adds a comment after a declaration, theirs a declaration on the same line: no side
/// has the two next to each other, and the text before theirs' declaration on its side, a
/// space, went after ours' comment: the declaration became part of the comment.
#[test]
fn a_line_comment_swallows_no_code() {
    clean_both_ways(
        b"int a;\n",
        b"int a;\n// note\n",
        b"int a; int c;\n",
        [b"int a;\n// note\nint c;\n", b"int a; int c;\n// note\n"],
    );
}

/// The same with a macro: the declaration became its value.
#[test]
fn a_macro_swallows_no_code() {
    clean_both_ways(
        b"int a;\n",
        b"int a;\n#define B\n",
        b"int a; int c;\n",
        [
            b"int a;\n#define B\nint c;\n",
            b"int a; int c;\n#define B\n",
        ],
    );
}

/// The text before theirs' declaration ends its line with a blank: put after ours' macro,
/// which has no value, the blank stood between its name and its line break. After a
/// declaration, it may stay.
#[test]
fn borrowed_blanks_stand_not_before_the_line_break_of_a_macro() {
    clean_both_ways(
        b"int a; \n",
        b"int a; \n#define B\n",
        b"int a; \nint c;\n",
        [
            b"int a; \n#define B\nint c;\n",
            b"int a; \nint c; \n#define B\n",
        ],
    );
}

/// Theirs moves a macro after a declaration, ours ends the declaration's line with a blank:
/// the text that closes the file is ours', and its blank, after the macro that is now last,
/// stood between its name and its line break. It goes: it ends no line of the result.
#[test]
fn the_text_that_closes_a_list_starts_after_a_line_break() {
    clean_both_ways(
        b"#define X\nint a;\n",
        b"#define X\nint a; \n",
        b"int a;\n#define X\n",
        [b"int a;\n#define X\n", b"int a;\n#define X\n"],
    );
}

/// The same after a line comment, in Gleam: ours changes a function's value and adds a
/// comment after it, theirs empties the function. The text that closes theirs' list of the
/// function's elements (the body's brace, and its closing one) went after ours' comment,
/// which swallowed the brace; on a line of its own, it leaves a body that doesn't close,
/// and the merge to the line merge.
#[test]
fn a_line_comment_swallows_no_closing_text() {
    let base: &[u8] = b"pub fn limit() {\n  10\n}\n";
    let ours: &[u8] = b"pub fn limit() {\n  20 // note\n}\n";
    let theirs: &[u8] = b"pub fn limit() {\n}\n";
    for (ours, theirs) in [(ours, theirs), (theirs, ours)] {
        assert_eq!(
            merge(Language::Gleam, base, ours, theirs),
            Merged::NotHandled(NotHandled::ResultUnparsable)
        );
    }
}

/// A merge whose result has a parse error that no side has is not clean, even when no node
/// shows the error: here the separator of the table, a C include whose path a blank parts
/// from its line break, has the parser suppose a line break that the grammar hides. (A
/// macro would not do: the line after it would become its value.)
#[test]
fn a_result_that_does_not_parse_is_never_clean() {
    let grammar = Language::C.grammar().unwrap();
    let table = Table {
        free: &["translation_unit/declaration"],
        separators: &[("translation_unit", "\n#include <a.h> \n")],
        ..Table::default()
    };
    let (base, ours, theirs) = (b"int a;\n", b"char b;\n", b"long c;\n");
    assert!(!parses(Language::C, b"char b;\n#include <a.h> \nlong c;\n"));
    assert_eq!(
        merge_with(&grammar, &table, base, ours, theirs, &Limits::default()),
        Merged::NotHandled(NotHandled::ResultUnparsable)
    );
}

/// A command of PowerShell holds the blank before the comment that ends its line. Kept with
/// the command, as the blanks before a line break that a node holds are, it left no blank
/// before the comment, and a command put before the comment ran into it.
#[test]
fn a_blank_that_ends_a_node_without_a_line_break_leaves_it() {
    let base: &[u8] = b"Import-Module Pester\n\nInvoke-Pester\n";
    let ours: &[u8] = b"Import-Module Pester\nImport-Module PSScriptAnalyzer\n\nInvoke-Pester\n";
    let theirs: &[u8] = b"Import-Module Pester # note\nImport-Module PSReadLine\n\nInvoke-Pester\n";
    assert_eq!(
        merge(Language::PowerShell, base, ours, theirs),
        Merged::Clean(
            b"Import-Module Pester\nImport-Module PSScriptAnalyzer # note\nImport-Module PSReadLine\n\nInvoke-Pester\n"
                .to_vec()
        )
    );
}
