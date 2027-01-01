//! The service of users: an admin does everything; a holder of the users right of some
//! repositories manages, within them, the users who hold no more than it may grant, and
//! sees no more of them, and the keys it adds sign in at most to write; a user shows
//! itself, and adds and removes its own keys with the proof of another; a token narrowed
//! for a program reaches none of it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::keys::{TestKey, login_message};
use common::signin::{
    add, add_key, challenge, failure, grant, list, remove_key, remove_key_with, show, sign_in,
};
use common::{Running, folder_with, run};
use urd_auth::{Call, Narrowing, Op, Repos, Rights, Target, Token, Verifier};
use urd_engine::TransportKind;
use urd_env::{Env as _, RealEnv};
use urd_rpc::RemoteClient;
use urdd::users::{self, Access};
use urdd::{Config, folder, tokens};

fn scope(repos: &[&str]) -> BTreeSet<String> {
    repos.iter().map(|repo| (*repo).to_owned()).collect()
}

fn one(repo: &str) -> Repos {
    Repos::One(repo.to_owned())
}

/// A token of `user`, signed by the folder `dir`'s key, with `grants` and the users right
/// of `managed`.
async fn token(
    dir: &std::path::Path,
    user: &str,
    grants: &[(Repos, Op)],
    managed: &[Repos],
) -> Token {
    let env = RealEnv::new();
    folder::read_key(&env, dir)
        .await
        .unwrap()
        .mint_rights(
            &env,
            &Rights {
                user: user.to_owned(),
                grants: grants.to_vec(),
                users: managed.to_vec(),
                mint: vec![],
                manage: Vec::new(),
                create: false,
                by: None,
                expires: env.now() + Duration::from_hours(1),
            },
        )
        .unwrap()
}

fn with(running: &Running, token: &Token) -> RemoteClient {
    running.bare_client("mono").with_token(token)
}

fn kind<T: std::fmt::Debug>(result: Result<T, urd_engine::Error>) -> TransportKind {
    failure(result).0
}

/// The proof that `user` holds `key`: a challenge of the server, signed by it.
async fn proof(running: &Running, user: &str, key: &TestKey) -> (Vec<u8>, String) {
    let given = challenge(&running.bare_client("mono"), user, &key.line())
        .await
        .unwrap();
    let signature = key.sign(
        "urd-login",
        &login_message(&given.address, user, &given.challenge),
    );
    (given.challenge, signature)
}

/// Whether the token `token` of the server of `dir` allows `op` on `target`, and the
/// repositories of its users right.
async fn allowed(
    dir: &std::path::Path,
    token: &str,
    target: Target<'_>,
    op: Op,
) -> (bool, Vec<Repos>) {
    let env = RealEnv::new();
    let roster = urdd::roster::Roster::load(&env, dir).await.unwrap();
    let registry = urdd::registry::Registry::load(&env, dir).await.unwrap();
    let verifier = Verifier::new(tokens::public_key(&env, dir).await.unwrap()).with_people(roster);
    let mut id = String::new();
    let target = common::found(&registry, target, &mut id);
    let allows = verifier
        .check(token, &Call { target, op }, env.now())
        .is_ok();
    let (_, managed) = verifier.users_of(token, env.now()).unwrap();
    (allows, managed)
}

/// A served folder with the repositories `mono` and `docs`.
async fn served() -> (common::Scratch, std::path::PathBuf, Running) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono", "docs"]).await;
    let running = Running::start_known(&dir).await;
    (scratch, dir, running)
}

#[test]
fn an_admin_makes_users_adds_and_removes_keys_and_grants() {
    run(async {
        let (_scratch, _dir, running) = served().await;
        let admin = running.client("mono");
        let made = add(&admin, "ada").await.unwrap();
        assert_eq!(made.name, "ada");
        assert!(made.keys.is_empty() && made.grants.is_empty());
        assert_eq!(kind(add(&admin, "ada").await), TransportKind::Rejected);
        let key = TestKey::new(1, "ada@laptop");
        let added = add_key(&admin, "ada", &key.line(), None).await.unwrap();
        assert_eq!(added.fingerprint, key.fingerprint());
        assert_eq!(added.scope, ["*"]);
        assert_eq!(added.max_op, "");
        assert_eq!(added.added_by, "test");
        assert_eq!(added.public_key, key.line());
        grant(&admin, "ada", "mono", "admin").await.unwrap();
        let ada = grant(&admin, "ada", "*", "users").await.unwrap();
        assert_eq!(ada.grants.len(), 1);
        assert_eq!(
            (ada.grants[0].repo.as_str(), ada.grants[0].op.as_str()),
            ("mono", "admin")
        );
        assert_eq!(ada.users, ["*"]);
        assert_eq!(show(&admin, "ada").await.unwrap(), ada);
        add(&admin, "bob").await.unwrap();
        assert_eq!(list(&admin).await.unwrap(), ["ada", "bob"]);
        remove_key(&admin, "ada", &key.fingerprint()).await.unwrap();
        assert_eq!(show(&admin, "ada").await.unwrap().keys, []);
        assert_eq!(
            kind(remove_key(&admin, "ada", &key.fingerprint()).await),
            TransportKind::NoRepository
        );
        assert_eq!(
            kind(show(&admin, "carol").await),
            TransportKind::NoRepository
        );
        assert_eq!(
            kind(grant(&admin, "ada", "mono", "everything").await),
            TransportKind::Rejected
        );
        // No token, no call.
        let anonymous = running.bare_client("mono");
        assert_eq!(kind(list(&anonymous).await), TransportKind::Unauthenticated);
    });
}

#[test]
fn the_users_right_manages_within_its_repositories_and_never_more_than_writing() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let admin = running.client("mono");
        // ada administers mono: no holder of the users right of mono manages her.
        add(&admin, "ada").await.unwrap();
        grant(&admin, "ada", "mono", "admin").await.unwrap();
        let ada_key = TestKey::new(1, "ada");
        add_key(&admin, "ada", &ada_key.line(), None).await.unwrap();
        // bob reads docs and mono.
        add(&admin, "bob").await.unwrap();
        grant(&admin, "bob", "docs", "read").await.unwrap();
        grant(&admin, "bob", "mono", "read").await.unwrap();
        let bob_key = TestKey::new(2, "bob");
        add_key(&admin, "bob", &bob_key.line(), None).await.unwrap();

        let lead = with(&running, &token(&dir, "lead", &[], &[one("mono")]).await);
        // Makes users, and lists them all.
        add(&lead, "carol").await.unwrap();
        assert_eq!(list(&lead).await.unwrap(), ["ada", "bob", "carol"]);
        // Grants read and write within mono, and takes them away.
        grant(&lead, "carol", "mono", "write").await.unwrap();
        grant(&lead, "bob", "mono", "write").await.unwrap();
        grant(&lead, "bob", "mono", "none").await.unwrap();
        grant(&lead, "bob", "mono", "read").await.unwrap();
        for (repo, op) in [
            ("mono", "admin"),
            ("mono", "users"),
            ("docs", "read"),
            ("*", "read"),
        ] {
            assert_eq!(
                kind(grant(&lead, "carol", repo, op).await),
                TransportKind::Denied,
                "{repo} {op}"
            );
        }
        // Its keys have its scope.
        let carol_key = TestKey::new(3, "carol");
        let added = add_key(&lead, "carol", &carol_key.line(), None)
            .await
            .unwrap();
        assert_eq!(added.scope, ["mono"]);
        assert_eq!(added.max_op, "write");
        assert_eq!(added.added_by, "lead");
        let carol = users::read(&env, &dir, &users::UserName::new("carol").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(carol.keys[0].scope, scope(&["mono"]));
        // Sees of bob what is within mono alone: neither docs nor his key of every
        // repository.
        let bob = show(&lead, "bob").await.unwrap();
        assert_eq!(bob.grants.len(), 1);
        assert_eq!(bob.grants[0].repo, "mono");
        assert_eq!(bob.keys, []);
        // Removes only the keys within its scope.
        assert_eq!(
            kind(remove_key(&lead, "bob", &bob_key.fingerprint()).await),
            TransportKind::NoRepository
        );
        remove_key(&lead, "carol", &carol_key.fingerprint())
            .await
            .unwrap();
        // Manages no admin of its repositories: no key, no grant, no removal.
        let mine = TestKey::new(4, "lead's own");
        assert_eq!(
            kind(add_key(&lead, "ada", &mine.line(), None).await),
            TransportKind::Denied
        );
        assert_eq!(
            kind(grant(&lead, "ada", "mono", "read").await),
            TransportKind::Denied
        );
        assert_eq!(
            kind(remove_key(&lead, "ada", &ada_key.fingerprint()).await),
            TransportKind::Denied
        );
        // Nor a holder of the users right.
        users::grant(&env, &dir, "carol", "mono", Access::Users, "urdd")
            .await
            .unwrap();
        assert_eq!(
            kind(grant(&lead, "carol", "mono", "read").await),
            TransportKind::Denied
        );
        // A token narrowed to reads holds no users right.
        let narrowed = token(&dir, "lead", &[], &[one("mono")])
            .await
            .narrow(&env, &[Narrowing::AtMost(Op::Read)])
            .unwrap();
        assert_eq!(
            kind(list(&with(&running, &narrowed)).await),
            TransportKind::Denied
        );
    });
}

#[test]
fn a_user_shows_itself_and_adds_its_own_keys_with_a_proof() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let admin = running.client("mono");
        add(&admin, "ada").await.unwrap();
        grant(&admin, "ada", "mono", "write").await.unwrap();
        add(&admin, "bob").await.unwrap();
        let laptop = TestKey::new(1, "ada@laptop");
        users::add_key(
            &env,
            &dir,
            "ada",
            &laptop.line(),
            scope(&["mono"]),
            None,
            "urdd",
        )
        .await
        .unwrap();
        let bob_key = TestKey::new(2, "bob");
        add_key(&admin, "bob", &bob_key.line(), None).await.unwrap();
        let signed = sign_in(&running.bare_client("mono"), "ada", &laptop)
            .await
            .unwrap();
        let ada = with(&running, &signed.token.parse().unwrap());
        let me = show(&ada, "").await.unwrap();
        assert_eq!(me.name, "ada");
        assert_eq!(me.keys.len(), 1);
        assert_eq!(kind(show(&ada, "bob").await), TransportKind::Denied);
        assert_eq!(kind(list(&ada).await), TransportKind::Denied);
        assert_eq!(kind(add(&ada, "eve").await), TransportKind::Denied);
        assert_eq!(
            kind(grant(&ada, "ada", "mono", "admin").await),
            TransportKind::Denied
        );
        assert_eq!(
            kind(remove_key(&ada, "ada", &laptop.fingerprint()).await),
            TransportKind::Denied
        );

        // A new key needs the proof of one she holds, and takes its scope.
        let phone = TestKey::new(5, "ada@phone");
        assert_eq!(
            kind(add_key(&ada, "", &phone.line(), None).await),
            TransportKind::Denied
        );
        let proof = |key: &TestKey, user: &str| {
            let client = running.bare_client("mono");
            let (key_line, user) = (key.line(), user.to_owned());
            async move {
                let given = challenge(&client, &user, &key_line).await.unwrap();
                (given.challenge.clone(), given.address.clone())
            }
        };
        let (bytes, address) = proof(&laptop, "ada").await;
        let signature = laptop.sign("urd-login", &login_message(&address, "ada", &bytes));
        let added = add_key(
            &ada,
            "",
            &phone.line(),
            Some((bytes.clone(), signature.clone())),
        )
        .await
        .unwrap();
        assert_eq!(added.scope, ["mono"]);
        assert_eq!(added.added_by, "ada");
        // A proof serves once.
        let tablet = TestKey::new(6, "ada@tablet");
        assert_eq!(
            kind(add_key(&ada, "", &tablet.line(), Some((bytes, signature))).await),
            TransportKind::Unauthenticated
        );
        // The proof of a key she does not hold proves nothing, nor one of bob's.
        for (key, user) in [(&tablet, "ada"), (&bob_key, "bob")] {
            let (bytes, address) = proof(key, user).await;
            let signature = key.sign("urd-login", &login_message(&address, user, &bytes));
            assert_eq!(
                kind(add_key(&ada, "", &tablet.line(), Some((bytes, signature))).await),
                TransportKind::Unauthenticated
            );
        }
        // Nor to bob's user.
        let (bytes, address) = proof(&laptop, "ada").await;
        let signature = laptop.sign("urd-login", &login_message(&address, "ada", &bytes));
        assert_eq!(
            kind(add_key(&ada, "bob", &tablet.line(), Some((bytes, signature))).await),
            TransportKind::Denied
        );
        assert_eq!(show(&ada, "").await.unwrap().keys.len(), 2);

        // A token narrowed for a program reaches none of it.
        let token: Token = signed.token.parse().unwrap();
        for narrowing in [
            Narrowing::AtMost(Op::Write),
            Narrowing::Repo("mono".to_owned()),
        ] {
            let narrowed = token.narrow(&env, &[narrowing]).unwrap();
            assert_eq!(
                kind(show(&with(&running, &narrowed), "").await),
                TransportKind::Denied
            );
        }
    });
}

#[test]
fn a_key_the_users_right_adds_never_signs_in_above_writing() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let env = RealEnv::new();
        let admin = running.client("mono");
        add(&admin, "carol").await.unwrap();
        grant(&admin, "carol", "mono", "write").await.unwrap();
        // A holder of the users right of mono adds a key to carol: it reaches mono, and
        // writes at most.
        let lead = with(&running, &token(&dir, "lead", &[], &[one("mono")]).await);
        let leads = TestKey::new(3, "added by lead");
        let added = add_key(&lead, "carol", &leads.line(), None).await.unwrap();
        assert_eq!(
            (added.scope, added.max_op),
            (vec!["mono".to_owned()], "write".to_owned())
        );
        let carol = users::read(&env, &dir, &users::UserName::new("carol").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(carol.keys[0].max_op, Some(Op::Write));
        // An admin's key has no cap.
        let admins = TestKey::new(4, "added by an admin");
        let added = add_key(&admin, "carol", &admins.line(), None)
            .await
            .unwrap();
        assert_eq!(
            (added.scope, added.max_op),
            (vec!["*".to_owned()], String::new())
        );

        // carol becomes an admin of every repository, with the users right of every one.
        grant(&admin, "carol", "*", "admin").await.unwrap();
        grant(&admin, "carol", "*", "users").await.unwrap();
        let client = running.bare_client("mono");
        // The key of the users right still writes mono at most, and manages no one.
        let capped = sign_in(&client, "carol", &leads).await.unwrap().token;
        assert_eq!(
            allowed(&dir, &capped, Target::Repo("mono"), Op::Write).await,
            (true, vec![])
        );
        assert!(
            !allowed(&dir, &capped, Target::Repo("mono"), Op::Admin)
                .await
                .0
        );
        assert!(!allowed(&dir, &capped, Target::Server, Op::Admin).await.0);
        let carol_capped = with(&running, &capped.parse().unwrap());
        assert_eq!(kind(list(&carol_capped).await), TransportKind::Denied);
        // The admin's key signs in as the admin she is now.
        let full = sign_in(&client, "carol", &admins).await.unwrap().token;
        assert_eq!(
            allowed(&dir, &full, Target::Server, Op::Admin).await,
            (true, vec![Repos::All])
        );

        // A key added with the proof of the capped key is capped as it is, with its scope.
        let phone = TestKey::new(5, "carol@phone");
        let shown = proof(&running, "carol", &leads).await;
        let added = add_key(&carol_capped, "", &phone.line(), Some(shown))
            .await
            .unwrap();
        assert_eq!(
            (added.scope, added.max_op),
            (vec!["mono".to_owned()], "write".to_owned())
        );
        let token = sign_in(&client, "carol", &phone).await.unwrap().token;
        assert_eq!(
            allowed(&dir, &token, Target::Repo("mono"), Op::Write).await,
            (true, vec![])
        );
        assert!(
            !allowed(&dir, &token, Target::Repo("mono"), Op::Admin)
                .await
                .0
        );
        // One added with the proof of the admin's key has no cap.
        let desk = TestKey::new(6, "carol@desk");
        let shown = proof(&running, "carol", &admins).await;
        let added = add_key(&carol_capped, "", &desk.line(), Some(shown))
            .await
            .unwrap();
        assert_eq!(
            (added.scope, added.max_op),
            (vec!["*".to_owned()], String::new())
        );
        let token = sign_in(&client, "carol", &desk).await.unwrap().token;
        assert!(allowed(&dir, &token, Target::Server, Op::Admin).await.0);
    });
}

#[test]
fn a_user_removes_a_key_of_its_own_with_the_proof_of_another_that_reaches_as_far() {
    run(async {
        let (_scratch, dir, running) = served().await;
        let admin = running.client("mono");
        add(&admin, "ada").await.unwrap();
        grant(&admin, "ada", "mono", "write").await.unwrap();
        add(&admin, "bob").await.unwrap();
        let (laptop, phone) = (TestKey::new(1, "ada@laptop"), TestKey::new(2, "ada@phone"));
        let bob_key = TestKey::new(3, "bob");
        add_key(&admin, "ada", &laptop.line(), None).await.unwrap();
        add_key(&admin, "ada", &phone.line(), None).await.unwrap();
        add_key(&admin, "bob", &bob_key.line(), None).await.unwrap();
        // The laptop is lost: ada signs in with her phone.
        let client = running.bare_client("mono");
        let signed = sign_in(&client, "ada", &phone).await.unwrap();
        let ada = with(&running, &signed.token.parse().unwrap());
        // Without a proof, she removes nothing.
        assert_eq!(
            kind(remove_key_with(&ada, "", &laptop.fingerprint(), None).await),
            TransportKind::Denied
        );
        // Nor with the proof of the key removed.
        let shown = proof(&running, "ada", &phone).await;
        assert_eq!(
            kind(remove_key_with(&ada, "", &phone.fingerprint(), Some(shown)).await),
            TransportKind::Denied
        );
        // Nor a key of another user.
        let shown = proof(&running, "ada", &phone).await;
        assert_eq!(
            kind(remove_key_with(&ada, "bob", &bob_key.fingerprint(), Some(shown)).await),
            TransportKind::Denied
        );
        // Nor with the proof of a key of another user.
        let shown = proof(&running, "bob", &bob_key).await;
        assert_eq!(
            kind(remove_key_with(&ada, "", &laptop.fingerprint(), Some(shown)).await),
            TransportKind::Unauthenticated
        );
        // With the proof of her phone, she removes the laptop, which signs in no more.
        let shown = proof(&running, "ada", &phone).await;
        remove_key_with(&ada, "", &laptop.fingerprint(), Some(shown.clone()))
            .await
            .unwrap();
        let keys = show(&ada, "").await.unwrap().keys;
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].fingerprint, phone.fingerprint());
        assert_eq!(
            kind(sign_in(&client, "ada", &laptop).await),
            TransportKind::Unauthenticated
        );
        // A proof serves once.
        let tablet = TestKey::new(4, "ada@tablet");
        add_key(&admin, "ada", &tablet.line(), None).await.unwrap();
        assert_eq!(
            kind(remove_key_with(&ada, "", &tablet.fingerprint(), Some(shown)).await),
            TransportKind::Unauthenticated
        );
        // A key she does not hold is not found.
        let shown = proof(&running, "ada", &phone).await;
        assert_eq!(
            kind(remove_key_with(&ada, "", &laptop.fingerprint(), Some(shown)).await),
            TransportKind::NoRepository
        );

        // A key of a narrower reach removes no key that reaches further: neither a key of
        // the users right one of the admin, nor a key of one repository one of every one.
        let lead = with(&running, &token(&dir, "lead", &[], &[one("mono")]).await);
        let narrow = TestKey::new(5, "added by lead");
        add_key(&lead, "ada", &narrow.line(), None).await.unwrap();
        let shown = proof(&running, "ada", &narrow).await;
        assert_eq!(
            kind(remove_key_with(&ada, "", &tablet.fingerprint(), Some(shown)).await),
            TransportKind::Denied
        );
        // The wider removes the narrower.
        let shown = proof(&running, "ada", &phone).await;
        remove_key_with(&ada, "", &narrow.fingerprint(), Some(shown))
            .await
            .unwrap();
        // And of two keys of the same reach, each removes the other.
        let shown = proof(&running, "ada", &tablet).await;
        remove_key_with(&ada, "", &phone.fingerprint(), Some(shown))
            .await
            .unwrap();
        // The token of the phone is refused from the next call.
        assert_eq!(kind(show(&ada, "").await), TransportKind::Unauthenticated);
        let signed = sign_in(&client, "ada", &tablet).await.unwrap();
        let ada = with(&running, &signed.token.parse().unwrap());
        let keys = show(&ada, "").await.unwrap().keys;
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].fingerprint, tablet.fingerprint());
    });
}
