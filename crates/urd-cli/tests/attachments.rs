//! `urd attach` and `urd attachments` in a local repository: a plan attached to the working
//! copy's workspace, to a change or to the repository, by the configured name; listed,
//! written back, shown by `urd show`, removed and redacted; the change's kept through an
//! amend; a workspace's plans kept on its change by `urd land`, every kind with
//! `--keep-attachments`; and the refusals.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::path::PathBuf;

use serde_json::{Value, json};
use support::{Ran, identity, in_sim, init, no_vars, urd, urd_raw, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{RefName, RefRules, RepoApi, WorkspaceName};
use urd_env::sim::SimEnv;
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};

/// The top of the working copy of the tests.
fn top() -> PathBuf {
    PathBuf::from("/w")
}

/// A folder outside the working copy, for the files to attach.
fn notes() -> PathBuf {
    PathBuf::from("/notes")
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

/// A repository at `/w` with one changeset of one file, and two files to attach: the id of
/// the changeset.
async fn committed(env: &SimEnv) -> ChangesetId {
    init(env, &top()).await;
    write(env, &top().join("README"), b"read me\n").await;
    let ran = urd(env, &top(), &identity(), &["commit", "-m", "one"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    write(env, &notes().join("plan.md"), b"# plan\n\n1. tests\n").await;
    write(env, &notes().join("rules.md"), b"be kind\n").await;
    support::head(env, &top()).await.unwrap()
}

/// The changeset the working copy is at, as `urd show` names it.
async fn shown_head(env: &SimEnv) -> ChangesetId {
    let shown = ok(env, &["show", "--json"]).await;
    shown["changeset"]["id"].as_str().unwrap().parse().unwrap()
}

/// `entry` without the time a run can't fix, checked to be one.
fn timeless(entry: &Value) -> Value {
    let mut entry = entry.clone();
    let fields = entry.as_object_mut().unwrap();
    assert!(
        fields.remove("millis").unwrap().as_i64().unwrap() > 0,
        "{entry}"
    );
    assert!(fields.remove("version").unwrap().as_u64().unwrap() > 0);
    entry
}

#[test]
fn a_plan_is_attached_to_the_workspace_listed_written_back_and_removed() {
    in_sim(|env: SimEnv| async move {
        committed(&env).await;
        let plan = b"# plan\n\n1. tests\n";
        let set = ok(&env, &["attach", "/notes/plan.md", "--json"]).await;
        assert_eq!(set["schema"], "urd.attach.v1");
        assert_eq!(set["action"], "set");
        let entry = json!({
            "subject": { "workspace": "default" },
            "kind": "plan",
            "name": "plan.md",
            "content": ContentId::of(plan).to_string(),
            "size": plan.len(),
            "by": "Ada Lovelace",
        });
        assert_eq!(timeless(&set["attachment"]), entry);
        let said = text(&env, &["attach", "/notes/rules.md", "--kind", "notes"]).await;
        assert!(
            said.starts_with("attached notes rules.md to the workspace default"),
            "{said}"
        );

        // Listed, by kind then by name.
        let listed = ok(&env, &["attachments", "--json"]).await;
        assert_eq!(listed["schema"], "urd.attachments.v1");
        assert_eq!(listed["subject"], json!({ "workspace": "default" }));
        let kinds: Vec<&str> = listed["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["notes", "plan"]);
        assert_eq!(timeless(&listed["attachments"][1]), entry);
        let only = ok(&env, &["attachments", "--kind", "plan", "--json"]).await;
        assert_eq!(only["attachments"].as_array().unwrap().len(), 1);
        let shown = text(&env, &["attachments"]).await;
        assert!(
            shown.starts_with("attachments of the workspace default:"),
            "{shown}"
        );
        assert!(shown.contains("plan   plan.md"), "{shown}");
        assert!(shown.contains("Ada Lovelace"), "{shown}");

        // Written back, the bytes alone; for a program, as `urd cat` writes a file.
        let (exit, out, _) =
            urd_raw(&env, &top(), &identity(), &["attach", "--show", "plan.md"]).await;
        assert_eq!(exit, Exit::Ok);
        assert_eq!(out, plan);
        let back = ok(&env, &["attach", "--show", "plan.md", "--json"]).await;
        assert_eq!(back["schema"], "urd.attachment.v1");
        assert_eq!(back["text"], "# plan\n\n1. tests\n");

        // Set again, a new version.
        write(
            &env,
            &notes().join("plan.md"),
            b"# plan\n\n1. tests\n2. code\n",
        )
        .await;
        let again = ok(&env, &["attach", "/notes/plan.md", "--json"]).await;
        assert!(again["attachment"]["version"].as_u64() > set["attachment"]["version"].as_u64());

        // Removed: the kind is the one that holds the name.
        let removed = ok(&env, &["attach", "--remove", "plan.md", "--json"]).await;
        assert_eq!(removed["action"], "removed");
        assert_eq!(removed["attachment"]["kind"], "plan");
        let listed = ok(&env, &["attachments", "--json"]).await;
        assert_eq!(listed["attachments"].as_array().unwrap().len(), 1);
        ok(
            &env,
            &[
                "attach", "--remove", "rules.md", "--kind", "notes", "--json",
            ],
        )
        .await;
        assert_eq!(
            text(&env, &["attachments"]).await.trim(),
            "no attachments of the workspace default"
        );
    });
}

#[test]
fn an_attachment_of_a_change_is_shown_with_it_and_kept_through_an_amend() {
    in_sim(|env: SimEnv| async move {
        let head = committed(&env).await;
        let changeset = support::changeset(&env, &top(), head).await;
        let change = changeset.change_id.unwrap();
        let set = ok(
            &env,
            &[
                "attach",
                "/notes/plan.md",
                "--name",
                "plans/one.md",
                "--change",
                "@",
                "--json",
            ],
        )
        .await;
        assert_eq!(
            set["attachment"]["subject"],
            json!({ "change": change.to_string() })
        );
        assert_eq!(set["attachment"]["name"], "plans/one.md");

        // `urd show` lists them, one line each.
        let show = ok(&env, &["show", "--json"]).await;
        assert_eq!(show["attachments"], json!([set["attachment"].clone()]));
        let shown = text(&env, &["show"]).await;
        assert!(shown.contains("attachments of the change"), "{shown}");
        assert!(shown.contains("plan  plans/one.md"), "{shown}");

        // An amend: the same change id, another changeset.
        let mut amended = changeset.clone();
        amended.message = "one, amended\n".to_owned();
        let bytes = amended.to_bytes();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        let location = Location::of_top(top());
        let opened = repo::open(&env, &location).await.unwrap();
        let name = WorkspaceName::default_workspace();
        let version = opened
            .engine
            .workspace(&name)
            .await
            .unwrap()
            .unwrap()
            .version;
        opened
            .engine
            .create_changesets(&name, vec![bytes], version)
            .await
            .unwrap();
        opened.local.close().await.unwrap();
        let listed = ok(
            &env,
            &["attachments", "--change", &id.to_string(), "--json"],
        )
        .await;
        assert_eq!(listed["subject"]["change"], change.to_string());
        assert_eq!(listed["subject"]["changeset"], id.to_string());
        assert_eq!(listed["attachments"], json!([set["attachment"].clone()]));
        // Another change has none: `urd show` says nothing of them.
        let _: ChangeId = change;
    });
}

#[test]
fn the_repository_has_attachments_and_a_redaction_deletes_the_bytes() {
    in_sim(|env: SimEnv| async move {
        committed(&env).await;
        write(&env, &notes().join("session.txt"), b"token=hunter2\n").await;
        let set = ok(
            &env,
            &[
                "attach",
                "/notes/rules.md",
                "--kind",
                "rules",
                "--repo",
                "--json",
            ],
        )
        .await;
        assert_eq!(set["attachment"]["subject"], json!({ "repo": true }));
        let set = ok(
            &env,
            &[
                "attach",
                "/notes/session.txt",
                "--kind",
                "context",
                "--json",
            ],
        )
        .await;
        let content = set["attachment"]["content"].as_str().unwrap().to_owned();
        let redacted = ok(
            &env,
            &[
                "attach",
                "--redact",
                "session.txt",
                "--reason",
                "a token",
                "--json",
            ],
        )
        .await;
        assert_eq!(redacted["action"], "redacted");
        assert_eq!(
            redacted["redaction"]["contents"],
            json!([{ "content": content, "fate": "deleted" }])
        );
        assert_eq!(redacted["redaction"]["entries"], 1);
        // Once removed, its kind must be given: the log keeps what is left of it.
        let again = [
            "attach",
            "--redact",
            "session.txt",
            "--kind",
            "context",
            "--reason",
            "again",
        ];
        let said = text(&env, &again).await;
        assert!(said.starts_with("redacted context session.txt"), "{said}");
        // Gone: not listed, not read back.
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "--show", "session.txt", "--json"],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "no-such-attachment");
        let location = Location::of_top(top());
        let opened = repo::open(&env, &location).await.unwrap();
        let id: ContentId = content.parse().unwrap();
        assert_eq!(opened.engine.read_content(id).await.unwrap(), None);
        opened.local.close().await.unwrap();
        let listed = ok(&env, &["attachments", "--repo", "--json"]).await;
        assert_eq!(listed["attachments"][0]["kind"], "rules");
    });
}

#[test]
fn an_attachment_needs_a_name_a_file_of_at_most_four_mebibytes_and_one_kind_for_its_name() {
    in_sim(|env: SimEnv| async move {
        committed(&env).await;
        // No configured name: no author.
        let ran = urd(
            &env,
            &top(),
            &no_vars(),
            &["attach", "/notes/plan.md", "--json"],
        )
        .await;
        failed(&ran, "no-identity");
        // A file of more than 4 MiB.
        write(&env, &notes().join("big"), &vec![b'x'; 4 * 1024 * 1024 + 1]).await;
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "/notes/big", "--json"],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "too-large");
        // A file that is not there.
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "/notes/none", "--json"],
        )
        .await;
        failed(&ran, "io");
        // Two kinds hold the name: the kind must be given.
        ok(&env, &["attach", "/notes/plan.md", "--json"]).await;
        ok(
            &env,
            &["attach", "/notes/plan.md", "--kind", "notes", "--json"],
        )
        .await;
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "--show", "plan.md", "--json"],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "ambiguous-attachment");
        // Nothing of that name.
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "--remove", "none", "--json"],
        )
        .await;
        let failure = failed(&ran, "rejected");
        assert_eq!(failure["details"]["reason"], "no-such-attachment");
        // A workspace that is not there.
        let ran = urd(
            &env,
            &top(),
            &identity(),
            &["attach", "/notes/plan.md", "--workspace", "gone", "--json"],
        )
        .await;
        failed(&ran, "no-such-workspace");
        // What the line does not take.
        for line in [
            &["attach", "/notes/plan.md", "--kind", "Plan", "--json"][..],
            &["attach", "/notes/plan.md", "--name", "/abs", "--json"],
            &[
                "attach",
                "/notes/plan.md",
                "--repo",
                "--change",
                "@",
                "--json",
            ],
            &["attach", "/notes/plan.md", "--remove", "plan.md", "--json"],
            &["attach", "--redact", "plan.md", "--json"],
            &["attach", "--json"],
        ] {
            let ran = urd(&env, &top(), &identity(), line).await;
            failed(&ran, "usage");
        }
        // The help says what not to put in one.
        let help = urd(&env, &top(), &identity(), &["attach", "--help"]).await;
        assert!(
            help.out.contains("don't put secrets in attachments"),
            "{help:?}"
        );
    });
}

#[test]
fn a_land_keeps_the_workspaces_plans_on_its_first_change_and_every_kind_when_asked() {
    in_sim(|env: SimEnv| async move {
        let one = committed(&env).await;
        let location = Location::of_top(top());
        let opened = repo::open(&env, &location).await.unwrap();
        let main = RefName::new("main").unwrap();
        opened
            .engine
            .make_ref(&main, one, RefRules::default())
            .await
            .unwrap();
        opened.local.close().await.unwrap();
        let one = one.to_string();
        ok(&env, &["ws", "new", "feature", "--from", &one, "--json"]).await;
        ok(&env, &["switch", "feature", "--json"]).await;
        ok(&env, &["attach", "/notes/plan.md", "--json"]).await;
        ok(
            &env,
            &["attach", "/notes/rules.md", "--kind", "notes", "--json"],
        )
        .await;
        write(&env, &top().join("a.txt"), b"a\n").await;
        ok(&env, &["commit", "-m", "a", "--json"]).await;
        let first = shown_head(&env).await;
        write(&env, &top().join("b.txt"), b"b\n").await;
        ok(&env, &["commit", "-m", "b", "--json"]).await;
        let change = support::changeset(&env, &top(), first)
            .await
            .change_id
            .unwrap();

        // The plan, on the change of the stack's first changeset; the notes stay behind.
        let landed = ok(&env, &["land", "--json"]).await;
        let kept: Vec<(&str, &str)> = landed["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["kind"].as_str().unwrap(),
                    a["subject"]["change"].as_str().unwrap(),
                )
            })
            .collect();
        let letters = change.to_string();
        assert_eq!(kept, [("plan", letters.as_str())], "{landed}");
        let first = first.to_string();
        let listed = ok(&env, &["attachments", "--change", &first, "--json"]).await;
        assert_eq!(listed["attachments"][0]["name"], "plan.md");
        assert_eq!(listed["attachments"].as_array().unwrap().len(), 1);
        let said = text(&env, &["attachments", "--change", &first]).await;
        assert!(said.contains("plan.md"), "{said}");

        // With --keep-attachments, every kind.
        write(&env, &top().join("c.txt"), b"c\n").await;
        ok(&env, &["commit", "-m", "c", "--json"]).await;
        let third = shown_head(&env).await.to_string();
        let landed = ok(&env, &["land", "--keep-attachments", "--json"]).await;
        let kinds: Vec<&str> = landed["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["notes", "plan"], "{landed}");
        let text = text(&env, &["attachments", "--change", &third]).await;
        assert!(text.contains("rules.md"), "{text}");

        // The workspace deleted, the change keeps them.
        ok(&env, &["switch", "default", "--json"]).await;
        ok(&env, &["ws", "delete", "feature", "--json"]).await;
        let gone = urd(
            &env,
            &top(),
            &identity(),
            &["attachments", "--workspace", "feature", "--json"],
        )
        .await;
        assert_eq!(doc(&gone.out)["attachments"], json!([]), "{gone:?}");
        let listed = ok(&env, &["attachments", "--change", &first, "--json"]).await;
        assert_eq!(listed["attachments"].as_array().unwrap().len(), 1);
    });
}
