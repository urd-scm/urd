//! `urd import git`: a repository of git made by git, imported by the command, its answer
//! for a person and for a program; the refs and tags chosen and named; a second run that
//! imports nothing, then one commit added; a source of another configuration refused
//! before anything is written; progress on standard error when it is a terminal, and
//! nowhere else.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use support::git::{self, Small};
use support::{Ran, init, no_vars, on_real, run_on, urd};
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_cli::{Call, Exit};
use urd_engine::Oid;
use urd_engine::{RepoApi, SourceId, SourceName};
use urd_env::RealEnv;
use urd_import::config::Config;
use urd_types::id::ChangesetId;

/// What a repository holds of an import: its refs and its tags, by name, and the changeset
/// each commit is mapped to.
type State = (
    BTreeMap<String, ChangesetId>,
    BTreeMap<String, ChangesetId>,
    Vec<Option<ChangesetId>>,
);

/// Runs `urd` with `args` in `w`, and reads its document.
async fn json(env: &RealEnv, w: &Path, args: &[&str]) -> (Exit, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let ran = urd(env, w, &no_vars(), &args).await;
    let document =
        serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"));
    (ran.exit, document)
}

/// What the repository whose working copy is `w` holds: each ref and each tag at its
/// changeset, by name, and the changeset each commit of `commits` is mapped to by `source`.
async fn held(env: &RealEnv, w: &Path, source: &str, commits: &[String]) -> State {
    let opened = repo::open(env, &Location::of_top(w.to_path_buf()))
        .await
        .unwrap();
    let api = &opened.engine;
    let refs = api
        .refs(None, 1000)
        .await
        .unwrap()
        .refs
        .into_iter()
        .map(|(name, reference)| (name.as_str().to_owned(), reference.head))
        .collect();
    let tags = api
        .tags(None, 1000)
        .await
        .unwrap()
        .tags
        .into_iter()
        .map(|(name, tag)| (name.as_str().to_owned(), tag.changeset))
        .collect();
    let ids: Vec<SourceId> = commits
        .iter()
        .map(|hex| SourceId::new(Oid::from_hex(hex.as_bytes()).unwrap().as_bytes().to_vec()))
        .collect::<Result<_, _>>()
        .unwrap();
    let source = SourceName::new(source).unwrap();
    let mapped = if api.declaration(&source).await.unwrap().is_some() {
        api.mapped_ids(&source, &ids).await.unwrap()
    } else {
        vec![None; ids.len()]
    };
    opened.local.close().await.unwrap();
    (refs, tags, mapped)
}

/// The small history, and a repository of Urd beside it, in `w`.
async fn setup(env: &RealEnv, scratch: &Path) -> (Small, std::path::PathBuf) {
    let small = git::small(scratch);
    let w = scratch.join("w");
    init(env, &w).await;
    (small, w)
}

/// The path of the repository of git, as an argument.
fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// The entry of `list` whose `key` is `value`.
fn entry<'a>(list: &'a Value, key: &str, value: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|entry| entry[key] == value)
        .unwrap_or_else(|| panic!("no {key} {value} in {list}"))
}

#[test]
fn a_history_comes_over_with_its_branches_and_tags() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        let (exit, doc) = json(&env, &w, &["import", "git", arg(&small.repo.dir)]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["schema"], "urd.import.v1");
        assert_eq!(doc["source"], "git");
        assert_eq!(
            doc["commits"],
            serde_json::json!({"walked": 4, "imported": 4, "skipped": 0, "verified": 4})
        );
        assert_eq!(doc["batches"], 1);
        assert_eq!(doc["readers"], 4);
        assert_eq!(doc["not_verifiable"], serde_json::json!([]));
        assert_eq!(doc["not_verified"], serde_json::json!([]));

        let (refs, tags, mapped) = held(&env, &w, "git", &small.commits).await;
        let mapped: Vec<ChangesetId> = mapped.into_iter().map(Option::unwrap).collect();
        let [first, topic, _, merge] = mapped[..] else {
            panic!("{mapped:?}")
        };
        // `HEAD`'s branch becomes `main`; `Feature` is no name of Urd's.
        assert_eq!(
            refs,
            BTreeMap::from([("main".to_owned(), merge), ("topic".to_owned(), topic)])
        );
        assert_eq!(
            tags,
            BTreeMap::from([
                ("v1".to_owned(), first),
                ("v2".to_owned(), merge),
                ("v3".to_owned(), merge)
            ])
        );
        let main = entry(&doc["refs"], "name", "main");
        assert_eq!(main["git"], "refs/heads/master");
        assert_eq!(main["outcome"], "made");
        assert_eq!(main["at"], merge.to_string());
        assert_eq!(entry(&doc["tags"], "name", "v3")["outcome"], "made");
        let unnamed = entry(&doc["unnamed"], "git", "refs/heads/Feature");
        assert_eq!(unnamed["reason"], "invalid");
        assert!(
            unnamed["hint"].as_str().unwrap().contains("--ref Feature="),
            "{unnamed}"
        );
        for stage in [
            "walk", "read", "convert", "put", "verify", "map", "barriers",
        ] {
            assert!(
                doc["stages"][stage]["time_ms"].is_number(),
                "{stage}: {doc}"
            );
        }

        // For a person, the same import into another repository.
        let w2 = scratch.join("w2");
        init(&env, &w2).await;
        let ran = urd(
            &env,
            &w2,
            &no_vars(),
            &["import", "git", arg(&small.repo.dir)],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(
            ran.err, "",
            "no progress when standard error is no terminal"
        );
        for line in [
            "imported 4 commits from ",
            "4 walked, 0 skipped, 4 verified",
            "refs: 2 made",
            "made main (refs/heads/master) at ",
            "made topic (refs/heads/topic) at ",
            "tags: 3 made",
            "not named: refs/heads/Feature: ",
            "--ref Feature=<name>",
        ] {
            assert!(ran.out.contains(line), "{line:?} in {}", ran.out);
        }
    });
}

#[test]
fn the_branches_and_tags_chosen_are_imported_under_the_names_given() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        let (exit, doc) = json(
            &env,
            &w,
            &[
                "import",
                "git",
                arg(&small.repo.dir),
                "--ref",
                "Feature=feature",
                "--ref",
                "topic",
                "--tag",
                "v2=release-2",
            ],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        let (refs, tags, mapped) = held(&env, &w, "git", &small.commits).await;
        assert_eq!(
            refs,
            BTreeMap::from([
                ("feature".to_owned(), mapped[0].unwrap()),
                ("topic".to_owned(), mapped[1].unwrap())
            ])
        );
        assert_eq!(
            tags,
            BTreeMap::from([("release-2".to_owned(), mapped[3].unwrap())])
        );
        assert_eq!(doc["commits"]["walked"], 4);

        // `HEAD`'s branch chosen keeps the name the rules give it; `--no-tags` takes none.
        let w2 = scratch.join("w2");
        init(&env, &w2).await;
        let (exit, doc) = json(
            &env,
            &w2,
            &[
                "import",
                "git",
                arg(&small.repo.dir),
                "--ref",
                "master",
                "--no-tags",
            ],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        let (refs, tags, _) = held(&env, &w2, "git", &small.commits).await;
        assert_eq!(refs.keys().collect::<Vec<_>>(), ["main"]);
        assert_eq!(tags, BTreeMap::new());
        assert_eq!(doc["tags"], serde_json::json!([]));

        // The proposal's branches, and no tag.
        let w3 = scratch.join("w3");
        init(&env, &w3).await;
        let (exit, _) = json(
            &env,
            &w3,
            &["import", "git", arg(&small.repo.dir), "--no-tags"],
        )
        .await;
        assert_eq!(exit, Exit::Ok);
        let (refs, tags, _) = held(&env, &w3, "git", &small.commits).await;
        assert_eq!(refs.keys().collect::<Vec<_>>(), ["main", "topic"]);
        assert_eq!(tags, BTreeMap::new());

        // A branch of git may hold `=`, a name of Urd never does: the last `=` ends the
        // branch.
        small.repo.git(&["branch", "release=1", &small.commits[0]]);
        let w4 = scratch.join("w4");
        init(&env, &w4).await;
        let (exit, doc) = json(
            &env,
            &w4,
            &[
                "import",
                "git",
                arg(&small.repo.dir),
                "--ref",
                "release=1=rel",
                "--no-tags",
            ],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        let (refs, _, mapped) = held(&env, &w4, "git", &small.commits).await;
        assert_eq!(
            refs,
            BTreeMap::from([("rel".to_owned(), mapped[0].unwrap())])
        );
    });
}

#[test]
fn what_is_not_there_or_has_no_name_is_refused_before_anything_is_written() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        let dir = arg(&small.repo.dir);
        for (args, code) in [
            (vec!["--ref", "nowhere"], "no-such-reference"),
            (vec!["--tag", "v9"], "no-such-reference"),
            (vec!["--ref", "Feature"], "usage"),
            (vec!["--ref", "topic=Bad"], "usage"),
            (vec!["--source", "Not A Name"], "usage"),
            (vec!["--tag", "v1", "--no-tags"], "usage"),
            (vec!["--readers", "0"], "usage"),
        ] {
            let mut line = vec!["import", "git", dir];
            line.extend(args.iter().copied());
            let (exit, doc) = json(&env, &w, &line).await;
            assert_eq!(exit, Exit::Error, "{args:?}: {doc}");
            assert_eq!(doc["code"], code, "{args:?}: {doc}");
        }
        let (refs, tags, mapped) = held(&env, &w, "git", &small.commits).await;
        assert_eq!((refs.len(), tags.len()), (0, 0));
        assert_eq!(mapped, vec![None; 4]);

        // Not a repository of git.
        let plain = scratch.join("plain");
        support::mkdir(&env, &plain).await;
        let (exit, doc) = json(&env, &w, &["import", "git", arg(&plain)]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "not-a-git-repository", "{doc}");
    });
}

#[test]
fn a_second_run_imports_nothing_and_a_third_the_commit_added() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        let line = ["import", "git", arg(&small.repo.dir)];
        let (exit, first) = json(&env, &w, &line).await;
        assert_eq!(exit, Exit::Ok, "{first}");
        let before = held(&env, &w, "git", &small.commits).await;

        let (exit, again) = json(&env, &w, &line).await;
        assert_eq!(exit, Exit::Ok, "{again}");
        assert_eq!(
            again["commits"],
            serde_json::json!({"walked": 4, "imported": 0, "skipped": 4, "verified": 0})
        );
        assert_eq!(again["batches"], 0);
        assert_eq!(entry(&again["refs"], "name", "main")["outcome"], "there");
        assert_eq!(entry(&again["tags"], "name", "v2")["outcome"], "there");
        assert_eq!(held(&env, &w, "git", &small.commits).await, before);

        // A commit added in git: one imported, `main` moved forward to it.
        let added = small.repo.commit("d.txt", "d\n", "added");
        let (exit, third) = json(&env, &w, &line).await;
        assert_eq!(exit, Exit::Ok, "{third}");
        assert_eq!(
            third["commits"],
            serde_json::json!({"walked": 5, "imported": 1, "skipped": 4, "verified": 1})
        );
        let mut commits = small.commits.clone();
        commits.push(added);
        let (refs, _, mapped) = held(&env, &w, "git", &commits).await;
        let main = entry(&third["refs"], "name", "main");
        assert_eq!(main["outcome"], "moved");
        assert_eq!(main["from"], mapped[3].unwrap().to_string());
        assert_eq!(main["at"], mapped[4].unwrap().to_string());
        assert_eq!(refs["main"], mapped[4].unwrap());

        // For a person, a run that finds nothing new says so.
        let ran = urd(&env, &w, &no_vars(), &line).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(
            ran.out.contains("imported 0 commits from ") && ran.out.contains("5 skipped"),
            "{}",
            ran.out
        );
        assert!(ran.out.contains("refs: 2 already there"), "{}", ran.out);
    });
}

#[test]
fn a_source_declared_with_another_configuration_is_refused_before_anything_is_written() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        {
            let opened = repo::open(&env, &Location::of_top(w.clone()))
                .await
                .unwrap();
            opened
                .engine
                .declare_source(
                    &SourceName::new("git").unwrap(),
                    Config::keep_going().hash(),
                )
                .await
                .unwrap();
            opened.local.close().await.unwrap();
        }
        let (exit, doc) = json(&env, &w, &["import", "git", arg(&small.repo.dir)]).await;
        assert_eq!(exit, Exit::Rejected, "{doc}");
        assert_eq!(doc["code"], "other-configuration");
        assert_eq!(doc["details"]["source"], "git");
        assert_eq!(
            doc["details"]["recorded"],
            Config::keep_going().hash().to_string()
        );
        assert!(
            doc["message"]
                .as_str()
                .unwrap()
                .contains("another configuration"),
            "{doc}"
        );
        let (refs, tags, mapped) = held(&env, &w, "git", &small.commits).await;
        assert_eq!((refs.len(), tags.len()), (0, 0));
        assert_eq!(mapped, vec![None; 4]);

        // Under another source, it goes.
        let (exit, doc) = json(
            &env,
            &w,
            &["import", "git", arg(&small.repo.dir), "--source", "mirror"],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["source"], "mirror");
        let (_, _, mapped) = held(&env, &w, "mirror", &small.commits).await;
        assert!(mapped.iter().all(Option::is_some), "{mapped:?}");
    });
}

/// Runs `args` in `w` with standard output and standard error each a terminal or not.
async fn with_terminals(
    env: &RealEnv,
    w: &Path,
    args: &[&str],
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
) -> Ran {
    let call = Call {
        args: args.iter().map(OsString::from).collect(),
        cwd: w.to_path_buf(),
        vars: no_vars(),
        stdout_is_terminal,
        stderr_is_terminal,
        utc_offset: || Some(0),
        stdin: urd_cli::Stdin::empty(),
    };
    run_on(env.clone(), call).await
}

#[test]
fn progress_goes_to_standard_error_when_it_is_a_terminal_and_nowhere_else() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, w) = setup(&env, &scratch).await;
        let line = ["import", "git", arg(&small.repo.dir)];
        let ran = with_terminals(&env, &w, &line, false, true).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.err.starts_with('\r'), "{:?}", ran.err);
        assert!(ran.err.contains("walked 4"), "{:?}", ran.err);
        assert!(ran.err.ends_with('\n'), "{:?}", ran.err);
        assert!(!ran.out.contains('\r'), "{:?}", ran.out);

        // Standard output a terminal, standard error not: no progress anywhere.
        let ran = with_terminals(&env, &w, &line, true, false).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(ran.err, "");
        assert!(!ran.out.contains('\r'), "{:?}", ran.out);
        assert!(!ran.out.contains("walked 4,"), "{:?}", ran.out);
    });
}

#[test]
fn the_help_says_a_run_stopped_goes_on_and_gives_an_example() {
    for (path, example) in [
        (vec!["import", "git"], "urd import git "),
        (vec!["import", "verify", "git"], "urd import verify git "),
        (vec!["export"], "urd export "),
    ] {
        let mut args = path.clone();
        args.push("--help");
        let ran = support::run(&args);
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("Example"), "{path:?}: {}", ran.out);
        assert!(ran.out.contains(example), "{path:?}: {}", ran.out);
    }
    let ran = support::run(&["import", "git", "--help"]);
    assert!(
        ran.out.contains("stopped") && ran.out.contains("run again"),
        "{}",
        ran.out
    );
    let ran = support::run(&["help"]);
    for command in ["import", "export"] {
        assert!(ran.out.contains(command), "{command}: {}", ran.out);
    }
}

#[test]
fn the_program_gives_threads_to_an_import_and_an_export_only() {
    let wants = |args: &[&str]| {
        urd_cli::wants_threads(&args.iter().map(OsString::from).collect::<Vec<_>>())
    };
    assert!(wants(&["import", "git", "x"]));
    assert!(wants(&["--json", "export", "--output", "f"]));
    assert!(wants(&["-R", "w", "import", "verify", "git", "x"]));
    assert!(!wants(&["status"]));
    assert!(!wants(&["-R", "import", "status"]));
    assert!(!wants(&["log", "--", "export"]));
    assert!(!wants(&["help", "import"]));
    assert!(wants(&["switch", "topic"]));
    assert!(wants(&["undo"]));
    assert!(!wants(&["ws", "show", "switch"]));
}
