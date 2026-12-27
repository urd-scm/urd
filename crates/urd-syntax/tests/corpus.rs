//! The corpus of merge cases: `tests/corpus/<language>/<case>.merge`, one directory for
//! each language, named as `Language::name` names it.
//!
//! A case holds sections, each opened by a line that starts with `@@@`:
//!
//! ```text
//! @@@ base
//! (the base)
//! @@@ ours
//! (our side)
//! @@@ theirs
//! (their side)
//! @@@ merged
//! (the clean result expected, byte for byte)
//! ```
//!
//! Instead of `@@@ merged`, a case may end with `@@@ conflicts`, then one line for each
//! conflict expected, in order: its kind, ` | `, and a piece of its path (such as
//! `BothChanged | function_item parse`); or with `@@@ not handled <reason>`, the
//! `NotHandled` variant's name.
//!
//! Every language whose grammar is built has a directory with at least the four kinds of
//! case its name starts with: `both-add` (both sides add different members at one place),
//! `move-edit` (one side moves a member, the other edits it), `imports` (both sides add
//! imports; not for languages that have none, such as JSON), `conflict` (a true conflict
//! stays one). Every case runs as it is and with the
//! sides swapped: a clean merge stays clean (its order may differ), a conflict stays a
//! conflict of the mirrored kind.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a test reads its corpus from the disk"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use urd_syntax::{ConflictKind, Language, Merged, NotHandled, merge};

/// What a case expects.
#[derive(Debug)]
enum Expected {
    Merged(Vec<u8>),
    Conflicts(Vec<(ConflictKind, String)>),
    NotHandled(String),
}

#[derive(Debug)]
struct Case {
    name: String,
    base: Vec<u8>,
    ours: Vec<u8>,
    theirs: Vec<u8>,
    expected: Expected,
}

fn kind_named(name: &str) -> ConflictKind {
    match name {
        "BothChanged" => ConflictKind::BothChanged,
        "ChangedDeleted" => ConflictKind::ChangedDeleted,
        "DeletedChanged" => ConflictKind::DeletedChanged,
        "BothAdded" => ConflictKind::BothAdded,
        "BothMoved" => ConflictKind::BothMoved,
        "SameKey" => ConflictKind::SameKey,
        other => panic!("no conflict kind is named {other:?}"),
    }
}

fn mirrored(kind: ConflictKind) -> ConflictKind {
    match kind {
        ConflictKind::ChangedDeleted => ConflictKind::DeletedChanged,
        ConflictKind::DeletedChanged => ConflictKind::ChangedDeleted,
        other => other,
    }
}

/// A reason as it reads with the sides swapped, if they are.
fn mirrored_reason(reason: &str, swapped: bool) -> String {
    if !swapped {
        return reason.to_owned();
    }
    match reason {
        "Unparsable(Ours)" => "Unparsable(Theirs)".to_owned(),
        "Unparsable(Theirs)" => "Unparsable(Ours)".to_owned(),
        other => other.to_owned(),
    }
}

fn parse_case(path: &Path) -> Case {
    let text = std::fs::read(path).unwrap();
    let mut sections: Vec<(String, Vec<u8>)> = Vec::new();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        if let Some(header) = line.strip_prefix(b"@@@") {
            let header = String::from_utf8(header.to_vec()).unwrap();
            sections.push((header.trim().to_owned(), Vec::new()));
        } else {
            let Some((_, body)) = sections.last_mut() else {
                panic!("{}: text before the first section", path.display());
            };
            body.extend_from_slice(line);
        }
    }
    let mut take = |name: &str| -> Vec<u8> {
        let index = sections
            .iter()
            .position(|(header, _)| header == name)
            .unwrap_or_else(|| panic!("{}: no section {name}", path.display()));
        sections.remove(index).1
    };
    let base = take("base");
    let ours = take("ours");
    let theirs = take("theirs");
    assert_eq!(sections.len(), 1, "{}: one expectation", path.display());
    let (header, body) = sections.pop().unwrap();
    let expected = if header == "merged" {
        Expected::Merged(body)
    } else if header == "conflicts" {
        let body = String::from_utf8(body).unwrap();
        Expected::Conflicts(
            body.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let (kind, path) = line.split_once(" | ").unwrap_or((line, ""));
                    (kind_named(kind.trim()), path.trim().to_owned())
                })
                .collect(),
        )
    } else if let Some(reason) = header.strip_prefix("not handled") {
        Expected::NotHandled(reason.trim().to_owned())
    } else {
        panic!("{}: unknown section {header:?}", path.display());
    };
    Case {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        base,
        ours,
        theirs,
        expected,
    }
}

fn corpus_dir(language: Language) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("corpus")
        .join(language.name())
}

fn cases(language: Language) -> Vec<Case> {
    let dir = corpus_dir(language);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "merge")
        })
        .collect();
    paths.sort();
    paths.iter().map(|path| parse_case(path)).collect()
}

fn show(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn describe(merged: &Merged) -> String {
    match merged {
        Merged::Clean(text) => format!("clean:\n{}", show(text)),
        Merged::Conflicts(conflicted) => {
            let mut text = String::from("conflicts:\n");
            for conflict in conflicted.conflicts() {
                writeln!(
                    text,
                    "  {:?} | {}\n    base: {:?}\n    ours: {:?}\n    theirs: {:?}",
                    conflict.kind,
                    conflict.path_text(),
                    show(&conflict.base),
                    show(&conflict.ours),
                    show(&conflict.theirs)
                )
                .unwrap();
            }
            text
        }
        Merged::NotHandled(why) => format!("not handled: {why:?}"),
    }
}

/// Runs one case, as it is or with its sides swapped; an error says what went wrong.
fn run(language: Language, case: &Case, swapped: bool) -> Result<(), String> {
    let (ours, theirs) = if swapped {
        (&case.theirs, &case.ours)
    } else {
        (&case.ours, &case.theirs)
    };
    let merged = merge(language, &case.base, ours, theirs);
    let fail = |what: &str| {
        Err(format!(
            "{}/{}{}: {what}, got {}",
            language.name(),
            case.name,
            if swapped { " (sides swapped)" } else { "" },
            describe(&merged)
        ))
    };
    match &case.expected {
        Expected::Merged(expected) => match &merged {
            Merged::Clean(text) if swapped || text == expected => Ok(()),
            _ => fail(&format!("expected clean:\n{}", show(expected))),
        },
        Expected::Conflicts(expected) => {
            let Merged::Conflicts(conflicted) = &merged else {
                return fail("expected conflicts");
            };
            let got: Vec<_> = conflicted.conflicts().collect();
            if got.len() != expected.len() {
                return fail(&format!("expected {} conflicts", expected.len()));
            }
            for (conflict, (kind, path)) in got.iter().zip(expected) {
                let kind = if swapped { mirrored(*kind) } else { *kind };
                if conflict.kind != kind || !conflict.path_text().contains(path.as_str()) {
                    return fail(&format!("expected {kind:?} | {path}"));
                }
            }
            Ok(())
        }
        Expected::NotHandled(reason) => match &merged {
            Merged::NotHandled(why) if format!("{why:?}") == mirrored_reason(reason, swapped) => {
                Ok(())
            }
            _ => fail(&format!("expected not handled {reason}")),
        },
    }
}

/// The required kinds of case, by the start of their names.
const REQUIRED: [&str; 4] = ["both-add", "move-edit", "imports", "conflict"];

/// Languages that have no imports: data, documents and markup. They need no `imports`
/// case.
const NO_IMPORTS: &[&str] = &[
    "graphql", "hcl", "html", "ini", "json", "markdown", "matlab", "nix", "sql", "toml", "xml",
    "yaml",
];

#[test]
fn every_built_language_merges_its_corpus() {
    let mut failures = Vec::new();
    let mut count = 0;
    for &language in Language::ALL {
        if !language.is_built() {
            continue;
        }
        let cases = cases(language);
        for required in REQUIRED {
            if required == "imports" && NO_IMPORTS.contains(&language.name()) {
                continue;
            }
            if !cases.iter().any(|case| case.name.starts_with(required)) {
                failures.push(format!("{}: no case {required}-*", language.name()));
            }
        }
        for case in &cases {
            count += 1;
            for swapped in [false, true] {
                if let Err(failure) = run(language, case, swapped) {
                    failures.push(failure);
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {count} cases failed:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// The inputs of every case parse, unless the case expects one not to or is named for the
/// parse errors it holds (`parse-errors-*`); so does every clean result expected: a case
/// can't pass by a broken fixture.
#[test]
fn every_case_holds_files_its_grammar_parses() {
    let mut failures = Vec::new();
    for &language in Language::ALL {
        let Some(grammar) = language.grammar() else {
            continue;
        };
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).unwrap();
        for case in cases(language) {
            if matches!(&case.expected, Expected::NotHandled(reason) if reason.starts_with("Unparsable"))
                || case.name.starts_with("parse-errors")
            {
                continue;
            }
            let mut files = vec![
                ("base", &case.base),
                ("ours", &case.ours),
                ("theirs", &case.theirs),
            ];
            if let Expected::Merged(merged) = &case.expected {
                files.push(("merged", merged));
            }
            for (side, text) in files {
                let tree = parser.parse(text, None).unwrap();
                if tree.root_node().has_error() {
                    failures.push(format!(
                        "{}/{}: {side} doesn't parse: {}",
                        language.name(),
                        case.name,
                        tree.root_node().to_sexp()
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A merge whose answer is a conflict hands the three versions of what conflicts.
#[test]
fn conflicts_hold_the_texts_of_each_side() {
    for &language in Language::ALL {
        if !language.is_built() {
            continue;
        }
        for case in cases(language) {
            let Merged::Conflicts(conflicted) =
                merge(language, &case.base, &case.ours, &case.theirs)
            else {
                continue;
            };
            for conflict in conflicted.conflicts() {
                assert!(
                    conflict.ours != conflict.theirs,
                    "{}/{}: a conflict between equal texts",
                    language.name(),
                    case.name
                );
                for text in [&conflict.base, &conflict.ours, &conflict.theirs] {
                    let found = [&case.base, &case.ours, &case.theirs].iter().any(|input| {
                        input.windows(text.len().max(1)).any(|w| w == &text[..]) || text.is_empty()
                    });
                    assert!(
                        found,
                        "{}/{}: a conflict's text {:?} is in no input",
                        language.name(),
                        case.name,
                        show(text)
                    );
                }
            }
            assert!(
                !conflicted.chunks().windows(2).any(|pair| matches!(
                    pair,
                    [urd_syntax::Chunk::Text(_), urd_syntax::Chunk::Text(_)]
                )),
                "{}/{}: two text chunks in a row",
                language.name(),
                case.name
            );
        }
    }
}

#[test]
fn unknown_reasons_are_names_of_not_handled() {
    // The reasons the corpus may name: keeps a misspelt reason from passing by accident.
    let known = [
        NotHandled::UnknownLanguage,
        NotHandled::TooLarge,
        NotHandled::TooMuchWork,
        NotHandled::ResultUnparsable,
        NotHandled::ChangeLost,
        NotHandled::NoSeparator,
    ]
    .map(|why| format!("{why:?}"));
    for &language in Language::ALL {
        if !language.is_built() {
            continue;
        }
        for case in cases(language) {
            if let Expected::NotHandled(reason) = &case.expected {
                assert!(
                    known.contains(reason) || reason.starts_with("Unparsable("),
                    "{}/{}: unknown reason {reason:?}",
                    language.name(),
                    case.name
                );
            }
        }
    }
}
