//! The rules a ref sets for its lands on the command line, in a local repository: `urd ref
//! rules` shows and sets them, `urd refs` marks them, and `urd land` refused by one says
//! what to do: land with `--squash`, ask for approvals of a changeset, attest the tree it
//! names with `urd attest --tree-id`; then the same land lands.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Ran, identity, in_sim, init, urd, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{RefName, RefRules, RepoApi};
use urd_env::sim::SimEnv;

async fn ran(env: &SimEnv, args: &[&str]) -> Ran {
    urd(env, Path::new("/w"), &identity(), args).await
}

async fn ok(env: &SimEnv, args: &[&str]) -> String {
    let ran = ran(env, args).await;
    assert_eq!(ran.exit, Exit::Ok, "urd {args:?}: {ran:?}");
    ran.out
}

fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// The identity of another user than the author.
fn bob() -> BTreeMap<String, OsString> {
    BTreeMap::from([
        ("URD_USER_NAME".to_owned(), OsString::from("Bob")),
        (
            "URD_USER_EMAIL".to_owned(),
            OsString::from("bob@example.com"),
        ),
    ])
}

/// The reason of a `rejected` failure, its document and its text for a person.
fn rejected(ran: &Ran) -> (Value, String) {
    assert_eq!(ran.exit, Exit::Rejected, "{ran:?}");
    let found = doc(&ran.out);
    assert_eq!(found["code"], "rejected", "{ran:?}");
    (found["details"].clone(), ran.err.clone())
}

async fn head(env: &SimEnv) -> String {
    doc(&ok(env, &["show", "--json"]).await)["changeset"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A repository in `/w` with one commit, `main` made at it: its id.
async fn repository(env: &SimEnv) -> String {
    init(env, Path::new("/w")).await;
    write(env, Path::new("/w/README"), b"one\n").await;
    ok(env, &["commit", "-m", "one"]).await;
    let one = head(env).await;
    let location = Location::of_top(PathBuf::from("/w"));
    let opened = repo::open(env, &location).await.unwrap();
    opened
        .engine
        .make_ref(
            &RefName::new("main").unwrap(),
            one.parse().unwrap(),
            RefRules::default(),
        )
        .await
        .unwrap();
    opened.local.close().await.unwrap();
    one
}

#[test]
fn rules_are_shown_set_marked_and_turned_off() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        let shown = ok(&env, &["ref", "rules", "main"]).await;
        assert_eq!(
            shown,
            format!(
                "main at {}, moves forward\n  no rules of lands: any land that settles lands\n",
                &one[..12]
            )
        );
        let none = doc(&ok(&env, &["ref", "rules", "main", "--json"]).await);
        assert_eq!(none["schema"], "urd.ref-rules.v1", "{none}");
        assert_eq!(none["action"], "shown", "{none}");
        assert_eq!(none["rules"], serde_json::json!({}), "{none}");

        let set = doc(&ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--tested",
                "--ci-by",
                "ci-mac",
                "--ci-by",
                "ci-bot",
                "--approvals",
                "2",
                "--approval-path",
                "src",
                "--approval-path",
                "docs",
                "--approver",
                "cleo",
                "--approver",
                "bob",
                "--strict",
                "--squash",
                "--json",
            ],
        )
        .await);
        assert_eq!(set["action"], "set", "{set}");
        assert_eq!(
            set["rules"],
            serde_json::json!({
                "tested": {"kind": "ci", "by": ["ci-bot", "ci-mac"]},
                "approvals": {
                    "count": 2,
                    "kind": "approval",
                    "paths": ["docs", "src"],
                    "approvers": ["bob", "cleo"],
                },
                "strict": true,
                "squash": true,
            }),
            "{set}"
        );
        // Again: as asked already.
        let again = doc(&ok(&env, &["ref", "rules", "main", "--squash", "--json"]).await);
        assert_eq!(again["action"], "unchanged", "{again}");
        let text = ok(&env, &["ref", "rules", "main"]).await;
        assert!(
            text.contains(
                "tested     the tree it moves to needs an attestation ci by ci-bot or ci-mac"
            ),
            "{text}"
        );
        assert!(
            text.contains("under docs, src needs 2 approval by writers among bob, cleo"),
            "{text}"
        );
        assert!(text.contains("strict"), "{text}");
        assert!(text.contains("lands must be squashed"), "{text}");

        // `urd refs` marks them.
        let refs = ok(&env, &["refs"]).await;
        assert_eq!(
            refs,
            format!(
                "{}  main  [tested:ci-bot,ci-mac approvals:2 approvers:bob,cleo strict squash]\n",
                &one[..12]
            )
        );
        let listed = doc(&ok(&env, &["refs", "--json"]).await);
        assert_eq!(listed["refs"][0]["rules"], set["rules"], "{listed}");
    });
}

#[test]
fn a_ref_with_rules_moves_by_a_land_alone_until_they_are_off() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(
            &env,
            &["ref", "rules", "main", "--approvals", "1", "--squash"],
        )
        .await;
        // A ref with rules moves only by a land.
        write(&env, Path::new("/w/README"), b"two\n").await;
        ok(&env, &["commit", "-m", "two"]).await;
        let (details, err) = rejected(&ran(&env, &["promote", "main", "@", "--json"]).await);
        assert_eq!(details["reason"], "lands-only", "{details}");
        assert!(err.contains("urd land"), "{err}");

        // Each turned off; then the kind of the CI and its user turn `tested` on.
        let off = doc(&ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--no-tested",
                "--no-approvals",
                "--no-strict",
                "--no-squash",
                "--json",
            ],
        )
        .await);
        assert_eq!(off["rules"], serde_json::json!({}), "{off}");
        assert_eq!(ok(&env, &["refs"]).await, format!("{}  main\n", &one[..12]));
        // Off, the ref moves again.
        ok(&env, &["promote", "main", "@"]).await;
        // A tested tree that no one may attest: a usage error, which names `--ci-by`.
        for line in [
            &["ref", "rules", "main", "--tested", "--json"][..],
            &["ref", "rules", "main", "--ci-kind", "ci/linux", "--json"],
        ] {
            let usage = ran(&env, line).await;
            assert_eq!(usage.exit, Exit::Error, "{usage:?}");
            let failure = doc(&usage.out);
            assert_eq!(failure["code"], "usage", "{failure}");
            assert_eq!(failure["details"]["argument"], "--ci-by", "{failure}");
        }
        let kind = doc(&ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--ci-kind",
                "ci/linux",
                "--ci-by",
                "ci-bot",
                "--json",
            ],
        )
        .await);
        assert_eq!(
            kind["rules"],
            serde_json::json!({"tested": {"kind": "ci/linux", "by": ["ci-bot"]}}),
            "{kind}"
        );
        // A kind of approvals, or approvers, with no rule of them and no count: a usage
        // error.
        let usage = ran(&env, &["ref", "rules", "main", "--approval-kind", "review"]).await;
        assert_eq!(usage.exit, Exit::Error, "{usage:?}");
        let usage = ran(&env, &["ref", "rules", "main", "--approver", "bob"]).await;
        assert_eq!(usage.exit, Exit::Error, "{usage:?}");
        // A user's name that breaks the rules of a user: refused by the parser.
        let bad = ran(&env, &["ref", "rules", "main", "--ci-by", "a,b"]).await;
        assert_eq!(bad.exit, Exit::Error, "{bad:?}");
        // Off and on at once: refused by the parser.
        let both = ran(&env, &["ref", "rules", "main", "--squash", "--no-squash"]).await;
        assert_eq!(both.exit, Exit::Error, "{both:?}");
        let unknown = ran(&env, &["ref", "rules", "nothing"]).await;
        assert_ne!(unknown.exit, Exit::Ok, "{unknown:?}");
    });
}

#[test]
fn a_refused_land_says_what_to_do_and_lands_once_it_is_done() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--tested",
                "--ci-by",
                "Bob",
                "--approvals",
                "1",
                "--self-refused",
                "--squash",
            ],
        )
        .await;
        ok(&env, &["ws", "new", "topic", "--from", &one]).await;
        ok(&env, &["switch", "topic"]).await;
        write(&env, Path::new("/w/topic.txt"), b"topic\n").await;
        ok(&env, &["commit", "-m", "topic"]).await;
        let topic = head(&env).await;

        // Not squashed.
        let (details, err) = rejected(&ran(&env, &["land", "--json"]).await);
        assert_eq!(details["reason"], "squash-required", "{details}");
        assert!(err.contains("--squash"), "{err}");
        // Unapproved: the author's own approval does not count, as the rule refuses it.
        ok(&env, &["attest", "@"]).await;
        let (details, err) = rejected(&ran(&env, &["land", "--squash", "--json"]).await);
        assert_eq!(details["reason"], "unapproved", "{details}");
        assert_eq!(details["changeset"], topic.as_str(), "{details}");
        assert!(
            err.contains(&format!("1 more of {}", &topic[..12])),
            "{err}"
        );
        assert!(err.contains("urd attest REVISION --kind approval"), "{err}");
        let approved = urd(&env, Path::new("/w"), &bob(), &["attest", "@"]).await;
        assert_eq!(approved.exit, Exit::Ok, "{approved:?}");
        // Untested: the tree named, attested by its id.
        let refused = ran(&env, &["land", "--squash", "--json"]).await;
        let (details, err) = rejected(&refused);
        assert_eq!(details["reason"], "untested", "{details}");
        let doc_message = doc(&refused.out)["message"].as_str().unwrap().to_owned();
        let tree = doc_message
            .split_whitespace()
            .find(|word| word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            .unwrap_or_else(|| panic!("no tree in {doc_message}"))
            .to_owned();
        assert!(
            err.contains(&format!("urd attest --tree-id {tree} --kind ci")),
            "{err}"
        );
        assert!(err.contains("urd ref rules main"), "{err}");
        // The lander's own attestation of the tree: not one of the users the rule names.
        ok(&env, &["attest", "--tree-id", &tree, "--kind", "ci"]).await;
        let (details, _) = rejected(&ran(&env, &["land", "--squash", "--json"]).await);
        assert_eq!(details["reason"], "untested", "{details}");
        let attested = doc(&urd(
            &env,
            Path::new("/w"),
            &bob(),
            &["attest", "--tree-id", &tree, "--kind", "ci", "--json"],
        )
        .await
        .out);
        assert_eq!(attested["attestation"]["about"], "tree", "{attested}");
        assert_eq!(
            attested["attestation"]["subject"],
            tree.as_str(),
            "{attested}"
        );
        assert!(attested.get("changeset").is_none(), "{attested}");
        // A tree the repository does not hold.
        let unknown = ran(&env, &["attest", "--tree-id", &"ab".repeat(32), "--json"]).await;
        let (details, _) = rejected(&unknown);
        assert_eq!(details["reason"], "unknown-tree", "{details}");
        // The same land lands, at that tree.
        let landed = doc(&ok(&env, &["land", "--squash", "--json"]).await);
        assert_eq!(landed["action"], "landed", "{landed}");
        let listed = doc(&ok(&env, &["attestations", "--json"]).await);
        assert_eq!(listed["tree"], tree.as_str(), "{listed}");
        let by: Vec<&str> = listed["of_tree"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["by"].as_str().unwrap())
            .collect();
        assert_eq!(by, ["Ada Lovelace", "Bob"], "{listed}");
        // In a repository of one's own, each attestation is a writer's.
        assert_eq!(listed["of_tree"][1]["writer"], true, "{listed}");
    });
}
