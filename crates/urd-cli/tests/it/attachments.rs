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

use crate::support;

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

/// The numbers of the versions of `history`, a document `urd.attachment-history.v1`.
fn numbers(history: &Value) -> Vec<u64> {
    history["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_u64().unwrap())
        .collect()
}

/// The failure of `args`, which must fail with `code`.
async fn failure(env: &SimEnv, args: &[&str], code: &str) -> Value {
    let ran = urd(env, &top(), &identity(), args).await;
    failed(&ran, code)
}

/// The bytes of the first and of the second version of `plan.md`.
const FIRST: &[u8] = b"# plan\n\n1. tests\n";
const SECOND: &[u8] = b"# plan\n\n1. tests\n2. code\n";

/// A repository at `/w` whose workspace has `plan.md` set twice, to [`FIRST`] then to
/// [`SECOND`]: the two versions.
async fn set_twice(env: &SimEnv) -> (u64, u64) {
    committed(env).await;
    let v1 = ok(env, &["attach", "/notes/plan.md", "--json"]).await;
    write(env, &notes().join("plan.md"), SECOND).await;
    let v2 = ok(env, &["attach", "/notes/plan.md", "--json"]).await;
    (
        v1["attachment"]["version"].as_u64().unwrap(),
        v2["attachment"]["version"].as_u64().unwrap(),
    )
}

#[test]
fn every_version_of_an_attachment_is_listed_newest_first_and_read_back() {
    in_sim(|env: SimEnv| async move {
        let (v1, v2) = set_twice(&env).await;
        let (first, second) = (FIRST.to_vec(), SECOND.to_vec());

        // Newest first, each with who, when, its contents and their size.
        let history = ok(&env, &["attach", "--history", "plan.md", "--json"]).await;
        assert_eq!(history["schema"], "urd.attachment-history.v1");
        assert_eq!(history["subject"], json!({ "workspace": "default" }));
        assert_eq!(
            (&history["kind"], &history["name"]),
            (&json!("plan"), &json!("plan.md"))
        );
        assert_eq!(numbers(&history), [v2, v1]);
        assert_eq!(
            timeless(&history["versions"][1]),
            json!({
                "action": "set",
                "by": "Ada Lovelace",
                "content": ContentId::of(&first).to_string(),
                "size": first.len(),
            })
        );
        let said = text(&env, &["attach", "--history", "plan.md"]).await;
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(
            lines[0],
            "history of plan plan.md of the workspace default:"
        );
        assert!(
            lines[1].starts_with(&format!("  version {v2}  set  Ada Lovelace  ")),
            "{said}"
        );
        let short = ContentId::of(&second).to_string()[..12].to_owned();
        assert!(lines[1].ends_with(&format!("25 bytes  {short}")), "{said}");
        assert!(lines[2].contains(&format!("version {v1}")), "{said}");

        // An old version, byte for byte; and in a document.
        let old = v1.to_string();
        let (exit, out, _) = urd_raw(
            &env,
            &top(),
            &identity(),
            &["attach", "--show", "plan.md", "--at", &old],
        )
        .await;
        assert_eq!((exit, out), (Exit::Ok, first.clone()));
        let shown = ok(
            &env,
            &["attach", "--show", "plan.md", "--at", &old, "--json"],
        )
        .await;
        assert_eq!(shown["schema"], "urd.attachment.v1");
        assert_eq!(shown["attachment"]["version"], v1);
        assert_eq!(shown["text"], "# plan\n\n1. tests\n");
        // Never set: no history.
        let none = ok(&env, &["attach", "--history", "none.md", "--json"]).await;
        assert_eq!(none["versions"], json!([]));
        let said = text(&env, &["attach", "--history", "none.md"]).await;
        assert_eq!(
            said,
            "no history of plan none.md of the workspace default\n"
        );
        // What the line does not take.
        for line in [
            &["attach", "--at", "1", "--json"][..],
            &["attach", "/notes/plan.md", "--history", "plan.md", "--json"],
            &[
                "attach",
                "--history",
                "plan.md",
                "--remove",
                "plan.md",
                "--json",
            ],
        ] {
            failure(&env, line, "usage").await;
        }
    });
}

#[test]
fn a_removed_attachment_keeps_its_history_and_a_redaction_its_versions_without_contents() {
    in_sim(|env: SimEnv| async move {
        let (v1, _) = set_twice(&env).await;
        let first = FIRST.to_vec();
        let old = v1.to_string();
        // Removed, its history stays, and its kind is found without the attachment.
        ok(&env, &["attach", "--remove", "plan.md", "--json"]).await;
        let history = ok(&env, &["attach", "--history", "plan.md", "--json"]).await;
        assert_eq!(history["versions"].as_array().unwrap().len(), 3);
        assert_eq!(history["versions"][0]["action"], "removed");
        assert_eq!(
            history["versions"][0]["content"],
            ContentId::of(SECOND).to_string()
        );
        let said = text(&env, &["attach", "--history", "plan.md"]).await;
        assert!(
            said.lines().nth(1).unwrap().contains("  removed  "),
            "{said}"
        );
        let (exit, out, _) = urd_raw(
            &env,
            &top(),
            &identity(),
            &["attach", "--show", "plan.md", "--at", &old],
        )
        .await;
        assert_eq!((exit, out), (Exit::Ok, first.clone()));

        // Redacted: listed still, without contents, and read back no more.
        let redact = [
            "attach", "--redact", "plan.md", "--kind", "plan", "--reason", "a secret", "--json",
        ];
        ok(&env, &redact).await;
        let history = ok(&env, &["attach", "--history", "plan.md", "--json"]).await;
        let versions = history["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 4);
        assert_eq!(versions[0]["action"], "redacted");
        for version in versions {
            assert!(version.get("content").is_none() && version.get("size").is_none());
            assert_eq!(version["redaction"]["by"], "Ada Lovelace", "{version}");
            assert_eq!(version["redaction"]["reason"], "a secret", "{version}");
        }
        let said = text(&env, &["attach", "--history", "plan.md"]).await;
        assert_eq!(said.lines().count(), 5, "{said}");
        for line in said.lines().skip(1) {
            assert!(
                line.ends_with("redacted by Ada Lovelace: a secret"),
                "{said}"
            );
        }
        let failed = failure(
            &env,
            &["attach", "--show", "plan.md", "--at", &old, "--json"],
            "rejected",
        )
        .await;
        assert_eq!(failed["details"]["reason"], "redacted", "{failed}");
        let failed = failure(
            &env,
            &["attach", "--show", "plan.md", "--at", "999999", "--json"],
            "rejected",
        )
        .await;
        assert_eq!(failed["details"]["reason"], "no-such-version", "{failed}");
    });
}

/// Checks the log of attachments that the test of the log leaves at `/w`, as a person reads
/// it: its first entry is `first`.
async fn log_for_a_person(env: &SimEnv, first: u64) {
    // For a person, oldest first, a line each.
    let said = text(env, &["attachments", "--log"]).await;
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines.len(), 4, "{said}");
    assert!(lines[0].contains("  set "), "{said}");
    assert!(
        lines[0].contains("plan plan.md of the workspace default"),
        "{said}"
    );
    assert!(
        lines[0].ends_with("redacted by Ada Lovelace: a secret"),
        "{said}"
    );
    let short = &ContentId::of(b"be kind\n").to_string()[..12];
    assert!(
        lines[1].contains("rules rules.md of the repository"),
        "{said}"
    );
    assert!(lines[1].ends_with(short), "{said}");
    assert!(lines[3].contains("  redacted  "), "{said}");
    let cut = urd(
        env,
        &top(),
        &identity(),
        &["attachments", "--log", "--limit", "1"],
    )
    .await;
    assert_eq!(cut.exit, Exit::Ok, "{cut:?}");
    assert_eq!(cut.out.lines().count(), 1, "{cut:?}");
    assert!(
        cut.err.contains(&format!(
            "more entries may follow: `--after {first}` goes on"
        )),
        "{cut:?}"
    );
}

#[test]
fn the_log_of_attachments_lists_every_write_oldest_first_by_subject_a_page_at_a_time() {
    in_sim(|env: SimEnv| async move {
        committed(&env).await;
        ok(&env, &["attach", "/notes/plan.md", "--json"]).await;
        ok(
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
        ok(&env, &["attach", "--remove", "plan.md", "--json"]).await;
        let redact = [
            "attach", "--redact", "plan.md", "--kind", "plan", "--reason", "a secret", "--json",
        ];
        ok(&env, &redact).await;

        let log = ok(&env, &["attachments", "--log", "--json"]).await;
        assert_eq!(log["schema"], "urd.attachment-log.v1");
        assert_eq!(log["more"], false);
        let entries = log["entries"].as_array().unwrap();
        let actions: Vec<&str> = entries
            .iter()
            .map(|e| e["action"].as_str().unwrap())
            .collect();
        assert_eq!(actions, ["set", "set", "removed", "redacted"]);
        for entry in entries {
            assert_eq!(
                entry["attachments"][0]["version"], entry["sequence"],
                "{entry}"
            );
            assert_eq!(entry["by"], "Ada Lovelace");
        }
        assert_eq!(entries[1]["subject"], json!({ "repo": true }));
        // The first set, redacted since: who did what, but not its contents.
        assert_eq!(
            entries[0]["attachments"][0]["redaction"]["reason"],
            "a secret"
        );
        assert!(entries[0]["attachments"][0].get("content").is_none());
        assert_eq!(
            entries[1]["attachments"][0]["content"],
            ContentId::of(b"be kind\n").to_string()
        );

        // A subject's alone.
        let repo = ok(&env, &["attachments", "--log", "--repo", "--json"]).await;
        assert_eq!(repo["entries"], json!([entries[1].clone()]));
        let workspace = ["attachments", "--log", "--workspace", "default", "--json"];
        let workspace = ok(&env, &workspace).await;
        assert_eq!(workspace["entries"].as_array().unwrap().len(), 3);
        let rules = ok(&env, &["attachments", "--log", "--kind", "rules", "--json"]).await;
        assert_eq!(rules["entries"], json!([entries[1].clone()]));

        // A page at a time.
        let page = ok(&env, &["attachments", "--log", "--limit", "2", "--json"]).await;
        assert_eq!(page["entries"], json!(entries[..2]));
        assert_eq!(page["more"], true);
        let last = entries[1]["sequence"].as_u64().unwrap().to_string();
        let rest = ok(&env, &["attachments", "--log", "--after", &last, "--json"]).await;
        assert_eq!(rest["entries"], json!(entries[2..]));
        assert_eq!(rest["more"], false);

        log_for_a_person(&env, entries[0]["sequence"].as_u64().unwrap()).await;
        // `--limit` and `--after` go with `--log`.
        failure(&env, &["attachments", "--limit", "1", "--json"], "usage").await;
        failure(&env, &["attachments", "--after", "1", "--json"], "usage").await;
    });
}
