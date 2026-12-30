//! What a revision names in a repository: `@`, the start of an id, `~N`; and each refusal,
//! with its reason and its details, and the text as it was written.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use support::history::{self, Meta};
use support::{in_sim, init, no_vars, urd};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::MAX_MATCHES;
use urd_env::sim::SimEnv;
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::{Object, ObjectType};

/// The root changeset whose message is `n`, and its id.
fn root(n: u64) -> (ChangesetId, Vec<u8>) {
    let mut changeset = Changeset::new(
        Person {
            name: "R".to_owned(),
            email: "r@example.com".to_owned(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    changeset.message = n.to_string();
    let bytes = changeset.to_bytes();
    (
        ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
        bytes,
    )
}

/// `count` root changesets whose ids start with the same four digits, sorted by id.
fn sharing(count: usize) -> Vec<(ChangesetId, Vec<u8>)> {
    let mut by_prefix: BTreeMap<String, Vec<(ChangesetId, Vec<u8>)>> = BTreeMap::new();
    for n in 0.. {
        let (id, bytes) = root(n);
        let bucket = by_prefix.entry(id.to_string()[..4].to_owned()).or_default();
        bucket.push((id, bytes));
        if bucket.len() == count {
            let mut found = bucket.clone();
            found.sort_by_key(|(id, _)| *id);
            return found;
        }
    }
    unreachable!()
}

/// The digits of `id` that a person is shown.
fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_owned()
}

/// Runs `lines` with `--json` in a repository whose changesets are `made` (made through
/// the engine, in one batch: the head is the last), and gives what each gave.
fn with_changesets(made: Vec<Vec<u8>>, lines: Vec<Vec<String>>) -> Vec<support::Ran> {
    in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        if !made.is_empty() {
            let opened = repo::open(&env, &Location::of_top(w.clone()))
                .await
                .unwrap();
            history::create(&opened.engine, made).await;
            opened.local.close().await.unwrap();
        }
        let mut ran = Vec::new();
        for line in lines {
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ran.push(urd(&env, Path::new("/w"), &no_vars(), &line).await);
        }
        ran
    })
}

fn line(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// The document and the text of a failure.
fn failure(code: &str, message: &str, hint: &str, details: &str) -> support::Ran {
    support::failed_json(
        Exit::Error,
        &format!(
            "{{\"schema\":\"urd.error.v1\",\"code\":\"{code}\",\"exit\":1,\"message\":{},\
             \"hint\":{},\"details\":{details}}}",
            serde_json::to_string(message).unwrap(),
            serde_json::to_string(hint).unwrap()
        ),
        &format!("urd: {message}\nhint: {hint}\n"),
    )
}

/// The ids of the changesets of a document of `urd log`.
fn logged(ran: &support::Ran) -> Vec<String> {
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    document["changesets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|changeset| changeset["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_prefix_shared_by_two_changesets_is_refused_with_both() {
    let pair = sharing(2);
    let prefix = pair[0].0.to_string()[..4].to_owned();
    let longer = pair[0].0.to_string()[..20].to_owned();
    let upper = format!("{}~0", prefix.to_uppercase());
    let ran = with_changesets(
        pair.iter().map(|(_, bytes)| bytes.clone()).collect(),
        vec![
            line(&["show", &prefix, "--json"]),
            line(&["log", &upper, "--json"]),
            line(&["log", &longer, "--json"]),
        ],
    );
    let ids: Vec<String> = pair.iter().map(|(id, _)| id.to_string()).collect();
    let refused = |text: &str| {
        failure(
            "ambiguous-revision",
            &format!(
                "ambiguous revision `{text}`: the ids of several changesets start with {prefix}"
            ),
            &format!(
                "give more digits of the id: {prefix} starts {}, {}",
                short(pair[0].0),
                short(pair[1].0)
            ),
            &format!(
                "{{\"text\":\"{text}\",\"matches\":[\"{}\",\"{}\"],\"more\":false,\"forms\":[]}}",
                ids[0], ids[1]
            ),
        )
    };
    assert_eq!(ran[0], refused(&prefix));
    // The text as it was written, in either case.
    assert_eq!(ran[1], refused(&upper));
    // More digits name one.
    assert_eq!(ran[2].exit, Exit::Ok, "{:?}", ran[2]);
    assert_eq!(logged(&ran[2]), [ids[0].clone()]);
}

#[test]
fn a_prefix_of_many_gives_the_first_ten_and_says_more_follow() {
    let many = sharing(MAX_MATCHES + 1);
    let prefix = many[0].0.to_string()[..4].to_owned();
    let ran = with_changesets(
        many.iter().map(|(_, bytes)| bytes.clone()).collect(),
        vec![line(&["log", &prefix, "--json"])],
    );
    let document: serde_json::Value = serde_json::from_str(&ran[0].out).unwrap();
    assert_eq!(ran[0].exit, Exit::Error);
    assert_eq!(document["code"], "ambiguous-revision");
    let matches: Vec<&str> = document["details"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    let first_ten: Vec<String> = many[..MAX_MATCHES]
        .iter()
        .map(|(id, _)| id.to_string())
        .collect();
    assert_eq!(matches, first_ten);
    assert_eq!(document["details"]["more"], true);
    assert!(
        document["hint"].as_str().unwrap().ends_with(", and more"),
        "{document}"
    );
}

#[test]
fn a_prefix_that_starts_no_id() {
    let (id, bytes) = root(1);
    // Four digits that the one id does not start with.
    let first = id.to_string();
    let prefix = if first.starts_with("0000") {
        "1111"
    } else {
        "0000"
    };
    let ran = with_changesets(
        vec![bytes],
        vec![
            line(&["log", prefix, "--json"]),
            line(&[
                "diff",
                "--from",
                "@",
                "--to",
                &format!("{prefix}~2"),
                "--json",
            ]),
        ],
    );
    let refused = |text: &str| {
        failure(
            "unknown-revision",
            &format!("unknown revision `{text}`: no changeset's id starts with {prefix}"),
            "`urd log` shows the history",
            &format!("{{\"text\":\"{text}\",\"reason\":\"no-match\",\"from\":null}}"),
        )
    };
    assert_eq!(ran[0], refused(prefix));
    assert_eq!(ran[1], refused(&format!("{prefix}~2")));
}

#[test]
fn back_to_the_root_and_past_it() {
    let (ids, ran) = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let ids = history::line(&opened.engine, None, 3).await;
        opened.local.close().await.unwrap();
        let head = ids[2].to_string();
        let mut ran = Vec::new();
        for words in [
            &["log", "@~2", "--json"][..],
            &["log", "@~1~1", "--json"],
            &["log", &format!("{head}~1"), "--json"],
            &["log", "@~3", "--json"],
            &["show", &format!("{}~5", &head[..6]), "--json"],
            &["log", "@~0", "--json"],
        ] {
            ran.push(urd(&env, &w, &no_vars(), words).await);
        }
        (ids, ran)
    });
    let id = |n: usize| ids[n].to_string();
    assert_eq!(logged(&ran[0]), [id(0)]);
    assert_eq!(logged(&ran[1]), [id(0)]);
    // A whole id, and one step back from it.
    assert_eq!(logged(&ran[2]), [id(1), id(0)]);
    let past = |text: &str, steps: u64| {
        failure(
            "unknown-revision",
            &format!(
                "unknown revision `{text}`: the line of first parents of {} ends before \
                 {steps} steps back",
                short(ids[2])
            ),
            "`urd log` shows the history",
            &format!(
                "{{\"text\":\"{text}\",\"reason\":\"past-root\",\"from\":\"{}\"}}",
                id(2)
            ),
        )
    };
    assert_eq!(ran[3], past("@~3", 3));
    assert_eq!(ran[4], past(&format!("{}~5", &id(2)[..6]), 5));
    assert_eq!(logged(&ran[5]), [id(2), id(1), id(0)]);
}

#[test]
fn a_text_that_is_not_a_revision_is_refused_before_any_is_looked_for() {
    let ran = with_changesets(
        Vec::new(),
        vec![
            line(&["log", "@", "--exclude", "Xyz", "--json"]),
            line(&["cat", "@~x:f", "--json"]),
            line(&["ls", "@x", "--json"]),
        ],
    );
    for ran in &ran {
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["code"], "invalid-revision", "{ran:?}");
    }
}

#[test]
fn excluded_and_included_revisions() {
    let (ids, ran) = in_sim(|env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let ids = history::line(&opened.engine, None, 4).await;
        let side = history::make(
            &opened.engine,
            &[ids[1]],
            &history::Files::new(),
            &history::files(&[("s", "side\n")]),
            &Meta::message("side"),
        )
        .await;
        opened.local.close().await.unwrap();
        let mut ran = Vec::new();
        let (a, b) = (ids[3].to_string(), side.to_string());
        for words in [
            &["log", &a, &b, "--json"][..],
            &["log", &a, "--exclude", &b, "--json"],
            &["log", "--exclude", "@~1", "--json"],
            &["log", &a, "--exclude", &a, "--json"],
        ] {
            ran.push(urd(&env, &w, &no_vars(), words).await);
        }
        (vec![ids[0], ids[1], ids[2], ids[3], side], ran)
    });
    let all: Vec<String> = ids.iter().map(ToString::to_string).collect();
    // Both lines: generation first, then the smaller id.
    let mut top = vec![all[3].clone(), all[2].clone()];
    let (three, side) = (all[3].clone(), all[4].clone());
    let mut expected = vec![three.clone()];
    // `side` has the generation of `ids[2]`.
    let mut level = vec![all[2].clone(), side.clone()];
    level.sort();
    expected.extend(level);
    expected.extend([all[1].clone(), all[0].clone()]);
    assert_eq!(logged(&ran[0]), expected);
    top.truncate(2);
    assert_eq!(logged(&ran[1]), top);
    // With no revision, `@`: the side branch is the head.
    assert_eq!(logged(&ran[2]), [side]);
    assert_eq!(logged(&ran[3]), Vec::<String>::new());
}
