//! The rights of a person's token at each call, tested whole: for every user of a small
//! world, and every key a sign-in may use or every mint, what the checker allows through
//! the roster, against a model written apart from the rule's words; the same token
//! following each change of its user; and a user or a key gone refused.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_auth::ssh::{Key, KeyLine};
use urd_auth::{Call, MintedBy, Op, Person, Refusal, Repos, RootKey, Target, Token, Verifier, Via};
use urd_env::RealEnv;

use super::Roster;
use crate::users::{Access, User, UserKey, UserName};

/// The repositories of the world: the user's grants name `a` and `*`.
const REPOS: [&str; 2] = ["a", "b"];

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

/// The SSH key of the seed `seed`.
fn key(seed: u8) -> Key {
    let public = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]).verifying_key();
    let mut blob = Vec::new();
    for part in [&b"ssh-ed25519"[..], public.as_bytes()] {
        blob.extend(u32::try_from(part.len()).unwrap().to_be_bytes());
        blob.extend(part);
    }
    Key::from_blob(&blob).unwrap()
}

/// Every key of the world, with its scope and its cap: the scope of every repository, of
/// `a` or of `b`, with no cap, or the cap `read` or `write`.
fn keys() -> Vec<UserKey> {
    let mut keys = Vec::new();
    for scope in [&["*"][..], &["a"], &["b"]] {
        for cap in [None, Some(Op::Read), Some(Op::Write)] {
            keys.push(UserKey {
                line: KeyLine {
                    key: key(u8::try_from(keys.len()).unwrap() + 1),
                    comment: String::new(),
                },
                scope: scope.iter().map(|repo| (*repo).to_owned()).collect(),
                max_op: cap,
                added_by: "urdd".to_owned(),
                added: 0,
            });
        }
    }
    keys
}

/// Every user of the world, each holding every key of `keys`: a grant or none on `*` and
/// on `a`, and the users right of none, of `a`, or of `*`.
fn users(keys: &[UserKey]) -> Vec<User> {
    let ops = [None, Some(Op::Read), Some(Op::Write), Some(Op::Admin)];
    let mut users = Vec::new();
    for every in ops {
        for a in ops {
            for managed in [&[][..], &["a"], &["*"]] {
                let mut user = User::new(UserName::new("bob").unwrap());
                for (repo, op) in [("*", every), ("a", a)] {
                    if let Some(op) = op {
                        user.set(repo, Access::Op(op)).unwrap();
                    }
                }
                for repo in managed {
                    user.set(repo, Access::Users).unwrap();
                }
                for key in keys {
                    user.add_key(key.clone()).unwrap();
                }
                users.push(user);
            }
        }
    }
    users
}

/// What a call needs, of a repository or of the server (`*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    Op(Op),
    Users,
}

/// The most `user` holds on `repo`, a repository's name or `*` for the server: from the
/// rule's words, the larger of its grant there and its grant of every repository; on the
/// server, its grant of every repository alone.
fn granted(user: &User, repo: &str) -> Option<Op> {
    let every = user.grants.get("*").copied();
    if repo == "*" {
        return every;
    }
    user.grants.get(repo).copied().max(every)
}

/// The model of a sign-in with `key`: whether its token allows `need` of `repo`, as the
/// user stands. The key's scope reaches the repository, or the server only if it is `*`;
/// the grant is lowered to the cap; and the users right is the user's there only if the key
/// is capped at `admin`, or not at all.
fn signed_in(user: &User, key: &UserKey, repo: &str, need: Need) -> bool {
    let every = key.scope.contains("*");
    if !every && !key.scope.contains(repo) {
        return false;
    }
    match need {
        Need::Op(op) => granted(user, repo).is_some_and(|held| held.min(key.cap()).allows(op)),
        Need::Users => {
            key.cap() == Op::Admin
                && (user.users.contains("*") || (repo != "*" && user.users.contains(repo)))
        }
    }
}

/// The model of a mint asked for `asked` and `op`: whether its token allows `need` of
/// `repo`. Only a repository asked, the grant lowered to the operation asked, never the
/// users right.
fn minted(user: &User, asked: &BTreeSet<String>, op: Op, repo: &str, need: Need) -> bool {
    match need {
        Need::Op(needed) => {
            asked.contains(repo)
                && granted(user, repo).is_some_and(|held| held.min(op).allows(needed))
        }
        Need::Users => false,
    }
}

/// Whether the checker allows `token` to make a call that needs `need` of `repo`; panics
/// on a token that is not good.
fn allows(verifier: &Verifier, token: &Token, repo: &str, need: Need) -> bool {
    let target = if repo == "*" {
        Target::Server
    } else {
        Target::Repo(repo)
    };
    let checked = match need {
        Need::Op(op) => verifier.check(token.as_str(), &Call { target, op }, now()),
        Need::Users => verifier.check_users(token.as_str(), target, now()),
    };
    match checked {
        Ok(caller) => {
            assert_eq!(caller.user, "bob");
            true
        }
        Err(Refusal::Denied(_)) => false,
        Err(refusal @ Refusal::Unauthenticated(_)) => panic!("{repo} {need:?}: {refusal:?}"),
    }
}

/// Every call the world checks: each operation and the users right, of each repository
/// and of the server.
fn calls() -> Vec<(&'static str, Need)> {
    let mut calls = Vec::new();
    for repo in REPOS.iter().chain(&["*"]) {
        for need in Op::ALL.map(Need::Op).into_iter().chain([Need::Users]) {
            calls.push((*repo, need));
        }
    }
    calls
}

/// A key of tokens, the roster, and its checker.
fn world() -> (RootKey, Arc<Roster>, Verifier) {
    let key = RootKey::generate(&RealEnv::new()).unwrap();
    let roster = Arc::new(Roster::default());
    let verifier = Verifier::new(key.public()).with_people(Arc::clone(&roster) as _);
    (key, roster, verifier)
}

/// The token of `person`, of bob, signed by `key`.
fn token(key: &RootKey, via: Via, by: Option<MintedBy>) -> Token {
    let person = Person {
        user: "bob".to_owned(),
        via,
        by,
        expires: now() + Duration::from_hours(1),
    };
    key.mint_person(&RealEnv::new(), &person).unwrap()
}

#[test]
fn a_sign_in_allows_at_each_call_what_the_model_gives_in_every_case_of_the_world() {
    let (root, roster, verifier) = world();
    let keys = keys();
    let tokens: Vec<Token> = keys
        .iter()
        .map(|key| token(&root, Via::Key(key.line.key.fingerprint()), None))
        .collect();
    let mut cases = 0;
    // The same tokens, through every change of their user.
    for user in users(&keys) {
        roster.wrote(&user, Vec::new());
        for (key, token) in keys.iter().zip(&tokens) {
            for (repo, need) in calls() {
                assert_eq!(
                    allows(&verifier, token, repo, need),
                    signed_in(&user, key, repo, need),
                    "{:?} {:?} {:?} | {:?} {:?} | {repo} {need:?}",
                    user.grants,
                    user.users,
                    key.scope,
                    key.max_op,
                    key.line.key.fingerprint(),
                );
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 48 * 9 * 12);
}

#[test]
fn a_minted_token_allows_at_each_call_what_the_model_gives_in_every_case_of_the_world() {
    let (root, roster, verifier) = world();
    let by = MintedBy {
        token: "00ff".to_owned(),
        agent: None,
    };
    let mut mints = Vec::new();
    for asked in [&["a"][..], &["b"], &["a", "b"]] {
        let asked: BTreeSet<String> = asked.iter().map(|repo| (*repo).to_owned()).collect();
        for op in [Op::Read, Op::Write] {
            let via = Via::Asked {
                repos: asked.iter().map(|repo| Repos::One(repo.clone())).collect(),
                op,
            };
            mints.push((asked.clone(), op, token(&root, via, Some(by.clone()))));
        }
    }
    let mut cases = 0;
    for user in users(&[]) {
        roster.wrote(&user, Vec::new());
        for (asked, op, token) in &mints {
            for (repo, need) in calls() {
                assert_eq!(
                    allows(&verifier, token, repo, need),
                    minted(&user, asked, *op, repo, need),
                    "{:?} {:?} | {asked:?} {op} | {repo} {need:?}",
                    user.grants,
                    user.users,
                );
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 48 * 6 * 12);
}

#[test]
fn a_token_whose_user_or_key_is_gone_is_refused_at_the_next_call() {
    let (root, roster, verifier) = world();
    let keys = keys();
    let mut user = users(&keys).pop().unwrap();
    roster.wrote(&user, Vec::new());
    let first = token(&root, Via::Key(keys[0].line.key.fingerprint()), None);
    let read = Call {
        target: Target::Repo("a"),
        op: Op::Read,
    };
    verifier.check(first.as_str(), &read, now()).unwrap();
    let refused = |why: &str| match verifier.check(first.as_str(), &read, now()) {
        Err(Refusal::Unauthenticated(said)) => assert!(said.contains(why), "{said}"),
        other => panic!("{other:?}"),
    };
    // The key taken away.
    user.remove_key(&keys[0].line.key.fingerprint()).unwrap();
    roster.wrote(&user, Vec::new());
    refused(&keys[0].line.key.fingerprint());
    // A key it never held.
    let stranger = token(&root, Via::Key(key(200).fingerprint()), None);
    assert!(matches!(
        verifier.caller(stranger.as_str(), now()),
        Err(Refusal::Unauthenticated(_))
    ));
    // The user gone.
    roster.set("bob", None);
    refused("bob");
}
