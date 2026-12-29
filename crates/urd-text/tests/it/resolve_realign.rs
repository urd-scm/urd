//! Specification of the resolver's first step, re-align: merges written by hand whose line
//! merge conflicts, each with what the ladder makes of it when it holds no rule, command,
//! syntax-tree merge or known resolution.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_text::{Labels, Ladder, Settled, Step, TextError, merge};

const LABELS: Labels<'static> = Labels {
    left: "ours",
    base: "base",
    right: "theirs",
};

/// The ladder's resolution of a merge, by step 1 alone.
fn resolve(base: &str, ours: &str, theirs: &str) -> urd_text::Resolution {
    Ladder::default()
        .resolve(
            "file.txt",
            base.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
        )
        .unwrap()
}

/// The number of conflicts of the plain line merge.
fn line_conflicts(base: &str, ours: &str, theirs: &str) -> usize {
    merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
        .unwrap()
        .conflicts()
}

/// Asserts that the line merge conflicts once, and that step 1 settles it as `expected`.
fn settled_by_realign(base: &str, ours: &str, theirs: &str, expected: &str) {
    assert_eq!(
        line_conflicts(base, ours, theirs),
        1,
        "the line merge conflicts"
    );
    for (ours, theirs) in [(ours, theirs), (theirs, ours)] {
        let resolution = resolve(base, ours, theirs);
        assert_eq!(
            resolution.content().map(|c| String::from_utf8(c).unwrap()),
            Some(expected.to_owned()),
            "{ours:?} against {theirs:?}"
        );
        assert_eq!(
            resolution.settled(),
            [Settled {
                step: Step::Realign,
                hunks: 1
            }]
        );
        assert_eq!(resolution.settled_hunks(), 1);
        assert!(resolution.regenerate().is_none());
    }
}

/// Asserts that step 1 leaves the line merge as it is: the same conflicts, rendered alike.
fn left_alone(base: &str, ours: &str, theirs: &str) {
    let plain = merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes()).unwrap();
    let resolution = resolve(base, ours, theirs);
    assert_eq!(resolution.conflicts(), plain.conflicts());
    assert_eq!(resolution.settled(), []);
    assert_eq!(
        String::from_utf8(resolution.render(&LABELS).unwrap()).unwrap(),
        String::from_utf8(plain.render(&LABELS).unwrap()).unwrap()
    );
    assert_eq!(resolution.content(), plain.content());
}

#[test]
fn a_line_both_add_with_one_more_after_it_on_one_side_is_settled() {
    settled_by_realign(
        "use a;\nfn main() {}\n",
        "use a;\nuse b;\nfn main() {}\n",
        "use a;\nuse b;\nuse c;\nfn main() {}\n",
        "use a;\nuse b;\nuse c;\nfn main() {}\n",
    );
}

#[test]
fn a_line_both_add_with_one_more_before_it_on_one_side_is_settled() {
    settled_by_realign(
        "use a;\nfn main() {}\n",
        "use a;\nuse b;\nfn main() {}\n",
        "use a;\nuse x;\nuse b;\nfn main() {}\n",
        "use a;\nuse x;\nuse b;\nfn main() {}\n",
    );
}

#[test]
fn lines_both_add_before_a_line_one_side_changes_are_settled() {
    settled_by_realign("a\n", "n\na\n", "n\na2\n", "n\na2\n");
    settled_by_realign(
        "x\ny\n",
        "h1\nh2\nx\ny\n",
        "h1\nh2\nx2\ny\n",
        "h1\nh2\nx2\ny\n",
    );
}

#[test]
fn lines_both_add_after_a_line_one_side_changes_are_settled() {
    settled_by_realign("a\nz\n", "a\nn\nz\n", "a2\nn\nz\n", "a2\nn\nz\n");
}

#[test]
fn changes_that_touch_stay_a_conflict() {
    left_alone("x\ny\n", "x2\ny\n", "x\ny2\n");
    left_alone("a\nb\n", "n\na\nb1\n", "n\na2\nb\n");
}

#[test]
fn different_lines_added_at_one_place_stay_a_conflict() {
    left_alone("a\nc\n", "a\nb1\nc\n", "a\nb2\nc\n");
    left_alone("", "a\nb\nc\n", "a\nB\nc\n");
    left_alone("", "x", "y");
}

#[test]
fn a_clean_line_merge_is_taken_as_it_is() {
    for (base, ours, theirs) in [
        ("a\nb\nc\n", "A\nb\nc\n", "a\nb\nC\n"),
        ("a\n", "a\n", "b\n"),
        ("a\n", "x\n", "x\n"),
        ("", "", ""),
        ("a\nb\n", "a\n", "a\nb\n"),
    ] {
        left_alone(base, ours, theirs);
        assert!(resolve(base, ours, theirs).is_clean());
    }
}

#[test]
fn each_conflict_is_settled_on_its_own_and_counted() {
    let base = "use a;\n\nfn one() {}\n\nfn two() {}\n\nx\ny\n";
    let ours = "use a;\nuse b;\n\nfn one() {}\n\nfn two() {}\nfn three() {}\n\nx2\ny\n";
    let theirs = "use a;\nuse b;\nuse c;\n\nfn one() {}\n\nfn two() {}\nfn three() {}\nfn four() {}\n\nx\ny2\n";
    assert_eq!(line_conflicts(base, ours, theirs), 3);
    let resolution = resolve(base, ours, theirs);
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Realign,
            hunks: 2
        }]
    );
    assert_eq!(
        String::from_utf8(resolution.render(&LABELS).unwrap()).unwrap(),
        "use a;\nuse b;\nuse c;\n\nfn one() {}\n\nfn two() {}\nfn three() {}\nfn four() {}\n\n\
         <<<<<<< ours\nx2\ny\n||||||| base\nx\ny\n=======\nx\ny2\n>>>>>>> theirs\n"
    );
    let hunks: Vec<_> = resolution.hunks().collect();
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].base, b"x\ny\n");
    assert_eq!(hunks[0].ours, b"x2\ny\n");
    assert_eq!(hunks[0].theirs, b"x\ny2\n");
}

#[test]
fn binary_files_are_refused_unless_a_whole_file_case_holds() {
    let ladder = Ladder::default();
    assert_eq!(
        ladder.resolve("f", b"a\0", b"b\0", b"c\0"),
        Err(TextError::NotText)
    );
    assert_eq!(
        ladder.resolve("f", b"a\n", b"b\n", b"c\0"),
        Err(TextError::NotText)
    );
    let same = ladder.resolve("f", b"a\0", b"a\0", b"c\0").unwrap();
    assert_eq!(same.content(), Some(b"c\0".to_vec()));
    assert_eq!(same.settled(), []);
}

#[test]
fn a_label_with_a_line_break_is_refused() {
    let resolution = resolve("b\n", "l\n", "r\n");
    let labels = Labels {
        left: "a\nb",
        ..LABELS
    };
    assert_eq!(resolution.render(&labels), Err(TextError::LineBreakInLabel));
}

#[test]
fn the_steps_have_words_and_places() {
    let steps = [
        (Step::Realign, "re-align", 1),
        (Step::Format, "format", 2),
        (Step::Union, "union", 3),
        (Step::Ours, "ours", 3),
        (Step::Theirs, "theirs", 3),
        (Step::Regenerate, "regenerate", 3),
        (Step::Syntax, "syntax", 4),
        (Step::Known, "known", 5),
    ];
    for (step, word, number) in steps {
        assert_eq!(step.word(), word);
        assert_eq!(step.number(), number);
        assert_eq!(Step::from_word(word), Some(step));
    }
    assert_eq!(Step::from_word("rule"), None);
}
