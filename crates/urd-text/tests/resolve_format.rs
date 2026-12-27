//! Specification of the resolver's second step, formatting, and of the hook of its fourth,
//! the syntax-tree merge: both with stand-ins written here, as the ladder knows neither
//! programs nor languages.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers may panic on bad fixtures"
)]

use std::sync::Mutex;

use urd_text::{
    Attributes, Command, Commands, Labels, Ladder, Resolution, Settled, Step, SyntaxMerge, merge,
};

const LABELS: Labels<'static> = Labels {
    left: "ours",
    base: "base",
    right: "theirs",
};

/// A formatter in memory: each line's leading spaces and tabs become four spaces per
/// level of two spaces or one tab, and its trailing spaces go. The program `deny` is not
/// allowed; the program `fail` fails.
#[derive(Default)]
struct Reindent {
    calls: Mutex<Vec<(String, Command)>>,
}

impl Commands for Reindent {
    fn allows(&self, command: &Command) -> bool {
        command.program != "deny"
    }

    fn format(&self, path: &str, command: &Command, input: &[u8]) -> Option<Vec<u8>> {
        self.calls
            .lock()
            .unwrap()
            .push((path.to_owned(), command.clone()));
        if command.program == "fail" || !self.allows(command) {
            return None;
        }
        let text = std::str::from_utf8(input).ok()?;
        let mut out = String::new();
        for line in text.split_inclusive('\n') {
            let (body, newline) = match line.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (line, ""),
            };
            let trimmed = body.trim_start_matches([' ', '\t']);
            let lead = &body[..body.len() - trimmed.len()];
            let level = lead.matches('\t').count() + lead.matches("  ").count();
            out.push_str(&"    ".repeat(level));
            out.push_str(trimmed.trim_end_matches(' '));
            out.push_str(newline);
        }
        Some(out.into_bytes())
    }
}

fn attributes(text: &str) -> Attributes {
    let (attributes, errors) = Attributes::parse(text.as_bytes());
    assert_eq!(errors, []);
    attributes
}

/// Our side reindents the file and changes nothing else; theirs changes a line.
const BASE: &str = "fn main() {\n\tlet a = 1;\n\tlet b = 2;\n\tlet c = 3;\n}\n";
const OURS: &str = "fn main() {\n  let a = 1;\n  let b = 2;\n  let c = 3;\n}\n";
const THEIRS: &str = "fn main() {\n\tlet a = 1;\n\tlet b = 20;\n\tlet c = 3;\n}\n";
const FORMATTED: &str = "fn main() {\n    let a = 1;\n    let b = 20;\n    let c = 3;\n}\n";

fn resolve(rules: &str, commands: &Reindent, path: &str) -> Resolution {
    let attributes = attributes(rules);
    Ladder {
        attributes: Some(&attributes),
        commands: Some(commands),
        ..Ladder::default()
    }
    .resolve(path, BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes())
    .unwrap()
}

#[test]
fn a_side_that_changed_only_the_layout_is_merged_once_formatted() {
    let plain = merge(BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes()).unwrap();
    assert_eq!(plain.conflicts(), 1);
    let commands = Reindent::default();
    let resolution = resolve("*.rs format reindent --width 4", &commands, "src/main.rs");
    assert_eq!(
        String::from_utf8(resolution.content().expect("settled")).unwrap(),
        FORMATTED
    );
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Format,
            hunks: 1
        }]
    );
    // The three versions, formatted by the declared command for the path.
    let calls = commands.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (path, command) in calls.iter() {
        assert_eq!(path, "src/main.rs");
        assert_eq!(command.program, "reindent");
        assert_eq!(command.args, ["--width", "4"]);
    }
}

#[test]
fn a_formatter_not_allowed_or_failing_settles_nothing() {
    for program in ["deny", "fail"] {
        let commands = Reindent::default();
        let resolution = resolve(&format!("*.rs format {program}"), &commands, "a.rs");
        assert_eq!(resolution.conflicts(), 1, "{program}");
        assert_eq!(resolution.settled(), []);
        let plain = merge(BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes()).unwrap();
        assert_eq!(
            resolution.render(&LABELS).unwrap(),
            plain.render(&LABELS).unwrap()
        );
    }
    // A program not allowed is not run at all, and the resolution names its command; one
    // that fails was allowed, and is not named.
    let commands = Reindent::default();
    let refused = resolve("*.rs format deny -i 4", &commands, "a.rs");
    assert_eq!(commands.calls.lock().unwrap().len(), 0);
    assert_eq!(
        refused.refused(),
        [Command {
            program: "deny".to_owned(),
            args: vec!["-i".to_owned(), "4".to_owned()],
        }]
    );
    assert_eq!(resolve("*.rs format fail", &commands, "a.rs").refused(), []);
}

#[test]
fn no_formatter_runs_without_a_rule_commands_or_a_conflict() {
    let commands = Reindent::default();
    let resolution = resolve("*.py format reindent", &commands, "a.rs");
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(commands.calls.lock().unwrap().len(), 0);
    assert_eq!(resolution.refused(), []);

    // Without commands, as on a server, the rule is not followed.
    let attributes = attributes("*.rs format reindent");
    let ladder = Ladder {
        attributes: Some(&attributes),
        ..Ladder::default()
    };
    let resolution = ladder
        .resolve("a.rs", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes())
        .unwrap();
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(resolution.refused(), []);

    // A clean merge formats nothing, and refuses nothing.
    let denied = self::attributes("*.rs format deny");
    let ladder = Ladder {
        attributes: Some(&denied),
        commands: Some(&commands),
        ..Ladder::default()
    };
    let clean = ladder
        .resolve("a.rs", BASE.as_bytes(), BASE.as_bytes(), THEIRS.as_bytes())
        .unwrap();
    assert_eq!(clean.refused(), []);
    let ladder = Ladder {
        attributes: Some(&attributes),
        commands: Some(&commands),
        ..Ladder::default()
    };
    let clean = ladder
        .resolve("a.rs", BASE.as_bytes(), BASE.as_bytes(), THEIRS.as_bytes())
        .unwrap();
    assert_eq!(clean.content(), Some(THEIRS.as_bytes().to_vec()));
    assert_eq!(commands.calls.lock().unwrap().len(), 0);
}

#[test]
fn a_formatted_merge_that_still_conflicts_is_not_taken() {
    let commands = Reindent::default();
    let attributes = attributes("*.rs format reindent\n*.rs union\n");
    let ladder = Ladder {
        attributes: Some(&attributes),
        commands: Some(&commands),
        ..Ladder::default()
    };
    // Both sides change the same line, one of them reindenting too.
    let ours = "fn main() {\n  let a = 1;\n  let b = 5;\n  let c = 3;\n}\n";
    let resolution = ladder
        .resolve("a.rs", BASE.as_bytes(), ours.as_bytes(), THEIRS.as_bytes())
        .unwrap();
    // The union of the unformatted lines settles it instead.
    assert_eq!(resolution.settled()[0].step, Step::Union);
    assert!(
        String::from_utf8(resolution.content().unwrap())
            .unwrap()
            .contains("  let a = 1;\n")
    );
    assert_eq!(commands.calls.lock().unwrap().len(), 3);
}

/// A call of the syntax-tree merge: the path and the three files.
type Call = (String, Vec<u8>, Vec<u8>, Vec<u8>);

/// A syntax-tree merge in memory: it settles the files whose path ends with `.rs` with
/// `merged`, and handles no other.
struct Syntax {
    merged: &'static str,
    calls: Mutex<Vec<Call>>,
}

impl Syntax {
    fn new(merged: &'static str) -> Self {
        Self {
            merged,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl SyntaxMerge for Syntax {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        self.calls.lock().unwrap().push((
            path.to_owned(),
            base.to_vec(),
            ours.to_vec(),
            theirs.to_vec(),
        ));
        let rust = path.rsplit('.').next() == Some("rs");
        rust.then(|| self.merged.as_bytes().to_vec())
    }
}

#[test]
fn the_syntax_tree_merge_gets_the_whole_files_when_a_conflict_is_left() {
    let syntax = Syntax::new("merged\n");
    let ladder = Ladder {
        syntax: Some(&syntax),
        ..Ladder::default()
    };
    let resolution = ladder
        .resolve(
            "src/a.rs",
            BASE.as_bytes(),
            OURS.as_bytes(),
            THEIRS.as_bytes(),
        )
        .unwrap();
    assert_eq!(resolution.content(), Some(b"merged\n".to_vec()));
    assert_eq!(
        resolution.settled(),
        [Settled {
            step: Step::Syntax,
            hunks: 1
        }]
    );
    let calls = syntax.calls.lock().unwrap();
    assert_eq!(
        *calls,
        [(
            "src/a.rs".to_owned(),
            BASE.as_bytes().to_vec(),
            OURS.as_bytes().to_vec(),
            THEIRS.as_bytes().to_vec()
        )]
    );
}

#[test]
fn a_file_the_syntax_tree_merge_does_not_handle_goes_on_by_lines() {
    let syntax = Syntax::new("merged\n");
    let ladder = Ladder {
        syntax: Some(&syntax),
        ..Ladder::default()
    };
    let resolution = ladder
        .resolve("a.txt", BASE.as_bytes(), OURS.as_bytes(), THEIRS.as_bytes())
        .unwrap();
    assert_eq!(resolution.conflicts(), 1);
    assert_eq!(resolution.settled(), []);
    assert_eq!(syntax.calls.lock().unwrap().len(), 1);
}

#[test]
fn the_syntax_tree_merge_is_not_asked_when_nothing_is_left_or_a_command_regenerates() {
    let syntax = Syntax::new("merged\n");
    let attributes = attributes("*.rs union\nCargo.lock regenerate cargo generate-lockfile\n");
    let commands = Reindent::default();
    let ladder = Ladder {
        attributes: Some(&attributes),
        commands: Some(&commands),
        syntax: Some(&syntax),
        ..Ladder::default()
    };
    // A clean merge.
    ladder.resolve("a.rs", b"a\n", b"b\n", b"a\n").unwrap();
    // A conflict step 1 settles.
    ladder
        .resolve("a.rs", b"a\n", b"n\na\n", b"n\na2\n")
        .unwrap();
    // A conflict a rule settles.
    let union = ladder.resolve("a.rs", b"a\n", b"b\n", b"c\n").unwrap();
    assert_eq!(union.content(), Some(b"b\nc\n".to_vec()));
    // A conflict left to a command.
    let lock = ladder
        .resolve("Cargo.lock", b"a\n", b"b\n", b"c\n")
        .unwrap();
    assert!(lock.regenerate().is_some());
    assert_eq!(syntax.calls.lock().unwrap().len(), 0);
}
