//! Join tokens: their text, their checks, and their single use.

use std::time::Duration;

use urd_ca::store::TokenError;
use urd_ca::token::Record;
use urd_ca::{Authority, Files, JoinToken, Refusal, Role, Roles};
use urd_env::{Env, RealEnv};

use crate::{Clocked, Scratch, run};

fn roles(text: &str) -> Roles {
    text.parse().unwrap()
}

#[test]
fn a_token_reads_back_from_its_text() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let text = token.expose();
    assert!(text.starts_with("urdjoin1_"));
    assert_eq!(text.len(), "urdjoin1_".len() + 96);
    let read = JoinToken::parse(&format!("  {}\n", text.as_str())).unwrap();
    assert_eq!(read.id(), token.id());
    assert_eq!(read.fingerprint(), authority.fingerprint());
    assert_eq!(read.secret_hash(), token.secret_hash());
}

#[test]
fn a_text_that_is_no_token_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let text = JoinToken::generate(&env, authority.fingerprint())
        .unwrap()
        .expose()
        .to_string();
    let body = &text["urdjoin1_".len()..];
    for wrong in [
        String::new(),
        body.to_owned(),
        format!("urdjoin2_{body}"),
        text[..text.len() - 1].to_owned(),
        format!("{text}A"),
        format!(
            "urdjoin1_{}",
            body.replace(|c: char| c.is_ascii_alphanumeric(), "+")
        ),
        format!("urdjoin1_{}=", &body[..95]),
    ] {
        assert!(JoinToken::parse(&wrong).is_err(), "{wrong:?} taken");
    }
}

/// A record of `token` giving `given`, expiring in an hour.
fn record(env: &RealEnv, token: &JoinToken, given: Roles) -> Record {
    Record {
        secret_hash: token.secret_hash(),
        roles: given,
        expires: env.now() + Duration::from_hours(1),
    }
}

#[test]
fn a_record_gives_the_roles_asked_or_all_its_roles() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let record = record(&env, &token, roles("meta,store"));
    assert_eq!(
        record.check(&token, env.now(), roles("store")),
        Ok(roles("store"))
    );
    assert_eq!(
        record.check(&token, env.now(), Roles::NONE),
        Ok(roles("meta,store"))
    );
}

#[test]
fn a_token_of_another_secret_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let other = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let record = record(&env, &token, roles("meta"));
    assert_eq!(
        record.check(&other, env.now(), Roles::NONE),
        Err(Refusal::WrongSecret)
    );
}

#[test]
fn an_expired_token_is_refused() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let record = record(&env, &token, roles("meta"));
    assert_eq!(
        record.check(&token, record.expires, Roles::NONE),
        Err(Refusal::Expired),
        "refused from the second it expires"
    );
    assert_eq!(
        record.check(
            &token,
            record.expires + Duration::from_hours(1),
            Roles::NONE
        ),
        Err(Refusal::Expired)
    );
}

#[test]
fn a_token_for_store_gives_no_meta_role() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let record = record(&env, &token, roles("store"));
    assert_eq!(
        record.check(&token, env.now(), roles("meta")),
        Err(Refusal::RolesExceeded {
            given: roles("store")
        })
    );
    assert_eq!(
        record.check(&token, env.now(), roles("store,meta")),
        Err(Refusal::RolesExceeded {
            given: roles("store")
        })
    );
    let granted = record.check(&token, env.now(), Roles::NONE).unwrap();
    assert!(!granted.contains(Role::Meta));
}

/// The token store of a new authority in `scratch`, through `env`.
fn store<E: Env>(env: &E, scratch: &Scratch) -> (Files<E>, Authority) {
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(env).unwrap();
    (files, authority)
}

#[test]
fn a_token_is_used_once() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        let token = tokens
            .mint(roles("meta,store"), Duration::from_hours(1))
            .await
            .unwrap();
        let granted = tokens.check(&token, roles("meta")).await.unwrap();
        assert_eq!(tokens.consume(granted).await.unwrap(), roles("meta"));
        match tokens.check(&token, roles("meta")).await {
            Err(TokenError::Refused(Refusal::Unknown)) => {}
            other => panic!("a second use: {other:?}"),
        }
    });
}

#[test]
fn of_two_joins_checked_with_one_token_one_uses_it() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        let token = tokens
            .mint(roles("meta"), Duration::from_hours(1))
            .await
            .unwrap();
        let first = tokens.check(&token, Roles::NONE).await.unwrap();
        let second = tokens.check(&token, Roles::NONE).await.unwrap();
        assert!(tokens.consume(first).await.is_ok());
        match tokens.consume(second).await {
            Err(TokenError::Refused(Refusal::Unknown)) => {}
            other => panic!("the second consumption: {other:?}"),
        }
    });
}

#[test]
fn a_token_minted_is_refused_once_expired() {
    let scratch = Scratch::new();
    let env = Clocked::new();
    let (files, authority) = store(&env, &scratch);
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        let token = tokens
            .mint(roles("meta"), Duration::from_hours(1))
            .await
            .unwrap();
        env.advance(Duration::from_hours(1));
        match tokens.check(&token, Roles::NONE).await {
            Err(TokenError::Refused(Refusal::Expired)) => {}
            other => panic!("an expired token: {other:?}"),
        }
    });
}

#[test]
fn a_token_of_another_authority_is_refused() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    let other = Authority::generate(&env).unwrap();
    run(async {
        let token = files
            .tokens(other.fingerprint())
            .mint(roles("meta"), Duration::from_hours(1))
            .await
            .unwrap();
        match files
            .tokens(authority.fingerprint())
            .check(&token, Roles::NONE)
            .await
        {
            Err(TokenError::Refused(Refusal::OtherAuthority)) => {}
            other => panic!("a token of another authority: {other:?}"),
        }
    });
}

#[test]
fn a_token_never_made_is_refused() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    run(async {
        let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
        match files
            .tokens(authority.fingerprint())
            .check(&token, Roles::NONE)
            .await
        {
            Err(TokenError::Refused(Refusal::Unknown)) => {}
            other => panic!("a token never made: {other:?}"),
        }
    });
}

#[test]
fn a_token_for_store_asked_for_meta_is_refused_and_left_unused() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        let token = tokens
            .mint(roles("store"), Duration::from_hours(1))
            .await
            .unwrap();
        match tokens.check(&token, roles("meta")).await {
            Err(TokenError::Refused(Refusal::RolesExceeded { .. })) => {}
            other => panic!("meta with a token of store: {other:?}"),
        }
        let granted = tokens.check(&token, Roles::NONE).await.unwrap();
        assert_eq!(tokens.consume(granted).await.unwrap(), roles("store"));
    });
}

#[test]
fn a_token_lasts_at_most_seven_days_and_gives_a_role() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let (files, authority) = store(&env, &scratch);
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        assert!(
            tokens
                .mint(roles("meta"), Duration::from_hours(24 * 8))
                .await
                .is_err()
        );
        assert!(tokens.mint(roles("meta"), Duration::ZERO).await.is_err());
        assert!(
            tokens
                .mint(Roles::NONE, Duration::from_hours(1))
                .await
                .is_err()
        );
    });
}
