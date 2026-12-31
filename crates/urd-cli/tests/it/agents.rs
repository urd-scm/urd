//! Work an agent does for a user, on the command line, in a local repository: `urd commit`,
//! `commit --amend`, `urd commit-files`, `urd attest` and `urd land` take the agent's model
//! with `--provenance` (its id and program beside it), or from the environment, the option
//! winning; `urd show`, `urd log` and `urd attestations` name the agent beside the person;
//! and the rule of approvals of a ref says whose approvals count, and how.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use support::{Ran, identity, in_sim, init, urd, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{RefName, RefRules, RepoApi};
use urd_env::sim::SimEnv;

/// The identity of the author, with the variables `more`.
fn with(more: &[(&str, &str)]) -> BTreeMap<String, OsString> {
    let mut vars = identity();
    for (name, value) in more {
        vars.insert((*name).to_owned(), OsString::from(value));
    }
    vars
}

/// The identity of another user than the author, with the variables `more`.
fn bob(more: &[(&str, &str)]) -> BTreeMap<String, OsString> {
    let mut vars = BTreeMap::from([
        ("URD_USER_NAME".to_owned(), OsString::from("Bob")),
        (
            "URD_USER_EMAIL".to_owned(),
            OsString::from("bob@example.com"),
        ),
    ]);
    for (name, value) in more {
        vars.insert((*name).to_owned(), OsString::from(value));
    }
    vars
}

async fn ran_as(env: &SimEnv, vars: &BTreeMap<String, OsString>, args: &[&str]) -> Ran {
    urd(env, Path::new("/w"), vars, args).await
}

async fn ok_as(env: &SimEnv, vars: &BTreeMap<String, OsString>, args: &[&str]) -> String {
    let ran = ran_as(env, vars, args).await;
    assert_eq!(ran.exit, Exit::Ok, "urd {args:?}: {ran:?}");
    ran.out
}

async fn ok(env: &SimEnv, args: &[&str]) -> String {
    ok_as(env, &identity(), args).await
}

fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// The usage failure of `ran`: its document.
fn usage(ran: &Ran) -> Value {
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    let found = doc(&ran.out);
    assert_eq!(found["code"], "usage", "{ran:?}");
    found
}

/// The provenance of the head, as `urd show --json` writes it.
async fn provenance(env: &SimEnv) -> Value {
    doc(&ok(env, &["show", "--json"]).await)["changeset"]["provenance"].clone()
}

async fn head(env: &SimEnv) -> String {
    doc(&ok(env, &["show", "--json"]).await)["changeset"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Writes `bytes` to the file `name` and commits it as `args` add, as `vars` say.
async fn commit_as(
    env: &SimEnv,
    vars: &BTreeMap<String, OsString>,
    name: &str,
    bytes: &[u8],
    args: &[&str],
) {
    write(env, &Path::new("/w").join(name), bytes).await;
    let mut line = vec!["commit", "-m", name];
    line.extend_from_slice(args);
    ok_as(env, vars, &line).await;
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
fn a_commit_names_the_agent_of_the_option_or_of_the_environment_the_option_winning() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        // A person's commit has no provenance.
        assert_eq!(provenance(&env).await, Value::Null);

        // All three by options.
        let options = [
            "--provenance",
            "acme,large,2.1",
            "--agent-id",
            "run-7",
            "--agent-program",
            "acme-cli/3.1",
        ];
        commit_as(&env, &identity(), "a", b"a\n", &options).await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "acme,large,2.1", "{found}");
        assert_eq!(found["agent"], "acme-cli/3.1", "{found}");
        assert_eq!(found["session"], "run-7", "{found}");

        // The model alone, from the environment: no program, no id.
        let vars = with(&[("URD_PROVENANCE", "example,base,1.0")]);
        commit_as(&env, &vars, "b", b"b\n", &[]).await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "example,base,1.0", "{found}");
        assert_eq!(found["agent"], "unknown", "{found}");
        assert_eq!(found["session"], Value::Null, "{found}");

        // All three from the environment, the options winning where given.
        let vars = with(&[
            ("URD_PROVENANCE", "example,base,1.0"),
            ("URD_AGENT_ID", "env-id"),
            ("URD_AGENT_PROGRAM", "env-cli/1"),
        ]);
        let options = [
            "--provenance",
            "acme,large,2.2-preview",
            "--agent-id",
            "opt-id",
        ];
        commit_as(&env, &vars, "c", b"c\n", &options).await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "acme,large,2.2-preview", "{found}");
        assert_eq!(found["agent"], "env-cli/1", "{found}");
        assert_eq!(found["session"], "opt-id", "{found}");

        // `urd show` and `urd log` name the agent beside the author.
        let shown = ok(&env, &["show"]).await;
        assert!(
            shown.contains(
                "author    Ada Lovelace <ada@example.com>, with acme,large,2.2-preview \
                 (env-cli/1, id opt-id)"
            ),
            "{shown}"
        );
        let log = ok(&env, &["log"]).await;
        assert!(
            log.contains("Ada Lovelace <ada@example.com>, with acme,large,2.2-preview"),
            "{log}"
        );
        assert!(
            log.contains("Ada Lovelace <ada@example.com>, with example,base,1.0\n"),
            "{log}"
        );
    });
}

#[test]
fn a_model_that_breaks_its_form_is_a_usage_error_naming_the_part() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        write(&env, Path::new("/w/a"), b"a\n").await;
        let refused = ran_as(
            &env,
            &identity(),
            &["commit", "-m", "a", "--provenance", "acme,large", "--json"],
        )
        .await;
        let failure = usage(&refused);
        assert_eq!(failure["details"]["argument"], "--provenance", "{failure}");
        assert!(
            failure["message"].as_str().unwrap().contains("no version"),
            "{failure}"
        );
        let refused = ran_as(
            &env,
            &with(&[("URD_PROVENANCE", "Acme,large,2.1")]),
            &["commit", "-m", "a", "--json"],
        )
        .await;
        let failure = usage(&refused);
        assert_eq!(
            failure["details"]["argument"], "URD_PROVENANCE",
            "{failure}"
        );
        assert!(
            failure["message"].as_str().unwrap().contains("provider"),
            "{failure}"
        );
        // An id or a program without a model.
        let refused = ran_as(
            &env,
            &identity(),
            &["commit", "-m", "a", "--agent-id", "run-7", "--json"],
        )
        .await;
        let failure = usage(&refused);
        assert_eq!(failure["details"]["argument"], "--provenance", "{failure}");
        // Nothing was committed.
        assert_eq!(provenance(&env).await, Value::Null);
    });
}

#[test]
fn an_amend_names_the_agent_and_one_without_keeps_the_provenance() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        commit_as(&env, &identity(), "a", b"a\n", &[]).await;
        write(&env, Path::new("/w/a"), b"a again\n").await;
        ok(
            &env,
            &["commit", "--amend", "--provenance", "acme,large,2.1"],
        )
        .await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "acme,large,2.1", "{found}");
        assert_eq!(found["agent"], "unknown", "{found}");
        write(&env, Path::new("/w/a"), b"a once more\n").await;
        ok(&env, &["commit", "--amend"]).await;
        assert_eq!(provenance(&env).await["model"], "acme,large,2.1");
    });
}

#[test]
fn a_commit_of_files_names_the_agent_as_a_commit_does() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        write(&env, Path::new("/in/a"), b"a\n").await;
        let put = ["commit-files", "--put", "a=/in/a", "-m", "by a bot"];

        // All three by options.
        let mut line = put.to_vec();
        line.extend([
            "--provenance",
            "acme,large,2.1",
            "--agent-id",
            "run-7",
            "--agent-program",
            "acme-cli/3.1",
        ]);
        ok(&env, &line).await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "acme,large,2.1", "{found}");
        assert_eq!(found["agent"], "acme-cli/3.1", "{found}");
        assert_eq!(found["session"], "run-7", "{found}");

        // From the environment, the option winning.
        write(&env, Path::new("/in/a"), b"a again\n").await;
        let vars = with(&[
            ("URD_PROVENANCE", "example,base,1.0"),
            ("URD_AGENT_PROGRAM", "env-cli/1"),
        ]);
        let mut line = put.to_vec();
        line.extend(["--agent-id", "opt-id"]);
        ok_as(&env, &vars, &line).await;
        let found = provenance(&env).await;
        assert_eq!(found["model"], "example,base,1.0", "{found}");
        assert_eq!(found["agent"], "env-cli/1", "{found}");
        assert_eq!(found["session"], "opt-id", "{found}");

        // Checked as a commit checks it, before anything is sent.
        let before = head(&env).await;
        let mut line = put.to_vec();
        line.extend(["--provenance", "acme,large", "--json"]);
        let failure = usage(&ran_as(&env, &identity(), &line).await);
        assert_eq!(failure["details"]["argument"], "--provenance", "{failure}");
        let mut line = put.to_vec();
        line.extend(["--agent-id", "run-7", "--json"]);
        let failure = usage(&ran_as(&env, &identity(), &line).await);
        assert_eq!(failure["details"]["argument"], "--provenance", "{failure}");
        assert_eq!(head(&env).await, before);

        // A person's commit of files has none.
        write(&env, Path::new("/in/a"), b"a by hand\n").await;
        ok(&env, &put).await;
        assert_eq!(provenance(&env).await, Value::Null);
    });
}

#[test]
fn an_attestation_names_the_agent_and_each_identity_keeps_its_own() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        commit_as(&env, &identity(), "a", b"a\n", &[]).await;
        ok(&env, &["attest", "@"]).await;
        let attested = doc(&ok(
            &env,
            &[
                "attest",
                "@",
                "--provenance",
                "acme,large,2.1",
                "--agent-id",
                "run-7",
                "--json",
            ],
        )
        .await);
        assert_eq!(
            attested["attestation"]["agent"],
            json!({"model": "acme,large,2.1", "id": "run-7"}),
            "{attested}"
        );
        let vars = with(&[("URD_PROVENANCE", "example,base,1.0")]);
        ok_as(&env, &vars, &["attest", "@"]).await;
        let listed = doc(&ok(&env, &["attestations", "--json"]).await);
        let agents: Vec<Value> = listed["of_change"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["agent"].clone())
            .collect();
        assert_eq!(
            agents,
            [
                Value::Null,
                json!({"model": "acme,large,2.1", "id": "run-7"}),
                json!({"model": "example,base,1.0"}),
            ],
            "{listed}"
        );
        let text = ok(&env, &["attestations"]).await;
        assert!(
            text.contains("Ada Lovelace, with acme,large,2.1 (id run-7)"),
            "{text}"
        );
        // The agent revokes its own; the person's stays.
        let revoked = doc(&ok_as(&env, &vars, &["attest", "--revoke", "@", "--json"]).await);
        assert_eq!(
            revoked["attestation"]["agent"],
            json!({"model": "example,base,1.0"}),
            "{revoked}"
        );
        let listed = doc(&ok(&env, &["attestations", "--json"]).await);
        let states: Vec<&str> = listed["of_change"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["holds", "holds", "revoked"], "{listed}");
    });
}

#[test]
fn the_author_approves_by_default_and_not_once_the_rule_refuses_it() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(&env, &["ref", "rules", "main", "--approvals", "1"]).await;
        ok(&env, &["ws", "new", "topic", "--from", &one]).await;
        ok(&env, &["switch", "topic"]).await;
        commit_as(&env, &identity(), "topic", b"topic\n", &[]).await;
        // Refused: the author's own approval does not count.
        ok(&env, &["ref", "rules", "main", "--self-refused"]).await;
        ok(&env, &["attest", "@"]).await;
        let refused = ran_as(&env, &identity(), &["land", "--json"]).await;
        assert_eq!(refused.exit, Exit::Rejected, "{refused:?}");
        let failure = doc(&refused.out);
        assert_eq!(failure["details"]["reason"], "unapproved", "{failure}");
        let message = failure["message"].as_str().unwrap();
        assert!(message.contains("not counted: Ada Lovelace: "), "{message}");
        // Allowed again, the default: the same approval counts, and the land lands, with
        // the lander's agent named.
        ok(&env, &["ref", "rules", "main", "--no-self-refused"]).await;
        let landed = doc(&ok(&env, &["land", "--provenance", "acme,large,2.1", "--json"]).await);
        assert_eq!(landed["action"], "landed", "{landed}");
    });
}

#[test]
fn who_approves_and_how_they_count_are_set_shown_and_marked() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        let set = doc(&ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--approvals",
                "2",
                "--self-refused",
                "--approve-by",
                "agent",
                "--approve-by",
                "Bob=person",
                "--approve-model",
                "acme,large,2.1+",
                "--approve-model",
                "example,base,1.0",
                "--approval-counting",
                "per-person",
                "--json",
            ],
        )
        .await);
        assert_eq!(set["action"], "set", "{set}");
        assert_eq!(
            set["rules"]["approvals"],
            json!({
                "count": 2,
                "kind": "approval",
                "paths": [],
                "approvers": [],
                "refuse_self": true,
                "by": [
                    {
                        "approver": "agent",
                        "models": ["acme,large,2.1+", "example,base,1.0"],
                    },
                    {"user": "Bob", "approver": "person"},
                ],
                "counting": "per-person",
            }),
            "{set}"
        );
        let text = ok(&env, &["ref", "rules", "main"]).await;
        assert!(
            text.contains("needs 2 approval by writers other than its own people"),
            "{text}"
        );
        assert!(
            text.contains(
                "who        anyone: an agent's alone, of acme,large,2.1 or later, or \
                 example,base,1.0"
            ),
            "{text}"
        );
        assert!(
            text.contains("who        Bob: the person's alone"),
            "{text}"
        );
        assert!(text.contains("counted    once per person"), "{text}");
        let refs = ok(&env, &["refs"]).await;
        assert_eq!(
            refs,
            format!(
                "{}  main  [approvals:2 self-refused approve-by:agent approve-by:Bob=person \
                 per-person]\n",
                &one[..12]
            )
        );
        // Each turned back to its default.
        let back = doc(&ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--no-self-refused",
                "--no-approve-by",
                "--approval-counting",
                "per-identity",
                "--json",
            ],
        )
        .await);
        assert_eq!(
            back["rules"]["approvals"],
            json!({"count": 2, "kind": "approval", "paths": [], "approvers": []}),
            "{back}"
        );
        let text = ok(&env, &["ref", "rules", "main"]).await;
        assert!(text.contains("needs 2 approval by writers,"), "{text}");
    });
}

#[test]
fn models_for_a_persons_approvals_and_bad_patterns_are_usage_errors() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        ok(&env, &["ref", "rules", "main", "--approvals", "2"]).await;
        let both = ran_as(
            &env,
            &identity(),
            &[
                "ref",
                "rules",
                "main",
                "--approve-by",
                "Bob=person",
                "--approve-model",
                "Bob=acme,large,2.1",
                "--json",
            ],
        )
        .await;
        let failure = usage(&both);
        assert_eq!(
            failure["details"]["argument"], "--approve-model",
            "{failure}"
        );
        let bad = ran_as(
            &env,
            &identity(),
            &[
                "ref",
                "rules",
                "main",
                "--approve-model",
                "acme,large",
                "--json",
            ],
        )
        .await;
        usage(&bad);
        let bad = ran_as(
            &env,
            &identity(),
            &["ref", "rules", "main", "--approve-by", "robots", "--json"],
        )
        .await;
        usage(&bad);
    });
}

#[test]
fn an_agent_of_a_model_the_rule_does_not_take_is_named_as_not_counted() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(
            &env,
            &[
                "ref",
                "rules",
                "main",
                "--approvals",
                "1",
                "--approve-by",
                "agent",
                "--approve-model",
                "acme,large,2.1+",
            ],
        )
        .await;
        ok(&env, &["ws", "new", "topic", "--from", &one]).await;
        ok(&env, &["switch", "topic"]).await;
        commit_as(&env, &identity(), "topic", b"topic\n", &[]).await;
        ok_as(&env, &bob(&[]), &["attest", "@"]).await;
        ok_as(
            &env,
            &bob(&[("URD_PROVENANCE", "acme,large,2.0")]),
            &["attest", "@"],
        )
        .await;
        let refused = ran_as(&env, &identity(), &["land", "--json"]).await;
        assert_eq!(refused.exit, Exit::Rejected, "{refused:?}");
        let message = doc(&refused.out)["message"].as_str().unwrap().to_owned();
        assert!(message.contains("Bob: "), "{message}");
        assert!(message.contains("Bob, with acme,large,2.0: "), "{message}");
        // A later version of the family counts.
        ok_as(
            &env,
            &bob(&[("URD_PROVENANCE", "acme,large,2.10")]),
            &["attest", "@"],
        )
        .await;
        let landed = doc(&ok(&env, &["land", "--json"]).await);
        assert_eq!(landed["action"], "landed", "{landed}");
    });
}

#[test]
fn the_commands_that_record_work_tell_agents_to_name_their_model() {
    in_sim(|env: SimEnv| async move {
        repository(&env).await;
        for command in ["commit", "attest", "land"] {
            let help = ok(&env, &[command, "--help"]).await;
            assert!(help.contains("--provenance <MODEL>"), "{command}: {help}");
            assert!(
                help.contains("provider,family,version"),
                "{command}: {help}"
            );
            assert!(help.contains("URD_PROVENANCE"), "{command}: {help}");
        }
        let help = ok(&env, &["ref", "rules", "--help"]).await;
        assert!(help.contains("--self-refused"), "{help}");
        assert!(
            help.contains("The approvals of a changeset's own people count"),
            "{help}"
        );
    });
}
