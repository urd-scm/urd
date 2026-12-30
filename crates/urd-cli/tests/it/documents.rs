//! The documents of the commands that read, frozen whole, on a changeset with every field
//! set and a time fixed; the text a person reads of it; and each failure these commands
//! add, as a document and as text.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use support::history::{self, Files, path};
use support::{Ran, answered, failed_json, in_sim, init, no_vars, urd};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_env::sim::SimEnv;
use urd_types::changeset::{
    Changeset, FileKind, Person, Provenance, Signature, SignatureScheme, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};

/// 2026-12-08 13:03:11.250 UTC.
const MILLIS: i64 = 1_796_734_991_250;

/// The changeset with every field set, on `parents`, whose tree is `files` (its first
/// parent's being `base`).
fn full(parents: &[ChangesetId], base: &Files, files: &Files) -> (ChangesetId, Vec<u8>) {
    let (_, bytes, nodes) = history::encode(parents, base, files, &history::Meta::message("x"));
    assert_eq!(nodes.len(), 0);
    let mut changeset = Changeset::from_bytes(&bytes).unwrap();
    changeset.author = Person {
        name: "Ada \"the first\" Lovelace".to_owned(),
        email: "ada@example.com".to_owned(),
    };
    changeset.author_time = Timestamp {
        millis: MILLIS,
        offset_minutes: 330,
    };
    changeset.committer = Some(Person {
        name: "Server".to_owned(),
        email: "server@example.com".to_owned(),
    });
    changeset.commit_time = Some(Timestamp {
        millis: MILLIS + 1000,
        offset_minutes: -300,
    });
    "Title\n\nA body,\non two lines.".clone_into(&mut changeset.message);
    changeset.change_id = Some(ChangeId::from_bytes([0x01; 16]));
    changeset.provenance = Some(Provenance {
        agent: "an-agent/1.0".to_owned(),
        model: Some("example,base,1.0".to_owned()),
        session: None,
        on_behalf_of: Some(Person {
            name: "Grace".to_owned(),
            email: "grace@example.com".to_owned(),
        }),
        transcript: Some(ContentId::of(b"transcript")),
        extra: BTreeMap::from([("note".to_owned(), b"\x00\xff".to_vec())]),
    });
    changeset.extra = BTreeMap::from([("import.git.sha1".to_owned(), vec![0xab, 0xcd])]);
    changeset.signature = Some(Signature {
        scheme: SignatureScheme::SshSig,
        bytes: vec![1, 2, 3],
    });
    let bytes = changeset.to_bytes();
    (
        ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
        bytes,
    )
}

/// The document of the changeset `id` made by [`full`] on `parents`.
fn full_entry(id: ChangesetId, parents: &[ChangesetId]) -> String {
    let parents: Vec<String> = parents.iter().map(|id| format!("\"{id}\"")).collect();
    format!(
        "{{\"id\":\"{id}\",\"parents\":[{}],\
         \"author\":{{\"name\":\"Ada \\\"the first\\\" Lovelace\",\"email\":\"ada@example.com\"}},\
         \"author_time\":{{\"millis\":{MILLIS},\"offset_minutes\":330}},\
         \"committer\":{{\"name\":\"Server\",\"email\":\"server@example.com\"}},\
         \"commit_time\":{{\"millis\":{},\"offset_minutes\":-300}},\
         \"change_id\":\"{}\",\"message\":\"Title\\n\\nA body,\\non two lines.\",\
         \"provenance\":{{\"agent\":\"an-agent/1.0\",\"model\":\"example,base,1.0\",\"session\":null,\
         \"on_behalf_of\":{{\"name\":\"Grace\",\"email\":\"grace@example.com\"}},\
         \"transcript\":\"{}\",\"extra\":{{\"note\":\"00ff\"}}}},\
         \"snapshot\":false,\"extra\":{{\"import.git.sha1\":\"abcd\"}},\
         \"signature\":{{\"scheme\":\"ssh-sig\",\"bytes\":\"010203\"}},\
         \"refs\":[],\"tags\":[],\"git_commit\":null}}",
        parents.join(","),
        MILLIS + 1000,
        ChangeId::from_bytes([0x01; 16]),
        ContentId::of(b"transcript"),
    )
}

/// The files of the root of the repository of these tests.
fn root_files() -> Files {
    let mut files = history::files(&[("a.txt", "alpha\n"), ("d/x", "x\n"), ("d.x", "dot\n")]);
    files.insert(
        path("tool"),
        (b"#!/bin/sh\n".to_vec(), FileKind::Executable),
    );
    files.insert(path("link"), (b"a.txt".to_vec(), FileKind::Symlink));
    files
}

/// The files of the changeset with every field set, on the root.
fn full_files() -> Files {
    let mut files = root_files();
    files.insert(
        path("a.txt"),
        (b"alpha\nbeta\n".to_vec(), FileKind::Regular),
    );
    files.remove(&path("d.x"));
    files
}

/// Runs `lines` in a repository whose history is a root and the changeset with every
/// field set on it; gives what each gave, and the two ids.
fn in_repository(lines: &[&[&str]]) -> (Vec<Ran>, ChangesetId, ChangesetId) {
    let lines: Vec<Vec<String>> = lines
        .iter()
        .map(|line| line.iter().map(|word| (*word).to_owned()).collect())
        .collect();
    in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let root = history::make(
            &opened.engine,
            &[],
            &Files::new(),
            &root_files(),
            &history::Meta::message("root"),
        )
        .await;
        history::put_files(&opened.engine, &full_files()).await;
        let (id, bytes) = full(&[root], &root_files(), &full_files());
        history::create(&opened.engine, vec![bytes]).await;
        opened.local.close().await.unwrap();
        let mut ran = Vec::new();
        for line in lines {
            let line: Vec<String> = line
                .iter()
                .map(|word| word.replace("ROOT", &root.to_string()))
                .collect();
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ran.push(urd(&env, Path::new("/w"), &no_vars(), &line).await);
        }
        (ran, root, id)
    })
}

#[test]
fn the_documents_of_the_five_commands() {
    let (ran, root, id) = in_repository(&[
        &["log", "--json"],
        &["show", "--json"],
        &[
            "diff", "--from", "@~1", "--to", "@", "--json", "--limit", "1",
        ],
        &["cat", "@:a.txt", "--json"],
        &["ls", "@:d", "--json"],
        &[
            "ls",
            "--recursive",
            "--json",
            "--limit",
            "2",
            "--after",
            "a.txt",
        ],
        &["cat", "@:link", "--json"],
    ]);
    let entry = full_entry(id, &[root]);
    let state = |bytes: &[u8], kind: &str| {
        format!(
            "{{\"content\":\"{}\",\"size\":{},\"kind\":\"{kind}\"}}",
            ContentId::of(bytes),
            bytes.len()
        )
    };
    let modified = format!(
        "{{\"path\":\"a.txt\",\"change\":\"modified\",\"was\":{},\"now\":{}}}",
        state(b"alpha\n", "regular"),
        state(b"alpha\nbeta\n", "regular")
    );
    let removed = format!(
        "{{\"path\":\"d.x\",\"change\":\"removed\",\"was\":{},\"now\":null}}",
        state(b"dot\n", "regular")
    );
    // The history: the changeset, then the root, which has no parent.
    let ran_log: serde_json::Value = serde_json::from_str(&ran[0].out).unwrap();
    assert_eq!(
        ran_log["changesets"][0],
        serde_json::from_str::<serde_json::Value>(&entry).unwrap()
    );
    assert!(ran[0].out.starts_with(&format!(
        "{{\"schema\":\"urd.log.v1\",\"changesets\":[{entry},{{\"id\":\"{root}\",\"parents\":[],"
    )));
    assert!(ran[0].out.ends_with("],\"rest\":null}\n"), "{}", ran[0].out);
    assert_eq!(
        ran[1],
        answered(&format!(
            "{{\"schema\":\"urd.show.v1\",\"changeset\":{entry},\"changes\":[{modified},{removed}],\
             \"more\":false}}\n"
        ))
    );
    assert_eq!(
        ran[2],
        answered(&format!(
            "{{\"schema\":\"urd.diff.v1\",\"from\":\"{root}\",\"to\":\"{id}\",\
             \"changes\":[{modified}],\"more\":true,\"problems\":[]}}\n"
        ))
    );
    assert_eq!(
        ran[3],
        answered(&format!(
            "{{\"schema\":\"urd.cat.v1\",\"changeset\":\"{id}\",\"path\":\"a.txt\",\
             \"kind\":\"regular\",\"content\":\"{}\",\"size\":11,\"text\":\"alpha\\nbeta\\n\"}}\n",
            ContentId::of(b"alpha\nbeta\n")
        ))
    );
    assert_eq!(
        ran[4],
        answered(&format!(
            "{{\"schema\":\"urd.ls.v1\",\"changeset\":\"{id}\",\"path\":\"d\",\"recursive\":false,\
             \"entries\":[{{\"name\":\"x\",\"path\":\"d/x\",\"kind\":\"regular\",\
             \"content\":\"{}\",\"size\":2}}],\"more\":false}}\n",
            ContentId::of(b"x\n")
        ))
    );
    assert_eq!(
        ran[5],
        answered(&format!(
            "{{\"schema\":\"urd.ls.v1\",\"changeset\":\"{id}\",\"path\":null,\"recursive\":true,\
             \"entries\":[{{\"name\":\"x\",\"path\":\"d/x\",\"kind\":\"regular\",\
             \"content\":\"{}\",\"size\":2}},{{\"name\":\"link\",\"path\":\"link\",\
             \"kind\":\"symlink\",\"content\":\"{}\",\"size\":5}}],\"more\":true}}\n",
            ContentId::of(b"x\n"),
            ContentId::of(b"a.txt")
        ))
    );
    assert_eq!(
        ran[6],
        answered(&format!(
            "{{\"schema\":\"urd.cat.v1\",\"changeset\":\"{id}\",\"path\":\"link\",\
             \"kind\":\"symlink\",\"content\":\"{}\",\"size\":5,\"text\":\"a.txt\"}}\n",
            ContentId::of(b"a.txt")
        ))
    );
}

#[test]
fn a_directory_in_a_listing_has_its_tree() {
    let (ran, _, _) = in_repository(&[&["ls", "--json"]]);
    let document: serde_json::Value = serde_json::from_str(&ran[0].out).unwrap();
    let entries = document["entries"].as_array().unwrap();
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a.txt", "d", "link", "tool"]);
    let dir = &entries[1];
    assert_eq!(dir["kind"], "directory");
    assert_eq!(dir["path"], "d");
    assert_eq!(dir["tree"].as_str().unwrap().len(), 64);
    assert!(dir.get("content").is_none() && dir.get("size").is_none());
    assert_eq!(entries[3]["kind"], "executable");
    assert!(entries[0].get("tree").is_none());
}

#[test]
fn what_a_person_reads_of_a_changeset() {
    let (ran, root, id) = in_repository(&[&["log", "@", "--limit", "1"], &["show", "ROOT"]]);
    // The time in the offset it was recorded in: 13:03:11 UTC is 18:33:11 at +05:30.
    assert_eq!(
        ran[0],
        Ran {
            exit: Exit::Ok,
            out: format!(
                "changeset {}\nauthor    Ada \"the first\" Lovelace <ada@example.com>, with \
                 example,base,1.0 (an-agent/1.0)\n\
                 date      2026-12-08 18:33:11 +0530\n\n    Title\n\n    A body,\n    \
                 on two lines.\n\n",
                &id.to_string()[..12]
            ),
            err: format!(
                "warning: more changesets follow: `urd log {root} --limit 1` shows the next\n"
            ),
        }
    );
    // A root: its parents are none; then its patch, every file added.
    assert_eq!(
        ran[1],
        answered(&format!(
            "changeset {}\nparents   none\nauthor    Grace Hopper <grace@example.com>\n\
             date      2026-12-08 14:03:11 +0100\n\n    root\n\n\
             diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n\
             @@ -0,0 +1 @@\n+alpha\n\
             diff --git a/d/x b/d/x\nnew file mode 100644\n--- /dev/null\n+++ b/d/x\n\
             @@ -0,0 +1 @@\n+x\n\
             diff --git a/d.x b/d.x\nnew file mode 100644\n--- /dev/null\n+++ b/d.x\n\
             @@ -0,0 +1 @@\n+dot\n\
             diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n\
             @@ -0,0 +1 @@\n+a.txt\n\\ No newline at end of file\n\
             diff --git a/tool b/tool\nnew file mode 100755\n--- /dev/null\n+++ b/tool\n\
             @@ -0,0 +1 @@\n+#!/bin/sh\n",
            &root.to_string()[..12]
        ))
    );
}

/// The document and the text of a failure of `code` with `message`, `hint` and `details`.
fn failure(code: &str, exit: u8, message: &str, hint: Option<&str>, details: &str) -> Ran {
    let hint_json = hint.map_or("null".to_owned(), |hint| {
        serde_json::to_string(hint).unwrap()
    });
    let mut err = format!("urd: {message}\n");
    for line in hint.unwrap_or_default().lines() {
        let _ = writeln!(err, "hint: {line}");
    }
    failed_json(
        match exit {
            1 => Exit::Error,
            4 => Exit::Retry,
            _ => panic!("{exit}"),
        },
        &format!(
            "{{\"schema\":\"urd.error.v1\",\"code\":\"{code}\",\"exit\":{exit},\"message\":{},\
             \"hint\":{hint_json},\"details\":{details}}}",
            serde_json::to_string(message).unwrap()
        ),
        &err,
    )
}

#[test]
fn the_failures_of_paths() {
    let (ran, _, id) = in_repository(&[
        &["cat", "@:nowhere", "--json"],
        &["ls", "@:d/nowhere", "--json"],
        &["cat", "@:d", "--json"],
        &["cat", "@:", "--json"],
        &["cat", "@", "--json"],
        &["ls", "@:d", "--after", "d.x", "--json"],
        &["ls", "@:a.txt", "--after", "a.txt/b", "--json"],
    ]);
    let short = &id.to_string()[..12];
    assert_eq!(
        ran[0],
        failure(
            "no-such-path",
            1,
            &format!("no `nowhere` in {short}"),
            Some(&format!("`urd ls {short}` lists what it holds")),
            &format!("{{\"changeset\":\"{id}\",\"path\":\"nowhere\"}}")
        )
    );
    assert_eq!(
        ran[1],
        failure(
            "no-such-path",
            1,
            &format!("no `d/nowhere` in {short}"),
            Some(&format!("`urd ls {short}` lists what it holds")),
            &format!("{{\"changeset\":\"{id}\",\"path\":\"d/nowhere\"}}")
        )
    );
    assert_eq!(
        ran[2],
        failure(
            "not-a-file",
            1,
            &format!("`d` is a directory in {short}, not a file"),
            Some(&format!("`urd ls {short}:d` lists it")),
            &format!("{{\"changeset\":\"{id}\",\"path\":\"d\"}}")
        )
    );
    assert_eq!(
        ran[3],
        failure(
            "not-a-file",
            1,
            &format!("the top is a directory in {short}, not a file"),
            Some(&format!("`urd ls {short}` lists it")),
            &format!("{{\"changeset\":\"{id}\",\"path\":null}}")
        )
    );
    assert_eq!(
        ran[4],
        failure(
            "usage",
            1,
            "`@` names a changeset, not a file in it",
            Some("name the file as REVISION:PATH, its path from the top"),
            "{\"problem\":\"invalid-value\",\"argument\":\"REVISION:PATH\",\"value\":\"@\",\
             \"suggestions\":[]}"
        )
    );
    // `d.x` sorts after everything in `d`, but is not inside it.
    assert_eq!(
        ran[5],
        failure(
            "usage",
            1,
            "--after `d.x` is not inside `d`, the directory listed",
            Some("the next page goes on after the last path of the page before"),
            "{\"problem\":\"invalid-value\",\"argument\":\"--after <PATH>\",\"value\":\"d.x\",\
             \"suggestions\":[]}"
        )
    );
    // Nothing is inside a file.
    assert_eq!(
        ran[6],
        failure(
            "usage",
            1,
            "--after `a.txt/b` is not inside `a.txt`, the directory listed",
            Some("the next page goes on after the last path of the page before"),
            "{\"problem\":\"invalid-value\",\"argument\":\"--after <PATH>\",\
             \"value\":\"a.txt/b\",\"suggestions\":[]}"
        )
    );
}

#[test]
fn a_limit_of_zero_and_a_path_that_is_not_one_are_usage_failures() {
    for line in [
        &["log", "--limit", "0", "--json"][..],
        &["diff", "--limit", "0", "--json"],
        &["show", "--after", "a//b", "--json"],
        &["ls", "--after", "/a", "--json"],
        &["diff", "--context", "-1", "--json"],
    ] {
        let ran = support::run(line);
        assert_eq!(ran.exit, Exit::Error, "{line:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["code"], "usage", "{line:?}");
        assert!(
            ["invalid-value", "unknown-argument"]
                .contains(&document["details"]["problem"].as_str().unwrap()),
            "{line:?}: {document}"
        );
    }
    let ran = support::run(&["log", "--limit", "0", "--json"]);
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        document["message"],
        "invalid value '0' for '--limit <N>': a limit is at least 1"
    );
}

#[test]
fn a_directory_ends_before_a_sibling_whose_name_goes_on_with_a_dot() {
    // In the root, `d.x` sorts right after the files of `d`.
    let (ran, root, _) = in_repository(&[&["ls", "ROOT:d", "--recursive", "--json"]]);
    assert_eq!(
        ran[0],
        answered(&format!(
            "{{\"schema\":\"urd.ls.v1\",\"changeset\":\"{root}\",\"path\":\"d\",\"recursive\":true,\
             \"entries\":[{{\"name\":\"x\",\"path\":\"d/x\",\"kind\":\"regular\",\
             \"content\":\"{}\",\"size\":2}}],\"more\":false}}\n",
            ContentId::of(b"x\n")
        ))
    );
}

/// `--context` sets how many unchanged lines surround each change, in the three forms of a
/// patch: between two changesets, against the disk, and in `show`.
#[test]
fn a_patch_has_the_context_it_is_asked_for() {
    let ran = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for (text, message) in [
            (&b"1\n2\n3\n4\n5\n6\n7\n"[..], "one"),
            (b"1\n2\n3\nfour\n5\n6\n7\n", "two"),
        ] {
            support::write(&env, &w.join("f"), text).await;
            let ran = urd(&env, &w, &support::identity(), &["commit", "-m", message]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        }
        support::write(&env, &w.join("f"), b"1\n2\n3\nfour\n5\n6\nseven\n").await;
        let mut ran = Vec::new();
        for line in [
            &["diff", "--from", "@~1", "--to", "@", "--context", "1"][..],
            &["diff", "--context", "1"],
            &["show", "--context", "1"],
        ] {
            ran.push(urd(&env, &w, &no_vars(), line).await);
        }
        ran
    });
    let head = "diff --git a/f b/f\n--- a/f\n+++ b/f\n";
    let between = format!("{head}@@ -3,3 +3,3 @@\n 3\n-4\n+four\n 5\n");
    assert_eq!(ran[0], answered(&between));
    assert_eq!(
        ran[1],
        answered(&format!("{head}@@ -6,2 +6,2 @@\n 6\n-7\n+seven\n"))
    );
    assert_eq!(ran[2].exit, Exit::Ok, "{:?}", ran[2]);
    assert!(
        ran[2].out.ends_with(&format!("\n\n{between}")),
        "{:?}",
        ran[2]
    );
}

/// The bytes of a file go under `text` when they are UTF-8, a NUL among them included, and
/// under `base64` otherwise.
#[test]
fn a_file_of_utf8_with_a_nul_is_text() {
    let ran = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        support::write(&env, &w.join("nul"), b"a\0b").await;
        support::write(&env, &w.join("bytes"), b"a\xffb").await;
        let ran = urd(&env, &w, &support::identity(), &["commit", "-m", "x"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let mut ran = Vec::new();
        for path in ["@:nul", "@:bytes"] {
            ran.push(urd(&env, &w, &no_vars(), &["cat", path, "--json"]).await);
        }
        ran
    });
    let nul: serde_json::Value = serde_json::from_str(&ran[0].out).unwrap();
    assert_eq!(nul["text"], "a\u{0}b");
    assert!(nul.get("base64").is_none(), "{nul}");
    let bytes: serde_json::Value = serde_json::from_str(&ran[1].out).unwrap();
    assert_eq!(bytes["base64"], "Yf9i");
    assert!(bytes.get("text").is_none(), "{bytes}");
}

/// What can't be tracked, in a diff against the disk: a warning a line, and the array
/// `problems` of the document, as `urd status` writes it; the exit code is 0.
#[test]
fn the_problems_of_the_disk_are_warnings_and_in_the_document() {
    let long = "n".repeat(300);
    let name = long.clone();
    let (json, text) = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        support::write(&env, &w.join("f"), b"f\n").await;
        let ran = urd(&env, &w, &support::identity(), &["commit", "-m", "x"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        support::write(&env, &w.join("d").join(&name), b"x").await;
        support::write(&env, &w.join("f"), b"g\n").await;
        let json = urd(&env, &w, &no_vars(), &["diff", "--json"]).await;
        let text = urd(&env, &w, &no_vars(), &["diff"]).await;
        (json, text)
    });
    let warning = format!(
        "warning: {}: the name can't be in a repository: component of 300 bytes at byte 0, \
         more than 255\n",
        Path::new("d").join(&long).display()
    );
    let document: serde_json::Value = serde_json::from_str(&json.out).unwrap();
    assert_eq!(json.exit, Exit::Ok);
    assert_eq!(json.err, warning);
    assert_eq!(
        document["problems"],
        serde_json::json!([{
            "path": format!("d/{long}"),
            "exact": true,
            "problem": "invalid-name",
            "reason": "name-too-long",
        }])
    );
    assert_eq!(document["changes"][0]["path"], "f");
    assert_eq!(
        text,
        Ran {
            exit: Exit::Ok,
            out: "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-f\n+g\n".to_owned(),
            err: warning,
        }
    );
}

#[test]
fn every_document_is_one_line() {
    let (ran, _, _) = in_repository(&[
        &["log", "--json"],
        &["show", "--json"],
        &["diff", "--json"],
        &["cat", "@:a.txt", "--json"],
        &["ls", "--json"],
        &["cat", "@:nowhere", "--json"],
    ]);
    for ran in ran {
        assert_eq!(ran.out.matches('\n').count(), 1, "{ran:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert!(document["schema"].as_str().unwrap().starts_with("urd."));
    }
}
