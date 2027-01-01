//! The mint right, which a service acting for people holds (a forge): a right of its own on
//! named repositories, which no operation gives; and the tokens such a service has the
//! server mint for a person, which name the token that asked for them and die with it.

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
    Agent, Call, Grant, MintedBy, Narrowing, Op, Refusal, Repos, Revoked, Rights, RootKey, Target,
    Token, TokenError, Verifier,
};
use urd_env::RealEnv;

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

fn one(name: &str) -> Repos {
    Repos::One(name.to_owned())
}

/// The rights of `user`: `grants`, the users right of `users`, the mint right of `mint`.
fn rights(user: &str, grants: &[(Repos, Op)], users: &[Repos], mint: &[Repos]) -> Rights {
    Rights {
        user: user.to_owned(),
        grants: grants.to_vec(),
        users: users.to_vec(),
        mint: mint.to_vec(),
        manage: Vec::new(),
        create: false,
        by: None,
        expires: now() + Duration::from_hours(8),
    }
}

/// Whether `token` mints for `target`; panics on a token that is not good.
fn mints(verifier: &Verifier, token: &str, target: Target<'_>) -> bool {
    match verifier.check_mint(token, target, now()) {
        Ok(_) => true,
        Err(Refusal::Denied(why)) => {
            assert!(why.contains("mint"), "{why}");
            false
        }
        Err(other) => panic!("{target:?}: {other:?}"),
    }
}

fn allows(verifier: &Verifier, token: &str, target: Target<'_>, op: Op) -> bool {
    match verifier.check(token, &Call { target, op }, now()) {
        Ok(_) => true,
        Err(Refusal::Denied(_)) => false,
        Err(other) => panic!("{target:?} {op}: {other:?}"),
    }
}

#[test]
fn the_mint_right_is_its_own_covers_its_repositories_and_gives_no_access() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let forge = key
        .mint_rights(
            &env,
            &rights("forge", &[], &[], &[one("mono"), one("docs")]),
        )
        .unwrap();
    let forge = forge.as_str();
    assert!(mints(&verifier, forge, Target::Repo("mono")));
    assert!(mints(&verifier, forge, Target::Repo("docs")));
    assert!(!mints(&verifier, forge, Target::Repo("other")));
    assert!(!mints(&verifier, forge, Target::Server));
    let caller = verifier
        .check_mint(forge, Target::Repo("mono"), now())
        .unwrap();
    assert_eq!(caller.user, "forge");
    // It reads, writes, administers and manages nothing.
    for target in [Target::Repo("mono"), Target::Server] {
        for op in Op::ALL {
            assert!(!allows(&verifier, forge, target, op), "{target:?} {op}");
        }
        assert!(verifier.check_users(forge, target, now()).is_err());
    }
    assert_eq!(verifier.users_of(forge, now()).unwrap().1, []);
    // On every repository, it covers each, and the server.
    let every = key
        .mint_rights(&env, &rights("forge", &[], &[], &[Repos::All]))
        .unwrap();
    for target in [
        Target::Repo("mono"),
        Target::Repo("team/web"),
        Target::Server,
    ] {
        assert!(mints(&verifier, every.as_str(), target), "{target:?}");
    }
}

#[test]
fn no_operation_and_no_users_right_gives_the_mint_right() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let all = rights(
        "root",
        &[(Repos::All, Op::Admin), (one("mono"), Op::Admin)],
        &[Repos::All, one("mono")],
        &[],
    );
    let root = key.mint_rights(&env, &all).unwrap();
    let by_hand = key
        .mint(
            &env,
            &Grant {
                user: "root".to_owned(),
                repos: Repos::All,
                op: Op::Admin,
                expires: now() + Duration::from_hours(1),
            },
        )
        .unwrap();
    for token in [&root, &by_hand] {
        for target in [Target::Repo("mono"), Target::Server] {
            assert!(!mints(&verifier, token.as_str(), target), "{target:?}");
        }
    }
}

#[test]
fn a_holder_narrows_the_mint_right_and_never_widens_it() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let forge = key
        .mint_rights(&env, &rights("forge", &[], &[], &[Repos::All]))
        .unwrap();
    let to_mono = forge
        .narrow(&env, &[Narrowing::Repo("mono".to_owned())])
        .unwrap();
    assert!(mints(&verifier, to_mono.as_str(), Target::Repo("mono")));
    assert!(!mints(&verifier, to_mono.as_str(), Target::Repo("docs")));
    // The mint right is past what a token that writes allows, as the users right is.
    let writes = forge.narrow(&env, &[Narrowing::AtMost(Op::Write)]).unwrap();
    assert!(!mints(&verifier, writes.as_str(), Target::Repo("mono")));
    let admin = forge.narrow(&env, &[Narrowing::AtMost(Op::Admin)]).unwrap();
    assert!(mints(&verifier, admin.as_str(), Target::Repo("mono")));
    // Out of time, it is unauthenticated.
    let short = forge
        .narrow(&env, &[Narrowing::Until(now() - Duration::from_secs(1))])
        .unwrap();
    assert!(matches!(
        verifier.check_mint(short.as_str(), Target::Repo("mono"), now()),
        Err(Refusal::Unauthenticated(_))
    ));
    // A fact its holder adds grants nothing.
    let narrow = key
        .mint_rights(&env, &rights("forge", &[], &[], &[one("mono")]))
        .unwrap();
    let block = BlockBuilder::new()
        .fact(fact("mint", &[string("*")]))
        .unwrap();
    let forged = UnverifiedBiscuit::from_base64(narrow.as_str())
        .unwrap()
        .append(block)
        .unwrap()
        .to_base64()
        .unwrap();
    assert!(mints(&verifier, &forged, Target::Repo("mono")));
    assert!(!mints(&verifier, &forged, Target::Repo("docs")));
    assert!(!mints(&verifier, &forged, Target::Server));
}

/// A token of `bob`'s that writes `mono`, minted at the request of the token `forge`, with
/// `agent`.
fn minted(key: &RootKey, forge: &Token, agent: Option<Agent>) -> Token {
    let mut bob = rights("bob", &[(one("mono"), Op::Write)], &[], &[]);
    bob.by = Some(MintedBy {
        token: forge.ids().unwrap()[0].clone(),
        agent,
    });
    bob.expires = now() + Duration::from_mins(15);
    key.mint_rights(&RealEnv::new(), &bob).unwrap()
}

#[test]
fn a_minted_token_names_who_asked_for_it_and_dies_with_it() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let forge = key
        .mint_rights(&env, &rights("forge", &[], &[], &[one("mono")]))
        .unwrap();
    let agent = Agent {
        model: "acme,large,2.1".to_owned(),
        id: Some("7f3a".to_owned()),
        program: None,
    };
    let bob = minted(&key, &forge, Some(agent.clone()));
    let write = Call {
        target: Target::Repo("mono"),
        op: Op::Write,
    };
    let caller = verifier.check(bob.as_str(), &write, now()).unwrap();
    assert_eq!(caller.user, "bob");
    assert_eq!(caller.token, bob.ids().unwrap()[0]);
    let by = caller.by.unwrap();
    assert_eq!(by.token, forge.ids().unwrap()[0]);
    assert_eq!(by.agent, Some(agent));
    // Without an agent, it names none; a token nobody asked for names nobody.
    let plain = minted(&key, &forge, None);
    let caller = verifier.check(plain.as_str(), &write, now()).unwrap();
    assert_eq!(caller.by.unwrap().agent, None);
    let own = key
        .mint_rights(&env, &rights("bob", &[(one("mono"), Op::Write)], &[], &[]))
        .unwrap();
    assert_eq!(
        verifier.check(own.as_str(), &write, now()).unwrap().by,
        None
    );
    // Another token revoked leaves it good.
    verifier.revoke(Revoked::none().with(&own.ids().unwrap()[0]).unwrap());
    verifier.check(bob.as_str(), &write, now()).unwrap();
    // The token that asked for it revoked, it is refused from the next call, and what it
    // still reaches, its account, too: the answers kept are not.
    verifier.revoke(Revoked::none().with(&forge.ids().unwrap()[0]).unwrap());
    for checked in [
        verifier.check(bob.as_str(), &write, now()),
        verifier.check(plain.as_str(), &write, now()),
        verifier.check_account(bob.as_str(), now()),
    ] {
        let Err(Refusal::Unauthenticated(why)) = checked else {
            panic!("{checked:?}");
        };
        assert!(why.contains("revoked"), "{why}");
    }
    assert!(matches!(
        verifier.check_mint(forge.as_str(), Target::Repo("mono"), now()),
        Err(Refusal::Unauthenticated(_))
    ));
    // Taken off the list, both are good again.
    verifier.revoke(Revoked::none());
    verifier.check(bob.as_str(), &write, now()).unwrap();
}

#[test]
fn a_mint_of_rights_refuses_a_mint_right_or_a_maker_a_token_cannot_hold() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let invalid = |rights: &Rights| {
        matches!(
            key.mint_rights(&env, rights),
            Err(TokenError::Invalid { .. })
        )
    };
    for bad in [one(""), one("*")] {
        assert!(
            invalid(&rights("forge", &[], &[], std::slice::from_ref(&bad))),
            "{bad:?}"
        );
    }
    let maker = |token: &str, model: &str| {
        let mut bob = rights("bob", &[], &[], &[]);
        bob.by = Some(MintedBy {
            token: token.to_owned(),
            agent: Some(Agent {
                model: model.to_owned(),
                id: None,
                program: None,
            }),
        });
        bob
    };
    assert!(!invalid(&maker("0a1b", "acme,large,2.1")));
    for (token, model) in [
        ("", "acme,large,2.1"),
        ("abc", "acme,large,2.1"),
        ("0g", "acme,large,2.1"),
        ("0a1b", ""),
    ] {
        assert!(invalid(&maker(token, model)), "{token:?} {model:?}");
    }
}
