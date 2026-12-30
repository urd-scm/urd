//! The tables name kinds and fields their grammars have: a misspelt name would be ignored
//! silently, and the merge would treat the kind the default way.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::Language;

fn named_kinds(grammar: &tree_sitter::Language) -> Vec<String> {
    (0..grammar.node_kind_count())
        .filter_map(|id| u16::try_from(id).ok())
        .filter(|&id| grammar.node_kind_is_named(id) && grammar.node_kind_is_visible(id))
        .filter_map(|id| grammar.node_kind_for_id(id).map(str::to_owned))
        .collect()
}

#[test]
fn tables_name_kinds_and_fields_of_their_grammars() {
    let mut failures = Vec::new();
    for &language in Language::ALL {
        let Some(grammar) = language.grammar() else {
            continue;
        };
        let kinds = named_kinds(&grammar);
        let table = language.table();
        let check_kind = |failures: &mut Vec<String>, list: &str, kind: &str| {
            if !kinds.iter().any(|known| known == kind) {
                failures.push(format!(
                    "{}: {list}: no named kind {kind:?}",
                    language.name()
                ));
            }
        };
        for (list, names) in [
            ("unordered", table.unordered),
            ("free", table.free),
            ("atomic", table.atomic),
            ("keyed_by_text", table.keyed_by_text),
        ] {
            for entry in names {
                // `parent/kind` in `free`: both are kinds.
                for kind in entry.split('/') {
                    check_kind(&mut failures, list, kind);
                }
            }
        }
        for (kind, patterns) in table.free_by_text {
            check_kind(&mut failures, "free_by_text", kind);
            assert!(
                !patterns.is_empty(),
                "{}: no pattern for {kind}",
                language.name()
            );
        }
        for (kind, _) in table.separators {
            check_kind(&mut failures, "separators", kind);
        }
        for (kind, paths) in table.keys {
            check_kind(&mut failures, "keys", kind);
            for path in *paths {
                for field in path.split('.') {
                    if let Some(kind) = field.strip_prefix(':') {
                        check_kind(&mut failures, "keys", kind);
                    } else if field != "@first" && grammar.field_id_for_name(field).is_none() {
                        failures.push(format!(
                            "{}: keys of {kind}: no field {field:?}",
                            language.name()
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Two languages never claim one extension or one file name, except those listed as
/// ambiguous, which give several candidates.
#[test]
fn extensions_and_file_names_are_claimed_once() {
    let mut seen: Vec<(String, Language)> = Vec::new();
    for &language in Language::ALL {
        for extension in language.extensions() {
            let path = format!("x.{extension}");
            if Language::candidates_for_path(&path).len() > 1 {
                continue;
            }
            if let Some((_, other)) = seen.iter().find(|(known, _)| known == extension) {
                panic!("{extension} is claimed by {other:?} and {language:?}");
            }
            seen.push(((*extension).to_owned(), language));
        }
        for file_name in language.file_names() {
            assert_eq!(
                Language::from_path(file_name),
                Some(language),
                "{file_name}"
            );
        }
    }
}

/// The languages in which the spaces between tokens carry meaning: indentation (Python,
/// YAML, Haskell, F#, Elm, Starlark, Scala's indented syntax, Typst's lists), tabs (the
/// recipes of a Makefile), indents and blank lines (Markdown), continuation lines (INI files
/// as Python's configuration parser reads them). A re-indentation there is a change of its
/// own, never dropped for the other side's change.
#[test]
fn the_layout_sensitive_languages_are_those_whose_spaces_carry_meaning() {
    let marked: Vec<&str> = Language::ALL
        .iter()
        .filter(|language| language.table().layout_sensitive)
        .map(|language| language.name())
        .collect();
    assert_eq!(
        marked,
        [
            "elm",
            "fsharp",
            "fsharp-signature",
            "haskell",
            "ini",
            "make",
            "markdown",
            "python",
            "scala",
            "starlark",
            "typst",
            "yaml",
        ]
    );
}
