//! Tokens of a user's rights, as a sign-in mints them: an operation per repository, the
//! right to manage the users of some repositories, and the account of the token's own user.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biscuit_auth::builder::{fact, string};
use biscuit_auth::{BlockBuilder, UnverifiedBiscuit};
use urd_auth::{
    Call, Grant, Narrowing, Op, Refusal, Repos, Revoked, Rights, RootKey, Target, Token,
    TokenError, Verifier,
};
use urd_env::RealEnv;

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

fn one(name: &str) -> Repos {
    Repos::One(name.to_owned())
}

fn rights(grants: &[(Repos, Op)], users: &[Repos]) -> Rights {
    Rights {
        user: "ada".to_owned(),
        grants: grants.to_vec(),
        users: users.to_vec(),
        mint: vec![],
        manage: Vec::new(),
        create: false,
        by: None,
        expires: now() + Duration::from_hours(8),
    }
}

/// A key, the checker of its tokens, and a token of `rights`.
fn setup(rights: &Rights) -> (RootKey, Verifier, Token) {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let token = key.mint_rights(&env, rights).unwrap();
    (key, verifier, token)
}

fn allows(verifier: &Verifier, token: &str, repo: &str, op: Op) -> bool {
    let call = Call {
        target: Target::Repo(repo),
        op,
    };
    match verifier.check(token, &call, now()) {
        Ok(caller) => {
            assert_eq!(caller.user, "ada");
            true
        }
        Err(Refusal::Denied(_)) => false,
        Err(other) => panic!("{repo} {op}: {other:?}"),
    }
}

fn server_admin(verifier: &Verifier, token: &str) -> Result<urd_auth::Caller, Refusal> {
    verifier.check(
        token,
        &Call {
            target: Target::Server,
            op: Op::Admin,
        },
        now(),
    )
}

#[test]
fn a_token_of_rights_gives_each_repository_its_own_operation() {
    let (_, verifier, token) = setup(&rights(
        &[(one("mono"), Op::Write), (one("docs"), Op::Read)],
        &[],
    ));
    let token = token.as_str();
    assert!(allows(&verifier, token, "mono", Op::Read));
    assert!(allows(&verifier, token, "mono", Op::Write));
    assert!(!allows(&verifier, token, "mono", Op::Admin));
    assert!(allows(&verifier, token, "docs", Op::Read));
    assert!(!allows(&verifier, token, "docs", Op::Write));
    for op in Op::ALL {
        assert!(!allows(&verifier, token, "other", op));
    }
    assert!(matches!(
        server_admin(&verifier, token),
        Err(Refusal::Denied(_))
    ));
}

#[test]
fn a_right_on_every_repository_reaches_each_and_the_most_of_two_holds() {
    let (_, verifier, token) = setup(&rights(
        &[(Repos::All, Op::Read), (one("mono"), Op::Admin)],
        &[],
    ));
    let token = token.as_str();
    for repo in ["mono", "docs", "team/web"] {
        assert!(allows(&verifier, token, repo, Op::Read));
    }
    assert!(allows(&verifier, token, "mono", Op::Admin));
    assert!(!allows(&verifier, token, "docs", Op::Write));
    // Admin of every repository reaches the server's own services.
    let (_, verifier, token) = setup(&rights(&[(Repos::All, Op::Admin)], &[]));
    server_admin(&verifier, token.as_str()).unwrap();
    // A token of no right still names its user, and allows no call.
    let (_, verifier, token) = setup(&rights(&[], &[]));
    for op in Op::ALL {
        assert!(!allows(&verifier, token.as_str(), "mono", op));
    }
}

#[test]
fn the_users_right_is_its_own_and_gives_no_access() {
    let (_, verifier, token) = setup(&rights(&[(one("docs"), Op::Read)], &[one("mono")]));
    let token = token.as_str();
    let (caller, scope) = verifier.users_of(token, now()).unwrap();
    assert_eq!(caller.user, "ada");
    assert_eq!(scope, [one("mono")]);
    verifier
        .check_users(token, Target::Repo("mono"), now())
        .unwrap();
    for target in [Target::Repo("docs"), Target::Repo("other"), Target::Server] {
        let checked = verifier.check_users(token, target, now());
        assert!(
            matches!(checked, Err(Refusal::Denied(_))),
            "{target:?}: {checked:?}"
        );
    }
    // It reads, writes and administers nothing.
    for op in Op::ALL {
        assert!(!allows(&verifier, token, "mono", op));
    }
    // An admin, of one repository or of every one, holds no users right.
    for repos in [one("mono"), Repos::All] {
        let (_, verifier, token) = setup(&rights(&[(repos.clone(), Op::Admin)], &[]));
        let token = token.as_str();
        assert_eq!(verifier.users_of(token, now()).unwrap().1, []);
        let checked = verifier.check_users(token, Target::Repo("mono"), now());
        assert!(
            matches!(checked, Err(Refusal::Denied(_))),
            "{repos}: {checked:?}"
        );
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Verifier::new(key.public());
        let old = key
            .mint(
                &env,
                &Grant {
                    user: "root".to_owned(),
                    repos,
                    op: Op::Admin,
                    expires: now() + Duration::from_hours(1),
                },
            )
            .unwrap();
        assert_eq!(verifier.users_of(old.as_str(), now()).unwrap().1, []);
    }
}

#[test]
fn the_users_right_of_every_repository_covers_each() {
    let (_, verifier, token) = setup(&rights(&[], &[Repos::All]));
    let token = token.as_str();
    assert_eq!(verifier.users_of(token, now()).unwrap().1, [Repos::All]);
    for repo in ["mono", "docs"] {
        verifier
            .check_users(token, Target::Repo(repo), now())
            .unwrap();
    }
    verifier.check_users(token, Target::Server, now()).unwrap();
}

#[test]
fn a_holder_narrows_the_users_right_and_never_widens_it() {
    let env = RealEnv::new();
    let (_, verifier, token) = setup(&rights(&[], &[one("mono"), one("docs")]));
    let scope = |token: &Token| verifier.users_of(token.as_str(), now()).unwrap().1;
    // In the order of their names.
    assert_eq!(scope(&token), [one("docs"), one("mono")]);
    let to_mono = token
        .narrow(&env, &[Narrowing::Repo("mono".to_owned())])
        .unwrap();
    assert_eq!(scope(&to_mono), [one("mono")]);
    // The users right is past what a token that writes allows.
    let writes = token.narrow(&env, &[Narrowing::AtMost(Op::Write)]).unwrap();
    assert_eq!(scope(&writes), []);
    let checked = verifier.check_users(writes.as_str(), Target::Repo("mono"), now());
    assert!(matches!(checked, Err(Refusal::Denied(_))), "{checked:?}");
    let admin = token.narrow(&env, &[Narrowing::AtMost(Op::Admin)]).unwrap();
    assert_eq!(scope(&admin), [one("docs"), one("mono")]);
    // Out of time, it is unauthenticated.
    let short = token
        .narrow(&env, &[Narrowing::Until(now() - Duration::from_secs(1))])
        .unwrap();
    let checked = verifier.users_of(short.as_str(), now());
    assert!(
        matches!(checked, Err(Refusal::Unauthenticated(_))),
        "{checked:?}"
    );
    // Facts a holder adds grant nothing.
    let block = BlockBuilder::new()
        .fact(fact("users", &[string("*")]))
        .unwrap()
        .fact(fact("right", &[string("*"), string("admin")]))
        .unwrap();
    let forged = UnverifiedBiscuit::from_base64(token.as_str())
        .unwrap()
        .append(block)
        .unwrap()
        .to_base64()
        .unwrap();
    assert_eq!(
        verifier.users_of(&forged, now()).unwrap().1,
        [one("docs"), one("mono")]
    );
    assert!(!allows(&verifier, &forged, "mono", Op::Read));
    assert!(matches!(
        server_admin(&verifier, &forged),
        Err(Refusal::Denied(_))
    ));
}

#[test]
fn a_token_reaches_its_own_account_unless_narrowed_to_calls() {
    let env = RealEnv::new();
    let (key, verifier, token) = setup(&rights(&[(one("mono"), Op::Read)], &[]));
    let caller = verifier.check_account(token.as_str(), now()).unwrap();
    assert_eq!(caller.user, "ada");
    assert_eq!(caller.token, token.ids().unwrap()[0]);
    // A token minted by hand reaches it too.
    let old = key
        .mint(
            &env,
            &Grant {
                user: "bob".to_owned(),
                repos: one("mono"),
                op: Op::Read,
                expires: now() + Duration::from_hours(1),
            },
        )
        .unwrap();
    assert_eq!(
        verifier.check_account(old.as_str(), now()).unwrap().user,
        "bob"
    );
    // A token narrowed to an operation or a repository, as one given to a program, does not.
    for narrowing in [
        Narrowing::AtMost(Op::Write),
        Narrowing::AtMost(Op::Read),
        Narrowing::Repo("mono".to_owned()),
    ] {
        let narrowed = token
            .narrow(&env, std::slice::from_ref(&narrowing))
            .unwrap();
        let checked = verifier.check_account(narrowed.as_str(), now());
        assert!(
            matches!(checked, Err(Refusal::Denied(_))),
            "{narrowing:?}: {checked:?}"
        );
    }
    let shorter = token
        .narrow(&env, &[Narrowing::Until(now() + Duration::from_mins(1))])
        .unwrap();
    verifier.check_account(shorter.as_str(), now()).unwrap();
    // Expired, revoked, or not a token: unauthenticated.
    let late = now() + Duration::from_hours(9);
    assert!(matches!(
        verifier.check_account(token.as_str(), late),
        Err(Refusal::Unauthenticated(_))
    ));
    assert!(matches!(
        verifier.check_account("garbage", now()),
        Err(Refusal::Unauthenticated(_))
    ));
    verifier.revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
    assert!(matches!(
        verifier.check_account(token.as_str(), now()),
        Err(Refusal::Unauthenticated(_))
    ));
}

#[test]
fn a_mint_of_rights_refuses_what_a_token_cannot_hold() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let invalid = |rights: &Rights| {
        matches!(
            key.mint_rights(&env, rights),
            Err(TokenError::Invalid { .. })
        )
    };
    let mut nobody = rights(&[], &[]);
    nobody.user = String::new();
    assert!(invalid(&nobody));
    for bad in [one(""), one("*")] {
        assert!(invalid(&rights(&[(bad.clone(), Op::Read)], &[])), "{bad:?}");
        assert!(invalid(&rights(&[], std::slice::from_ref(&bad))), "{bad:?}");
    }
    let mut before = rights(&[], &[]);
    before.expires = UNIX_EPOCH - Duration::from_secs(1);
    assert!(invalid(&before));
}
