//! Each command that reads gives the same output on a local repository and once it is
//! published, and in a clone of it: a repository imported from git, with branches, tags, a
//! merge and the map of its import.

use std::path::Path;

use urd_cli::Exit;

use crate::common::{ok, on_loopback, person, urd, urd_in};
use crate::node::{Daemon, knows_main};
use crate::support::git;
use crate::support::{Ran, mkdir};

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
            &["login", "origin"],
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
