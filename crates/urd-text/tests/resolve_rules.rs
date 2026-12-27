//! Specification of the attributes file and of the resolver's third step: the rules a
//! repository declares for its paths.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers may panic on bad fixtures"
)]

use urd_text::{
    ATTRIBUTES_FILE, AttributeError, Attributes, Command, Commands, Ladder, MergeRule, Resolution,
    Settled, Step, TextError,
};

fn parse(text: &str) -> Attributes {
    let (attributes, errors) = Attributes::parse(text.as_bytes());
    assert_eq!(errors, [], "{text}");
    attributes
}

fn command(program: &str, args: &[&str]) -> Command {
    Command {
        program: program.to_owned(),
        args: args.iter().map(|&a| a.to_owned()).collect(),
    }
}

/// The merge rule of `path` by the attributes `text`.
fn merge_rule(text: &str, path: &str) -> Option<MergeRule> {
    parse(text).rules(path).merge.cloned()
}

fn resolve(text: &str, path: &str, base: &str, ours: &str, theirs: &str) -> Resolution {
    let attributes = parse(text);
    Ladder {
        attributes: Some(&attributes),
        ..Ladder::default()
    }
    .resolve(path, base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
    .unwrap()
}

fn content(resolution: &Resolution) -> String {
    String::from_utf8(resolution.content().expect("settled")).unwrap()
}

#[test]
fn the_file_is_named_urdattributes() {
    assert_eq!(ATTRIBUTES_FILE, ".urdattributes");
}

#[test]
fn each_line_names_a_pattern_and_a_rule() {
    let text = "# The rules of this repository.\n\
                \n\
                CHANGELOG.md   union\n\
                *.gen          ours\n\
                vendor/**      theirs\n\
                *.png\tbinary\n\
                Cargo.lock     regenerate cargo generate-lockfile\n\
                *.rs           format rustfmt --edition 2024\n";
    let attributes = parse(text);
    assert_eq!(
        attributes.rules("CHANGELOG.md").merge,
        Some(&MergeRule::Union)
    );
    assert_eq!(attributes.rules("a/b.gen").merge, Some(&MergeRule::Ours));
    assert_eq!(
        attributes.rules("vendor/x/y.c").merge,
        Some(&MergeRule::Theirs)
    );
    assert_eq!(
        attributes.rules("img/a.png").merge,
        Some(&MergeRule::Binary)
    );
    assert_eq!(
        attributes.rules("Cargo.lock").merge,
        Some(&MergeRule::Regenerate(command(
            "cargo",
            &["generate-lockfile"]
        )))
    );
    let rust = attributes.rules("src/main.rs");
    assert_eq!(rust.merge, None);
    assert_eq!(
        rust.format,
        Some(&command("rustfmt", &["--edition", "2024"]))
    );
    assert_eq!(attributes.rules("README.md").merge, None);
    assert_eq!(attributes.rules("README.md").format, None);
    assert!(!attributes.is_empty());
    assert!(Attributes::default().is_empty());
}

#[test]
fn a_command_is_read_from_a_line_as_an_attributes_file_writes_it() {
    // The words between runs of spaces or tabs: the program, then its arguments.
    assert_eq!(
        Command::parse(" rustfmt\t--edition  2024 "),
        Some(command("rustfmt", &["--edition", "2024"]))
    );
    assert_eq!(Command::parse("cp a b"), Some(command("cp", &["a", "b"])));
    assert_eq!(Command::parse(" \t "), None);
    assert_eq!(Command::parse(""), None);
    // As the rule would read it, and as it is written back.
    let rules = parse("f format  rustfmt --edition\t2024");
    let declared = rules.rules("f").format.cloned();
    assert_eq!(declared, Command::parse("rustfmt --edition 2024"));
    assert_eq!(declared.unwrap().to_string(), "rustfmt --edition 2024");
}

#[test]
fn lines_that_do_not_read_are_reported_and_skipped() {
    let text = "a union\n\
                b frobnicate\n\
                c regenerate\n\
                d union now\n\
                e\n\
                f format\n\
                g ours\n";
    let (attributes, errors) = Attributes::parse(text.as_bytes());
    let lines: Vec<usize> = errors.iter().map(|e: &AttributeError| e.line).collect();
    assert_eq!(lines, [2, 3, 4, 5, 6]);
    assert!(errors.iter().all(|e| !e.message.is_empty()));
    assert!(errors[0].message.contains("frobnicate"), "{}", errors[0]);
    assert_eq!(attributes.rules("a").merge, Some(&MergeRule::Union));
    assert_eq!(attributes.rules("g").merge, Some(&MergeRule::Ours));
    assert_eq!(attributes.rules("b").merge, None);

    let (_, errors) = Attributes::parse(b"x union\n\xff ours\n");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].line, 2);
}

#[test]
fn a_pattern_without_a_slash_matches_a_name_at_any_depth() {
    let text = "*.lock union";
    assert_eq!(merge_rule(text, "Cargo.lock"), Some(MergeRule::Union));
    assert_eq!(merge_rule(text, "a/b/yarn.lock"), Some(MergeRule::Union));
    assert_eq!(merge_rule(text, "a.lockx"), None);
    assert_eq!(merge_rule(text, "a.lock/b"), None);
    assert_eq!(merge_rule("f?le union", "x/file"), Some(MergeRule::Union));
    assert_eq!(merge_rule("f?le union", "x/fle"), None);
    assert_eq!(merge_rule("f?le union", "f/le"), None);
}

#[test]
fn a_pattern_with_a_slash_matches_from_the_top() {
    assert_eq!(
        merge_rule("/Cargo.lock union", "Cargo.lock"),
        Some(MergeRule::Union)
    );
    assert_eq!(merge_rule("/Cargo.lock union", "a/Cargo.lock"), None);
    let text = "guide/*.md union";
    assert_eq!(merge_rule(text, "guide/a.md"), Some(MergeRule::Union));
    assert_eq!(merge_rule(text, "guide/x/a.md"), None);
    assert_eq!(merge_rule(text, "a/guide/a.md"), None);
}

#[test]
fn two_stars_match_any_depth() {
    let all = "vendor/** theirs";
    assert_eq!(merge_rule(all, "vendor/a"), Some(MergeRule::Theirs));
    assert_eq!(merge_rule(all, "vendor/a/b/c.c"), Some(MergeRule::Theirs));
    assert_eq!(merge_rule(all, "vendors/a"), None);
    assert_eq!(
        merge_rule("vendor/ theirs", "vendor/a/b"),
        Some(MergeRule::Theirs)
    );
    let any = "**/CHANGELOG.md union";
    assert_eq!(merge_rule(any, "CHANGELOG.md"), Some(MergeRule::Union));
    assert_eq!(merge_rule(any, "a/b/CHANGELOG.md"), Some(MergeRule::Union));
    let middle = "a/**/b union";
    for path in ["a/b", "a/x/b", "a/x/y/b"] {
        assert_eq!(merge_rule(middle, path), Some(MergeRule::Union), "{path}");
    }
    assert_eq!(merge_rule(middle, "a/x/bb"), None);
    assert_eq!(merge_rule(middle, "x/a/b"), None);
}

#[test]
fn the_last_line_that_matches_wins_for_each_kind_of_rule() {
    let text = "*.lock union\n\
                *.rs format rustfmt\n\
                Cargo.lock regenerate cargo update -w\n\
                special.lock ours\n\
                src/gen.rs format other-formatter\n\
                src/gen.rs theirs\n";
    let attributes = parse(text);
    assert_eq!(attributes.rules("yarn.lock").merge, Some(&MergeRule::Union));
    assert_eq!(
        attributes.rules("Cargo.lock").merge,
        Some(&MergeRule::Regenerate(command("cargo", &["update", "-w"])))
    );
    assert_eq!(
        attributes.rules("special.lock").merge,
        Some(&MergeRule::Ours)
    );
    let generated = attributes.rules("src/gen.rs");
    assert_eq!(generated.merge, Some(&MergeRule::Theirs));
    assert_eq!(generated.format, Some(&command("other-formatter", &[])));
    assert_eq!(
        attributes.rules("src/main.rs").format,
        Some(&command("rustfmt", &[]))
    );
}

#[test]
fn union_takes_both_sides_lines() {
    let rules = "CHANGES union";
    let resolution = resolve(rules, "CHANGES", "a\nc\n", "a\nb1\nc\n", "a\nb2\nc\n");
    assert_eq!(content(&resolution), "a\nb1\nb2\nc\n");
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Union,
            hunks: 1
        }]
    );
    // A line both add goes in once.
    let resolution = resolve(rules, "CHANGES", "a\nc\n", "a\nx\ny\nc\n", "a\ny\nz\nc\n");
    assert_eq!(content(&resolution), "a\nx\ny\nz\nc\n");
    // A line a side removes stays removed.
    let resolution = resolve(
        rules,
        "CHANGES",
        "a\nold\nc\n",
        "a\nnew1\nc\n",
        "a\nnew2\nc\n",
    );
    assert_eq!(content(&resolution), "a\nnew1\nnew2\nc\n");
    let resolution = resolve(
        rules,
        "CHANGES",
        "a\nx\ny\nc\n",
        "a\ny\nn1\nc\n",
        "a\nx\nn2\nc\n",
    );
    assert_eq!(content(&resolution), "a\nn1\nn2\nc\n");
}

#[test]
fn union_keeps_a_sorted_list_sorted() {
    let rules = "deps union";
    let resolution = resolve(
        rules,
        "deps",
        "alpha\ndelta\n",
        "alpha\ncharlie\ndelta\n",
        "alpha\nbeta\ndelta\n",
    );
    assert_eq!(content(&resolution), "alpha\nbeta\ncharlie\ndelta\n");
    // The base's lines there were not in order: ours first, then theirs.
    let resolution = resolve(
        rules,
        "deps",
        "zeta\nalpha\n",
        "zeta\nc\nalpha\n",
        "zeta\nb\nalpha\n",
    );
    assert_eq!(content(&resolution), "zeta\nc\nb\nalpha\n");
}

#[test]
fn union_leaves_a_conflict_whose_lines_would_run_together() {
    let resolution = resolve("f union", "f", "a\n", "a\nx", "a\ny");
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(resolution.settled(), []);
}

#[test]
fn ours_and_theirs_take_a_whole_side_when_a_conflict_is_left() {
    let base = "a\nb\nc\nd\ne\n";
    let ours = "A\nb\nc\nd\nE1\n";
    let theirs = "a\nb\nC\nd\nE2\n";
    let resolution = resolve("*.gen ours", "x.gen", base, ours, theirs);
    assert_eq!(content(&resolution), ours);
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Ours,
            hunks: 1
        }]
    );
    let resolution = resolve("*.gen theirs", "x.gen", base, ours, theirs);
    assert_eq!(content(&resolution), theirs);
    assert_eq!(resolution.settled()[0].step, Step::Theirs);
    // A clean merge is the merge.
    let resolution = resolve("*.gen ours", "x.gen", base, "A\nb\nc\nd\ne\n", theirs);
    assert_eq!(content(&resolution), "A\nb\nC\nd\nE2\n");
    assert_eq!(resolution.settled(), []);
}

#[test]
fn ours_and_theirs_settle_binary_files() {
    for (rule, step, expected) in [
        ("ours", Step::Ours, &b"o\0"[..]),
        ("theirs", Step::Theirs, &b"t\0"[..]),
    ] {
        let attributes = parse(&format!("*.bin {rule}"));
        let resolution = Ladder {
            attributes: Some(&attributes),
            ..Ladder::default()
        }
        .resolve("a.bin", b"b\0", b"o\0", b"t\0")
        .unwrap();
        assert_eq!(resolution.content(), Some(expected.to_vec()));
        assert_eq!(resolution.settled(), [Settled { step, hunks: 1 }]);
    }
}

#[test]
fn a_binary_path_is_never_merged_by_lines() {
    let attributes = parse("*.svg binary");
    let ladder = Ladder {
        attributes: Some(&attributes),
        ..Ladder::default()
    };
    assert_eq!(
        ladder.resolve("a.svg", b"a\nb\nc\n", b"A\nb\nc\n", b"a\nb\nC\n"),
        Err(TextError::NotText)
    );
    // A side that did not change still gives the other.
    let one_side = ladder.resolve("a.svg", b"a\n", b"a\n", b"b\n").unwrap();
    assert_eq!(one_side.content(), Some(b"b\n".to_vec()));
}

/// Commands that allow one command, its program and arguments written as one line, and
/// format nothing.
struct Allow(&'static str);

impl Commands for Allow {
    fn allows(&self, command: &Command) -> bool {
        command.to_string() == self.0
    }

    fn format(&self, _path: &str, _command: &Command, _input: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

fn regenerate(
    text: &str,
    allowed: &'static str,
    files: (&[u8], &[u8], &[u8]),
) -> Result<Resolution, TextError> {
    let attributes = parse(text);
    let commands = Allow(allowed);
    Ladder {
        attributes: Some(&attributes),
        commands: Some(&commands),
        ..Ladder::default()
    }
    .resolve("Cargo.lock", files.0, files.1, files.2)
}

#[test]
fn regenerate_leaves_the_conflicts_to_its_command() {
    let rules = "Cargo.lock regenerate cargo generate-lockfile";
    let allowed = "cargo generate-lockfile";
    let resolution = regenerate(rules, allowed, (b"a\nb\n", b"a\nb1\n", b"a\nb2\n")).unwrap();
    assert_eq!(
        resolution.regenerate(),
        Some(&command("cargo", &["generate-lockfile"]))
    );
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(resolution.settled(), []);
    assert_eq!(resolution.refused(), []);
    // A clean merge needs no command.
    let clean = regenerate(rules, allowed, (b"a\nb\n", b"a\nb1\n", b"a\nb\n")).unwrap();
    assert_eq!(clean.regenerate(), None);
    // Nor a conflict that step 1 settles.
    let realigned = regenerate(rules, allowed, (b"a\n", b"n\na\n", b"n\na2\n")).unwrap();
    assert_eq!(realigned.regenerate(), None);
    assert_eq!(content(&realigned), "n\na2\n");
    // A binary file is left to the command too.
    let binary = regenerate(rules, allowed, (b"b\0", b"o\0", b"t\0")).unwrap();
    assert!(binary.regenerate().is_some());
    assert_eq!(binary.conflicts(), 1);
}

#[test]
fn regenerate_applies_only_where_the_commands_allow_its_command() {
    let rules = "Cargo.lock regenerate cargo generate-lockfile";
    // Not allowed, the file merges as if it had no rule: its conflicts are left, and the
    // steps after the rules still run.
    // The resolution names the command refused, for the user to allow it: the same
    // program with other arguments, or one more, is another command.
    let wanted = command("cargo", &["generate-lockfile"]);
    for other in [
        "other",
        "cargo",
        "cargo update",
        "cargo generate-lockfile --offline",
    ] {
        let denied = regenerate(rules, other, (b"a\nb\n", b"a\nb1\n", b"a\nb2\n")).unwrap();
        assert_eq!(denied.regenerate(), None, "{other}");
        assert_eq!(denied.conflicts(), 1);
        assert_eq!(denied.refused(), std::slice::from_ref(&wanted), "{other}");
    }
    // A clean merge refuses nothing.
    let clean = regenerate(rules, "other", (b"a\nb\n", b"a\nb1\n", b"a\nb\n")).unwrap();
    assert_eq!(clean.refused(), []);
    // A binary file is refused as without a rule; the ladder names the command refused.
    assert_eq!(
        regenerate(rules, "other", (b"b\0", b"o\0", b"t\0")),
        Err(TextError::NotText)
    );
    let attributes = parse(rules);
    let (other, cargo) = (Allow("other"), Allow("cargo generate-lockfile"));
    let ladder = |commands: &'static str| Ladder {
        attributes: Some(&attributes),
        commands: Some(if commands == "other" { &other } else { &cargo }),
        ..Ladder::default()
    };
    assert_eq!(
        ladder("other").refused_regenerate("Cargo.lock"),
        Some(&wanted)
    );
    assert_eq!(ladder("cargo").refused_regenerate("Cargo.lock"), None);
    assert_eq!(ladder("other").refused_regenerate("other.lock"), None);
    // Without commands, none may run, and none is refused: a server runs none.
    let none = resolve(rules, "Cargo.lock", "a\nb\n", "a\nb1\n", "a\nb2\n");
    assert_eq!(none.regenerate(), None);
    assert_eq!(none.conflicts(), 1);
    assert_eq!(none.refused(), []);
    let server = Ladder {
        attributes: Some(&attributes),
        ..Ladder::default()
    };
    assert_eq!(server.refused_regenerate("Cargo.lock"), None);
}

#[test]
fn rules_come_after_step_1() {
    let resolution = resolve(
        "f union",
        "f",
        "use a;\nfn main() {}\n\nx\n",
        "use a;\nuse b;\nfn main() {}\n\nx1\n",
        "use a;\nuse b;\nuse c;\nfn main() {}\n\nx2\n",
    );
    assert_eq!(
        content(&resolution),
        "use a;\nuse b;\nuse c;\nfn main() {}\n\nx1\nx2\n"
    );
    assert_eq!(
        resolution.settled(),
        [
            Settled {
                step: Step::Realign,
                hunks: 1
            },
            Settled {
                step: Step::Union,
                hunks: 1
            }
        ]
    );
}
