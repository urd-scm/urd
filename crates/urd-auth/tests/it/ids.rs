//! Repositories by id, and the manage right.
//!
//! - A fact of `id:<id>` reaches the repository the server found of that id, whatever the
//!   call names it, and never another repository that takes one of its names; a fact of a
//!   name reaches, by that name alone, whichever repository the call finds by it. The name
//!   a token carries beside an id is shown, never checked.
//! - The manage right renames, deletes, restores and purges: held on a repository, on `*`
//!   or on `+created`; `admin` of a repository holds it there, `write` and `create` do not;
//!   it reads nothing.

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

use biscuit_auth::UnverifiedBiscuit;
use urd_auth::{
    Call, Gone, Grant, Held, MintedBy, Narrowing, Op, People, Person, Refusal, Repos, Rights,
    RootKey, Target, Token, Verifier, Via,
};
use urd_env::RealEnv;

/// A time well after 1970, to the second.
fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_hours(500_000)
}

/// The id of the repository `web`, first named `ada/web`.
const X: &str = "00112233445566778899aabbccddeeff";

/// The id of another repository, which takes a name `web` had.
const Y: &str = "ffeeddccbbaa99887766554433221100";

/// The repository of the id `id`, as the call named it `name`.
fn known<'a>(name: &'a str, id: &'a str) -> Target<'a> {
    Target::Known { name, id }
}

/// The people of a test: what the one person holds, who made which repository (by the
/// value the checker asks with), and the questions asked.
#[derive(Default)]
struct World {
    version: AtomicU64,
    held: Mutex<Option<Held>>,
    made: Mutex<BTreeSet<(String, String)>>,
    asked: Mutex<Vec<Via>>,
}

impl People for World {
    fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    fn rights(&self, _: &str, via: &Via) -> Result<Held, Gone> {
        self.asked.lock().unwrap().push(via.clone());
        self.held.lock().unwrap().clone().ok_or(Gone::User)
    }

    fn made(&self, user: &str, repo: &str) -> bool {
        self.made
            .lock()
            .unwrap()
            .contains(&(user.to_owned(), repo.to_owned()))
    }
}

impl World {
    /// Sets what the person holds, and moves the version on.
    fn hold(&self, grants: &[(Repos, Op)]) {
        *self.held.lock().unwrap() = Some(Held {
            grants: grants.to_vec(),
            users: Vec::new(),
        });
        self.version.fetch_add(1, Ordering::SeqCst);
    }

    /// Records that `user` made the repository of `repo`, and moves the version on.
    fn make(&self, user: &str, repo: &str) {
        self.made
            .lock()
            .unwrap()
            .insert((user.to_owned(), repo.to_owned()));
        self.version.fetch_add(1, Ordering::SeqCst);
    }
}

/// A key, its people, and the checker that reads them.
fn world() -> (RootKey, Arc<World>, Verifier) {
    let key = RootKey::generate(&RealEnv::new()).unwrap();
    let people = Arc::new(World::default());
    let verifier = Verifier::new(key.public()).with_people(Arc::clone(&people) as _);
    (key, people, verifier)
}

/// A token of written rights of `user`, as `fill` says.
fn written(key: &RootKey, user: &str, fill: impl FnOnce(&mut Rights)) -> Token {
    let mut rights = Rights {
        user: user.to_owned(),
        grants: Vec::new(),
        users: Vec::new(),
        mint: Vec::new(),
        manage: Vec::new(),
        create: false,
        by: None,
        expires: now() + Duration::from_hours(1),
    };
    fill(&mut rights);
    key.mint_rights(&RealEnv::new(), &rights).unwrap()
}

/// Whether `answer` allowed; panics on a token that is not good.
fn allowed<T: std::fmt::Debug>(answer: Result<T, Refusal>) -> bool {
    match answer {
        Ok(_) => true,
        Err(Refusal::Denied(_)) => false,
        Err(other) => panic!("{other:?}"),
    }
}

/// Whether `token` allows `op` on `target`.
fn allows(verifier: &Verifier, token: &Token, target: Target<'_>, op: Op) -> bool {
    allowed(verifier.check(token.as_str(), &Call { target, op }, now()))
}

/// Whether `token` manages `target`.
fn manages(verifier: &Verifier, token: &Token, target: Target<'_>) -> bool {
    allowed(verifier.check_manage(token.as_str(), target, now()))
}

#[test]
fn a_right_by_id_reaches_its_repository_by_any_name_and_no_other() {
    let (key, _, verifier) = world();
    let token = written(&key, "ci", |rights| {
        rights.grants = vec![(Repos::of_id(X, "ada/web"), Op::Write)];
    });
    for name in ["ada/web", "team/web", "anything"] {
        assert!(
            allows(&verifier, &token, known(name, X), Op::Write),
            "{name}"
        );
        assert!(
            allows(&verifier, &token, known(name, X), Op::Read),
            "{name}"
        );
        assert!(
            !allows(&verifier, &token, known(name, X), Op::Admin),
            "{name}"
        );
    }
    // Another repository that took its name is not reached, nor a name of no known id.
    assert!(!allows(&verifier, &token, known("ada/web", Y), Op::Read));
    assert!(!allows(
        &verifier,
        &token,
        Target::Repo("ada/web"),
        Op::Read
    ));
    // Nor the id's text as a name.
    let id = format!("id:{X}");
    assert!(!allows(&verifier, &token, Target::Repo(&id), Op::Read));
}

#[test]
fn a_right_by_name_reaches_by_that_name_alone_whichever_repository_holds_it() {
    let (key, _, verifier) = world();
    let token = written(&key, "ci", |rights| {
        rights.grants = vec![(Repos::One("ada/web".to_owned()), Op::Read)];
    });
    assert!(allows(&verifier, &token, known("ada/web", X), Op::Read));
    assert!(allows(&verifier, &token, Target::Repo("ada/web"), Op::Read));
    // The name taken by another repository: the limit of a token by name.
    assert!(allows(&verifier, &token, known("ada/web", Y), Op::Read));
    // The repository by its new name: not by this token.
    assert!(!allows(&verifier, &token, known("team/web", X), Op::Read));
}

#[test]
fn the_name_beside_an_id_is_shown_and_never_checked() {
    let (key, _, verifier) = world();
    let token = written(&key, "ci", |rights| {
        rights.grants = vec![(Repos::of_id(X, "ada/web"), Op::Read)];
        rights.mint = vec![Repos::of_id(Y, "docs")];
    });
    let read = UnverifiedBiscuit::from_base64(token.as_str()).unwrap();
    let block = read.print_block_source(0).unwrap();
    for fact in [
        format!("right(\"id:{X}\", \"read\")"),
        format!("name(\"id:{X}\", \"ada/web\")"),
        format!("mint(\"id:{Y}\")"),
        format!("name(\"id:{Y}\", \"docs\")"),
    ] {
        assert!(block.contains(&fact), "{fact} in {block}");
    }
    // A name given beside an id reaches nothing by itself.
    assert!(!allows(
        &verifier,
        &token,
        Target::Repo("ada/web"),
        Op::Read
    ));
    assert!(!allows(&verifier, &token, known("ada/web", Y), Op::Read));
}

#[test]
fn a_grant_by_hand_the_users_right_and_the_mint_right_name_repositories_by_id_too() {
    let (key, _, verifier) = world();
    let env = RealEnv::new();
    let by_hand = key
        .mint(
            &env,
            &Grant {
                user: "ci".to_owned(),
                repos: Repos::of_id(X, "ada/web"),
                op: Op::Read,
                expires: now() + Duration::from_hours(1),
            },
        )
        .unwrap();
    assert!(allows(&verifier, &by_hand, known("team/web", X), Op::Read));
    assert!(!allows(&verifier, &by_hand, known("ada/web", Y), Op::Read));
    let rights = written(&key, "forge", |rights| {
        rights.users = vec![Repos::of_id(X, "ada/web")];
        rights.mint = vec![Repos::of_id(X, "ada/web")];
    });
    let (token, now) = (rights.as_str(), now());
    assert!(allowed(verifier.check_users(
        token,
        known("team/web", X),
        now
    )));
    assert!(!allowed(verifier.check_users(
        token,
        known("ada/web", Y),
        now
    )));
    assert!(allowed(verifier.check_mint(
        token,
        known("team/web", X),
        now
    )));
    assert!(!allowed(verifier.check_mint(
        token,
        known("ada/web", Y),
        now
    )));
    let (_, managed) = verifier.users_of(token, now).unwrap();
    assert_eq!(
        managed,
        [Repos::Id {
            id: format!("id:{X}"),
            name: "ada/web".to_owned()
        }]
    );
}

#[test]
fn an_answer_kept_within_its_second_holds_for_one_repository_alone() {
    let (key, _, verifier) = world();
    let by_id = written(&key, "ci", |rights| {
        rights.grants = vec![(Repos::of_id(X, "a"), Op::Read)];
    });
    let by_name = written(&key, "ci", |rights| {
        rights.grants = vec![(Repos::One("a".to_owned()), Op::Read)];
    });
    // The same name, the same second: the repository it names changed between the calls.
    for _ in 0..2 {
        assert!(allows(&verifier, &by_id, known("a", X), Op::Read));
        assert!(!allows(&verifier, &by_id, known("a", Y), Op::Read));
        assert!(allows(&verifier, &by_name, known("a", Y), Op::Read));
        assert!(!allows(&verifier, &by_name, known("b", X), Op::Read));
    }
}

#[test]
fn manage_is_held_on_a_repository_every_one_or_those_made_and_reads_nothing() {
    let (key, people, verifier) = world();
    let one = written(&key, "ops", |rights| {
        rights.manage = vec![Repos::of_id(X, "ada/web")];
    });
    assert!(manages(&verifier, &one, known("team/web", X)));
    assert!(!manages(&verifier, &one, known("ada/web", Y)));
    for op in Op::ALL {
        assert!(!allows(&verifier, &one, known("ada/web", X), op), "{op}");
    }
    let every = written(&key, "ops", |rights| rights.manage = vec![Repos::All]);
    assert!(manages(&verifier, &every, known("ada/web", X)));
    assert!(manages(&verifier, &every, Target::Repo("lost")));
    // What its user made, by the id the checker knows: made now, or not.
    let made = written(&key, "forge", |rights| rights.manage = vec![Repos::Created]);
    assert!(!manages(&verifier, &made, known("ada/web", X)));
    people.make("forge", &format!("id:{X}"));
    assert!(manages(&verifier, &made, known("ada/web", X)));
    assert!(!manages(&verifier, &made, known("ada/web", Y)));
    // The create right alone manages nothing, not even what it made.
    let creates = written(&key, "forge", |rights| rights.create = true);
    assert!(!manages(&verifier, &creates, known("ada/web", X)));
}

#[test]
fn admin_of_a_repository_manages_it_and_write_does_not() {
    let (key, _, verifier) = world();
    let env = RealEnv::new();
    let admin = written(&key, "ada", |rights| {
        rights.grants = vec![(Repos::of_id(X, "ada/web"), Op::Admin)];
    });
    assert!(manages(&verifier, &admin, known("team/web", X)));
    assert!(!manages(&verifier, &admin, known("ada/web", Y)));
    let writes = written(&key, "ada", |rights| {
        rights.grants = vec![(Repos::of_id(X, "ada/web"), Op::Write)];
    });
    assert!(!manages(&verifier, &writes, known("ada/web", X)));
    let server = key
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
    assert!(manages(&verifier, &server, known("ada/web", X)));
    assert!(manages(&verifier, &server, Target::Server));
    // Narrowed to writing, an admin manages nothing; narrowed to a name, by that name.
    let narrowed = server
        .narrow(&env, &[Narrowing::AtMost(Op::Write)])
        .unwrap();
    assert!(!manages(&verifier, &narrowed, known("ada/web", X)));
    let narrowed = server
        .narrow(&env, &[Narrowing::Repo("ada/web".to_owned())])
        .unwrap();
    assert!(manages(&verifier, &narrowed, known("ada/web", X)));
    assert!(!manages(&verifier, &narrowed, known("team/web", X)));
}

#[test]
fn a_persons_grants_by_id_reach_by_id_and_admin_manages() {
    let (key, people, verifier) = world();
    let env = RealEnv::new();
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
    people.hold(&[(Repos::of_id(X, "ada/web"), Op::Admin)]);
    assert!(allows(&verifier, &token, known("team/web", X), Op::Write));
    assert!(manages(&verifier, &token, known("team/web", X)));
    assert!(!allows(&verifier, &token, known("ada/web", Y), Op::Read));
    assert!(!manages(&verifier, &token, known("ada/web", Y)));
    people.hold(&[(Repos::of_id(X, "ada/web"), Op::Write)]);
    assert!(allows(&verifier, &token, known("team/web", X), Op::Write));
    assert!(!manages(&verifier, &token, known("team/web", X)));
}

#[test]
fn a_minted_persons_token_asks_for_repositories_by_id() {
    let (key, people, verifier) = world();
    let asked = vec![Repos::of_id(X, "ada/web"), Repos::One("old".to_owned())];
    let token = key
        .mint_person(
            &RealEnv::new(),
            &Person {
                user: "ada".to_owned(),
                via: Via::Asked {
                    repos: asked.clone(),
                    op: Op::Write,
                },
                by: Some(MintedBy {
                    token: "00ff".to_owned(),
                    agent: None,
                }),
                expires: now() + Duration::from_mins(15),
            },
        )
        .unwrap();
    people.hold(&[(Repos::of_id(X, "ada/web"), Op::Write)]);
    assert!(allows(&verifier, &token, known("team/web", X), Op::Write));
    // What the people were asked: the repositories as the token names them, in order, the
    // name beside each id.
    let mut sorted = asked;
    sorted.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(
        people.asked.lock().unwrap().clone(),
        [Via::Asked {
            repos: sorted,
            op: Op::Write
        }]
    );
    let block = UnverifiedBiscuit::from_base64(token.as_str())
        .unwrap()
        .print_block_source(0)
        .unwrap();
    assert!(
        block.contains(&format!("name(\"id:{X}\", \"ada/web\")")),
        "{block}"
    );
}
