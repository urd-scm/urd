//! Lines: a line of the C preprocessor ends at its line break, a token its grammar hides;
//! a clean merge parses (fresh, without a tree to reuse) when the inputs do, even where the
//! parser supposes such a line break.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::{Language, Merged, NotHandled, merge};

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

/// Theirs moves a macro after a declaration, ours ends the declaration's line with a blank:
/// the text that closes the file is ours', and its blank, after the macro that is now last,
/// stands between its name and its line break. The parser supposes a line break that no
/// node shows; the merge sees it and leaves the file to the line merge.
#[test]
fn a_result_that_does_not_parse_is_never_clean() {
    let base: &[u8] = b"#define X\nint a;\n";
    let ours: &[u8] = b"#define X\nint a; \n";
    let theirs: &[u8] = b"int a;\n#define X\n";
    assert!(
        [base, ours, theirs]
            .iter()
            .all(|file| parses(Language::C, file))
    );
    assert!(!parses(Language::C, b"int a;\n#define X \n"));
    assert_eq!(
        merge(Language::C, base, ours, theirs),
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
