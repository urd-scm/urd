//! The rights of a minted token, tested whole: for every mint right of the caller, user,
//! set of repositories asked and operation of a small world, what the rule gives against a
//! model written apart; the caller's mint right as the server's checker reads it; and each
//! token the rule leads to, as the checker reads it: its grants, and never `admin`, the
//! users right or the mint right.

use std::collections::BTreeMap;

use urd_auth::{Call, Rights, Token};
use urd_env::RealEnv;

use super::*;
use crate::copies::COPY_LEASE;
use crate::roster::Roster;
use crate::users::Access;

/// The repositories of the world: the user's grants name the first two, and `*`.
const REPOS: [&str; 3] = ["a", "b", "c"];

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

fn name(repo: &str) -> RepoName {
    RepoName::new(repo).unwrap()
}

/// Every user of the world: a grant or none on `*`, `a` and `b`, and the users right of
/// none, of `a`, or of `*`.
fn users() -> Vec<User> {
    let ops = [None, Some(Op::Read), Some(Op::Write), Some(Op::Admin)];
    let mut users = Vec::new();
    for every in ops {
        for a in ops {
            for b in ops {
                for managed in [&[][..], &["a"], &["*"]] {
                    let mut user = User::new(UserName::new("bob").unwrap());
                    for (repo, op) in [("*", every), ("a", a), ("b", b)] {
                        if let Some(op) = op {
                            user.set(repo, Access::Op(op)).unwrap();
                        }
                    }
                    for repo in managed {
                        user.set(repo, Access::Users).unwrap();
                    }
                    users.push(user);
                }
            }
        }
    }
    users
}

/// Every mint right of a caller of the world.
fn credentials() -> Vec<Vec<Repos>> {
    let one = |repo: &str| Repos::One(repo.to_owned());
    vec![
        vec![],
        vec![one("a")],
        vec![one("b")],
        vec![one("a"), one("b")],
        vec![Repos::All],
    ]
}

/// Every set of repositories asked: each set of [`REPOS`] but the empty one.
fn asks() -> Vec<BTreeSet<RepoName>> {
    (1..1 << REPOS.len())
        .map(|bits: usize| {
            (0..REPOS.len())
                .filter(|n| bits & (1 << n) != 0)
                .map(|n| name(REPOS[n]))
                .collect()
        })
        .collect()
}

/// Whether the mint right `credential` covers `repo`.
fn covers(credential: &[Repos], repo: &str) -> bool {
    credential
        .iter()
        .any(|covered| *covered == Repos::All || covered.as_str() == repo)
}

/// The model: what a token minted for `user`, asked for `asked` and `op` by a caller of the
/// mint right `credential`, holds, written from the rule's words alone.
fn model(
    user: Option<&User>,
    asked: &BTreeSet<RepoName>,
    credential: &[Repos],
    op: Op,
) -> Result<Vec<(Repos, Op)>, Refused> {
    if op == Op::Admin {
        return Err(Refused::Op(op));
    }
    let scope: Vec<&str> = asked
        .iter()
        .map(RepoName::as_str)
        .filter(|repo| covers(credential, repo))
        .collect();
    if scope.is_empty() {
        return Err(Refused::NotCovered);
    }
    let user = user.ok_or(Refused::NoUser)?;
    let mut grants = Vec::new();
    for repo in scope {
        let held = [user.grants.get(repo), user.grants.get("*")]
            .into_iter()
            .flatten()
            .max();
        if let Some(&held) = held {
            grants.push((Repos::One(repo.to_owned()), held.min(op)));
        }
    }
    if grants.is_empty() {
        return Err(Refused::NoGrant);
    }
    Ok(grants)
}

/// A key, the users in memory, their checker, and the mints of copies no directory
/// fills.
fn minter() -> (Arc<RootKey>, Arc<Roster>, Arc<Verifier>, Minter<RealEnv>) {
    let env = RealEnv::new();
    let key = Arc::new(RootKey::generate(&env).unwrap());
    let registry = Arc::new(Registry::default());
    let roster = Roster::new(Arc::clone(&registry));
    let verifier = Arc::new(Verifier::new(key.public()).with_people(Arc::clone(&roster) as _));
    let copies = Copies::new(registry, Arc::clone(&roster), None, 1, COPY_LEASE);
    let minter = Minter::new(env, copies, Arc::clone(&key), Arc::clone(&verifier));
    (key, roster, verifier, minter)
}

/// A token of the mint right of `credential`, signed by `key`.
fn credential_token(key: &RootKey, credential: &[Repos]) -> Token {
    let rights = Rights {
        user: "forge".to_owned(),
        grants: Vec::new(),
        users: Vec::new(),
        mint: credential.to_vec(),
        manage: Vec::new(),
        create: false,
        by: None,
        expires: now() + Duration::from_hours(1),
    };
    key.mint_rights(&RealEnv::new(), &rights).unwrap()
}

/// A mint the rule leads to: the user, the repositories asked and covered, the operation,
/// and the grants the rule gives.
type Mint = (User, BTreeSet<RepoName>, Op, Vec<(Repos, Op)>);

#[test]
fn the_rights_of_a_minted_token_are_those_of_the_rule_in_every_case_of_the_world() {
    let (key, roster, verifier, minter) = minter();
    let users = users();
    // A mint of each set of grants the rule gives.
    let mut tokens: BTreeMap<String, Mint> = BTreeMap::new();
    let mut cases = 0;
    for credential in credentials() {
        let token = credential_token(&key, &credential);
        for asked in asks() {
            // The caller's mint right, as the checker reads it.
            let covered = minter.covered(token.as_str(), &asked, now()).unwrap();
            let expected: BTreeSet<RepoName> = asked
                .iter()
                .filter(|repo| covers(&credential, repo.as_str()))
                .cloned()
                .collect();
            assert_eq!(covered, expected, "{credential:?} {asked:?}");
            for op in Op::ALL {
                for user in users.iter().map(Some).chain([None]) {
                    let got = rights(user, &asked, &covered, op);
                    let want = model(user, &asked, &credential, op);
                    assert_eq!(got, want, "{user:?} {asked:?} {credential:?} {op}");
                    if let (Ok(grants), Some(user)) = (got, user) {
                        let scope = asked.intersection(&covered).cloned().collect();
                        tokens.insert(format!("{grants:?}"), (user.clone(), scope, op, grants));
                    }
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 5 * 7 * 3 * (192 + 1));
    // Each token the rule leads to, as the checker reads it, its user as it was minted.
    let forge = credential_token(&key, &[Repos::All]);
    for (user, scope, op, grants) in tokens.into_values() {
        roster.put(&user);
        check_minted(&key, &verifier, &forge, (&scope, op), &grants);
    }
}

/// That the token minted for bob, asked for the repositories and the operation `asked` at
/// the call of `forge`, allows exactly `grants`, and never `admin`, the users right or the
/// mint right.
fn check_minted(
    key: &RootKey,
    verifier: &Verifier,
    forge: &Token,
    asked: (&BTreeSet<RepoName>, Op),
    grants: &[(Repos, Op)],
) {
    let by = MintedBy {
        token: forge.ids().unwrap()[0].clone(),
        agent: None,
    };
    let bob = UserName::new("bob").unwrap();
    let person = minted(&bob, asked.0, asked.1, by, now() + MAX_TTL);
    let token = key.mint_person(&RealEnv::new(), &person).unwrap();
    let token = token.as_str();
    for repo in REPOS.iter().chain(&["d"]) {
        let held = grants
            .iter()
            .find(|(granted, _)| granted.as_str() == *repo)
            .map(|(_, op)| *op);
        for op in Op::ALL {
            let call = Call {
                target: Target::Repo(repo),
                op,
            };
            let checked = verifier.check(token, &call, now());
            assert_eq!(
                checked.is_ok(),
                held.is_some_and(|held| held.allows(op)),
                "{grants:?} {repo} {op}: {checked:?}"
            );
            if let Ok(caller) = checked {
                assert_eq!(caller.user, "bob");
                assert_eq!(caller.by.unwrap().token, forge.ids().unwrap()[0]);
            }
        }
        assert!(
            verifier
                .check_users(token, Target::Repo(repo), now())
                .is_err()
        );
        assert!(
            verifier
                .check_mint(token, Target::Repo(repo), now())
                .is_err()
        );
    }
    for op in Op::ALL {
        let call = Call {
            target: Target::Server,
            op,
        };
        assert!(verifier.check(token, &call, now()).is_err());
    }
    assert!(verifier.check_users(token, Target::Server, now()).is_err());
    assert!(verifier.check_mint(token, Target::Server, now()).is_err());
    assert_eq!(verifier.users_of(token, now()).unwrap().1, []);
}

/// Rows of the rule, to read: the caller's mint right, the user's grants and users right,
/// the repositories asked, the operation, and what the token holds or why there is none.
#[rustfmt::skip]
const ROWS: &[(&str, &str, &str, &str, &str, &str)] = &[
    // mint right  grants            users  asked  op       holds or why not
    ("a",          "a=write",        "",    "a",   "write", "a=write"),
    ("a",          "a=read",         "",    "a",   "write", "a=read"),
    ("a",          "a=write",        "",    "a",   "read",  "a=read"),
    ("a",          "*=read a=admin", "*",   "a",   "write", "a=write"),
    ("a",          "*=write",        "",    "a b", "write", "a=write"),
    ("a b",        "a=write",        "",    "a b", "write", "a=write"),
    ("a b",        "*=read b=write", "",    "a b", "write", "a=read b=write"),
    ("b",          "a=write",        "",    "a",   "write", "not covered"),
    ("",           "*=admin",        "*",   "a",   "read",  "not covered"),
    ("a",          "b=write",        "a",   "a",   "read",  "no grant"),
    ("a",          "",               "",    "a",   "read",  "no grant"),
    ("a",          "a=admin",        "",    "a",   "admin", "admin"),
];

/// The repositories of `words`.
fn set(words: &str) -> BTreeSet<RepoName> {
    words.split_whitespace().map(name).collect()
}

/// The grants of `words`, `repo=op` each.
fn grants(words: &str) -> Vec<(String, Op)> {
    words
        .split_whitespace()
        .map(|grant| {
            let (repo, op) = grant.split_once('=').unwrap();
            (repo.to_owned(), op.parse().unwrap())
        })
        .collect()
}

#[test]
fn the_rule_reads_as_its_rows() {
    for &(covered, held, managed, asked, op, outcome) in ROWS {
        let mut user = User::new(UserName::new("bob").unwrap());
        for (repo, op) in grants(held) {
            user.set(&repo, Access::Op(op)).unwrap();
        }
        for repo in managed.split_whitespace() {
            user.set(repo, Access::Users).unwrap();
        }
        let expected = match outcome {
            "not covered" => Err(Refused::NotCovered),
            "no grant" => Err(Refused::NoGrant),
            "admin" => Err(Refused::Op(Op::Admin)),
            granted => Ok(grants(granted)
                .into_iter()
                .map(|(repo, op)| (Repos::One(repo), op))
                .collect()),
        };
        let got = rights(Some(&user), &set(asked), &set(covered), op.parse().unwrap());
        assert_eq!(
            got, expected,
            "{covered} | {held} | {managed} | {asked} | {op}"
        );
    }
    // Asked by a caller that covers it, for a user that is not, it says so.
    assert_eq!(
        rights(None, &set("a"), &set("a"), Op::Read),
        Err(Refused::NoUser)
    );
}
