//! Each command that reads gives the same output on a local repository and once it is
//! published, and in a clone of it: a repository imported from git, with branches, tags, a
//! merge and the map of its import. And each command of workspaces gives the same output on
//! a local repository and once it is published, but for versions and times.

use std::path::Path;

use serde_json::Value;
use urd_auth::Op;
use urd_cli::Exit;

use super::common::{ok, on_loopback, person, urd, urd_in};
use super::node::{Daemon, knows_main};
use super::server::token_of;
use crate::support::git;
use crate::support::{Ran, mkdir, write};

/// The lines to run, given the directory of the repository of git and its first commit.
fn lines(source: &Path, first: &str) -> Vec<Vec<String>> {
    let source = source.display().to_string();
    let lines: Vec<Vec<&str>> = vec![
        vec!["log", "main", "topic"],
        vec!["log", "main", "topic", "--json"],
        vec!["log", "--exclude", "v1", "main"],
        vec!["show", "main"],
        vec!["show", "v2", "--json"],
        vec!["show", "topic~1", "--json"],
        vec!["diff", "--from", "v1", "--to", "main"],
        vec!["diff", "--from", "v1", "--to", "main", "--json"],
        vec!["diff", "--from", "topic", "--to", "v3", "--limit", "1"],
        vec!["cat", "main:a.txt"],
        vec!["cat", "main:c.txt", "--json"],
        vec!["ls", "main", "--recursive"],
        vec!["ls", "v1", "--after", "a.txt"],
        vec!["ls", "main", "--json"],
        vec!["refs"],
        vec!["refs", "--json"],
        vec!["tags"],
        vec!["tags", "--json"],
        vec!["status"],
        vec!["export", "--report-only"],
        vec!["export"],
        vec!["import", "verify", "git", &source],
    ];
    let mut lines: Vec<Vec<String>> = lines
        .into_iter()
        .map(|line| line.into_iter().map(str::to_owned).collect())
        .collect();
    lines.push(vec!["log".to_owned(), format!("git#{first}")]);
    lines.push(vec![
        "show".to_owned(),
        format!("git#{}", &first[..12]),
        "--json".to_owned(),
    ]);
    lines
}

#[test]
fn each_command_gives_the_same_output_on_a_repository_once_published_and_in_a_clone() {
    same_output(false);
}

#[test]
fn each_command_gives_the_same_output_in_a_clone_through_the_daemon_of_the_machine() {
    same_output(true);
}

/// Runs each line on a repository, once published, and in a clone; the clone's commands
/// through a daemon of the machine if `through_daemon`.
fn same_output(through_daemon: bool) {
    if !git::available() {
        return;
    }
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let scratch = root.join("git");
        mkdir(&env, &scratch).await;
        let small = git::small(&scratch);
        let a = root.join("a");
        mkdir(&env, &a).await;
        ok(&env, &a, &vars, &["init"]).await;
        let source = small.repo.dir.display().to_string();
        ok(&env, &a, &vars, &["import", "git", &source]).await;

        let lines = lines(&small.repo.dir, &small.commits[0]);
        let mut local: Vec<Ran> = Vec::new();
        for line in &lines {
            let args: Vec<&str> = line.iter().map(String::as_str).collect();
            let ran = urd(&env, &a, &vars, &args).await;
            assert_eq!(ran.exit, Exit::Ok, "urd {line:?}: {ran:?}");
            local.push(ran);
        }

        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin", "--token"],
            server.write.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, Exit::Ok, "{login:?}");
        let published = ok(&env, &a, &vars, &["publish", "--json"]).await;
        assert!(published.contains(r#""refs":2"#), "{published}");
        assert!(published.contains(r#""tags":3"#), "{published}");
        assert!(published.contains(r#""mapped":4"#), "{published}");
        for (line, before) in lines.iter().zip(&local) {
            let args: Vec<&str> = line.iter().map(String::as_str).collect();
            let after = urd(&env, &a, &vars, &args).await;
            assert_eq!(
                steady(&after),
                steady(before),
                "urd {line:?} once published"
            );
        }

        let node_dir = root.join("node");
        let daemon = if through_daemon {
            Some(Daemon::start(&env, &node_dir).await)
        } else {
            None
        };
        let mut vars = vars;
        vars.insert("URD_NODE_DIR".to_owned(), node_dir.into_os_string());
        ok(
            &env,
            &root,
            &vars,
            &["clone", "--materialized", &server.url(), "b"],
        )
        .await;
        let b = root.join("b");
        for (line, before) in lines.iter().zip(&local) {
            let args: Vec<&str> = line.iter().map(String::as_str).collect();
            let after = urd(&env, &b, &vars, &args).await;
            assert_eq!(steady(&after), steady(before), "urd {line:?} in a clone");
        }
        if let Some(daemon) = daemon {
            knows_main(&daemon.view, &server, None).await;
            daemon.stop().await;
        }
        server.stop().await;
    });
}

/// `ran` without the lines that say how long the command took, which change from run to run.
fn steady(ran: &Ran) -> Ran {
    let kept = |text: &str| {
        let mut kept = String::new();
        for line in text.lines().filter(|line| !line.starts_with("took ")) {
            kept.push_str(line);
            kept.push('\n');
        }
        kept
    };
    Ran {
        exit: ran.exit,
        out: kept(&ran.out),
        err: kept(&ran.err),
    }
}

/// The lines of workspaces to run, in order, in a working copy at a changeset that follows
/// no workspace of these names.
const WORKSPACE_LINES: &[&[&str]] = &[
    &["ws", "new", "topic", "--from", "@", "--json"],
    &["ws", "new", "topic"],
    &["ws", "show", "topic", "--json"],
    &["ws", "show", "topic"],
    &["ws", "log", "topic", "--json"],
    &["ws", "log", "topic"],
    &["switch", "topic", "--json"],
    &["ws", "show", "--json"],
    &["ws", "list", "--mine", "--json"],
    &["ws", "list", "--mine"],
    &["undo", "--json"],
    &["undo"],
    &["ws", "new", "side"],
    &["ws", "delete", "side", "--json"],
    &["ws", "show", "side", "--json"],
    &["ws", "delete", "topic", "--json"],
    &["switch", "nowhere"],
];

/// `ran` without what differs from one repository to another for the same work: the
/// versions, which count every write of a repository, and the times. In a document, the
/// values of those keys; in text, every number, and the spaces that align them.
fn normalized(ran: &Ran) -> Ran {
    fn blank(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if ["version", "made", "moved", "millis", "restored"].contains(&key.as_str()) {
                        *value = Value::Null;
                    } else {
                        blank(value);
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(blank),
            _ => {}
        }
    }
    fn text(text: &str) -> String {
        if let Ok(mut value) = serde_json::from_str::<Value>(text) {
            blank(&mut value);
            return value.to_string();
        }
        let mut out = String::new();
        for c in text.chars() {
            let c = if c.is_ascii_digit() { '#' } else { c };
            let repeated = matches!((out.chars().last(), c), (Some('#'), '#') | (Some(' '), ' '));
            if !repeated {
                out.push(c);
            }
        }
        out
    }
    Ran {
        exit: ran.exit,
        out: text(&ran.out),
        err: text(&ran.err),
    }
}

#[test]
fn each_command_of_workspaces_gives_the_same_output_locally_and_once_published() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        mkdir(&env, &a).await;
        ok(&env, &a, &vars, &["init"]).await;
        write(&env, &a.join("README"), b"hello\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "one"]).await;

        let mut local = Vec::new();
        for line in WORKSPACE_LINES {
            local.push(urd(&env, &a, &vars, line).await);
        }
        let exits: Vec<Exit> = local.iter().map(|ran| ran.exit).collect();
        let (o, e) = (Exit::Ok, Exit::Error);
        assert_eq!(
            exits,
            [o, e, o, o, o, o, o, o, o, o, e, e, o, o, e, e, e],
            "{local:#?}"
        );
        assert!(
            local[3].out.contains("owner     Ada Lovelace"),
            "{local:#?}"
        );
        ok(&env, &a, &vars, &["switch", "default"]).await;
        ok(&env, &a, &vars, &["ws", "new", "side"]).await;
        ok(&env, &a, &vars, &["ws", "delete", "side"]).await;

        // Published, following `main`, with a token of the same user as the local one.
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let token = token_of(&env, &server.dir, "Ada Lovelace", Op::Write).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin", "--token"],
            token.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, Exit::Ok, "{login:?}");
        ok(&env, &a, &vars, &["publish", "--ref", "main"]).await;
        for (line, before) in WORKSPACE_LINES.iter().zip(&local) {
            let after = urd(&env, &a, &vars, line).await;
            assert_eq!(
                normalized(&after),
                normalized(before),
                "urd {line:?} once published"
            );
        }
        server.stop().await;
    });
}
