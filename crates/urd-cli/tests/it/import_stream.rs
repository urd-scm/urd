//! `urd import stream`: a stream imported by the command from a file and from standard
//! input, its answer for a person and for a program; the refs and tags chosen and named; a
//! second run that writes nothing again; marks carried from one stream to the next through
//! files; refusals that name the stream's line and command; progress on standard error when
//! it is a terminal, and nowhere else.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;
use support::{Ran, init, no_vars, on_real, run_on, urd, write};
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_cli::{Call, Exit, Stdin};
use urd_engine::{RepoApi, SourceId, SourceName};
use urd_env::RealEnv;
use urd_types::id::ChangesetId;

const PEOPLE: &str = "author A U Thor <a@example.com> 1700000000 +0100\n\
                      committer C O Mitter <c@example.com> 1700000100 -0230\n";

/// The 20 bytes the commit marked `mark` gives as its original id, in hex.
fn original(mark: u64) -> String {
    format!("{mark:040x}")
}

/// A commit on `branch` marked `mark`, with an original id, its file commands `body`.
fn commit(branch: &str, mark: u64, from: Option<u64>, body: &str) -> String {
    let from = from.map_or_else(String::new, |from| format!("from :{from}\n"));
    format!(
        "commit refs/heads/{branch}\nmark :{mark}\noriginal-oid {}\n{PEOPLE}data 2\nm\n{from}{body}\n",
        original(mark)
    )
}

/// A stream of three commits on `main`, a branch `Topic` (no name of Urd's), and tags.
fn small() -> String {
    [
        "feature done\n".to_owned(),
        "blob\nmark :1\ndata 4\none\n\n".to_owned(),
        commit("main", 10, None, "M 100644 :1 f\n"),
        commit("main", 11, None, "M 100755 :1 g\n"),
        commit("Topic", 12, Some(10), "D f\n"),
        commit("main", 13, None, "M 100644 inline h\ndata 2\nh\n"),
        "tag v1\nfrom :11\ntagger T <t@example.com> 1700000200 +0000\ndata 3\nv1\n".to_owned(),
        "reset refs/tags/light\nfrom :10\n\n".to_owned(),
        "done\n".to_owned(),
    ]
    .concat()
}

/// Runs `urd` with `args` in `w`, its standard input `stdin`.
async fn urd_in(env: &RealEnv, w: &Path, args: &[&str], stdin: &[u8], terminal: bool) -> Ran {
    let call = Call {
        stdin: Stdin::bytes(stdin.to_vec()),
        stderr_is_terminal: terminal,
        ..support::call(args, w, no_vars())
    };
    run_on(env.clone(), call).await
}

/// Runs `urd` with `args` and `--json` in `w`, and reads its document.
async fn json(env: &RealEnv, w: &Path, args: &[&str]) -> (Exit, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let ran = urd(env, w, &no_vars(), &args).await;
    let document =
        serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"));
    (ran.exit, document)
}

/// What the repository of `w` holds: its refs and its tags at their changesets, and the
/// changeset each of `marks` is mapped to under `source`.
async fn held(
    env: &RealEnv,
    w: &Path,
    source: &str,
    marks: &[u64],
) -> (
    BTreeMap<String, ChangesetId>,
    BTreeMap<String, ChangesetId>,
    Vec<Option<ChangesetId>>,
) {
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
    let ids: Vec<SourceId> = marks
        .iter()
        .map(|&mark| {
            let mut id = [0; 20];
            id[12..].copy_from_slice(&mark.to_be_bytes());
            SourceId::new(id.to_vec()).unwrap()
        })
        .collect();
    let source = SourceName::new(source).unwrap();
    let mapped = if api.declaration(&source).await.unwrap().is_some() {
        api.mapped_ids(&source, &ids).await.unwrap()
    } else {
        vec![None; ids.len()]
    };
    opened.local.close().await.unwrap();
    (refs, tags, mapped)
}

/// A path as an argument.
fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn a_stream_from_a_file_comes_over_with_its_branches_and_tags() {
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        let file = scratch.join("small.stream");
        write(&env, &file, small().as_bytes()).await;
        let (exit, doc) = json(
            &env,
            &w,
            &["import", "stream", "--source", "hg", arg(&file)],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["schema"], "urd.import-stream.v1");
        assert_eq!(doc["source"], "hg");
        assert_eq!(doc["stream"], arg(&file));
        assert_eq!(
            doc["commits"],
            serde_json::json!({"read": 4, "imported": 4, "skipped": 0, "mapped": 4})
        );
        assert_eq!(doc["contents"], 2);
        assert_eq!(doc["batches"], 1);
        assert_eq!(
            doc["marks"],
            serde_json::json!({"count": 5, "imported": null, "exported": null})
        );
        for stage in [
            "read", "upload", "convert", "reload", "put", "map", "barriers", "refs",
        ] {
            assert!(
                doc["stages"][stage]["time_ms"].is_number(),
                "{stage}: {doc}"
            );
        }
        let (refs, tags, mapped) = held(&env, &w, "hg", &[10, 11, 12, 13]).await;
        let mapped: Vec<ChangesetId> = mapped.into_iter().map(Option::unwrap).collect();
        assert_eq!(refs, BTreeMap::from([("main".to_owned(), mapped[3])]));
        assert_eq!(
            tags,
            BTreeMap::from([
                ("light".to_owned(), mapped[0]),
                ("v1".to_owned(), mapped[1])
            ])
        );
        let unnamed = &doc["unnamed"][0];
        assert_eq!(unnamed["git"], "refs/heads/Topic");
        assert_eq!(unnamed["reason"], "invalid");
        assert!(
            unnamed["hint"].as_str().unwrap().contains("--ref Topic="),
            "{unnamed}"
        );

        // Given again, it writes nothing twice; and for a person.
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &["import", "stream", "--source", "hg", arg(&file)],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(
            ran.err, "",
            "no progress when standard error is no terminal"
        );
        for line in [
            "imported 0 commits from ",
            "4 in the stream, 4 imported before, 4 mapped",
            "refs: 0 made, 0 moved, 1 already there, 0 refused",
            "tags: 0 made, 2 already there, 0 refused",
            "not named: refs/heads/Topic: ",
            "--ref Topic=<name>",
        ] {
            assert!(ran.out.contains(line), "{line:?} in {}", ran.out);
        }
    });
}

#[test]
fn a_stream_from_standard_input_with_its_branches_named() {
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        let ran = urd_in(
            &env,
            &w,
            &[
                "import",
                "stream",
                "--source",
                "svn",
                "--ref",
                "Topic=topic",
                "--ref",
                "main",
                "--no-tags",
            ],
            small().as_bytes(),
            true,
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("from standard input"), "{}", ran.out);
        assert!(
            ran.err.contains("imported 4 commits"),
            "progress: {:?}",
            ran.err
        );
        let (refs, tags, mapped) = held(&env, &w, "svn", &[12, 13]).await;
        assert_eq!(
            refs,
            BTreeMap::from([
                ("main".to_owned(), mapped[1].unwrap()),
                ("topic".to_owned(), mapped[0].unwrap())
            ])
        );
        assert_eq!(tags, BTreeMap::new());

        // A branch the stream does not hold: the history comes, and no ref.
        let w2 = scratch.join("w2");
        init(&env, &w2).await;
        let (exit, doc) = {
            let ran = urd_in(
                &env,
                &w2,
                &[
                    "import", "stream", "--source", "svn", "--ref", "nowhere", "--json",
                ],
                small().as_bytes(),
                false,
            )
            .await;
            (ran.exit, serde_json::from_str::<Value>(&ran.out).unwrap())
        };
        assert_eq!(exit, Exit::Error);
        assert_eq!(doc["code"], "no-such-reference", "{doc}");
        assert_eq!(doc["details"]["name"], "nowhere");
        let (refs, tags, mapped) = held(&env, &w2, "svn", &[13]).await;
        assert!(mapped[0].is_some());
        assert_eq!((refs.len(), tags.len()), (0, 0));
        // A name that is not one of Urd's.
        let ran = urd_in(
            &env,
            &w2,
            &["import", "stream", "--source", "svn", "--ref", "main=Main"],
            small().as_bytes(),
            false,
        )
        .await;
        assert_eq!(ran.exit, Exit::Error);
        assert!(ran.err.contains("not a name of a ref"), "{}", ran.err);
    });
}

#[test]
fn a_refusal_names_the_line_and_the_command() {
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        let stream = format!(
            "blob\nmark :1\ndata 4\none\n\n{}{}done\n",
            commit("main", 10, None, "M 100644 :1 f\n"),
            commit("main", 11, None, "M 100644 :9 g\n")
        );
        let ran = urd_in(
            &env,
            &w,
            &["import", "stream", "--source", "s", "--json"],
            stream.as_bytes(),
            false,
        )
        .await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let doc: Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(doc["code"], "stream-refused", "{doc}");
        assert_eq!(
            doc["details"],
            serde_json::json!({"line": 22, "command": "M", "problem": "unknown-mark"})
        );
        assert!(ran.err.contains("line 22"), "{}", ran.err);
        assert!(ran.err.contains("`M`"), "{}", ran.err);
        assert!(ran.err.contains(":9"), "{}", ran.err);
        // Nothing of its batch is mapped, and no ref is made.
        let (refs, _, mapped) = held(&env, &w, "s", &[10, 11]).await;
        assert_eq!(mapped, [None, None]);
        assert!(refs.is_empty());

        // A stream cut short; a feature not honoured.
        let cut = format!(
            "feature done\n{}",
            commit("main", 10, None, "M 100644 inline f\ndata 4\no")
        );
        let ran = urd_in(
            &env,
            &w,
            &["import", "stream", "--source", "s", "--json"],
            cut.as_bytes(),
            false,
        )
        .await;
        let doc: Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(doc["details"]["problem"], "cut-short", "{doc}");
        assert_eq!(doc["details"]["command"], Value::Null);
        let ran = urd_in(
            &env,
            &w,
            &["import", "stream", "--source", "s", "--json"],
            b"feature force\n",
            false,
        )
        .await;
        let doc: Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(
            doc["details"],
            serde_json::json!({"line": 1, "command": "feature", "problem": "feature"})
        );
    });
}

#[test]
fn marks_carry_a_history_from_one_stream_to_the_next() {
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        let marks = scratch.join("marks");
        let first = format!(
            "blob\nmark :1\ndata 4\none\n\n{}done\n",
            commit("main", 10, None, "M 100644 :1 f\n")
        );
        let second = format!("{}done\n", commit("main", 11, Some(10), "M 100644 :1 g\n"));
        let ran = urd_in(
            &env,
            &w,
            &[
                "import",
                "stream",
                "--source",
                "s",
                "--export-marks",
                arg(&marks),
            ],
            first.as_bytes(),
            false,
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("2 marks written to"), "{}", ran.out);
        let ran = urd_in(
            &env,
            &w,
            &[
                "import",
                "stream",
                "--source",
                "s",
                "--import-marks",
                arg(&marks),
                "--export-marks",
                arg(&marks),
            ],
            second.as_bytes(),
            false,
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let (refs, _, mapped) = held(&env, &w, "s", &[10, 11]).await;
        assert_eq!(refs["main"], mapped[1].unwrap());
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let second = opened
            .engine
            .changesets(&[mapped[1].unwrap()])
            .await
            .unwrap()[0]
            .clone()
            .unwrap();
        opened.local.close().await.unwrap();
        assert_eq!(second.parents, [mapped[0].unwrap()]);

        // A file of marks that does not read.
        let bad = scratch.join("bad");
        write(&env, &bad, b":1 not-an-id\n").await;
        let (exit, doc) = json(
            &env,
            &w,
            &[
                "import",
                "stream",
                "--source",
                "s",
                "--import-marks",
                arg(&bad),
                arg(&marks),
            ],
        )
        .await;
        assert_eq!(exit, Exit::Error);
        assert_eq!(doc["code"], "invalid-marks", "{doc}");
        assert_eq!(doc["details"]["line"], 1);
    });
}

#[test]
fn the_source_is_required_and_one_of_git_is_refused() {
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        let (exit, doc) = json(&env, &w, &["import", "stream"]).await;
        assert_eq!(exit, Exit::Error);
        assert_eq!(doc["code"], "usage", "{doc}");
        assert!(
            doc["details"]["argument"]
                .as_str()
                .unwrap()
                .contains("--source"),
            "{doc}"
        );
        // A source declared by an import of git.
        let opened = repo::open_deferred(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        opened
            .engine
            .declare_source(
                &SourceName::new("git").unwrap(),
                urd_import::config::Config::default().hash(),
            )
            .await
            .unwrap();
        opened.local.close().await.unwrap();
        let ran = urd_in(
            &env,
            &w,
            &["import", "stream", "--source", "git", "--json"],
            small().as_bytes(),
            false,
        )
        .await;
        let doc: Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(doc["code"], "other-configuration", "{doc}");
        assert_eq!(ran.exit, Exit::Rejected);
    });
}
