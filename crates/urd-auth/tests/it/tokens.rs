//! Tokens minted, narrowed and checked: what each allows, and the two ways a check fails.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biscuit_auth::builder::{fact, string};
use biscuit_auth::{BlockBuilder, UnverifiedBiscuit};
use urd_auth::{
    CACHED, Call, Grant, Narrowing, Op, PublicKey, Refusal, Repos, Revoked, RootKey, Target, Token,
    Verifier,
};
use urd_env::sim::{Sim, SimEnv};
use urd_env::{Env, RealEnv};

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

fn grant(user: &str, repos: Repos, op: Op) -> Grant {
    Grant {
        user: user.to_owned(),
        repos,
        op,
        expires: now() + Duration::from_hours(1),
    }
}

fn mono() -> Repos {
    Repos::One("mono".to_owned())
}

fn call(repo: &str, op: Op) -> Call<'_> {
    Call {
        target: Target::Repo(repo),
        op,
    }
}

fn server(op: Op) -> Call<'static> {
    Call {
        target: Target::Server,
        op,
    }
}

/// A key, the checker of its tokens, and a token of `grant`.
fn setup(grant: &Grant) -> (RootKey, Verifier, Token) {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let token = key.mint(&env, grant).unwrap();
    (key, verifier, token)
}

fn is_unauthenticated(result: &Result<urd_auth::Caller, Refusal>) -> bool {
    matches!(result, Err(Refusal::Unauthenticated(_)))
}

fn is_denied(result: &Result<urd_auth::Caller, Refusal>) -> bool {
    matches!(result, Err(Refusal::Denied(_)))
}

#[test]
fn a_token_allows_what_its_operation_allows_on_its_repository() {
    for have in Op::ALL {
        let (_, verifier, token) = setup(&grant("ada", mono(), have));
        for need in Op::ALL {
            let checked = verifier.check(token.as_str(), &call("mono", need), now());
            if have.allows(need) {
                let caller = checked.unwrap();
                assert_eq!(caller.user, "ada");
                assert_eq!(caller.token, token.ids().unwrap()[0]);
            } else {
                assert!(is_denied(&checked), "{have} allowed {need}: {checked:?}");
            }
            let elsewhere = verifier.check(token.as_str(), &call("other", need), now());
            assert!(is_denied(&elsewhere), "{elsewhere:?}");
        }
        // A token for one repository never reaches the server's own services.
        let checked = verifier.check(token.as_str(), &server(Op::Read), now());
        assert!(is_denied(&checked), "{checked:?}");
    }
}

#[test]
fn the_operations_are_ordered() {
    assert!(Op::Admin.allows(Op::Write) && Op::Write.allows(Op::Read));
    assert!(!Op::Read.allows(Op::Write) && !Op::Write.allows(Op::Admin));
    for op in Op::ALL {
        assert_eq!(op.as_str().parse::<Op>().unwrap(), op);
    }
    assert!("delete".parse::<Op>().is_err());
}

#[test]
fn a_token_for_every_repository_reaches_each_and_an_admin_one_the_server() {
    let (_, verifier, token) = setup(&grant("ada", Repos::All, Op::Write));
    for repo in ["mono", "team/web", "x"] {
        verifier
            .check(token.as_str(), &call(repo, Op::Write), now())
            .unwrap();
    }
    let checked = verifier.check(token.as_str(), &server(Op::Admin), now());
    assert!(is_denied(&checked), "{checked:?}");
    let (_, verifier, token) = setup(&grant("root", Repos::All, Op::Admin));
    verifier
        .check(token.as_str(), &server(Op::Admin), now())
        .unwrap();
    verifier
        .check(token.as_str(), &call("mono", Op::Write), now())
        .unwrap();
}

#[test]
fn a_token_that_is_not_good_is_unauthenticated() {
    let (_, verifier, token) = setup(&grant("ada", mono(), Op::Write));
    for garbage in ["", "x", "not a token", "AAAA", "eyJhbGciOiJIUzI1NiJ9.e30.x"] {
        let checked = verifier.check(garbage, &call("mono", Op::Read), now());
        assert!(is_unauthenticated(&checked), "{garbage:?}: {checked:?}");
    }
    // Signed by another server's key.
    let (_, _, foreign) = setup(&grant("ada", mono(), Op::Write));
    let checked = verifier.check(foreign.as_str(), &call("mono", Op::Read), now());
    assert!(is_unauthenticated(&checked), "{checked:?}");
    // Expired: good up to its second, refused past it.
    let expires = now() + Duration::from_hours(1);
    verifier
        .check(token.as_str(), &call("mono", Op::Read), expires)
        .unwrap();
    for late in [
        expires + Duration::from_secs(1),
        expires + Duration::from_hours(24),
    ] {
        let checked = verifier.check(token.as_str(), &call("mono", Op::Read), late);
        assert!(is_unauthenticated(&checked), "{checked:?}");
        // Expired comes first, even for a call it never allowed.
        let checked = verifier.check(token.as_str(), &call("other", Op::Admin), late);
        assert!(is_unauthenticated(&checked), "{checked:?}");
    }
}

#[test]
fn a_token_with_one_byte_changed_is_refused() {
    let (_, verifier, token) = setup(&grant("ada", mono(), Op::Read));
    let bytes = UnverifiedBiscuit::from_base64(token.as_str())
        .unwrap()
        .to_vec()
        .unwrap();
    let mut refused = 0;
    for at in 0..bytes.len() {
        let mut changed = bytes.clone();
        changed[at] ^= 0x01;
        let text = base64_url(&changed);
        let checked = verifier.check(&text, &call("mono", Op::Read), now());
        assert!(
            is_unauthenticated(&checked),
            "byte {at} of {} changed, and the token was taken: {checked:?}",
            bytes.len()
        );
        refused += 1;
    }
    assert_eq!(refused, bytes.len());
    // The token itself is still good: nothing above was kept as it.
    verifier
        .check(token.as_str(), &call("mono", Op::Read), now())
        .unwrap();
}

#[test]
fn a_holder_narrows_a_token_with_no_key_and_no_change_on_the_server() {
    let env = RealEnv::new();
    let (_, verifier, token) = setup(&grant("ada", Repos::All, Op::Write));

    let reader = token.narrow(&env, &[Narrowing::AtMost(Op::Read)]).unwrap();
    verifier
        .check(reader.as_str(), &call("mono", Op::Read), now())
        .unwrap();
    let checked = verifier.check(reader.as_str(), &call("mono", Op::Write), now());
    assert!(is_denied(&checked), "{checked:?}");

    let one = token
        .narrow(&env, &[Narrowing::Repo("mono".to_owned())])
        .unwrap();
    verifier
        .check(one.as_str(), &call("mono", Op::Write), now())
        .unwrap();
    let checked = verifier.check(one.as_str(), &call("web", Op::Read), now());
    assert!(is_denied(&checked), "{checked:?}");

    // Narrowed twice: both hold.
    let both = one.narrow(&env, &[Narrowing::AtMost(Op::Read)]).unwrap();
    assert_eq!(both.ids().unwrap().len(), 3);
    verifier
        .check(both.as_str(), &call("mono", Op::Read), now())
        .unwrap();
    for (repo, op) in [("mono", Op::Write), ("web", Op::Read)] {
        let checked = verifier.check(both.as_str(), &call(repo, op), now());
        assert!(is_denied(&checked), "{repo} {op}: {checked:?}");
    }

    // A shorter life: past it, the token has expired.
    let until = now() + Duration::from_secs(60);
    let short = token.narrow(&env, &[Narrowing::Until(until)]).unwrap();
    verifier
        .check(short.as_str(), &call("mono", Op::Write), until)
        .unwrap();
    let late = until + Duration::from_secs(1);
    let checked = verifier.check(short.as_str(), &call("mono", Op::Write), late);
    assert!(is_unauthenticated(&checked), "{checked:?}");
    // But a call it never allowed is still denied, not expired.
    let checked = verifier.check(short.as_str(), &call("mono", Op::Admin), late);
    assert!(is_denied(&checked), "{checked:?}");

    // A narrowing never widens.
    let (_, verifier, reader) = setup(&grant("ada", mono(), Op::Read));
    let wider = reader
        .narrow(&env, &[Narrowing::AtMost(Op::Admin)])
        .unwrap();
    let checked = verifier.check(wider.as_str(), &call("mono", Op::Write), now());
    assert!(is_denied(&checked), "{checked:?}");
}

#[test]
fn facts_a_holder_adds_grant_nothing() {
    let (_, verifier, token) = setup(&grant("ada", mono(), Op::Read));
    let block = BlockBuilder::new()
        .fact(fact("op", &[string("admin")]))
        .unwrap()
        .fact(fact("repo", &[string("*")]))
        .unwrap()
        .fact(fact("user", &[string("root")]))
        .unwrap();
    let forged = UnverifiedBiscuit::from_base64(token.as_str())
        .unwrap()
        .append(block)
        .unwrap()
        .to_base64()
        .unwrap();
    for (repo, op) in [("mono", Op::Write), ("other", Op::Read)] {
        let checked = verifier.check(&forged, &call(repo, op), now());
        assert!(is_denied(&checked), "{repo} {op}: {checked:?}");
    }
    let checked = verifier.check(&forged, &server(Op::Admin), now());
    assert!(is_denied(&checked), "{checked:?}");
    // What the first block grants still holds.
    let caller = verifier
        .check(&forged, &call("mono", Op::Read), now())
        .unwrap();
    assert_eq!(caller.user, "ada");
}

#[test]
fn a_revoked_token_is_refused_and_its_narrowings_with_it() {
    let env = RealEnv::new();
    let (key, verifier, token) = setup(&grant("ada", mono(), Op::Write));
    let narrowed = token.narrow(&env, &[Narrowing::AtMost(Op::Read)]).unwrap();
    let other = key.mint(&env, &grant("bob", mono(), Op::Write)).unwrap();
    let read = call("mono", Op::Read);
    for token in [&token, &narrowed, &other] {
        verifier.check(token.as_str(), &read, now()).unwrap();
    }

    // Only the narrowed one: the token it came from stays good.
    let ids = narrowed.ids().unwrap();
    verifier.revoke(Revoked::none().with(&ids[1]).unwrap());
    assert!(is_unauthenticated(&verifier.check(
        narrowed.as_str(),
        &read,
        now()
    )));
    verifier.check(token.as_str(), &read, now()).unwrap();

    // The first block: the token and every narrowing of it.
    let listed = format!("# ada's laptop, lost\n{}\n\n", token.ids().unwrap()[0]);
    verifier.revoke(Revoked::parse(&listed).unwrap());
    assert_eq!(verifier.revoked().len(), 1);
    for revoked in [&token, &narrowed] {
        let checked = verifier.check(revoked.as_str(), &read, now());
        assert!(is_unauthenticated(&checked), "{checked:?}");
    }
    verifier.check(other.as_str(), &read, now()).unwrap();

    // A new list replaces the old one.
    verifier.revoke(Revoked::none());
    verifier.check(token.as_str(), &read, now()).unwrap();
}

#[test]
fn the_list_of_revoked_tokens_reads_as_the_file_holds_it() {
    let listed = Revoked::parse("  # comment\nAbCd01 # whose\n\n0102\n").unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&[0xab, 0xcd, 0x01]));
    assert!(listed.contains(&[0x01, 0x02]));
    let error = Revoked::parse("0102\nabc\n").unwrap_err();
    assert_eq!(error.line, 2);
    let error = Revoked::parse("zz\n").unwrap_err();
    assert_eq!(error.line, 1);
    assert!(Revoked::parse("").unwrap().is_empty());
    assert!(!listed.is_empty());
}

#[test]
fn values_and_errors_say_what_they_are() {
    assert_eq!(Op::Write.to_string(), "write");
    assert_eq!(Repos::All.to_string(), "*");
    assert_eq!(mono().to_string(), "mono");
    let error = "delete".parse::<Op>().unwrap_err();
    assert_eq!(
        error.to_string(),
        "\"delete\" is not an operation: read, write or admin"
    );
    let error = "a b".parse::<Token>().unwrap_err();
    assert_eq!(
        error.to_string(),
        "the token does not read: ' ' is not a letter of URL-safe base64"
    );
    let error = "ed25519/zz".parse::<PublicKey>().unwrap_err();
    assert_eq!(
        error.to_string(),
        "the key does not read: 2 hexadecimal digits, where a key has 64"
    );
    let error = Revoked::parse("0102\nabc\n").unwrap_err();
    assert_eq!(
        error.to_string(),
        "line 2: \"abc\" has an odd number of hexadecimal digits"
    );
    // A refusal says why, and names the call.
    let (_, verifier, token) = setup(&grant("ada", mono(), Op::Read));
    let refused = verifier
        .check(token.as_str(), &call("web", Op::Write), now())
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "the token does not allow a call that writes \"web\""
    );
    let refused = verifier
        .check(token.as_str(), &server(Op::Admin), now())
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "the token does not allow a call that needs admin of the server"
    );
    let refused = verifier
        .check(
            token.as_str(),
            &call("mono", Op::Read),
            now() + Duration::from_hours(2),
        )
        .unwrap_err();
    assert_eq!(refused.to_string(), "the token has expired");
}

#[test]
fn a_token_is_read_up_to_sixteen_kibibytes() {
    let env = RealEnv::new();
    let (_, verifier, token) = setup(&grant("ada", Repos::All, Op::Write));
    // A narrowing to a repository of a long name makes a long token, which is read whole.
    let within = "r".repeat(14_000);
    let long = token
        .narrow(&env, &[Narrowing::Repo(within.clone())])
        .unwrap();
    verifier
        .check(long.as_str(), &call(&within, Op::Read), now())
        .unwrap();
    let checked = verifier.check(long.as_str(), &call("mono", Op::Read), now());
    assert!(is_denied(&checked), "{checked:?}");
    // Past the bound, it is not read at all.
    let past = "r".repeat(17_000);
    let too_long = token
        .narrow(&env, &[Narrowing::Repo(past.clone())])
        .unwrap();
    let checked = verifier.check(too_long.as_str(), &call(&past, Op::Read), now());
    assert!(is_unauthenticated(&checked), "{checked:?}");
}

#[test]
fn keys_read_back_as_they_are_written() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let text = key.to_text();
    assert!(text.starts_with("ed25519-private/"), "{text}");
    let back = RootKey::from_text(&format!("{text}\n")).unwrap();
    assert_eq!(back.public(), key.public());
    let public = key.public().to_string();
    assert!(public.starts_with("ed25519/"), "{public}");
    assert_eq!(public.parse::<PublicKey>().unwrap(), key.public());
    // A token the key read back signs is checked with the public key read back.
    let verifier = Verifier::new(public.parse().unwrap());
    let token = back.mint(&env, &grant("ada", mono(), Op::Read)).unwrap();
    verifier
        .check(token.as_str(), &call("mono", Op::Read), now())
        .unwrap();
    assert!(!format!("{key:?}").contains(&text[16..]));
    for bad in ["", "ed25519-private/00", "ed25519/00", "rsa/00", &public] {
        assert!(RootKey::from_text(bad).is_err(), "{bad:?}");
    }
    assert!("ed25519/zz".parse::<PublicKey>().is_err());
    assert!(text.parse::<PublicKey>().is_err());
}

#[test]
fn tokens_hold_only_what_a_header_carries_and_never_show_in_debug() {
    let (_, _, token) = setup(&grant("ada", mono(), Op::Read));
    assert_eq!(token.as_str().parse::<Token>().unwrap(), token);
    assert!(!format!("{token:?}").contains(token.as_str()));
    for bad in ["", "a b", "a\nb", "é"] {
        assert!(bad.parse::<Token>().is_err(), "{bad:?}");
    }
}

#[test]
fn a_mint_refuses_what_a_token_cannot_hold() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    for grant in [
        grant("", mono(), Op::Read),
        grant("ada", Repos::One(String::new()), Op::Read),
        grant("ada", Repos::One("*".to_owned()), Op::Read),
        Grant {
            expires: UNIX_EPOCH - Duration::from_secs(1),
            ..grant("ada", mono(), Op::Read)
        },
    ] {
        assert!(key.mint(&env, &grant).is_err(), "{grant:?}");
    }
    assert_eq!("*".parse::<Repos>().unwrap(), Repos::All);
    assert_eq!("mono".parse::<Repos>().unwrap(), mono());
    assert!("".parse::<Repos>().is_err());
}

#[test]
fn an_answer_kept_holds_within_its_second_and_no_longer() {
    let env = RealEnv::new();
    let (key, verifier, token) = setup(&grant("ada", Repos::All, Op::Write));
    let until = now() + Duration::from_secs(60);
    let short = token.narrow(&env, &[Narrowing::Until(until)]).unwrap();
    // Asked again and again in its last second, each call its own answer.
    for _ in 0..3 {
        for (repo, op, allowed) in [
            ("mono", Op::Read, true),
            ("web", Op::Write, true),
            ("mono", Op::Admin, false),
        ] {
            let checked = verifier.check(short.as_str(), &call(repo, op), until);
            assert_eq!(checked.is_ok(), allowed, "{repo} {op}: {checked:?}");
            if let Ok(caller) = checked {
                assert_eq!(caller.user, "ada");
                assert_eq!(caller.token, token.ids().unwrap()[0]);
            }
        }
        let checked = verifier.check(short.as_str(), &server(Op::Admin), until);
        assert!(is_denied(&checked), "{checked:?}");
    }
    // Within the same second, later or earlier: the same answers.
    let within = until + Duration::from_millis(999);
    verifier
        .check(short.as_str(), &call("mono", Op::Read), within)
        .unwrap();
    // The next second: expired, though allowed a moment before.
    let late = until + Duration::from_secs(1);
    let checked = verifier.check(short.as_str(), &call("mono", Op::Read), late);
    assert!(is_unauthenticated(&checked), "{checked:?}");
    // A clock set back finds its second again, and answers for it.
    verifier
        .check(short.as_str(), &call("mono", Op::Read), until)
        .unwrap();
    // Revoked: refused at once, whatever was answered within the second.
    verifier.revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
    let checked = verifier.check(short.as_str(), &call("mono", Op::Read), until);
    assert!(is_unauthenticated(&checked), "{checked:?}");
    drop(key);
}

#[test]
fn the_verified_tokens_kept_are_bounded() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let most = 8;
    let verifier = Verifier::new(key.public()).keeping(most);
    let token = key.mint(&env, &grant("ada", mono(), Op::Read)).unwrap();
    let read = call("mono", Op::Read);
    verifier.check(token.as_str(), &read, now()).unwrap();
    // Each narrowing is a token of its own.
    for n in 0..3 * most {
        let until = now() + Duration::from_secs(60 + n as u64);
        let narrowed = token.narrow(&env, &[Narrowing::Until(until)]).unwrap();
        verifier.check(narrowed.as_str(), &read, now()).unwrap();
        // A token checked again is not kept twice.
        verifier.check(narrowed.as_str(), &read, now()).unwrap();
        assert!(verifier.cached() <= most);
    }
    assert_eq!(verifier.cached(), most);
    // A token forgotten is verified again, as good as before, and so is a revoked one
    // refused.
    verifier.check(token.as_str(), &read, now()).unwrap();
    verifier.revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
    assert!(is_unauthenticated(&verifier.check(
        token.as_str(),
        &read,
        now()
    )));
    assert_eq!(Verifier::new(key.public()).keeping(0).cached(), 0);
    assert!(format!("{:?}", Verifier::new(key.public())).contains(&key.public().to_string()));
    assert_eq!(CACHED, 4096);
}

#[test]
fn one_seed_makes_one_key_and_one_token() {
    let made = |seed: u64| {
        let out = Arc::new(Mutex::new(None));
        let kept = Arc::clone(&out);
        let mut sim = Sim::new(seed);
        sim.client("minter", move |env: SimEnv| async move {
            let key = RootKey::generate(&env)?;
            let mut grant = grant("ada", mono(), Op::Read);
            grant.expires = env.now() + Duration::from_secs(60);
            let token = key.mint(&env, &grant).map_err(std::io::Error::other)?;
            *kept.lock().unwrap() = Some((key.to_text(), token));
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
        out.lock().unwrap().take().unwrap()
    };
    assert_eq!(made(7), made(7));
    assert_ne!(made(7).0, made(8).0);
}

/// `bytes` in URL-safe base64, with padding, as tokens are written.
fn base64_url(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let n = match chunk.len() {
            3 => u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8 | u32::from(chunk[2]),
            2 => u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8,
            _ => u32::from(chunk[0]) << 16,
        };
        for i in 0..4 {
            if i <= chunk.len() {
                text.push(char::from(LETTERS[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                text.push('=');
            }
        }
    }
    text
}
