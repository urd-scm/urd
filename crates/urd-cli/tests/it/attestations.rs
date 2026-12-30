//! `urd attest` and `urd attestations` in a local repository: an approval of a change or a
//! pass of CI on a tree, made by the configured name, listed, shown by `urd show`, revoked;
//! an expiry from a span or a time; the refusals; and a rebased changeset that keeps the
//! approvals of its change.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use support::history::{self, Meta, files};
use support::{Ran, identity, in_sim, init, no_vars, urd, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::RepoApi;
use urd_env::sim::SimEnv;
use urd_types::id::ChangesetId;

/// The top of the working copy of the tests.
fn top() -> PathBuf {
    PathBuf::from("/w")
}

/// The document `out`.
fn doc(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|error| panic!("{error}: {out}"))
}

/// Runs `args` at `/w` with the person's variables, and gives its document; it must answer.
async fn ok(env: &SimEnv, args: &[&str]) -> Value {
    let ran = urd(env, &top(), &identity(), args).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    doc(&ran.out)
}

/// Runs `args` at `/w` with the person's variables, and gives its text; it must answer.
async fn text(env: &SimEnv, args: &[&str]) -> String {
    let ran = urd(env, &top(), &identity(), args).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    ran.out
}

/// The document of the failure of `ran`, which must have failed with `code`.
fn failed(ran: &Ran, code: &str) -> Value {
    assert_ne!(ran.exit, Exit::Ok, "{ran:?}");
    let failure = doc(&ran.out);
    assert_eq!(failure["code"], code, "{ran:?}");
    failure
}

/// A repository at `/w` with one changeset of two files: its id.
async fn committed(env: &SimEnv) -> ChangesetId {
    init(env, &top()).await;
    write(env, &top().join("README"), b"read me\n").await;
    write(env, &top().join("src").join("lib.rs"), b"pub fn one() {}\n").await;
    let ran = urd(env, &top(), &identity(), &["commit", "-m", "one"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    support::head(env, &top()).await.unwrap()
}

/// The patch id of the changeset `id` of the repository at `/w`, and the id of its tree, in
/// hexadecimal.
async fn subjects(env: &SimEnv, id: ChangesetId) -> (String, String) {
    let changeset = support::changeset(env, &top(), id).await;
    let patch = changeset.patch_id(|_| None).unwrap();
    let location = Location::of_top(top());
    let opened = repo::open(env, &location).await.unwrap();
    let tree = opened.engine.root_tree(id).await.unwrap();
    opened.local.close().await.unwrap();
    (patch.to_string(), tree.to_string())
}

/// `entry` without the times a run can't fix, each checked to be one.
fn timeless(entry: &Value) -> Value {
    let mut entry = entry.clone();
    let fields = entry.as_object_mut().unwrap();
    assert!(
        fields.remove("made").unwrap().as_i64().unwrap() > 0,
        "{entry}"
    );
    if let Some(revoked) = fields.get_mut("revoked") {
        let revoked = revoked.as_object_mut().unwrap();
        assert!(revoked.remove("millis").unwrap().as_i64().unwrap() > 0);
    }
    entry
}

#[test]
fn an_approval_is_made_listed_shown_and_revoked_by_the_configured_name() {
    in_sim(|env: SimEnv| async move {
        let head = committed(&env).await;
        let (patch, tree) = subjects(&env, head).await;
        let made = ok(&env, &["attest", "@", "--note", "looks right", "--json"]).await;
        assert_eq!(made["schema"], "urd.attest.v1");
        assert_eq!(made["changeset"], head.to_string());
        let approval = json!({
            "about": "change",
            "subject": patch,
            "kind": "approval",
            "by": "Ada Lovelace",
            "note": "looks right",
            "state": "holds",
            "writer": true
        });
        assert_eq!(timeless(&made["attestation"]), approval);

        // A pass of CI on the tree, for a week.
        let passed = ok(
            &env,
            &[
                "attest",
                "@",
                "--tree",
                "--kind",
                "ci/linux",
                "--expires",
                "7d",
                "--json",
            ],
        )
        .await;
        let passed = &passed["attestation"];
        assert_eq!(passed["about"], "tree");
        assert_eq!(passed["subject"], tree);
        let week = passed["expires"].as_i64().unwrap() - passed["made"].as_i64().unwrap();
        assert!((week - 7 * 86_400_000).abs() < 60_000, "{passed}");

        // Listed, each under its subject.
        let listed = ok(&env, &["attestations", "--json"]).await;
        assert_eq!(listed["schema"], "urd.attestations.v1");
        assert_eq!(listed["changeset"], head.to_string());
        assert_eq!(listed["patch"], patch);
        assert_eq!(listed["tree"], tree);
        assert!(listed["now"].as_i64().unwrap() > 0);
        let of = |key: &str| -> Vec<Value> {
            listed[key]
                .as_array()
                .unwrap()
                .iter()
                .map(timeless)
                .collect()
        };
        assert_eq!(of("of_change"), std::slice::from_ref(&approval));
        assert_eq!(of("of_tree").len(), 1);
        assert_eq!(of("of_tree")[0]["kind"], "ci/linux");
        let shown = text(&env, &["attestations"]).await;
        assert!(shown.contains("attestations of the change"), "{shown}");
        assert!(shown.contains("approval  Ada Lovelace"), "{shown}");
        assert!(shown.contains("looks right"), "{shown}");
        assert!(shown.contains("ci/linux"), "{shown}");
        assert!(shown.contains("expires"), "{shown}");

        // `urd show` lists them, as `urd attestations` does.
        let show = ok(&env, &["show", "--json"]).await;
        let mut expected = listed.clone();
        let fields = expected.as_object_mut().unwrap();
        fields.remove("schema");
        fields.remove("changeset");
        let mut attestations = show["attestations"].clone();
        attestations["now"] = expected["now"].clone();
        assert_eq!(attestations, expected);
        let shown = text(&env, &["show"]).await;
        assert!(shown.contains("attestations of the tree"), "{shown}");

        // Revoked: it stays, with who revoked it; twice is once.
        let revoked = ok(&env, &["attest", "--revoke", "@", "--json"]).await;
        let revoked = &revoked["attestation"];
        assert_eq!(revoked["state"], "revoked");
        assert_eq!(revoked["revoked"]["by"], "Ada Lovelace");
        let again = ok(&env, &["attest", "--revoke", "@", "--json"]).await;
        assert_eq!(&again["attestation"], revoked);
        let text = text(&env, &["attest", "--revoke", "@"]).await;
        assert!(
            text.starts_with("revoked approval by Ada Lovelace"),
            "{text}"
        );
        let listed = ok(&env, &["attestations", "--json"]).await;
        assert_eq!(listed["of_change"][0]["state"], "revoked");

        // Nothing to revoke: refused.
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &[
                "attest",
                "--revoke",
                "@",
                "--kind",
                "security-review",
                "--json",
            ],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "no-such-attestation");
        assert_eq!(failure["details"]["changeset"], head.to_string());
    });
}

#[test]
fn an_attestation_needs_a_name_a_short_note_a_kind_and_an_expiry_it_reads() {
    in_sim(|env: SimEnv| async move {
        committed(&env).await;
        let run = |vars, args: &'static [&'static str]| {
            let env = env.clone();
            async move { urd(&env, &top(), &vars, args).await }
        };
        // No configured name: no author.
        let ran = run(no_vars(), &["attest", "@", "--json"]).await;
        failed(&ran, "no-identity");
        let ran = run(no_vars(), &["attest", "--revoke", "@", "--json"]).await;
        failed(&ran, "no-identity");
        // A note of more than 4 KiB.
        let long = "n".repeat(4097);
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attest", "@", "--note", &long, "--json"],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "note-too-long");
        // What the line does not take.
        for line in [
            &["attest", "@", "--kind", "CI", "--json"][..],
            &["attest", "@", "--by", "ada", "--json"],
            &["attest", "@", "--revoke", "--note", "x", "--json"],
            &["attest", "@", "--expires", "soon", "--json"],
            &["attest", "@", "--expires", "7y", "--json"],
        ] {
            let ran = urd(&env, &top(), &identity(), line).await;
            failed(&ran, "usage");
        }
        let listed = ok(&env, &["attestations", "--json"]).await;
        assert_eq!(listed["of_change"], json!([]));
        assert_eq!(
            text(&env, &["attestations"]).await.trim(),
            format!(
                "no attestations of the change or of the tree of {}",
                &listed["changeset"].as_str().unwrap()[..12]
            )
        );
        // An expiry at a time: a date is the start of its day in UTC.
        for (when, at) in [
            ("2027-01-31", 1_801_353_600_000_i64),
            ("2027-01-31T12:00:00+01:00", 1_801_393_200_000),
        ] {
            let made = ok(&env, &["attest", "@", "--expires", when, "--json"]).await;
            assert_eq!(made["attestation"]["expires"], at, "{when}");
        }
        // One in the past is kept, expired at once.
        let made = ok(&env, &["attest", "@", "--expires", "2020-01-01", "--json"]).await;
        assert_eq!(made["attestation"]["state"], "expired");
        let listed = ok(&env, &["attestations", "--json"]).await;
        assert_eq!(listed["of_change"][0]["state"], "expired");
        assert!(text(&env, &["attestations"]).await.contains("expired"));
    });
}

#[test]
fn a_rebased_changeset_shows_the_approvals_of_its_change() {
    in_sim(|env: SimEnv| async move {
        init(&env, &top()).await;
        let location = Location::of_top(top());
        let opened = repo::open(&env, &location).await.unwrap();
        let engine = &opened.engine;
        let base = files(&[("README", "read me\n")]);
        let ours = files(&[("README", "read me\n"), ("src/lib.rs", "pub fn one() {}\n")]);
        let theirs = files(&[("README", "read me\n"), ("NEWS", "news\n")]);
        let both = files(&[
            ("README", "read me\n"),
            ("NEWS", "news\n"),
            ("src/lib.rs", "pub fn one() {}\n"),
        ]);
        let empty = history::Files::new();
        let meta = Meta::message("x");
        let root = history::make(engine, &[], &empty, &base, &meta).await;
        let change = history::make(engine, &[root], &base, &ours, &meta).await;
        let other = history::make(engine, &[root], &base, &theirs, &meta).await;
        // The same change, on another parent: a clean rebase.
        let rebased = history::make(engine, &[other], &theirs, &both, &meta).await;
        opened.local.close().await.unwrap();
        let change_text = change.to_string();
        let rebased_text = rebased.to_string();
        ok(&env, &["attest", &change_text, "--json"]).await;
        ok(
            &env,
            &[
                "attest",
                &change_text,
                "--tree",
                "--kind",
                "ci/linux",
                "--json",
            ],
        )
        .await;
        let before = ok(&env, &["attestations", &change_text, "--json"]).await;
        let after = ok(&env, &["attestations", &rebased_text, "--json"]).await;
        assert_eq!(after["patch"], before["patch"]);
        assert_eq!(after["of_change"], before["of_change"]);
        assert_eq!(after["of_change"][0]["by"], "Ada Lovelace");
        // Its tree is another: CI's pass of the tree before does not cover it.
        assert_ne!(after["tree"], before["tree"]);
        assert_eq!(after["of_tree"], json!([]));
        assert_eq!(before["of_tree"].as_array().unwrap().len(), 1);
        // Another change of the same files is not the same change.
        let unrelated = ok(&env, &["attestations", &other.to_string(), "--json"]).await;
        assert_eq!(unrelated["of_change"], json!([]));
        let _: &Path = &top();
    });
}
