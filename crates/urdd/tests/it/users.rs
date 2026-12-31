//! The users of a data folder: a file per user, read strictly and written whole; the
//! commands that make users, add and remove their keys and grant them repositories; and
//! the rights a sign-in with each key gives.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;

use common::keys::TestKey;
use common::{folder_with, run, write_file};
use urd_auth::{Op, Repos};
use urd_env::{Env as _, Fs as _, RealEnv};
use urdd::registry::{Record, Registry, RepoId};
use urdd::roster::Roster;
use urdd::users::{self, Access, User, UserName, UsersError};
use urdd::{Config, RepoName};

fn name(text: &str) -> UserName {
    UserName::new(text).unwrap()
}

/// The id the table of [`names`] gives the `n`th repository.
fn id(n: u8) -> RepoId {
    format!("{n:02x}").repeat(16).parse().unwrap()
}

/// A table of the repositories `repos`, the `n`th of the id [`id`]`(n)`.
fn names(repos: &[&str]) -> Registry {
    Registry::of(repos.iter().zip(1..).map(|(repo, n)| Record {
        id: id(n),
        name: RepoName::new(*repo).unwrap(),
        public: false,
        made_by: String::new(),
        made: 0,
    }))
}

fn scope(repos: &[&str]) -> BTreeSet<String> {
    repos.iter().map(|repo| (*repo).to_owned()).collect()
}

fn one(repo: &str) -> Repos {
    Repos::One(repo.to_owned())
}

#[test]
fn user_names_are_short_lowercase_and_safe_as_file_names() {
    for good in ["ada", "a", "bob.smith", "ci-bot_2", "0day", &"a".repeat(64)] {
        assert_eq!(UserName::new(good).unwrap().as_str(), good);
    }
    for bad in [
        "",
        "Ada",
        ".ada",
        "-ada",
        "_ada",
        "ada.",
        "a/b",
        "a b",
        "ada\n",
        "con",
        "nul.txt",
        "café",
        "*",
        &"a".repeat(65),
    ] {
        assert!(UserName::new(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_user_file_reads_as_it_is_written() {
    let ada = TestKey::new(1, "ada@laptop");
    let ci = TestKey::new(2, "");
    let mut user = User::new(name("ada"));
    user.set("*", Access::Op(Op::Read)).unwrap();
    user.set("mono", Access::Op(Op::Write)).unwrap();
    user.set("team/web", Access::Users).unwrap();
    user.add_key(users::UserKey {
        line: ada.line().parse().unwrap(),
        scope: scope(&["*"]),
        max_op: None,
        added_by: "urdd".to_owned(),
        added: 1_798_650_000,
    })
    .unwrap();
    user.add_key(users::UserKey {
        line: ci.line().parse().unwrap(),
        scope: scope(&["mono", "team/web"]),
        max_op: Some(Op::Write),
        added_by: "bob \"the\" admin".to_owned(),
        added: 1_798_650_001,
    })
    .unwrap();
    let names = names(&["mono", "team/web"]);
    let text = user.to_toml(&names).unwrap();
    assert!(text.contains("max_op = \"write\""), "{text}");
    // The repositories by id, each with its name to show.
    assert!(text.contains("format = 2\n"), "{text}");
    assert!(
        text.contains(&format!("\"{}\" = \"write\" # mono\n", id(1))),
        "{text}"
    );
    assert!(
        text.contains(&format!("users = [\n    \"{}\", # team/web\n]", id(2))),
        "{text}"
    );
    assert!(!text.contains("\"mono\""), "{text}");
    assert_eq!(User::parse(&name("ada"), &text, &names).unwrap(), user);
    let shown = users::shown(&user);
    assert!(
        shown.contains("(scope mono team/web, at most write, added by bob"),
        "{shown}"
    );
    assert!(shown.contains("(scope *, added by urdd"), "{shown}");
    // What an admin writes by hand reads too: a key without its scope reaches every
    // repository.
    let by_hand = format!(
        "users = [\"mono\"]\n\n[grants]\n\"*\" = \"read\"\n\n[[keys]]\nkey = \"{}\"\n",
        ada.line()
    );
    let read = User::parse(&name("ada"), &by_hand, &names).unwrap();
    assert_eq!(read.keys.len(), 1);
    assert_eq!(read.keys[0].scope, scope(&["*"]));
    assert_eq!(read.keys[0].max_op, None);
    assert_eq!(read.keys[0].line.comment, "ada@laptop");
    assert_eq!(read.grants.get("*"), Some(&Op::Read));
    assert_eq!(read.users, scope(&["mono"]));
    assert_eq!(
        User::parse(&name("ada"), "", &names).unwrap(),
        User::new(name("ada"))
    );
}

#[test]
fn a_repository_the_server_does_not_hold_is_left_out_of_a_user_and_never_written() {
    let key = TestKey::new(1, "k").line();
    let names = names(&["mono"]);
    // By name, in a file of before ids; by id in one of now; in a grant, the users right
    // and a key's scope alike. A key left with no repository reaches none.
    let gone = id(9);
    for text in [
        format!(
            "users = [\"web\"]\n[grants]\nmono = \"read\"\nweb = \"write\"\n\
             [[keys]]\nkey = \"{key}\"\nscope = [\"web\"]\n"
        ),
        format!(
            "format = 2\nusers = [\"{gone}\"]\n[grants]\n\"{}\" = \"read\"\n\"{gone}\" = \
             \"write\"\n[[keys]]\nkey = \"{key}\"\nscope = [\"{gone}\"]\n",
            id(1)
        ),
    ] {
        let read = User::parse(&name("ada"), &text, &names).unwrap();
        assert_eq!(
            read.grants.iter().collect::<Vec<_>>(),
            [(&"mono".to_owned(), &Op::Read)],
            "{text}"
        );
        assert!(read.users.is_empty(), "{text}");
        assert!(read.keys[0].scope.is_empty(), "{text}");
        assert_eq!(read.rights(&read.keys[0].scope), (Vec::new(), Vec::new()));
    }
    // A repository named as no repository of the table is never written.
    let mut user = User::new(name("ada"));
    user.set("web", Access::Op(Op::Read)).unwrap();
    let error = user.to_toml(&names).unwrap_err();
    assert_eq!(error.to_string(), "there is no repository named \"web\"");
    // The scope of what a user made is written as it is, and read back.
    let mut user = User::new(name("ada"));
    user.add_key(users::UserKey {
        line: key.parse().unwrap(),
        scope: scope(&["+created:forge"]),
        max_op: Some(Op::Write),
        added_by: "forge".to_owned(),
        added: 1,
    })
    .unwrap();
    let text = user.to_toml(&names).unwrap();
    assert!(
        text.contains("scope = [\n    \"+created:forge\",\n]"),
        "{text}"
    );
    assert_eq!(User::parse(&name("ada"), &text, &names).unwrap(), user);
}

#[test]
fn a_user_file_that_breaks_the_format_is_refused_with_why() {
    let key = TestKey::new(1, "k").line();
    let rsa = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7 x";
    let cases = [
        ("not toml", "this is = = not toml", "TOML"),
        ("unknown key", "colour = \"red\"\n", "colour"),
        (
            "unknown key of a key",
            &format!("[[keys]]\nkey = \"{key}\"\ncolour = 1\n"),
            "colour",
        ),
        (
            "an operation that is none",
            "[grants]\nmono = \"delete\"\n",
            "delete",
        ),
        ("users as a grant", "[grants]\nmono = \"users\"\n", "users"),
        (
            "a repository's bad name",
            "[grants]\n\"Mono\" = \"read\"\n",
            "Mono",
        ),
        ("users of a bad name", "users = [\"../x\"]\n", "../x"),
        (
            "a key that is none",
            "[[keys]]\nkey = \"ssh-ed25519 AAAA\"\n",
            "key",
        ),
        (
            "an RSA key",
            &format!("[[keys]]\nkey = \"{rsa}\"\n"),
            "unsupported-key",
        ),
        (
            "a key twice",
            &format!("[[keys]]\nkey = \"{key}\"\n[[keys]]\nkey = \"{key}\"\n"),
            "twice",
        ),
        (
            "a format of another version",
            "format = 3\n",
            "format: this version reads 2",
        ),
        (
            "a name where an id is",
            "format = 2\n[grants]\nmono = \"read\"\n",
            "is not the id of a repository",
        ),
        (
            "the scope of what no user made",
            &format!("[[keys]]\nkey = \"{key}\"\nscope = [\"+created:Ada\"]\n"),
            "Ada",
        ),
        (
            "the scope of what a user made as a grant",
            "[grants]\n\"+created:ada\" = \"read\"\n",
            "+created:ada",
        ),
        (
            "a scope of a bad name",
            &format!("[[keys]]\nkey = \"{key}\"\nscope = [\"A\"]\n"),
            "A",
        ),
        (
            "a cap that is no operation",
            &format!("[[keys]]\nkey = \"{key}\"\nmax_op = \"users\"\n"),
            "max_op",
        ),
        (
            "a cap that is no string",
            &format!("[[keys]]\nkey = \"{key}\"\nmax_op = 2\n"),
            "max_op",
        ),
        (
            "a negative time",
            &format!("[[keys]]\nkey = \"{key}\"\nadded = -1\n"),
            "added",
        ),
        ("grants not a table", "grants = 1\n", "grants"),
    ];
    let names = names(&["mono"]);
    for (what, text, said) in cases {
        let error = User::parse(&name("ada"), text, &names).unwrap_err();
        assert!(error.contains(said), "{what}: {error}");
    }
}

#[test]
fn a_grant_replaces_what_the_user_may_do_and_none_takes_it_all_away() {
    let mut user = User::new(name("ada"));
    user.set("mono", Access::Op(Op::Admin)).unwrap();
    user.set("mono", Access::Op(Op::Read)).unwrap();
    assert_eq!(user.grants.get("mono"), Some(&Op::Read));
    user.set("mono", Access::Users).unwrap();
    assert_eq!(user.grants.get("mono"), Some(&Op::Read));
    assert_eq!(user.users, scope(&["mono"]));
    user.set("mono", Access::None).unwrap();
    assert!(user.grants.is_empty() && user.users.is_empty());
    for bad in ["", "Mono", "a//b", "../x"] {
        assert!(matches!(
            user.set(bad, Access::Op(Op::Read)),
            Err(UsersError::Invalid(_))
        ));
    }
    for (text, access) in [
        ("read", Access::Op(Op::Read)),
        ("write", Access::Op(Op::Write)),
        ("admin", Access::Op(Op::Admin)),
        ("users", Access::Users),
        ("none", Access::None),
    ] {
        assert_eq!(text.parse::<Access>().unwrap(), access);
        assert_eq!(access.to_string(), text);
    }
    assert!("delete".parse::<Access>().is_err());
}

#[test]
fn a_key_signs_in_with_the_users_grants_within_its_scope() {
    let mut user = User::new(name("ada"));
    user.set("*", Access::Op(Op::Read)).unwrap();
    user.set("mono", Access::Op(Op::Write)).unwrap();
    user.set("docs", Access::Op(Op::Admin)).unwrap();
    user.set("team/web", Access::Users).unwrap();
    // The whole of them, for a key of every repository.
    let (grants, managed) = user.rights(&scope(&["*"]));
    assert_eq!(
        grants,
        [
            (Repos::All, Op::Read),
            (one("docs"), Op::Admin),
            (one("mono"), Op::Write)
        ]
    );
    assert_eq!(managed, [one("team/web")]);
    // Within a scope: what reaches each repository of it, the most of two.
    let (grants, managed) = user.rights(&scope(&["mono", "other", "team/web"]));
    assert_eq!(
        grants,
        [
            (one("mono"), Op::Write),
            (one("other"), Op::Read),
            (one("team/web"), Op::Read)
        ]
    );
    assert_eq!(managed, [one("team/web")]);
    // The users right of every repository gives that of each repository of the scope.
    user.set("*", Access::Users).unwrap();
    let (_, managed) = user.rights(&scope(&["mono", "docs"]));
    assert_eq!(managed, [one("docs"), one("mono")]);
    let (_, managed) = user.rights(&scope(&["*"]));
    assert_eq!(managed, [Repos::All, one("team/web")]);
    // A user with no grant gets none.
    let nobody = User::new(name("bob"));
    assert_eq!(nobody.rights(&scope(&["*"])), (vec![], vec![]));
}

#[test]
fn a_key_with_a_cap_signs_in_with_no_more_and_without_the_users_right() {
    let mut user = User::new(name("ada"));
    user.set("*", Access::Op(Op::Admin)).unwrap();
    user.set("mono", Access::Op(Op::Read)).unwrap();
    user.set("*", Access::Users).unwrap();
    let key = |repos: &[&str], max_op| users::UserKey {
        line: TestKey::new(1, "k").line().parse().unwrap(),
        scope: scope(repos),
        max_op,
        added_by: "lead".to_owned(),
        added: 0,
    };
    // No cap: the user's rights within the scope, as they are.
    assert_eq!(
        user.rights_with(&key(&["*"], None)),
        user.rights(&scope(&["*"]))
    );
    // Capped at write: no grant above it, and no users right, which is an admin's to give.
    let (grants, managed) = user.rights_with(&key(&["*"], Some(Op::Write)));
    assert_eq!(grants, [(Repos::All, Op::Write), (one("mono"), Op::Read)]);
    assert_eq!(managed, []);
    let (grants, managed) = user.rights_with(&key(&["mono"], Some(Op::Read)));
    assert_eq!(grants, [(one("mono"), Op::Read)]);
    assert_eq!(managed, []);
    // A cap of admin caps nothing.
    assert_eq!(
        user.rights_with(&key(&["mono"], Some(Op::Admin))),
        user.rights(&scope(&["mono"]))
    );
}

/// Adds the key of the line `line` to `user` of the data folder `dir`, with the scope
/// `repos` and no cap, as the program does.
async fn add_key(
    dir: &std::path::Path,
    user: &str,
    line: &str,
    repos: &[&str],
) -> Result<users::UserKey, UsersError> {
    users::add_key(&RealEnv::new(), dir, user, line, scope(repos), None, "urdd").await
}

#[test]
fn the_commands_make_users_add_and_remove_keys_and_grant_repositories() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        assert_eq!(users::list(&env, &dir).await.unwrap(), Vec::<String>::new());
        assert!(
            users::read(&env, &dir, &name("ada"))
                .await
                .unwrap()
                .is_none()
        );
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        assert!(matches!(
            users::add(&env, &dir, "ada", "urdd").await,
            Err(UsersError::Exists(_))
        ));
        assert!(matches!(
            users::add(&env, &dir, "Ada", "urdd").await,
            Err(UsersError::Invalid(_))
        ));
        users::add(&env, &dir, "bob", "urdd").await.unwrap();
        assert_eq!(users::list(&env, &dir).await.unwrap(), ["ada", "bob"]);

        let laptop = TestKey::new(1, "ada@laptop");
        let added = add_key(&dir, "ada", &laptop.line(), &["*"]).await.unwrap();
        assert_eq!(added.line.key, laptop.key());
        assert_eq!(added.added_by, "urdd");
        let now = env
            .now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(added.added.abs_diff(now) < 60, "{} {now}", added.added);
        assert!(matches!(
            add_key(&dir, "ada", &laptop.line(), &["*"]).await,
            Err(UsersError::Exists(_))
        ));
        // Another user may hold the same key: it signs in as whoever it names.
        add_key(&dir, "bob", &laptop.line(), &["mono"])
            .await
            .unwrap();
        assert!(matches!(
            add_key(&dir, "carol", &laptop.line(), &["*"]).await,
            Err(UsersError::NoUser(_))
        ));
        let rsa = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7 x";
        match add_key(&dir, "ada", rsa, &["*"]).await {
            Err(UsersError::Invalid(why)) => assert!(why.contains("unsupported-key"), "{why}"),
            other => panic!("{other:?}"),
        }

        users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Write), "urdd")
            .await
            .unwrap();
        let ada = users::grant(&env, &dir, "ada", "*", Access::Users, "urdd")
            .await
            .unwrap();
        assert_eq!(ada.grants.get("mono"), Some(&Op::Write));
        assert_eq!(ada.users, scope(&["*"]));
        let read = users::read(&env, &dir, &name("ada"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read, ada);

        assert!(matches!(
            users::remove_key(&env, &dir, "ada", "SHA256:nothing", "urdd").await,
            Err(UsersError::NoKey(_))
        ));
        let removed = users::remove_key(&env, &dir, "ada", &laptop.fingerprint(), "urdd")
            .await
            .unwrap();
        assert_eq!(removed.line.key, laptop.key());
        let read = users::read(&env, &dir, &name("ada"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.keys, []);
        // Each user's file is a file of the folder's `users/`, which a server reads whole at
        // its start.
        let roster = Roster::load(&env, &dir).await.unwrap();
        assert_eq!(roster.names().len(), 2);
    });
}

#[test]
fn a_key_added_with_a_cap_keeps_it_in_its_file() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        users::add(&env, &dir, "bob", "urdd").await.unwrap();
        let key = TestKey::new(1, "bob@ci");
        let capped = users::add_key(
            &env,
            &dir,
            "bob",
            &key.line(),
            scope(&["mono"]),
            Some(Op::Write),
            "urdd",
        )
        .await
        .unwrap();
        assert_eq!(capped.max_op, Some(Op::Write));
        let bob = users::read(&env, &dir, &name("bob"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bob.keys, [capped]);
    });
}

#[test]
fn a_write_cut_short_leaves_the_user_as_it_was() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        let file = dir.join(users::USERS_DIR).join("ada.toml");
        let before = common::read_file(&file).unwrap();
        // A write cut short leaves its draft beside the file: neither the user, nor the
        // list, nor a server at its start reads it, and the next write replaces it.
        let draft = dir.join(users::USERS_DIR).join("ada.toml.new");
        write_file(&draft, b"garbage, half written");
        write_file(&dir.join(users::USERS_DIR).join("bob.toml.new"), b"x");
        assert_eq!(common::read_file(&file).unwrap(), before);
        assert_eq!(users::list(&env, &dir).await.unwrap(), ["ada"]);
        let roster = Roster::load(&env, &dir).await.unwrap();
        assert_eq!(roster.names(), ["ada"]);
        users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Read), "urdd")
            .await
            .unwrap();
        assert!(env.fs().metadata(&draft).is_err());
        let read = users::read(&env, &dir, &name("ada"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.grants.get("mono"), Some(&Op::Read));
        // A file broken by hand is refused, and says which.
        write_file(&file, b"[grants]\nmono = \"delete\"\n");
        match users::read(&env, &dir, &name("ada")).await {
            Err(error @ UsersError::Folder(_)) => {
                assert!(error.to_string().contains("ada.toml"), "{error}");
            }
            other => panic!("{other:?}"),
        }
        assert!(Roster::load(&env, &dir).await.is_err());
        // A file of another name is no user's.
        write_file(&dir.join(users::USERS_DIR).join("Not A User.toml"), b"");
        write_file(&file, b"");
        assert_eq!(users::list(&env, &dir).await.unwrap(), ["ada"]);
    });
}

#[test]
fn writers_of_one_user_wait_for_each_other() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for seed in 1..=16_u8 {
            let (env, dir) = (env.clone(), dir.clone());
            tasks.spawn(async move {
                let key = TestKey::new(seed, &format!("key {seed}"));
                users::add_key(&env, &dir, "ada", &key.line(), scope(&["*"]), None, "urdd")
                    .await
                    .unwrap();
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        let ada = users::read(&env, &dir, &name("ada"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ada.keys.len(), 16);
    });
}
