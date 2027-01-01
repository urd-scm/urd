//! The create right, and the rights on the repositories a token's user made (`+created`):
//! the one makes repositories and nothing else; the others reach, at each call, what the
//! server's records say the user made, a repository made after the token too, and no other.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_auth::{
    Call, Gone, Held, Narrowing, Op, People, Refusal, Repos, Rights, RootKey, Target, Token,
    TokenError, Verifier, Via,
};
use urd_env::RealEnv;

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

/// The records of a test: who made which repository, set by hand.
#[derive(Default)]
struct Records {
    version: AtomicU64,
    made: Mutex<BTreeSet<(String, String)>>,
}

impl Records {
    /// Records that `user` made `repo`, and moves the version on.
    fn make(&self, user: &str, repo: &str) {
        self.made
            .lock()
            .unwrap()
            .insert((user.to_owned(), repo.to_owned()));
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

impl People for Records {
    fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    fn rights(&self, _: &str, _: &Via) -> Result<Held, Gone> {
        Err(Gone::User)
    }

    fn made(&self, user: &str, repo: &str) -> bool {
        self.made
            .lock()
            .unwrap()
            .contains(&(user.to_owned(), repo.to_owned()))
    }
}

/// A key, its records, and the checker that reads them.
fn world() -> (RootKey, Arc<Records>, Verifier) {
    let key = RootKey::generate(&RealEnv::new()).unwrap();
    let records = Arc::new(Records::default());
    let verifier = Verifier::new(key.public()).with_people(Arc::clone(&records) as _);
    (key, records, verifier)
}

/// The rights of the forge: of what it makes, as `rights` says, and their token.
fn forge(key: &RootKey, rights: impl FnOnce(&mut Rights)) -> Token {
    let mut written = Rights {
        user: "forge".to_owned(),
        grants: Vec::new(),
        users: Vec::new(),
        mint: Vec::new(),
        manage: Vec::new(),
        create: false,
        by: None,
        expires: now() + Duration::from_hours(1),
    };
    rights(&mut written);
    key.mint_rights(&RealEnv::new(), &written).unwrap()
}

/// Whether `answer` allowed; panics on a token that is not good.
fn allowed<T: std::fmt::Debug>(answer: Result<T, Refusal>) -> bool {
    match answer {
        Ok(_) => true,
        Err(Refusal::Denied(_)) => false,
        Err(other) => panic!("{other:?}"),
    }
}

/// What `token` allows on `repo`: read, write, admin, users, mint.
fn reach(verifier: &Verifier, token: &Token, repo: &str) -> Vec<&'static str> {
    let mut can = Vec::new();
    for op in Op::ALL {
        let call = Call {
            target: Target::Repo(repo),
            op,
        };
        if allowed(verifier.check(token.as_str(), &call, now())) {
            can.push(op.as_str());
        }
    }
    let target = Target::Repo(repo);
    if allowed(verifier.check_users(token.as_str(), target, now())) {
        can.push("users");
    }
    if allowed(verifier.check_mint(token.as_str(), target, now())) {
        can.push("mint");
    }
    can
}

#[test]
fn the_create_right_makes_repositories_and_nothing_else() {
    let (key, _, verifier) = world();
    let creates = forge(&key, |rights| {
        rights.create = true;
    });
    assert!(allowed(verifier.check_create(creates.as_str(), now())));
    assert_eq!(reach(&verifier, &creates, "mono"), Vec::<&str>::new());
    for op in Op::ALL {
        let call = Call {
            target: Target::Server,
            op,
        };
        assert!(
            !allowed(verifier.check(creates.as_str(), &call, now())),
            "{op}"
        );
    }
    assert!(!allowed(verifier.check_users(
        creates.as_str(),
        Target::Server,
        now()
    )));
    assert!(!allowed(verifier.check_mint(
        creates.as_str(),
        Target::Server,
        now()
    )));
    // No other right holds it: an admin of every repository makes none by this check.
    let admin = key
        .mint(
            &RealEnv::new(),
            &urd_auth::Grant {
                user: "root".to_owned(),
                repos: Repos::All,
                op: Op::Admin,
                expires: now() + Duration::from_hours(1),
            },
        )
        .unwrap();
    assert!(!allowed(verifier.check_create(admin.as_str(), now())));
    let rights = forge(&key, |rights| {
        rights.grants = vec![(Repos::All, Op::Admin)];
        rights.users = vec![Repos::All];
        rights.mint = vec![Repos::All];
    });
    assert!(!allowed(verifier.check_create(rights.as_str(), now())));
    // A holder narrows it away.
    let narrowed = creates
        .narrow(&RealEnv::new(), &[Narrowing::AtMost(Op::Read)])
        .unwrap();
    assert!(!allowed(verifier.check_create(narrowed.as_str(), now())));
}

#[test]
fn a_right_on_what_its_user_made_reaches_at_each_call_what_the_records_say() {
    let (key, records, verifier) = world();
    let token = forge(&key, |rights| {
        rights.grants = vec![(Repos::Created, Op::Read)];
        rights.users = vec![Repos::Created];
        rights.mint = vec![Repos::Created];
    });
    assert_eq!(reach(&verifier, &token, "ada/web"), Vec::<&str>::new());
    // Made after the token: reached at the next call, as the records say.
    records.make("forge", "ada/web");
    assert_eq!(
        reach(&verifier, &token, "ada/web"),
        ["read", "users", "mint"]
    );
    // Made by another, or not made: not reached.
    records.make("root", "mono");
    assert_eq!(reach(&verifier, &token, "mono"), Vec::<&str>::new());
    assert_eq!(reach(&verifier, &token, "bob/app"), Vec::<&str>::new());
    // Nor the server itself.
    let call = Call {
        target: Target::Server,
        op: Op::Read,
    };
    assert!(!allowed(verifier.check(token.as_str(), &call, now())));
    // The same right of another user reaches nothing the forge made.
    let other = forge(&key, |rights| {
        rights.user = "other".to_owned();
        rights.grants = vec![(Repos::Created, Op::Read)];
    });
    assert_eq!(reach(&verifier, &other, "ada/web"), Vec::<&str>::new());
    // The users right on what it made is said as such.
    let (_, managed) = verifier.users_of(token.as_str(), now()).unwrap();
    assert_eq!(managed, [Repos::Created]);
}

#[test]
fn a_right_on_what_its_user_made_is_narrowed_as_any() {
    let (key, records, verifier) = world();
    records.make("forge", "ada/web");
    records.make("forge", "ada/app");
    let token = forge(&key, |rights| {
        rights.grants = vec![(Repos::Created, Op::Read)];
        rights.users = vec![Repos::Created];
    });
    let narrowed = token
        .narrow(&RealEnv::new(), &[Narrowing::Repo("ada/web".to_owned())])
        .unwrap();
    assert_eq!(reach(&verifier, &narrowed, "ada/web"), ["read", "users"]);
    assert_eq!(reach(&verifier, &narrowed, "ada/app"), Vec::<&str>::new());
    // Narrowed to a repository by name, it manages no `+created` as such.
    let (_, managed) = verifier.users_of(narrowed.as_str(), now()).unwrap();
    assert_eq!(managed, Vec::<Repos>::new());
}

#[test]
fn a_checker_without_records_reaches_nothing_by_what_a_user_made() {
    let key = RootKey::generate(&RealEnv::new()).unwrap();
    let verifier = Verifier::new(key.public());
    let token = forge(&key, |rights| {
        rights.grants = vec![(Repos::Created, Op::Read)];
    });
    assert_eq!(reach(&verifier, &token, "ada/web"), Vec::<&str>::new());
}

#[test]
fn a_right_on_what_its_user_made_reads_at_most_and_is_written_whole() {
    let key = RootKey::generate(&RealEnv::new()).unwrap();
    let env = RealEnv::new();
    for op in [Op::Write, Op::Admin] {
        let rights = Rights {
            user: "forge".to_owned(),
            grants: vec![(Repos::Created, op)],
            users: Vec::new(),
            mint: Vec::new(),
            manage: Vec::new(),
            create: false,
            by: None,
            expires: now() + Duration::from_hours(1),
        };
        assert!(
            matches!(
                key.mint_rights(&env, &rights),
                Err(TokenError::Invalid { .. })
            ),
            "{op}"
        );
    }
    // A grant by hand names its repositories; and no repository is named `+created`.
    let grant = urd_auth::Grant {
        user: "forge".to_owned(),
        repos: Repos::Created,
        op: Op::Read,
        expires: now() + Duration::from_hours(1),
    };
    assert!(matches!(
        key.mint(&env, &grant),
        Err(TokenError::Invalid { .. })
    ));
    let named = urd_auth::Grant {
        repos: Repos::One("+created".to_owned()),
        ..grant
    };
    assert!(matches!(
        key.mint(&env, &named),
        Err(TokenError::Invalid { .. })
    ));
    assert_eq!("+created".parse::<Repos>().unwrap(), Repos::Created);
    assert_eq!(Repos::Created.to_string(), "+created");
}
