//! `urd import verify git`: clean after an import; a map entry made wrong through the
//! engine is found and listed, and the command fails; a sample drawn from a seed checks the
//! same commits each time, and the seed it drew itself is said.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use serde_json::Value;
use support::git;
use support::{init, no_vars, on_real, urd};
use urd_cli::Exit;
use urd_cli::commands::commit::short;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::Oid;
use urd_engine::{RepoApi, SourceId, SourceName};
use urd_env::RealEnv;
use urd_types::id::ChangesetId;

async fn json(env: &RealEnv, w: &Path, args: &[&str]) -> (Exit, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let ran = urd(env, w, &no_vars(), &args).await;
    let document =
        serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"));
    (ran.exit, document)
}

fn source_id(hex: &str) -> SourceId {
    SourceId::new(Oid::from_hex(hex.as_bytes()).unwrap().as_bytes().to_vec()).unwrap()
}

/// The changeset `commit` is mapped to by the source `git` of the repository in `w`.
async fn mapped(env: &RealEnv, w: &Path, commit: &str) -> Option<ChangesetId> {
    let opened = repo::open(env, &Location::of_top(w.to_path_buf()))
        .await
        .unwrap();
    let found = opened
        .engine
        .mapped_ids(&SourceName::new("git").unwrap(), &[source_id(commit)])
        .await
        .unwrap()[0];
    opened.local.close().await.unwrap();
    found
}

#[test]
fn an_import_verifies_and_a_wrong_entry_is_listed() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = scratch.join("w");
        init(&env, &w).await;
        let dir = small.repo.dir.to_str().unwrap();
        let (exit, doc) = json(&env, &w, &["import", "git", dir]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");

        let (exit, doc) = json(&env, &w, &["import", "verify", "git", dir]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["schema"], "urd.import-verify.v1");
        assert_eq!(doc["source"], "git");
        assert_eq!(doc["walked"], 4);
        assert_eq!(doc["mapped"], 4);
        assert_eq!(doc["checked"], 4);
        assert_eq!(doc["mismatches"], serde_json::json!([]));
        assert_eq!(doc["sample"], Value::Null);
        let ran = urd(&env, &w, &no_vars(), &["import", "verify", "git", dir]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(
            ran.out.contains("checked 4 commits of 4 mapped") && ran.out.contains("all verify"),
            "{}",
            ran.out
        );

        // A commit added in git, mapped by hand to its parent's changeset.
        let parent = small.commits[3].clone();
        let added = small.repo.commit("d.txt", "d\n", "added");
        let parent_changeset = mapped(&env, &w, &parent).await.unwrap();
        {
            let opened = repo::open(&env, &Location::of_top(w.clone()))
                .await
                .unwrap();
            opened
                .engine
                .map_ids(
                    &SourceName::new("git").unwrap(),
                    vec![(source_id(&added), parent_changeset)],
                )
                .await
                .unwrap();
            opened.local.close().await.unwrap();
        }
        let added_tree = small.repo.id(&format!("{added}^{{tree}}"));
        let parent_tree = small.repo.id(&format!("{parent}^{{tree}}"));
        let (exit, doc) = json(&env, &w, &["import", "verify", "git", dir]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "not-verified");
        assert_eq!(doc["details"]["checked"], 5);
        assert_eq!(doc["details"]["mismatched"], 1);
        assert_eq!(
            doc["details"]["mismatches"],
            serde_json::json!([{
                "commit": added,
                "changeset": parent_changeset.to_string(),
                "tree": added_tree,
                "found": parent_tree,
                "why": null
            }])
        );
        let ran = urd(&env, &w, &no_vars(), &["import", "verify", "git", dir]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let listed = format!(
            "{added} {}: its tree is {added_tree}, its changeset's is {parent_tree}",
            short(&parent_changeset)
        );
        assert!(ran.out.contains(&listed), "{listed} in {}", ran.out);
        assert!(
            ran.err.contains("1 of 5 commits checked do not verify"),
            "{}",
            ran.err
        );
    });
}

#[test]
fn a_sample_from_a_seed_checks_the_same_commits() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let repo = git::line(&scratch, "line.git", 60);
        let w = scratch.join("w");
        init(&env, &w).await;
        let dir = repo.dir.to_str().unwrap();
        let (exit, doc) = json(&env, &w, &["import", "git", dir]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");

        let sample = |seed: &'static str| {
            let (env, w) = (&env, &w);
            async move {
                let (exit, doc) = json(
                    env,
                    w,
                    &[
                        "import", "verify", "git", dir, "--sample", "7", "--seed", seed,
                    ],
                )
                .await;
                assert_eq!(exit, Exit::Ok, "{doc}");
                assert_eq!(doc["checked"], 7);
                assert_eq!(doc["mapped"], 60);
                assert_eq!(doc["sample"]["size"], 7);
                assert_eq!(doc["sample"]["seed"].to_string(), seed);
                doc["sample"]["commits"].clone()
            }
        };
        let first = sample("12345").await;
        assert_eq!(first.as_array().unwrap().len(), 7);
        assert_eq!(sample("12345").await, first);
        assert_ne!(sample("54321").await, first);

        // Without a seed, one is drawn and said; given back, it draws the same.
        let (exit, doc) = json(&env, &w, &["import", "verify", "git", dir, "--sample", "7"]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        let seed = doc["sample"]["seed"].to_string();
        let again = json(
            &env,
            &w,
            &[
                "import", "verify", "git", dir, "--sample", "7", "--seed", &seed,
            ],
        )
        .await
        .1;
        assert_eq!(again["sample"]["commits"], doc["sample"]["commits"]);
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &["import", "verify", "git", dir, "--sample", "7"],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("--seed "), "{}", ran.out);

        // A seed without a sample, a sample of none, a source never imported.
        for (args, code) in [
            (vec!["--seed", "1"], "usage"),
            (vec!["--sample", "0"], "usage"),
            (vec!["--source", "other"], "unknown-source"),
        ] {
            let mut line = vec!["import", "verify", "git", dir];
            line.extend(args.iter().copied());
            let (exit, doc) = json(&env, &w, &line).await;
            assert_eq!(exit, Exit::Error, "{args:?}: {doc}");
            assert_eq!(doc["code"], code, "{args:?}: {doc}");
        }
    });
}
