//! A person's token: it holds no right of its own, and allows at each call what the
//! server's people give its user then, narrowed by its holders' checks; a user or a key
//! gone is refused at the next call; and the tokens of written rights keep theirs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_auth::{
    Call, Gone, Held, MintedBy, Narrowing, Op, People, Person, Refusal, Repos, Rights, RootKey,
    Target, Token, TokenError, Verifier, Via,
};
use urd_env::RealEnv;

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

fn one(name: &str) -> Repos {
    Repos::One(name.to_owned())
}

/// The people of a test: what each user holds, or why they are gone, set by hand; and the
/// questions they were asked.
#[derive(Default)]
struct Book {
    version: AtomicU64,
    held: Mutex<BTreeMap<String, Result<Held, Gone>>>,
    asked: Mutex<Vec<(String, Via)>>,
    questions: AtomicUsize,
}

impl Book {
    /// Sets what `user` holds, or why they are gone, and moves the version on.
    fn set(&self, user: &str, held: Result<Held, Gone>) {
        self.held.lock().unwrap().insert(user.to_owned(), held);
        self.version.fetch_add(1, Ordering::SeqCst);
    }

    /// How many times the rights were asked.
    fn questions(&self) -> usize {
        self.questions.load(Ordering::SeqCst)
    }
}

impl People for Book {
    fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    fn rights(&self, user: &str, via: &Via) -> Result<Held, Gone> {
        self.questions.fetch_add(1, Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .push((user.to_owned(), via.clone()));
        self.held
            .lock()
            .unwrap()
            .get(user)
            .cloned()
            .unwrap_or(Err(Gone::User))
    }

    fn made(&self, _: &str, _: &str) -> bool {
        false
    }
}

/// What the people say of a person who has `grants` and manages the users of `users`.
#[allow(clippy::unnecessary_wraps, reason = "what `Book::set` takes")]
fn holds(grants: &[(Repos, Op)], users: &[Repos]) -> Result<Held, Gone> {
    Ok(Held {
        grants: grants.to_vec(),
        users: users.to_vec(),
    })
}

/// A key, its people, the checker that reads them, and the token of a sign-in of ada with
/// the key `SHA256:ada`.
fn signed_in() -> (RootKey, Arc<Book>, Verifier, Token) {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let book = Arc::new(Book::default());
    let verifier = Verifier::new(key.public()).with_people(Arc::clone(&book) as Arc<dyn People>);
    let token = key
        .mint_person(
            &env,
            &Person {
                user: "ada".to_owned(),
                via: Via::Key("SHA256:ada".to_owned()),
                by: None,
                expires: now() + Duration::from_hours(8),
            },
        )
        .unwrap();
    (key, book, verifier, token)
}

/// Whether `token` allows `op` on `target`; panics on a token that is not good.
fn allows(verifier: &Verifier, token: &str, target: Target<'_>, op: Op) -> bool {
    match verifier.check(token, &Call { target, op }, now()) {
        Ok(caller) => {
            assert_eq!(caller.user, "ada");
            true
        }
        Err(Refusal::Denied(_)) => false,
        Err(other) => panic!("{target:?} {op}: {other:?}"),
    }
}

/// The most `token` allows on `repo`, as a word: `none`, `read`, `write` or `admin`.
fn most(verifier: &Verifier, token: &str, repo: &str) -> &'static str {
    Op::ALL
        .into_iter()
        .rev()
        .find(|op| allows(verifier, token, Target::Repo(repo), *op))
        .map_or("none", Op::as_str)
}

#[test]
fn a_persons_token_allows_what_the_people_give_at_each_call() {
    let (_, book, verifier, token) = signed_in();
    let token = token.as_str();
    book.set("ada", holds(&[(one("mono"), Op::Write)], &[]));
    assert_eq!(most(&verifier, token, "mono"), "write");
    assert_eq!(most(&verifier, token, "docs"), "none");
    // A grant taken away, in the same second: the next call is refused.
    book.set("ada", holds(&[(one("mono"), Op::Read)], &[]));
    assert_eq!(most(&verifier, token, "mono"), "read");
    // A grant given: the same token reaches it at the next call.
    book.set(
        "ada",
        holds(&[(one("mono"), Op::Read), (one("docs"), Op::Admin)], &[]),
    );
    assert_eq!(most(&verifier, token, "docs"), "admin");
    // Every repository, and the server.
    book.set("ada", holds(&[(Repos::All, Op::Admin)], &[]));
    assert_eq!(most(&verifier, token, "team/web"), "admin");
    assert!(allows(&verifier, token, Target::Server, Op::Admin));
    book.set("ada", holds(&[(Repos::All, Op::Write)], &[]));
    assert!(!allows(&verifier, token, Target::Server, Op::Admin));
    // The users right, read the same way.
    assert!(
        verifier
            .check_users(token, Target::Repo("mono"), now())
            .is_err()
    );
    book.set("ada", holds(&[], &[one("mono")]));
    verifier
        .check_users(token, Target::Repo("mono"), now())
        .unwrap();
    assert_eq!(verifier.users_of(token, now()).unwrap().1, [one("mono")]);
    assert_eq!(most(&verifier, token, "mono"), "none");
    // And the account of the user, while it is one.
    verifier.check_account(token, now()).unwrap();
}

#[test]
fn a_persons_token_is_refused_once_its_user_or_its_key_is_gone() {
    let (_, book, verifier, token) = signed_in();
    let token = token.as_str();
    let read = Call {
        target: Target::Repo("mono"),
        op: Op::Read,
    };
    book.set("ada", holds(&[(one("mono"), Op::Read)], &[]));
    verifier.check(token, &read, now()).unwrap();
    for (gone, words) in [
        (Gone::Key, "SHA256:ada"),
        (Gone::User, "ada"),
        (Gone::Unread, "can't read"),
    ] {
        book.set("ada", Err(gone.clone()));
        for refused in [
            verifier.check(token, &read, now()).map(drop),
            verifier.check_account(token, now()).map(drop),
            verifier.caller(token, now()).map(drop),
            verifier.users_of(token, now()).map(drop),
        ] {
            match refused {
                Err(Refusal::Unauthenticated(why)) => {
                    assert!(why.contains(words), "{gone:?}: {why}");
                }
                other => panic!("{gone:?}: {other:?}"),
            }
        }
    }
    // Back, it is allowed again: nothing was kept of the refusal.
    book.set("ada", holds(&[(one("mono"), Op::Read)], &[]));
    verifier.check(token, &read, now()).unwrap();
}

#[test]
fn the_people_are_asked_by_the_key_of_a_sign_in_or_what_a_mint_asked() {
    let (key, book, verifier, token) = signed_in();
    book.set("ada", holds(&[(one("mono"), Op::Write)], &[]));
    assert!(allows(
        &verifier,
        token.as_str(),
        Target::Repo("mono"),
        Op::Read
    ));
    let minted = key
        .mint_person(
            &RealEnv::new(),
            &Person {
                user: "ada".to_owned(),
                via: Via::Asked {
                    repos: vec![one("mono"), one("team/web")],
                    op: Op::Read,
                },
                by: Some(MintedBy {
                    token: "00ff".to_owned(),
                    agent: None,
                }),
                expires: now() + Duration::from_mins(15),
            },
        )
        .unwrap();
    let caller = verifier
        .check(
            minted.as_str(),
            &Call {
                target: Target::Repo("mono"),
                op: Op::Read,
            },
            now(),
        )
        .unwrap();
    assert_eq!(caller.by.unwrap().token, "00ff");
    let asked = book.asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        [
            ("ada".to_owned(), Via::Key("SHA256:ada".to_owned())),
            (
                "ada".to_owned(),
                Via::Asked {
                    repos: vec![one("mono"), one("team/web")],
                    op: Op::Read,
                }
            ),
        ]
    );
}

#[test]
fn a_persons_token_never_mints() {
    let (_, book, verifier, token) = signed_in();
    book.set(
        "ada",
        holds(&[(Repos::All, Op::Admin)], &[Repos::All, one("mono")]),
    );
    for target in [Target::Repo("mono"), Target::Server] {
        assert!(matches!(
            verifier.check_mint(token.as_str(), target, now()),
            Err(Refusal::Denied(_))
        ));
    }
}

#[test]
fn the_narrowings_of_a_persons_token_narrow_what_the_people_give() {
    let (_, book, verifier, token) = signed_in();
    book.set(
        "ada",
        holds(
            &[(one("mono"), Op::Admin), (one("docs"), Op::Write)],
            &[one("mono")],
        ),
    );
    let narrowed = token
        .narrow(
            &RealEnv::new(),
            &[
                Narrowing::AtMost(Op::Read),
                Narrowing::Repo("mono".to_owned()),
            ],
        )
        .unwrap();
    let narrowed = narrowed.as_str();
    assert_eq!(most(&verifier, narrowed, "mono"), "read");
    assert_eq!(most(&verifier, narrowed, "docs"), "none");
    assert!(verifier.check_account(narrowed, now()).is_err());
    // A narrowing never gives what the people take away.
    book.set("ada", holds(&[(one("docs"), Op::Write)], &[]));
    assert_eq!(most(&verifier, narrowed, "mono"), "none");
    // Its time, too: past it, the token has expired.
    let soon = token
        .narrow(
            &RealEnv::new(),
            &[Narrowing::Until(now() + Duration::from_secs(5))],
        )
        .unwrap();
    let later = now() + Duration::from_secs(6);
    match verifier.check(
        soon.as_str(),
        &Call {
            target: Target::Repo("docs"),
            op: Op::Read,
        },
        later,
    ) {
        Err(Refusal::Unauthenticated(why)) => assert!(why.contains("expired"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_rights_read_and_the_answers_are_kept_while_the_people_are_the_same() {
    let (_, book, verifier, token) = signed_in();
    let token = token.as_str();
    book.set("ada", holds(&[(one("mono"), Op::Write)], &[]));
    let read = Call {
        target: Target::Repo("mono"),
        op: Op::Read,
    };
    verifier.check(token, &read, now()).unwrap();
    let asked = book.questions();
    for _ in 0..10 {
        verifier.check(token, &read, now()).unwrap();
        verifier.caller(token, now()).unwrap();
    }
    // In the next second too: the people did not change.
    verifier
        .check(token, &read, now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(book.questions(), asked);
    // Changed, they are asked again, once.
    book.set("ada", holds(&[(one("mono"), Op::Write)], &[]));
    verifier.check(token, &read, now()).unwrap();
    verifier.check(token, &read, now()).unwrap();
    assert_eq!(book.questions(), asked + 1);
}

#[test]
fn a_checker_without_people_refuses_a_persons_token() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let verifier = Verifier::new(key.public());
    let token = key
        .mint_person(
            &env,
            &Person {
                user: "ada".to_owned(),
                via: Via::Key("SHA256:ada".to_owned()),
                by: None,
                expires: now() + Duration::from_hours(8),
            },
        )
        .unwrap();
    match verifier.caller(token.as_str(), now()) {
        Err(Refusal::Unauthenticated(why)) => assert!(why.contains("people"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_token_of_written_rights_keeps_them_and_the_people_are_not_asked() {
    let (key, book, verifier, _) = signed_in();
    book.set("ada", Err(Gone::User));
    let written = key
        .mint_rights(
            &RealEnv::new(),
            &Rights {
                user: "ada".to_owned(),
                grants: vec![(one("mono"), Op::Write)],
                users: vec![one("mono")],
                mint: vec![],
                manage: Vec::new(),
                create: false,
                by: None,
                expires: now() + Duration::from_hours(8),
            },
        )
        .unwrap();
    let written = written.as_str();
    assert_eq!(most(&verifier, written, "mono"), "write");
    verifier
        .check_users(written, Target::Repo("mono"), now())
        .unwrap();
    assert_eq!(book.questions(), 0);
}

#[test]
fn a_persons_token_is_minted_only_whole() {
    let env = RealEnv::new();
    let key = RootKey::generate(&env).unwrap();
    let by = || MintedBy {
        token: "00ff".to_owned(),
        agent: None,
    };
    let asked = |repos: &[&str], op| Via::Asked {
        repos: repos.iter().map(|repo| one(repo)).collect(),
        op,
    };
    let key_of = |fingerprint: &str| Via::Key(fingerprint.to_owned());
    for (user, via, by) in [
        ("", key_of("SHA256:ada"), None),
        ("ada", key_of(""), None),
        ("ada", key_of("SHA256:ada"), Some(by())),
        ("ada", asked(&["mono"], Op::Read), None),
        ("ada", asked(&[], Op::Read), Some(by())),
        ("ada", asked(&["*"], Op::Read), Some(by())),
        ("ada", asked(&[""], Op::Read), Some(by())),
        ("ada", asked(&["mono"], Op::Admin), Some(by())),
    ] {
        let person = Person {
            user: user.to_owned(),
            via: via.clone(),
            by,
            expires: now() + Duration::from_hours(1),
        };
        assert!(
            matches!(
                key.mint_person(&env, &person),
                Err(TokenError::Invalid { .. })
            ),
            "{user:?} {via:?}"
        );
    }
}
