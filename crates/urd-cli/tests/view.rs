//! The server's readable views agree with the command line. A diff names the files that
//! `urd diff` names, with the hunks its patch shows, on pairs of trees drawn at random,
//! paged or not, with any context. A revision names the changeset that `urd show` shows, or
//! fails for the reason it gives, with the same matches and forms, on revisions drawn at
//! random in a repository of refs, tags and imported commits. The views are called through
//! the server's router, in process, in Connect's JSON: as a forge calls them.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::TestRunner;
use serde_json::{Value, json};
use support::history::{self, Files, Meta};
use support::{in_sim, init, no_vars, urd, urd_raw};
use tower::ServiceExt as _;
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{Moves, RefName, RefRules, RepoApi, SourceId, SourceName, Tag};
use urd_env::sim::SimEnv;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

/// The working copy of the repository of these tests.
fn top() -> PathBuf {
    PathBuf::from("/w")
}

/// The answer of the method `method` of the view of the repository at `top`, to `request`
/// in Connect's JSON, through the server's router in process: its status and its document.
async fn view(env: &SimEnv, top: &Path, method: &str, request: &Value) -> (u16, Value) {
    let opened = repo::open(env, &Location::of_top(top.to_path_buf()))
        .await
        .unwrap();
    let repo::Repo { local, engine, .. } = opened;
    let engine = Arc::new(engine);
    let served = Arc::clone(&engine);
    let router = urd_rpc::router(move |name: &str| (name == "w").then(|| Arc::clone(&served)));
    let request = axum::http::Request::post(format!("/w/urd.view.v1.View/{method}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(request.to_string()))
        .unwrap();
    let answer = router.oneshot(request).await.unwrap();
    let status = answer.status().as_u16();
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    drop(engine);
    local.close().await.unwrap();
    let document = serde_json::from_slice(&body)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&body)));
    (status, document)
}

/// An id as Connect's JSON writes bytes.
fn base64(id: ChangesetId) -> String {
    base64::engine::general_purpose::STANDARD.encode(id.hash().as_bytes())
}

/// The text of a JSON value that is a string, or its number if it is one written as a
/// string (a 64-bit number), or 0 if it is absent (a field at its default).
fn number(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::Number(n) => n.as_u64().unwrap(),
        Value::String(text) => text.parse().unwrap(),
        other => panic!("{other}"),
    }
}

// ---------------------------------------------------------------------------------------
// Diff.

/// The names of the files of the trees. `f` is a file in some trees and a directory in
/// others.
const NAMES: [&str; 10] = [
    "plain",
    "with space",
    "quo\"te",
    "café",
    "d/x",
    "d/sub/y",
    "d.x",
    "f",
    "f/g",
    "tab\there",
];

const TEXTS: [&[u8]; 10] = [
    b"",
    b"a\n",
    b"a\nb\nc\n",
    b"a\nb\nc",
    b"x\r\ny\r\n",
    b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
    b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n11\ntwelve\n",
    b"-a line that starts like a hunk\n@@ -1 +1 @@\n\\ no\n",
    b"not \xff UTF-8\nat all\n",
    b"bin\0ary\n",
];

const TARGETS: [&str; 3] = ["plain", "../up", "a b"];

fn tree() -> impl Strategy<Value = Files> {
    prop::collection::vec(
        prop::option::weighted(0.6, (0..TEXTS.len(), 0..3usize, 0..TARGETS.len())),
        NAMES.len(),
    )
    .prop_map(|chosen| {
        let mut files = Files::new();
        for (name, choice) in NAMES.iter().zip(chosen) {
            let Some((text, kind, target)) = choice else {
                continue;
            };
            let kind = [FileKind::Regular, FileKind::Executable, FileKind::Symlink][kind];
            let bytes = if kind == FileKind::Symlink {
                TARGETS[target].as_bytes().to_vec()
            } else {
                TEXTS[text].to_vec()
            };
            files.insert(RepoPath::new(*name).unwrap(), (bytes, kind));
        }
        if files.contains_key(&RepoPath::new("f").unwrap()) {
            files.remove(&RepoPath::new("f/g").unwrap());
        }
        files
    })
}

/// The kind of a file as a document of the command line writes it.
fn kind_word(kind: &Value) -> &'static str {
    match kind.as_str() {
        None | Some("FILE_KIND_REGULAR") => "regular",
        Some("FILE_KIND_EXECUTABLE") => "executable",
        Some("FILE_KIND_SYMLINK") => "symlink",
        Some(other) => panic!("{other}"),
    }
}

/// A side of a file of the view, as a document of the command line writes it.
fn side(side: &Value) -> Value {
    if side.is_null() {
        return Value::Null;
    }
    json!({
        "content": side["content"]["hex"],
        "size": number(&side["size"]),
        "kind": kind_word(&side["kind"]),
    })
}

/// The files of a diff of the view, as a document of `urd diff` writes them.
fn entries(files: &[Value]) -> Vec<Value> {
    files
        .iter()
        .map(|file| {
            let change = match file["change"].as_str().unwrap() {
                "CHANGE_ADDED" => "added",
                "CHANGE_REMOVED" => "removed",
                "CHANGE_MODIFIED" | "CHANGE_MODE_CHANGED" => "modified",
                other => panic!("{other}"),
            };
            json!({
                "path": file["path"],
                "change": change,
                "was": side(&file["before"]),
                "now": side(&file["after"]),
            })
        })
        .collect()
}

/// One side of a hunk's header, as a patch writes it: `S,L`, or `S` alone when `L` is 1;
/// an empty range names the line before it.
fn header_side(start: u64, lines: u64) -> String {
    match lines {
        0 => format!("{},0", start - 1),
        1 => format!("{start}"),
        _ => format!("{start},{lines}"),
    }
}

/// The hunks of a file of the view, written as a patch writes them.
fn hunks_text(file: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    for hunk in file["hunks"].as_array().into_iter().flatten() {
        let header = format!(
            "@@ -{} +{} @@\n",
            header_side(number(&hunk["beforeStart"]), number(&hunk["beforeLines"])),
            header_side(number(&hunk["afterStart"]), number(&hunk["afterLines"])),
        );
        out.extend_from_slice(header.as_bytes());
        for line in hunk["lines"].as_array().unwrap() {
            out.push(match line["kind"].as_str() {
                None | Some("LINE_KIND_UNCHANGED") => b' ',
                Some("LINE_KIND_ADDED") => b'+',
                Some("LINE_KIND_REMOVED") => b'-',
                Some(other) => panic!("{other}"),
            });
            match line["raw"].as_str() {
                Some(raw) => out.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(raw)
                        .unwrap(),
                ),
                None => out.extend_from_slice(line["text"].as_str().unwrap_or("").as_bytes()),
            }
            out.push(b'\n');
            if line["noNewline"].as_bool() == Some(true) {
                out.extend_from_slice(b"\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// The sections of a patch, one per `diff --git` line.
fn sections(patch: &[u8]) -> Vec<Vec<u8>> {
    let mut sections: Vec<Vec<u8>> = Vec::new();
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            sections.push(Vec::new());
        }
        sections.last_mut().unwrap().extend_from_slice(line);
    }
    sections
}

/// The hunks of a section of a patch: from its first `@@` line to its end.
fn section_hunks(section: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut in_hunks = false;
    for line in section.split_inclusive(|&byte| byte == b'\n') {
        in_hunks |= line.starts_with(b"@@ ");
        if in_hunks {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Whether a file of the view turns a link into a file or the reverse: the patch shows it
/// as a removal and an addition, two sections.
fn link_and_file(file: &Value) -> bool {
    let link = |side: &Value| !side.is_null() && kind_word(&side["kind"]) == "symlink";
    let file_side = |side: &Value| !side.is_null() && kind_word(&side["kind"]) != "symlink";
    (link(&file["before"]) && file_side(&file["after"]))
        || (file_side(&file["before"]) && link(&file["after"]))
}

/// That the view's diff from `from` (or the first parent) to `to`, by pages of `limit`
/// with `context`, gives the files and hunks of `urd diff --from FROM --to TO`.
async fn check_diff(
    env: &SimEnv,
    from: Option<ChangesetId>,
    to: ChangesetId,
    limit: u64,
    context: u32,
) {
    let w = top();
    // The view, page by page.
    let mut files: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut request = json!({ "to": base64(to), "limit": limit, "context": context });
        if let Some(from) = from {
            request["from"] = json!(base64(from));
        }
        if let Some(after) = &after {
            request["after"] = json!(after);
        }
        let (status, answer) = view(env, &w, "Diff", &request).await;
        assert_eq!(status, 200, "{answer}");
        let page = answer["files"].as_array().cloned().unwrap_or_default();
        assert!(page.len() as u64 <= limit);
        for file in &page {
            // Nothing is too large here: only a binary side leaves hunks out.
            let omitted = file["omitted"].as_str().unwrap_or("OMITTED_NONE");
            assert!(
                ["OMITTED_NONE", "OMITTED_BINARY"].contains(&omitted),
                "{file}"
            );
        }
        files.extend(page);
        if answer["more"].as_bool() != Some(true) {
            break;
        }
        after = Some(files.last().unwrap()["path"].as_str().unwrap().to_owned());
    }
    // The command line.
    let from_arg = from.map_or_else(|| format!("{to}~1"), |from| from.to_string());
    let to_arg = to.to_string();
    let context_arg = context.to_string();
    let line = [
        "diff",
        "--from",
        &from_arg,
        "--to",
        &to_arg,
        "--context",
        &context_arg,
    ];
    let mut json_line = line.to_vec();
    json_line.push("--json");
    let ran = urd(env, &w, &no_vars(), &json_line).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let document: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        Value::Array(entries(&files)),
        document["changes"],
        "the files of the diff"
    );
    let (exit, patch, err) = urd_raw(env, &w, &no_vars(), &line).await;
    assert_eq!(exit, Exit::Ok, "{err}");
    let mut sections = sections(&patch).into_iter();
    for file in &files {
        let section = sections.next().unwrap();
        if link_and_file(file) {
            // The patch removes one and adds the other; the view compares them as one file.
            sections.next().unwrap();
            continue;
        }
        let binary = section
            .split(|&byte| byte == b'\n')
            .any(|line| line.starts_with(b"Binary files "));
        let omitted = file["omitted"].as_str() == Some("OMITTED_BINARY");
        assert_eq!(binary, omitted, "{file}");
        assert_eq!(
            String::from_utf8_lossy(&hunks_text(file)),
            String::from_utf8_lossy(&section_hunks(&section)),
            "{file}"
        );
    }
    assert!(sections.next().is_none());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn a_diff_of_the_view_is_the_diff_of_the_command_line(
        old in tree(),
        new in tree(),
        limit in 1..12u64,
        context in 0..5u32,
    ) {
        in_sim(move |env: SimEnv| async move {
            let w = top();
            init(&env, &w).await;
            let opened = repo::open(&env, &Location::of_top(w.clone()))
                .await
                .unwrap();
            let a = history::make(&opened.engine, &[], &Files::new(), &old, &Meta::message("old"))
                .await;
            let b = history::make(&opened.engine, &[a], &old, &new, &Meta::message("new")).await;
            opened.local.close().await.unwrap();
            check_diff(&env, Some(a), b, limit, context).await;
            check_diff(&env, None, b, 1000, 3).await;
        });
    }
}

// ---------------------------------------------------------------------------------------
// Resolve.

/// The revisions drawn: pieces a person writes, put together at random.
fn revision(texts: Vec<String>) -> impl Strategy<Value = String> {
    let base = prop_oneof![
        Just("@".to_owned()),
        prop::sample::select(texts),
        "[0-9a-fA-F]{1,9}",
        "(ref|tag|git|other|nope)#[0-9a-zA-Z]{0,6}",
        "(git|other|nope)#[0-9a-fA-F]{4,8}",
        "[a-z/.]{1,8}",
        "[@~#^ 0-9]{0,4}",
    ];
    (base, prop::option::of(0..5u8), "(~[0-9]{0,2})?").prop_map(|(base, back, suffix)| {
        let mut text = base;
        if let Some(back) = back {
            write!(text, "~{back}").unwrap();
        }
        text + &suffix
    })
}

/// What the command line says of `text`: the changeset it names, or why it names none.
async fn shown(env: &SimEnv, text: &str) -> Value {
    let ran = urd(env, &top(), &no_vars(), &["show", text, "--json"]).await;
    let document: Value = serde_json::from_str(&ran.out).unwrap();
    if ran.exit == Exit::Ok {
        return json!({ "changeset": document["changeset"]["id"] });
    }
    let details = &document["details"];
    match document["code"].as_str().unwrap() {
        "invalid-revision" => json!({ "invalid": details["position"] }),
        "unknown-revision" => json!({
            "unknown": details["reason"],
            "from": details["from"],
        }),
        "ambiguous-revision" => json!({
            "ambiguous": details["matches"],
            "more": details["more"],
            "forms": details["forms"],
        }),
        other => panic!("{other}: {ran:?}"),
    }
}

/// What the view says of `text`, written as [`shown`] writes it.
async fn resolved(env: &SimEnv, text: &str) -> Value {
    let (status, answer) = view(env, &top(), "Resolve", &json!({ "revision": text })).await;
    assert_eq!(status, 200, "{answer}");
    if let Some(id) = answer.get("changeset") {
        return json!({ "changeset": id["hex"] });
    }
    if let Some(invalid) = answer.get("invalid") {
        return json!({ "invalid": number(&invalid["position"]) });
    }
    if let Some(unknown) = answer.get("unknown") {
        let reason = unknown["reason"]
            .as_str()
            .unwrap()
            .strip_prefix("UNKNOWN_REASON_")
            .unwrap()
            .to_lowercase()
            .replace('_', "-");
        return json!({ "unknown": reason, "from": unknown["from"]["hex"] });
    }
    let ambiguous = &answer["ambiguous"];
    let matches: Vec<Value> = ambiguous["matches"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|found| {
            found
                .get("sourceId")
                .cloned()
                .unwrap_or_else(|| found["changeset"]["hex"].clone())
        })
        .collect();
    json!({
        "ambiguous": matches,
        "more": ambiguous["more"].as_bool().unwrap_or(false),
        "forms": ambiguous["forms"].as_array().cloned().unwrap_or_default(),
    })
}

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

/// Makes a repository of a line of changesets, two roots whose ids start alike, refs and
/// tags (one name both), a ref named as hex digits, and commits imported from two
/// sources; gives the texts that name something in it.
async fn fixture(env: &SimEnv) -> Vec<String> {
    let w = top();
    init(env, &w).await;
    let opened = repo::open(env, &Location::of_top(w.clone())).await.unwrap();
    let api = &opened.engine;
    let mut texts = Vec::new();
    // Two roots whose ids share their first four digits.
    let mut by_prefix = std::collections::BTreeMap::<String, Vec<ChangesetId>>::new();
    let mut roots = Vec::new();
    for n in 0.. {
        let (id, bytes, _) = history::encode(
            &[],
            &Files::new(),
            &Files::new(),
            &Meta::message(&format!("root {n}")),
        );
        roots.push(bytes);
        let bucket = by_prefix.entry(id.to_string()[..4].to_owned()).or_default();
        bucket.push(id);
        if bucket.len() == 2 {
            texts.push(id.to_string()[..4].to_owned());
            texts.push(id.to_string()[..5].to_owned());
            break;
        }
    }
    history::create(api, roots).await;
    let c = history::line(api, None, 4).await;
    for id in &c {
        texts.push(id.to_string()[..6].to_owned());
    }
    let forward = RefRules::default();
    let anywhere = RefRules {
        moves: Moves::Anywhere,
        ..RefRules::default()
    };
    api.make_ref(&name("main"), c[3], forward.clone()).await.unwrap();
    api.make_ref(&name("dev"), c[1], anywhere).await.unwrap();
    api.make_ref(&name("both"), c[0], forward.clone()).await.unwrap();
    api.make_ref(&name("release/1.0"), c[2], forward.clone())
        .await
        .unwrap();
    let hex = c[1].to_string()[..4].to_owned();
    api.make_ref(&name(&hex), c[2], forward.clone()).await.unwrap();
    let tag = |at: ChangesetId| Tag {
        changeset: at,
        annotation: None,
    };
    api.make_tag(&name("both"), tag(c[1])).await.unwrap();
    api.make_tag(&name("v1"), tag(c[2])).await.unwrap();
    texts.extend(
        [
            "main",
            "dev",
            "both",
            "release/1.0",
            "v1",
            "ref#both",
            "tag#both",
            "ref#v1",
            "tag#main",
        ]
        .map(str::to_owned),
    );
    texts.push(hex.clone());
    texts.push(format!("ref#{hex}"));
    let git = |first: &[u8], rest: u8| {
        let mut bytes = first.to_vec();
        bytes.resize(20, rest);
        SourceId::new(bytes).unwrap()
    };
    let (a, b) = (git(&[0xab, 0xcd, 0x00], 1), git(&[0xab, 0xcd, 0x11], 2));
    for (n, (source, entries)) in (1..).zip([
        ("git", vec![(a.clone(), c[0]), (b, c[1])]),
        ("other", vec![(a, c[2])]),
    ]) {
        let source = SourceName::new(source).unwrap();
        api.declare_source(&source, Hash::from_bytes([n; 32]))
            .await
            .unwrap();
        api.map_ids(&source, entries).await.unwrap();
    }
    texts.extend(
        [
            "git#abcd",
            "git#abcd0",
            "git#ABCD1",
            "other#abcd",
            "git#ffff",
            "nope#abcd",
            "git#ab",
        ]
        .map(str::to_owned),
    );
    opened.local.close().await.unwrap();
    texts
}

#[test]
fn a_revision_of_the_view_names_what_the_command_line_names() {
    in_sim(|env: SimEnv| async move {
        let texts = fixture(&env).await;
        // Drawn the same way each time: a failure names its text, and comes back.
        let mut runner = TestRunner::deterministic();
        let strategy = revision(texts.clone());
        let mut drawn: Vec<String> = texts;
        for _ in 0..160 {
            drawn.push(strategy.new_tree(&mut runner).unwrap().current());
        }
        let mut outcomes = std::collections::BTreeSet::new();
        let mut reasons = std::collections::BTreeSet::new();
        for text in drawn {
            let cli = shown(&env, &text).await;
            let view = resolved(&env, &text).await;
            assert_eq!(view, cli, "`{text}`");
            let outcome = ["ambiguous", "changeset", "invalid", "unknown"]
                .into_iter()
                .find(|outcome| cli.get(outcome).is_some())
                .unwrap();
            outcomes.insert(outcome);
            if let Some(reason) = cli["unknown"].as_str() {
                reasons.insert(reason.to_owned());
            }
        }
        // Every kind of outcome was met, and every reason a repository with history gives.
        assert_eq!(
            outcomes.into_iter().collect::<Vec<_>>(),
            ["ambiguous", "changeset", "invalid", "unknown"]
        );
        assert_eq!(
            reasons.into_iter().collect::<Vec<_>>(),
            [
                "no-match",
                "no-name",
                "no-ref",
                "no-tag",
                "not-mapped",
                "past-root",
                "unknown-source"
            ]
        );
    });
}
