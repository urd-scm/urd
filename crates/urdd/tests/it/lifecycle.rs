//! The life of a repository after its making, through a real server: a deleted repository
//! answers every call as a name the server does not hold, word for word, but its restoring
//! and its purge, which reach it for those who manage it alone; a restore gives it back
//! whole; an old name reaches the repository and says where it moved, to those who may
//! read it alone, until another repository takes it, and a token minted by id never
//! follows the name to that one; a rename is refused a name any repository holds, in the
//! trash included; the manage right on what its user made renames and purges that alone; a
//! purge removes the repository, its group and its grants, and frees its names.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::path::Path;
use std::time::Duration;

use common::cut::entries;
use common::keys::TestKey;
use common::signin::{
    Refused, add, add_key, create_repo, delete_repo, failure, grant, list_repos, list_trashed,
    mint, purge_repo, rename_repo, restore_repo, set_public, sign_in,
};
use common::{Running, folder_with, read_file, run};
use connectrpc::ErrorCode;
use urd_auth::{Op, Repos, Rights, Token};
use urd_engine::{RefName, RefRules, RepoApi, TransportKind};
use urd_env::{Env as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
use urdd::{Config, Done, admin, folder, tokens, users};

/// A token of `user`, signed by the folder `dir`'s key, with `rights` filled in.
async fn token(dir: &Path, user: &str, fill: impl FnOnce(&mut Rights)) -> Token {
    let env = RealEnv::new();
    let mut rights = Rights {
        user: user.to_owned(),
        grants: vec![],
        users: vec![],
        mint: vec![],
        manage: vec![],
        create: false,
        by: None,
        expires: env.now() + Duration::from_hours(1),
    };
    fill(&mut rights);
    folder::read_key(&env, dir)
        .await
        .unwrap()
        .mint_rights(&env, &rights)
        .unwrap()
}

/// A client of the repository `repo` of `running`, with `token`.
fn with(running: &Running, repo: &str, token: &Token) -> RemoteClient {
    running.bare_client(repo).with_token(token)
}

/// A served folder with `mono`, made by the server's admin, and the users ada and bob.
async fn served() -> (common::Scratch, std::path::PathBuf, Running) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    let env = RealEnv::new();
    for user in ["ada", "bob"] {
        users::add(&env, &dir, user, "urdd").await.unwrap();
    }
    let running = Running::start_known(&dir).await;
    (scratch, dir, running)
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// Makes a changeset in `repo` and points `main` at it: its id.
async fn with_main(repo: &RemoteClient) -> urd_types::id::ChangesetId {
    let (head, _) = common::commit(repo, None, 1, "f", b"x\n", 1).await;
    repo.make_ref(&main_ref(), head, RefRules::default())
        .await
        .unwrap();
    head
}

/// What every call of `client` answers, as a client reads each failure: one call of each
/// service a client of a repository makes.
async fn answers(client: &RemoteClient) -> Vec<(TransportKind, String)> {
    vec![
        failure(client.refs(None, 10).await),
        failure(client.reference(&main_ref()).await),
        failure(client.has_contents(&[]).await),
        failure(client.put_contents(vec![b"y".to_vec()]).await),
    ]
}

/// The code and the words of a refused call of the service of repositories.
fn refused<T: std::fmt::Debug>(answer: Result<T, Refused>) -> (ErrorCode, String) {
    let refused = answer.unwrap_err();
    (refused.code, refused.message)
}

#[test]
fn a_deleted_repository_answers_every_call_as_a_name_the_server_does_not_hold() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        create_repo(&admin, "web", false, &[("ada", "write")])
            .await
            .unwrap();
        let web = running.client("web");
        let head = with_main(&web).await;
        let purged = delete_repo(&admin, "web").await.unwrap();
        let days = (purged / 1000
            - RealEnv::new()
                .now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .cast_signed())
            / 86_400;
        assert!((29..=30).contains(&days), "{days}");
        // Word for word the answers of a name the server does not hold, to every token:
        // the server's admin, a user who could write it, and none.
        let ada = token(&dir, "ada", |rights| {
            rights.grants = vec![(Repos::One("web".to_owned()), Op::Write)];
        })
        .await;
        let gone = |name: &str| format!("no repository named {name:?}");
        for (client, other) in [
            (running.client("web"), running.client("nothing")),
            (with(&running, "web", &ada), with(&running, "nothing", &ada)),
        ] {
            let (trashed, unknown) = (answers(&client).await, answers(&other).await);
            for ((kind, words), (unknown_kind, unknown_words)) in trashed.iter().zip(&unknown) {
                assert_eq!(*kind, *unknown_kind);
                assert_eq!(*words, unknown_words.replace("nothing", "web"));
            }
            assert!(
                trashed
                    .iter()
                    .all(|(_, words)| words.contains(&gone("web"))),
                "{trashed:?}"
            );
        }
        assert_eq!(
            answers(&running.bare_client("web")).await,
            answers(&running.bare_client("nothing"))
                .await
                .into_iter()
                .map(|(kind, words)| (kind, words.replace("nothing", "web")))
                .collect::<Vec<_>>()
        );
        // The calls of the service of repositories, but its restoring and its purge.
        let never = (ErrorCode::NotFound, gone("web"));
        assert_eq!(refused(set_public(&admin, "web", true).await), never);
        assert_eq!(refused(rename_repo(&admin, "web", "site").await), never);
        assert_eq!(refused(delete_repo(&admin, "web").await), never);
        assert!(
            list_repos(&admin, false)
                .await
                .unwrap()
                .iter()
                .all(|repo| repo.name != "web")
        );
        // Its name stays held.
        assert_eq!(
            refused(create_repo(&admin, "web", false, &[]).await).0,
            ErrorCode::AlreadyExists
        );
        // Restored, as it was: its history, and its grants.
        restore_repo(&admin, "web").await.unwrap();
        assert_eq!(
            web.reference(&main_ref()).await.unwrap().unwrap().head,
            head
        );
        let ada_file = read_file(&users::users_dir(&dir).join("ada.toml")).unwrap();
        assert!(String::from_utf8(ada_file).unwrap().contains("# web"));
        with(&running, "web", &ada).refs(None, 10).await.unwrap();
    });
}

#[test]
fn restore_and_purge_reach_the_trash_for_those_who_manage_it_alone() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        let id = create_repo(&admin, "web", false, &[]).await.unwrap();
        let by_id = |op| vec![(Repos::of_id(&id, "web"), op)];
        let reader = token(&dir, "ada", |rights| rights.grants = by_id(Op::Read)).await;
        let writer = token(&dir, "ada", |rights| rights.grants = by_id(Op::Write)).await;
        let owner = token(&dir, "ada", |rights| rights.grants = by_id(Op::Admin)).await;
        let manager = token(&dir, "ops", |rights| {
            rights.manage = vec![Repos::of_id(&id, "web")];
        })
        .await;
        // Live: a reader is told it may not, another is told nothing.
        let as_reader = with(&running, "mono", &reader);
        assert_eq!(
            refused(delete_repo(&as_reader, "web").await).0,
            ErrorCode::PermissionDenied
        );
        let stranger = token(&dir, "bob", |rights| {
            rights.grants = vec![(Repos::One("mono".to_owned()), Op::Read)];
        })
        .await;
        let as_stranger = with(&running, "mono", &stranger);
        let never = (
            ErrorCode::NotFound,
            "no repository named \"web\"".to_owned(),
        );
        assert_eq!(refused(delete_repo(&as_stranger, "web").await), never);
        // The manage right deletes, and reads nothing.
        let as_manager = with(&running, "mono", &manager);
        assert_eq!(
            failure(with(&running, "web", &manager).refs(None, 10).await).0,
            TransportKind::NoRepository
        );
        delete_repo(&as_manager, "web").await.unwrap();
        // In the trash: to those who do not manage it, as a name the server does not hold.
        for token in [&reader, &writer, &stranger] {
            let client = with(&running, "mono", token);
            assert_eq!(refused(restore_repo(&client, "web").await), never);
            assert_eq!(refused(purge_repo(&client, "web", "web").await), never);
            assert_eq!(list_trashed(&client).await.unwrap(), []);
            assert_eq!(
                refused(restore_repo(&client, "nothing").await).1,
                "no repository named \"nothing\""
            );
        }
        // Its admin manages it, in the trash too; the trash lists it to them.
        let as_owner = with(&running, "mono", &owner);
        let listed = list_trashed(&as_owner).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].name.as_str(), listed[0].id.as_str()),
            ("web", id.as_str())
        );
        assert!(listed[0].deleted > 0);
        restore_repo(&as_owner, "web").await.unwrap();
        running.client("web").refs(None, 10).await.unwrap();
        // A purge is confirmed with the name.
        assert_eq!(
            refused(purge_repo(&as_manager, "web", "wbe").await).0,
            ErrorCode::InvalidArgument
        );
        running.client("web").refs(None, 10).await.unwrap();
        purge_repo(&as_manager, "web", "web").await.unwrap();
        assert_eq!(
            failure(running.client("web").refs(None, 10).await).0,
            TransportKind::NoRepository
        );
    });
}

#[test]
fn an_old_name_reaches_the_repository_and_says_where_it_moved() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        create_repo(&admin, "web", false, &[("ada", "write")])
            .await
            .unwrap();
        let head = with_main(&running.client("web")).await;
        rename_repo(&admin, "web", "site").await.unwrap();
        rename_repo(&admin, "site", "team/site").await.unwrap();
        for old in ["web", "site"] {
            let client = running.client(old);
            assert_eq!(client.moved_to(), None);
            assert_eq!(
                client.reference(&main_ref()).await.unwrap().unwrap().head,
                head
            );
            assert_eq!(client.moved_to().as_deref(), Some("team/site"), "{old}");
        }
        let now = running.client("team/site");
        now.refs(None, 10).await.unwrap();
        assert_eq!(now.moved_to(), None);
        // A token by name reaches it by that name; a person's grant, by every name.
        let by_name = token(&dir, "ci", |rights| {
            rights.grants = vec![(Repos::One("web".to_owned()), Op::Read)];
        })
        .await;
        with(&running, "web", &by_name)
            .refs(None, 10)
            .await
            .unwrap();
        assert_eq!(
            failure(with(&running, "team/site", &by_name).refs(None, 10).await).0,
            TransportKind::NoRepository
        );
        let key = TestKey::new(3, "ada@laptop");
        add_key(&admin, "ada", &key.line(), None).await.unwrap();
        let ada: Token = sign_in(&running.bare_client("mono"), "ada", &key)
            .await
            .unwrap()
            .token
            .parse()
            .unwrap();
        for name in ["web", "site", "team/site"] {
            with(&running, name, &ada)
                .put_contents(vec![b"ada".to_vec()])
                .await
                .unwrap();
        }
        // The list gives its old names, the newest first.
        let listed = list_repos(&admin, false).await.unwrap();
        let site = listed.iter().find(|repo| repo.name == "team/site").unwrap();
        assert_eq!(site.old_names, ["site", "web"]);
        // Renamed back, the name leaves the old names.
        rename_repo(&admin, "team/site", "web").await.unwrap();
        let listed = list_repos(&admin, false).await.unwrap();
        let web = listed.iter().find(|repo| repo.name == "web").unwrap();
        assert_eq!(web.old_names, ["team/site", "site"]);
    });
}

/// The whole answer of `running` to a call at `path` with the JSON `body`, and the token
/// `token` if given: its status line, its headers and its body, but its `date` header, the
/// time of the answer, which no two answers share.
async fn whole_answer(running: &Running, path: &str, body: &str, token: Option<&str>) -> String {
    let authorization = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let answer = common::raw(running.port, request.as_bytes(), Duration::from_secs(5)).await;
    answer
        .split("\r\n")
        .filter(|line| !line.to_ascii_lowercase().starts_with("date:"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// The answers of `running` to the calls, by the name `old`, of each caller `tokens` holds
/// (`None`: no token): calls of the repository's own services, and of the service of
/// repositories, which names repositories by their old names too.
async fn answers_by(running: &Running, old: &str, tokens: &[Option<&str>]) -> Vec<String> {
    let calls = [
        (format!("/{old}/urd.repo.v1.Repo/Refs"), "{}".to_owned()),
        (
            format!("/{old}/urd.repo.v1.Repo/PutContents"),
            "{}".to_owned(),
        ),
        (
            format!("/{old}/urd.repo.v1.Repo/SetRefRules"),
            "{}".to_owned(),
        ),
        (
            format!("/{old}/urd.watch.v1.Watch/WatchWorkspaces"),
            "{}".to_owned(),
        ),
        ("/urd.repos.v1.Repos/List".to_owned(), "{}".to_owned()),
        (
            "/urd.repos.v1.Repos/Rename".to_owned(),
            format!(r#"{{"name":"{old}","newName":"other"}}"#),
        ),
        (
            "/urd.repos.v1.Repos/Delete".to_owned(),
            format!(r#"{{"name":"{old}"}}"#),
        ),
        (
            "/urd.repos.v1.Repos/Restore".to_owned(),
            format!(r#"{{"name":"{old}"}}"#),
        ),
        (
            "/urd.repos.v1.Repos/Purge".to_owned(),
            format!(r#"{{"name":"{old}","confirm":"{old}"}}"#),
        ),
        (
            "/urd.repos.v1.Repos/SetPublic".to_owned(),
            format!(r#"{{"name":"{old}","public":true}}"#),
        ),
    ];
    let mut answers = Vec::new();
    for token in tokens {
        for (path, body) in &calls {
            answers.push(whole_answer(running, path, body, *token).await);
        }
    }
    answers
}

#[test]
fn an_old_name_says_where_the_repository_moved_to_those_who_read_it_alone() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        create_repo(&admin, "old", false, &[]).await.unwrap();
        let listed = list_repos(&admin, false).await.unwrap();
        let id = listed
            .iter()
            .find(|repo| repo.name == "old")
            .unwrap()
            .id
            .clone();
        rename_repo(&admin, "old", "new").await.unwrap();
        let stranger = token(&dir, "bob", |rights| {
            rights.grants = vec![(Repos::One("mono".to_owned()), Op::Admin)];
        })
        .await;
        let reader = token(&dir, "ada", |rights| {
            rights.grants = vec![(Repos::of_id(&id, "new"), Op::Read)];
        })
        .await;
        let refs = "/old/urd.repo.v1.Repo/Refs";

        // Those who may not read it: no token, another user's, one that is not good. Each
        // answer, headers and all, is the answer to a name no repository holds.
        let callers = [None, Some(stranger.as_str()), Some("nonsense")];
        let before = answers_by(&running, "old", &callers).await;
        for answer in &before {
            assert!(!answer.contains("urd-moved-to"), "{answer}");
        }
        // Those who read it hear where it moved.
        for token in [reader.as_str(), admin_token(&dir).await.as_str()] {
            let answer = whole_answer(&running, refs, r#"{"limit":10}"#, Some(token)).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert!(answer.contains("urd-moved-to: new\r\n"), "{answer}");
        }
        // Anyone, once it is public, by a read; and no one by a write.
        set_public(&admin, "new", true).await.unwrap();
        let read = whole_answer(&running, refs, r#"{"limit":10}"#, None).await;
        assert!(read.contains("urd-moved-to: new\r\n"), "{read}");
        let write = whole_answer(&running, "/old/urd.repo.v1.Repo/PutContents", "{}", None).await;
        assert!(!write.starts_with("HTTP/1.1 200"), "{write}");
        assert!(!write.contains("urd-moved-to"), "{write}");
        set_public(&admin, "new", false).await.unwrap();

        // A manager of another repository renaming it to the name is told the name is
        // taken, as a making would be, and nothing of the repository that holds it.
        let forge = token(&dir, "forge", |rights| {
            rights.create = true;
            rights.manage = vec![Repos::Created];
        })
        .await;
        let as_forge = with(&running, "mono", &forge);
        create_repo(&as_forge, "f/one", false, &[]).await.unwrap();
        let (code, words) = refused(rename_repo(&as_forge, "f/one", "new").await);
        assert_eq!(code, ErrorCode::AlreadyExists);
        assert!(
            !words.contains(&id) && !words.contains("\"old\""),
            "{words}"
        );

        // No repository holds the name any more.
        purge_repo(&admin, "new", "new").await.unwrap();
        let after = answers_by(&running, "old", &callers).await;
        for (before, after) in before.iter().zip(&after) {
            assert_eq!(before, after);
        }
    });
}

/// The token of the server's admin, which administers every repository of the folder
/// `dir`.
async fn admin_token(dir: &Path) -> Token {
    token(dir, "urdd", |rights| {
        rights.grants = vec![(Repos::All, Op::Admin)];
    })
    .await
}

#[test]
fn an_old_name_taken_reaches_its_new_holder_and_a_token_by_id_never_does() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        let first = create_repo(&admin, "web", false, &[("ada", "read")])
            .await
            .unwrap();
        let by_id = token(&dir, "ci", |rights| {
            rights.grants = vec![(Repos::of_id(&first, "web"), Op::Read)];
        })
        .await;
        let by_name = token(&dir, "ci", |rights| {
            rights.grants = vec![(Repos::One("web".to_owned()), Op::Read)];
        })
        .await;
        // A token minted for ada at a service's call names the repository by id too.
        let forge = token(&dir, "forge", |rights| rights.mint = vec![Repos::All]).await;
        let minted = mint(
            &with(&running, "mono", &forge),
            pa::MintRequest {
                user: "ada".to_owned(),
                repositories: vec!["web".to_owned()],
                op: "read".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let minted: Token = minted.token.parse().unwrap();
        rename_repo(&admin, "web", "site").await.unwrap();
        for token in [&by_id, &by_name, &minted] {
            with(&running, "web", token).refs(None, 10).await.unwrap();
        }
        // Another repository takes the old name, by a making.
        let second = create_repo(&admin, "web", false, &[]).await.unwrap();
        assert_ne!(first, second);
        let listed = list_repos(&admin, false).await.unwrap();
        let site = listed.iter().find(|repo| repo.name == "site").unwrap();
        assert_eq!(site.old_names, [] as [String; 0]);
        let web = running.client("web");
        web.refs(None, 10).await.unwrap();
        assert_eq!(web.moved_to(), None);
        assert_eq!(
            listed.iter().find(|repo| repo.name == "web").unwrap().id,
            second
        );
        // By id, never the second; by the name, the second: the limit of a token by name.
        for token in [&by_id, &minted] {
            assert_eq!(
                failure(with(&running, "web", token).refs(None, 10).await).0,
                TransportKind::NoRepository
            );
            with(&running, "site", token).refs(None, 10).await.unwrap();
        }
        with(&running, "web", &by_name)
            .refs(None, 10)
            .await
            .unwrap();
        // A rename takes an old name the same way.
        rename_repo(&admin, "site", "docs").await.unwrap();
        rename_repo(&admin, "mono", "site").await.unwrap();
        let listed = list_repos(&admin, false).await.unwrap();
        let docs = listed.iter().find(|repo| repo.name == "docs").unwrap();
        assert_eq!(docs.old_names, [] as [String; 0]);
        assert_eq!(
            listed
                .iter()
                .find(|repo| repo.name == "site")
                .unwrap()
                .old_names,
            ["mono"]
        );
        assert_eq!(
            failure(with(&running, "site", &by_id).refs(None, 10).await).0,
            TransportKind::NoRepository
        );
        with(&running, "docs", &by_id).refs(None, 10).await.unwrap();
    });
}

#[test]
fn a_rename_is_refused_a_name_a_repository_holds_in_the_trash_included() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let admin = running.client("mono");
        for name in ["web", "docs", "old"] {
            create_repo(&admin, name, false, &[]).await.unwrap();
        }
        delete_repo(&admin, "old").await.unwrap();
        for taken in ["docs", "old"] {
            let (code, words) = refused(rename_repo(&admin, "web", taken).await);
            assert_eq!(code, ErrorCode::AlreadyExists, "{taken}");
            assert!(words.contains(taken), "{words}");
        }
        assert_eq!(
            refused(rename_repo(&admin, "web", "Not A Name").await).0,
            ErrorCode::InvalidArgument
        );
        // Nothing moved.
        running.client("web").refs(None, 10).await.unwrap();
        assert_eq!(running.client("web").moved_to(), None);
        // Its own name: nothing to do.
        rename_repo(&admin, "web", "web").await.unwrap();
    });
}

#[test]
fn manage_on_what_its_user_made_renames_and_purges_that_and_nothing_else() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let forge = token(&dir, "forge", |rights| {
            rights.create = true;
            rights.manage = vec![Repos::Created];
        })
        .await;
        let as_forge = with(&running, "mono", &forge);
        create_repo(&as_forge, "f/one", false, &[]).await.unwrap();
        rename_repo(&as_forge, "f/one", "f/two").await.unwrap();
        delete_repo(&as_forge, "f/two").await.unwrap();
        // In the trash, it is still its maker's.
        assert_eq!(list_trashed(&as_forge).await.unwrap().len(), 1);
        restore_repo(&as_forge, "f/two").await.unwrap();
        delete_repo(&as_forge, "f/two").await.unwrap();
        purge_repo(&as_forge, "f/two", "f/two").await.unwrap();
        // Another's: not there, to it.
        let never = (
            ErrorCode::NotFound,
            "no repository named \"mono\"".to_owned(),
        );
        assert_eq!(refused(rename_repo(&as_forge, "mono", "x").await), never);
        assert_eq!(refused(delete_repo(&as_forge, "mono").await), never);
        assert_eq!(refused(purge_repo(&as_forge, "mono", "mono").await), never);
        // The create right alone manages nothing, not even what it made.
        let maker = token(&dir, "maker", |rights| rights.create = true).await;
        let as_maker = with(&running, "mono", &maker);
        create_repo(&as_maker, "m/one", false, &[]).await.unwrap();
        assert_eq!(
            refused(delete_repo(&as_maker, "m/one").await),
            (
                ErrorCode::NotFound,
                "no repository named \"m/one\"".to_owned()
            )
        );
        // An admin of every repository manages every one.
        rename_repo(&running.client("mono"), "m/one", "m/two")
            .await
            .unwrap();
    });
}

#[test]
fn a_purge_removes_the_repository_its_group_and_its_grants_and_frees_its_names() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        let id = create_repo(&admin, "web", false, &[("ada", "write"), ("bob", "read")])
            .await
            .unwrap();
        grant(&admin, "bob", "web", "admin").await.unwrap();
        add(&admin, "carol").await.unwrap();
        let key = TestKey::new(9, "carol@laptop");
        add_key(&admin, "carol", &key.line(), None).await.unwrap();
        grant(&admin, "carol", "web", "write").await.unwrap();
        // Open, its group running, its files held.
        with_main(&running.client("web")).await;
        rename_repo(&admin, "web", "site").await.unwrap();
        purge_repo(&admin, "site", "site").await.unwrap();
        // Answered once the purge began: no call reaches it from then on.
        for name in ["web", "site"] {
            assert_eq!(
                failure(running.client(name).refs(None, 10).await).0,
                TransportKind::NoRepository
            );
        }
        // Its directory goes, its group's files with it, once the server closed it.
        let repos = dir.join(folder::REPOS_DIR);
        let tmp = dir.join(folder::TMP_DIR);
        for _ in 0..500 {
            if !entries(&repos).contains(&id) && entries(&tmp).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!entries(&repos).contains(&id), "{:?}", entries(&repos));
        assert_eq!(entries(&tmp), Vec::<String>::new());
        // No user's file names it.
        for user in ["ada", "bob", "carol"] {
            let file = read_file(&users::users_dir(&dir).join(format!("{user}.toml"))).unwrap();
            let file = String::from_utf8(file).unwrap();
            assert!(!file.contains(&id), "{user}: {file}");
        }
        // Its names are free: a repository made by its old name is a new one.
        let again = create_repo(&admin, "web", false, &[]).await.unwrap();
        let site = create_repo(&admin, "site", false, &[]).await.unwrap();
        assert!(again != id && site != id);
        // The server stops cleanly, and starts again on the folder.
        running.stop().await;
        let running = Running::start(&dir).await;
        running.client("web").refs(None, 10).await.unwrap();
    });
}

#[test]
fn a_token_minted_on_the_folder_names_its_repository_by_id() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        let id = create_repo(&admin, "web", false, &[]).await.unwrap();
        let env = RealEnv::new();
        let repos = tokens::by_id(&env, &dir, &[Repos::One("web".to_owned())])
            .await
            .unwrap();
        assert_eq!(repos, [Repos::of_id(&id, "web")]);
        let ttl = Duration::from_hours(1);
        let read = tokens::mint(&env, &dir, "ci", &repos[0], Op::Read, ttl)
            .await
            .unwrap();
        let manage: tokens::Allows = "manage".parse().unwrap();
        let manager = tokens::mint_allowing(&env, &dir, "ops", &[manage], &repos, ttl)
            .await
            .unwrap();
        rename_repo(&admin, "web", "site").await.unwrap();
        with(&running, "site", &read).refs(None, 10).await.unwrap();
        delete_repo(&with(&running, "mono", &manager), "site")
            .await
            .unwrap();
        // A name no repository holds is refused; every repository, and those made, stay.
        assert!(
            tokens::by_id(&env, &dir, &[Repos::One("nothing".to_owned())])
                .await
                .is_err()
        );
        assert_eq!(
            tokens::by_id(&env, &dir, &[Repos::All, Repos::Created])
                .await
                .unwrap(),
            [Repos::All, Repos::Created]
        );
    });
}

#[test]
fn the_commands_of_the_program_change_the_folder_through_its_server_or_on_it() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let admin = running.client("mono");
        create_repo(&admin, "web", false, &[]).await.unwrap();
        let by_server = Some(Done::ByServer);
        assert_eq!(
            admin::rename(&env, &dir, "web", "site").await.ok(),
            by_server
        );
        running.client("web").refs(None, 1).await.unwrap();
        assert_eq!(admin::delete(&env, &dir, "site").await.ok(), by_server);
        let (trashed, done) = admin::list_trashed(&env, &dir).await.unwrap();
        assert_eq!(done, Done::ByServer);
        assert_eq!(trashed.len(), 1);
        assert_eq!(
            (trashed[0].name.as_str(), &trashed[0].old_names[..]),
            ("site", &["web".to_owned()][..])
        );
        assert_eq!(trashed[0].purged - trashed[0].deleted, 30 * 86_400);
        assert_eq!(admin::restore(&env, &dir, "site").await.ok(), by_server);
        running.client("site").refs(None, 1).await.unwrap();
        let code = |answer: Result<Done, urdd::CommandError>| match answer {
            Err(urdd::CommandError::Admin(error)) => error.code,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            code(admin::rename(&env, &dir, "nothing", "x").await),
            ErrorCode::NotFound
        );
        assert_eq!(
            code(admin::rename(&env, &dir, "site", "mono").await),
            ErrorCode::AlreadyExists
        );
        assert_eq!(admin::purge(&env, &dir, "site").await.ok(), by_server);
        assert_eq!(
            failure(running.client("site").refs(None, 1).await).0,
            TransportKind::NoRepository
        );
        // With no server, on the folder.
        running.stop().await;
        let on_folder = Some(Done::OnFolder);
        assert_eq!(admin::create(&env, &dir, "docs").await.ok(), on_folder);
        assert_eq!(
            admin::rename(&env, &dir, "docs", "guide").await.ok(),
            on_folder
        );
        assert_eq!(admin::delete(&env, &dir, "guide").await.ok(), on_folder);
        let (trashed, done) = admin::list_trashed(&env, &dir).await.unwrap();
        assert_eq!((trashed.len(), done), (1, Done::OnFolder));
        assert_eq!(admin::restore(&env, &dir, "guide").await.ok(), on_folder);
        // By its old name too; a name no repository had is none.
        assert_eq!(admin::delete(&env, &dir, "docs").await.ok(), on_folder);
        assert_eq!(
            code(admin::delete(&env, &dir, "nothing").await),
            ErrorCode::NotFound
        );
        assert_eq!(admin::purge(&env, &dir, "guide").await.ok(), on_folder);
        let (names, _) = admin::list(&env, &dir).await.unwrap();
        assert_eq!(names, ["mono"]);
    });
}
