//! Languages by name and by path, the limits, and merges with a table of one's own.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use urd_syntax::{
    ConflictKind, Language, Limits, Merged, NotHandled, Table, merge, merge_path, merge_with,
};

#[test]
fn languages_by_path() {
    for (path, language) in [
        ("src/lib.rs", Some(Language::Rust)),
        ("crates/a/src/MAIN.RS", Some(Language::Rust)),
        ("web\\app.ts", Some(Language::TypeScript)),
        ("web/types.d.ts", Some(Language::TypeScript)),
        ("web/app.tsx", Some(Language::Tsx)),
        ("web/app.mts", Some(Language::TypeScript)),
        ("src/main.c", Some(Language::C)),
        ("include/store.h", Some(Language::C)),
        ("src/app.cc", Some(Language::Cpp)),
        ("Gemfile", Some(Language::Ruby)),
        ("home/.bashrc", Some(Language::Bash)),
        ("Cargo.lock", Some(Language::Toml)),
        ("lib/a.mli", Some(Language::OCamlInterface)),
        ("lib/a.ml", Some(Language::OCaml)),
        ("README", None),
        ("archive.tar.zz", None),
        (".rs", None),
        ("", None),
    ] {
        assert_eq!(Language::from_path(path), language, "{path}");
    }
}

#[test]
fn languages_by_name() {
    assert_eq!(Language::from_name("rust"), Some(Language::Rust));
    assert_eq!(Language::from_name("RS"), Some(Language::Rust));
    assert_eq!(
        Language::from_name("TypeScript"),
        Some(Language::TypeScript)
    );
    assert_eq!(Language::from_name("tsx"), Some(Language::Tsx));
    assert_eq!(Language::from_name("C++"), Some(Language::Cpp));
    assert_eq!(Language::from_name("c#"), Some(Language::CSharp));
    assert_eq!(Language::from_name("klingon"), None);
    // A header may be C, C++ or Objective-C: all are candidates, C first; a `.m` file
    // Objective-C or MATLAB.
    assert_eq!(
        Language::candidates_for_path("include/store.h"),
        &[Language::C, Language::Cpp, Language::ObjectiveC]
    );
    assert_eq!(
        Language::candidates_for_path("src/View.m"),
        &[Language::ObjectiveC, Language::Matlab]
    );
    for &language in Language::ALL {
        assert_eq!(Language::from_name(language.name()), Some(language));
        for extension in language.extensions() {
            let path = format!("dir/file.{extension}");
            assert!(
                Language::candidates_for_path(&path).contains(&language),
                "{path} should name {language:?}"
            );
        }
        for file_name in language.file_names() {
            assert_eq!(
                Language::from_path(&format!("a/{file_name}")),
                Some(language)
            );
        }
    }
}

#[test]
fn every_language_is_built_with_default_features() {
    for &language in Language::ALL {
        // SCSS isn't built with Microsoft's C compiler, which refuses a flag of its build.
        let msvc = cfg!(target_env = "msvc") && language == Language::Scss;
        assert_eq!(language.is_built(), !msvc, "{language:?}");
    }
    let mut names: Vec<&str> = Language::ALL
        .iter()
        .map(|language| language.name())
        .collect();
    let sorted = {
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted
    };
    assert_eq!(names, sorted, "Language::ALL is in the order of the names");
    names.dedup();
    assert_eq!(names.len(), Language::ALL.len(), "names are unique");
}

const BASE: &[u8] = b"fn a() {}\n";
const OURS: &[u8] = b"fn a() {}\n\nfn b() {}\n";
const THEIRS: &[u8] = b"fn a() {}\n\nfn c() {}\n";
const MERGED: &[u8] = b"fn a() {}\n\nfn b() {}\n\nfn c() {}\n";

#[test]
fn merge_by_path() {
    assert_eq!(
        merge_path("src/x.rs", BASE, OURS, THEIRS),
        Merged::Clean(MERGED.to_vec())
    );
    assert_eq!(
        merge_path("src/x.unknown", BASE, OURS, THEIRS),
        Merged::NotHandled(NotHandled::UnknownLanguage)
    );
    // The merges that need no grammar answer for any path.
    assert_eq!(
        merge_path("x.unknown", BASE, OURS, OURS),
        Merged::Clean(OURS.to_vec())
    );
    assert_eq!(
        merge_path("x.unknown", BASE, BASE, THEIRS),
        Merged::Clean(THEIRS.to_vec())
    );
}

#[test]
fn whole_file_cases_need_no_parse() {
    // Not Rust at all, but nothing to merge.
    let junk: &[u8] = b"\0\xff{{{";
    assert_eq!(
        merge(Language::Rust, junk, junk, b"x"),
        Merged::Clean(b"x".to_vec())
    );
    assert_eq!(
        merge(Language::Rust, junk, b"y", junk),
        Merged::Clean(b"y".to_vec())
    );
    assert_eq!(
        merge(Language::Rust, junk, b"z", b"z"),
        Merged::Clean(b"z".to_vec())
    );
}

#[test]
fn inputs_that_do_not_parse_are_not_handled() {
    let grammar = Language::Rust.grammar().unwrap();
    let strict = Limits {
        max_unparsed: 0,
        ..Limits::default()
    };
    for (base, ours, theirs, side) in [
        (&b"fn a( {}\n"[..], OURS, THEIRS, urd_syntax::Side::Base),
        (
            BASE,
            &b"fn a() {}\nfn b( {}\n"[..],
            THEIRS,
            urd_syntax::Side::Ours,
        ),
        (
            BASE,
            OURS,
            &b"fn a() {}\nfn c() }\n"[..],
            urd_syntax::Side::Theirs,
        ),
    ] {
        assert_eq!(
            merge_with(
                &grammar,
                Language::Rust.table(),
                base,
                ours,
                theirs,
                &strict
            ),
            Merged::NotHandled(NotHandled::Unparsable(side))
        );
    }
    // An input mostly in errors is turned away whatever the limit.
    assert_eq!(
        merge(Language::Rust, b"fn a( {}\n", OURS, THEIRS),
        Merged::NotHandled(NotHandled::Unparsable(urd_syntax::Side::Base))
    );
}

const BROKEN_BASE: &[u8] = b"fn a() -> u32 {
    1
}

fn broken() {
    let x = 1 +;
}

fn d() -> u32 {
    4
}
";

/// A part of a file that the grammar can't parse stays as it is when neither side
/// touches it, and the merge goes on around it; both sides changing it is a conflict.
#[test]
fn parse_errors_the_sides_leave_alone_stay() {
    let ours = String::from_utf8(BROKEN_BASE.to_vec())
        .unwrap()
        .replace("    1\n", "    10\n");
    let theirs = String::from_utf8(BROKEN_BASE.to_vec())
        .unwrap()
        .replace("    4\n", "    40\n");
    let merged = String::from_utf8(BROKEN_BASE.to_vec())
        .unwrap()
        .replace("    1\n", "    10\n")
        .replace("    4\n", "    40\n");
    assert_eq!(
        merge(
            Language::Rust,
            BROKEN_BASE,
            ours.as_bytes(),
            theirs.as_bytes()
        ),
        Merged::Clean(merged.into_bytes())
    );
    let strict = Limits {
        max_unparsed: 0,
        ..Limits::default()
    };
    assert_eq!(
        merge_with(
            &Language::Rust.grammar().unwrap(),
            Language::Rust.table(),
            BROKEN_BASE,
            ours.as_bytes(),
            theirs.as_bytes(),
            &strict
        ),
        Merged::NotHandled(NotHandled::Unparsable(urd_syntax::Side::Base))
    );

    let ours = String::from_utf8(BROKEN_BASE.to_vec())
        .unwrap()
        .replace("1 +;", "2 +;");
    let theirs = String::from_utf8(BROKEN_BASE.to_vec())
        .unwrap()
        .replace("1 +;", "3 +;");
    let Merged::Conflicts(conflicted) = merge(
        Language::Rust,
        BROKEN_BASE,
        ours.as_bytes(),
        theirs.as_bytes(),
    ) else {
        panic!("expected a conflict");
    };
    let conflicts: Vec<_> = conflicted.conflicts().collect();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].kind, ConflictKind::BothChanged);
}

#[test]
fn limits() {
    let grammar = Language::Rust.grammar().unwrap();
    let table = Language::Rust.table();
    let tight = Limits {
        max_bytes: OURS.len() - 1,
        ..Limits::default()
    };
    assert_eq!(
        merge_with(&grammar, table, BASE, OURS, THEIRS, &tight),
        Merged::NotHandled(NotHandled::TooLarge)
    );
    let no_work = Limits {
        max_work: 1,
        ..Limits::default()
    };
    assert_eq!(
        merge_with(&grammar, table, BASE, OURS, THEIRS, &no_work),
        Merged::NotHandled(NotHandled::TooMuchWork)
    );
    assert_eq!(
        merge_with(&grammar, table, BASE, OURS, THEIRS, &Limits::default()),
        Merged::Clean(MERGED.to_vec())
    );
}

/// The table decides: with an empty one, the items of a Rust file are an ordered list,
/// and two functions added at one place conflict; with one that says the items of a
/// file may stand in any order, they don't.
#[test]
fn the_table_decides_what_may_stand_in_any_order() {
    let grammar = Language::Rust.grammar().unwrap();
    let empty = Table::default();
    let Merged::Conflicts(conflicted) =
        merge_with(&grammar, &empty, BASE, OURS, THEIRS, &Limits::default())
    else {
        panic!("expected a conflict");
    };
    let conflicts: Vec<_> = conflicted.conflicts().collect();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, ConflictKind::BothAdded);
    assert_eq!(conflicts[0].path_text(), "source_file");
    assert_eq!(conflicts[0].base, b"");
    assert_eq!(conflicts[0].ours, b"fn b() {}");
    assert_eq!(conflicts[0].theirs, b"fn c() {}");

    let unordered = Table {
        unordered: &["source_file"],
        ..Table::default()
    };
    assert_eq!(
        merge_with(&grammar, &unordered, BASE, OURS, THEIRS, &Limits::default()),
        Merged::Clean(MERGED.to_vec())
    );

    // Free by their text: both go in; one that the patterns don't name still conflicts.
    let by_text = Table {
        free_by_text: &[("function_item", &["fn b", "fn *c("])],
        ..Table::default()
    };
    assert_eq!(
        merge_with(&grammar, &by_text, BASE, OURS, THEIRS, &Limits::default()),
        Merged::Clean(MERGED.to_vec())
    );
    let only_one = Table {
        free_by_text: &[("function_item", &["fn b"])],
        ..Table::default()
    };
    assert!(matches!(
        merge_with(&grammar, &only_one, BASE, OURS, THEIRS, &Limits::default()),
        Merged::Conflicts(_)
    ));
}

/// The chunks of a merge with conflicts rebuild each side's choice: taking ours in every
/// conflict gives a file, the resolved text around it is the merge's.
/// A table that says its language's layout carries meaning turns a re-indentation that
/// meets the other side's change into a conflict, where by default the change of code wins
/// and the re-indentation is dropped.
#[test]
fn the_table_decides_whether_a_reindentation_yields() {
    const BASE: &[u8] = b"fn f() {\n  let a = 1;\n  a\n}\n";
    const OURS: &[u8] = b"fn f() {\n    let a = 1;\n    a\n}\n";
    const THEIRS: &[u8] = b"fn f() {\n  let a = 2;\n  a\n}\n";
    let grammar = Language::Rust.grammar().unwrap();
    let default = Table::default();
    assert_eq!(
        merge_with(&grammar, &default, BASE, OURS, THEIRS, &Limits::default()),
        Merged::Clean(THEIRS.to_vec())
    );
    let sensitive = Table {
        layout_sensitive: true,
        ..Table::default()
    };
    let Merged::Conflicts(conflicted) =
        merge_with(&grammar, &sensitive, BASE, OURS, THEIRS, &Limits::default())
    else {
        panic!("a re-indentation meets a change: a conflict");
    };
    let conflicts: Vec<_> = conflicted.conflicts().collect();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, ConflictKind::BothChanged);
    assert_eq!(conflicts[0].path_text(), "source_file > function_item f");
    assert_eq!(conflicts[0].ours, OURS.trim_ascii_end());
    // A re-indentation alone, the other side unchanged, is taken as any change is.
    assert_eq!(
        merge_with(&grammar, &sensitive, BASE, OURS, BASE, &Limits::default()),
        Merged::Clean(OURS.to_vec())
    );
}

#[test]
fn conflicted_chunks_around_a_conflict() {
    let base = b"fn f() -> u32 {\n    let a = 1;\n    a\n}\n\nfn g() {}\n";
    let ours = b"fn f() -> u32 {\n    let a = 2;\n    a\n}\n\nfn g() {}\n\nfn h() {}\n";
    let theirs = b"fn f() -> u32 {\n    let a = 3;\n    a\n}\n\nfn g() {}\n";
    let Merged::Conflicts(conflicted) = merge(Language::Rust, base, ours, theirs) else {
        panic!("expected a conflict");
    };
    let mut with_ours = Vec::new();
    let mut with_theirs = Vec::new();
    for chunk in conflicted.chunks() {
        match chunk {
            urd_syntax::Chunk::Text(text) => {
                with_ours.extend_from_slice(text);
                with_theirs.extend_from_slice(text);
            }
            urd_syntax::Chunk::Conflict(conflict) => {
                assert_eq!(conflict.kind, ConflictKind::BothChanged);
                assert_eq!(conflict.base, b"1");
                assert_eq!(conflict.ours, b"2");
                assert_eq!(conflict.theirs, b"3");
                assert_eq!(
                    conflict.path_text(),
                    "source_file > function_item f > block > let_declaration a > integer_literal"
                );
                with_ours.extend_from_slice(&conflict.ours);
                with_theirs.extend_from_slice(&conflict.theirs);
            }
        }
    }
    assert_eq!(with_ours, ours);
    assert_eq!(
        with_theirs,
        b"fn f() -> u32 {\n    let a = 3;\n    a\n}\n\nfn g() {}\n\nfn h() {}\n"
    );
}
