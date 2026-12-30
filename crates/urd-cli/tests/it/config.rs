//! Configuration: where the user's file is on each system, what wins over what, and what a
//! file that is not valid gives.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use support::{in_sim, mkdir, on_real, snapshot, vars, write};
use urd_cli::config::{self, Config, MAX_FILE_LEN, Remotes, Setting, Source, user_file};
use urd_cli::{Code, Context, Details, Failure, System, Vars};
use urd_env::Env as _;
use urd_types::changeset::Person;

// ----- where the user's file is -----

fn file_on(system: System, pairs: &[(&str, &str)]) -> Option<PathBuf> {
    user_file(system, &Vars::new(vars(pairs), system), Path::new("/w"))
}

/// `base` joined with each name, as the code joins them.
fn joined(base: &str, names: &[&str]) -> PathBuf {
    names
        .iter()
        .fold(PathBuf::from(base), |path, name| path.join(name))
}

#[test]
fn the_users_file_on_unix() {
    let unix = |pairs: &[(&str, &str)]| file_on(System::Unix, pairs);
    assert_eq!(unix(&[]), None);
    assert_eq!(
        unix(&[("HOME", "/h")]),
        Some(joined("/h", &[".config", "urd", "config.toml"]))
    );
    assert_eq!(
        unix(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]),
        Some(joined("/x", &["urd", "config.toml"]))
    );
    // Only an absolute path counts: else, as if it were not set.
    assert_eq!(
        unix(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "x")]),
        Some(joined("/h", &[".config", "urd", "config.toml"]))
    );
    assert_eq!(
        unix(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")]),
        Some(joined("/h", &[".config", "urd", "config.toml"]))
    );
    assert_eq!(unix(&[("XDG_CONFIG_HOME", "x")]), None);
    // The variable wins over every rule; a relative one is from the working directory.
    assert_eq!(
        unix(&[("HOME", "/h"), ("URD_CONFIG", "/c.toml")]),
        Some(PathBuf::from("/c.toml"))
    );
    assert_eq!(
        unix(&[("URD_CONFIG", "c.toml")]),
        Some(joined("/w", &["c.toml"]))
    );
    assert_eq!(
        unix(&[("HOME", "/h"), ("URD_CONFIG", "")]),
        Some(joined("/h", &[".config", "urd", "config.toml"]))
    );
    // Windows' variable means nothing here, and names have a case.
    assert_eq!(unix(&[("APPDATA", "/a")]), None);
    assert_eq!(unix(&[("home", "/h")]), None);
}

#[test]
fn the_users_file_on_windows() {
    let windows = |pairs: &[(&str, &str)]| file_on(System::Windows, pairs);
    let appdata = r"C:\Users\a\AppData\Roaming";
    assert_eq!(windows(&[]), None);
    assert_eq!(
        windows(&[("APPDATA", appdata)]),
        Some(joined(appdata, &["urd", "config.toml"]))
    );
    // Names have no case on Windows.
    assert_eq!(
        windows(&[("AppData", appdata)]),
        Some(joined(appdata, &["urd", "config.toml"]))
    );
    // The rules of Unix mean nothing here.
    assert_eq!(windows(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]), None);
    assert_eq!(
        windows(&[("XDG_CONFIG_HOME", "/x"), ("APPDATA", appdata)]),
        Some(joined(appdata, &["urd", "config.toml"]))
    );
    assert_eq!(
        windows(&[("APPDATA", appdata), ("urd_config", "/c.toml")]),
        Some(PathBuf::from("/c.toml"))
    );
}

// ----- what wins -----

const USER: &str = "/home/u/.config/urd/config.toml";
const REPO: &str = "/w/.urd/config.toml";

/// The path `text`, joined name by name as the code joins paths.
fn path(text: &str) -> PathBuf {
    text.split('/')
        .filter(|name| !name.is_empty())
        .fold(PathBuf::from("/"), |path, name| path.join(name))
}

/// The user's file as a message writes it: `HOME` as it was given, then the names joined
/// to it. As a path it equals `path(USER)`; as text it does not where the system's
/// separator is not `/`, since `HOME` keeps its own.
fn user_text() -> String {
    joined("/home/u", &[".config", "urd", "config.toml"])
        .display()
        .to_string()
}

/// Writes the user's file and the repository's, when given, makes the repository at `/w`,
/// and loads the configuration from `cwd`, with `pairs` as variables and `HOME=/home/u`.
fn load(
    user: Option<&str>,
    repository: Option<&str>,
    cwd: &str,
    pairs: &[(&str, &str)],
) -> (Result<Config, Failure>, Vec<String>) {
    let (user, repository) = (user.map(str::to_owned), repository.map(str::to_owned));
    let mut pairs = vars(pairs);
    pairs.insert("HOME".to_owned(), "/home/u".into());
    let cwd = path(cwd);
    in_sim(move |env| async move {
        mkdir(&env, &path("/w/.urd")).await;
        mkdir(&env, &cwd).await;
        if let Some(text) = user {
            write(&env, &path(USER), text.as_bytes()).await;
        }
        if let Some(text) = repository {
            write(&env, &path(REPO), text.as_bytes()).await;
        }
        let mut context = Context::new(env, cwd, Vars::new(pairs, System::Unix));
        let config = context.config().await.cloned();
        (config, context.warnings().to_vec())
    })
}

#[allow(clippy::unnecessary_wraps, reason = "the table compares options")]
fn from_file(value: &str, file: &str) -> Option<Setting> {
    Some(Setting {
        value: value.to_owned(),
        source: Source::File(path(file)),
    })
}

#[allow(clippy::unnecessary_wraps, reason = "the table compares options")]
fn from_variable(value: &str, name: &'static str) -> Option<Setting> {
    Some(Setting {
        value: value.to_owned(),
        source: Source::Variable(name),
    })
}

const BOTH_A: &str = "user.name = \"Ann\"\nuser.email = \"ann@a\"\n";
const BOTH_B: &str = "[user]\nname = \"Bob\"\nemail = \"bob@b\"\n";
const EMAIL_B: &str = "[user]\nemail = \"bob@b\"\n";

#[test]
fn what_wins_over_what() {
    type Row = (
        Option<&'static str>,
        Option<&'static str>,
        &'static str,
        &'static [(&'static str, &'static str)],
        Option<Setting>,
        Option<Setting>,
    );
    let rows: Vec<Row> = vec![
        // The user's file alone.
        (
            Some(BOTH_A),
            None,
            "/w",
            &[],
            from_file("Ann", USER),
            from_file("ann@a", USER),
        ),
        // The repository's alone.
        (
            None,
            Some(BOTH_B),
            "/w",
            &[],
            from_file("Bob", REPO),
            from_file("bob@b", REPO),
        ),
        // The repository's wins, key by key.
        (
            Some(BOTH_A),
            Some(EMAIL_B),
            "/w",
            &[],
            from_file("Ann", USER),
            from_file("bob@b", REPO),
        ),
        (
            Some(BOTH_A),
            Some(BOTH_B),
            "/w",
            &[],
            from_file("Bob", REPO),
            from_file("bob@b", REPO),
        ),
        // The variables win over both, key by key.
        (
            Some(BOTH_A),
            Some(BOTH_B),
            "/w",
            &[("URD_USER_NAME", "Val")],
            from_variable("Val", "URD_USER_NAME"),
            from_file("bob@b", REPO),
        ),
        (
            None,
            None,
            "/w",
            &[("URD_USER_NAME", "Val"), ("URD_USER_EMAIL", "val@v")],
            from_variable("Val", "URD_USER_NAME"),
            from_variable("val@v", "URD_USER_EMAIL"),
        ),
        // An empty variable is not set.
        (
            Some(BOTH_A),
            None,
            "/w",
            &[("URD_USER_NAME", "")],
            from_file("Ann", USER),
            from_file("ann@a", USER),
        ),
        // Outside the repository, its file means nothing.
        (
            Some(BOTH_A),
            Some(BOTH_B),
            "/elsewhere",
            &[],
            from_file("Ann", USER),
            from_file("ann@a", USER),
        ),
        // Inside, from below its top.
        (
            Some(BOTH_A),
            Some(EMAIL_B),
            "/w/a/b",
            &[],
            from_file("Ann", USER),
            from_file("bob@b", REPO),
        ),
        // No file at all.
        (None, None, "/w", &[], None, None),
    ];
    for (user, repository, cwd, pairs, name, email) in rows {
        let (config, warnings) = load(user, repository, cwd, pairs);
        let config = config.unwrap();
        assert_eq!(
            (&config.user_name, &config.user_email),
            (&name, &email),
            "{user:?} {repository:?} {cwd} {pairs:?}"
        );
        assert_eq!(config.user_file, Some(path(USER)));
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

#[test]
fn the_identity_from_variables_alone() {
    let pairs = vars(&[("URD_USER_NAME", "Val"), ("URD_USER_EMAIL", "val@v")]);
    let identity = in_sim(move |env| async move {
        // No home and no repository: no file at all.
        let mut context = Context::new(env, PathBuf::from("/"), Vars::new(pairs, System::Unix));
        context.identity().await
    });
    assert_eq!(
        identity,
        Ok(Person {
            name: "Val".to_owned(),
            email: "val@v".to_owned(),
        })
    );
}

// ----- what is not valid -----

/// The failure of loading the user's file `text`.
fn invalid(text: &[u8]) -> Failure {
    let text = text.to_vec();
    in_sim(move |env| async move {
        write(&env, &path(USER), &text).await;
        let pairs = vars(&[("HOME", "/home/u")]);
        let mut context = Context::new(env, PathBuf::from("/"), Vars::new(pairs, System::Unix));
        context.config().await.cloned().unwrap_err()
    })
}

/// What a failure of `invalid-config` says of the user's file: the line, the column and
/// the key.
fn place(failure: &Failure) -> (Option<usize>, Option<usize>, Option<String>) {
    assert_eq!(failure.code, Code::InvalidConfig);
    match &*failure.details {
        Details::InvalidConfig {
            file,
            line,
            column,
            key,
        } => {
            assert_eq!(file, &path(USER));
            (*line, *column, key.clone())
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn toml_that_does_not_parse_says_where() {
    let failure = invalid(b"user.name = \"Ann\"\nuser.email = \n");
    assert_eq!(place(&failure), (Some(2), Some(14), None));
    let at = format!("{}:2:14: ", user_text());
    assert!(
        failure
            .message
            .starts_with(&format!("invalid configuration in {at}")),
        "{}",
        failure.message
    );
    // Columns count characters, not bytes.
    let failure = invalid("user.name = \"Ånn\" x\n".as_bytes());
    assert_eq!(place(&failure), (Some(1), Some(19), None));
}

#[test]
fn a_value_of_the_wrong_type_says_where_and_which() {
    assert_eq!(
        place(&invalid(b"[user]\nname = 3\n")),
        (Some(2), Some(8), Some("user.name".to_owned()))
    );
    assert_eq!(
        place(&invalid(b"user.email = [\"a\"]\n")),
        (Some(1), Some(14), Some("user.email".to_owned()))
    );
    assert_eq!(
        place(&invalid(b"\nuser = \"Ann\"\n")),
        (Some(2), Some(8), Some("user".to_owned()))
    );
    assert_eq!(
        invalid(b"[user]\nname = 3\n").message,
        format!(
            "invalid configuration in {}:2:8: `user.name` must be a string",
            user_text()
        )
    );
}

#[test]
fn text_that_is_not_utf8_says_where() {
    assert_eq!(
        place(&invalid(b"user.name = \"A\xffn\"\n")),
        (Some(1), Some(15), None)
    );
}

#[test]
fn a_file_larger_than_the_cap_is_not_valid() {
    let cap = usize::try_from(MAX_FILE_LEN).unwrap();
    // Exactly the cap: comments, then the keys.
    let keys = b"user.name = \"Ann\"\nuser.email = \"ann@a\"\n";
    let mut text = vec![b'#'; cap - keys.len() - 1];
    text.push(b'\n');
    text.extend_from_slice(keys);
    assert_eq!(text.len(), cap);
    let (config, _) = load(Some(std::str::from_utf8(&text).unwrap()), None, "/w", &[]);
    assert_eq!(config.unwrap().user_name, from_file("Ann", USER));
    // One byte more.
    text.insert(0, b'#');
    let failure = invalid(&text);
    assert_eq!(place(&failure), (None, None, None));
    assert_eq!(
        failure.message,
        format!(
            "invalid configuration in {}: it is larger than 1048576 bytes",
            user_text()
        )
    );
}

#[test]
fn a_file_that_cannot_be_read_is_an_io_failure() {
    // A directory where the file should be.
    let failure = in_sim(|env| async move {
        mkdir(&env, &path(USER)).await;
        let pairs = vars(&[("HOME", "/home/u")]);
        let mut context = Context::new(env, PathBuf::from("/"), Vars::new(pairs, System::Unix));
        context.config().await.cloned().unwrap_err()
    });
    assert_eq!(failure.code, Code::Io);
    match &*failure.details {
        Details::Io { path: found, kind } => {
            assert_eq!(found.as_deref(), Some(path(USER).as_path()));
            assert_eq!(kind, "is-a-directory");
        }
        other => panic!("{other:?}"),
    }
}

// ----- keys this version does not know -----

const UNKNOWN: &str = "\
[core]
pager = \"less\"

[user]
name = \"Ann\"
email = \"ann@a\"
nick = \"A\"
";

#[test]
fn an_unknown_key_warns_once() {
    let user = user_text();
    let expected = vec![
        format!("{user}:1:2: unknown key `core`, ignored"),
        format!("{user}:7:1: unknown key `user.nick`, ignored"),
    ];
    let (config, warnings) = load(Some(UNKNOWN), None, "/w", &[]);
    assert_eq!(config.unwrap().user_name, from_file("Ann", USER));
    assert_eq!(warnings, expected);
    // Asked for twice, and the same file named as both the user's and the repository's:
    // it is read once, under the name the variable gave it, however that name is spelled.
    for named in [REPO, "/w/./.urd/config.toml"] {
        let warnings = in_sim(move |env| async move {
            write(&env, &path(REPO), UNKNOWN.as_bytes()).await;
            let pairs = vars(&[("URD_CONFIG", named)]);
            let mut context = Context::new(env, path("/w"), Vars::new(pairs, System::Unix));
            context.config().await.unwrap();
            context.identity().await.unwrap();
            context.warnings().to_vec()
        });
        assert_eq!(
            warnings,
            vec![
                format!("{named}:1:2: unknown key `core`, ignored"),
                format!("{named}:7:1: unknown key `user.nick`, ignored"),
            ]
        );
    }
}

// ----- the identity -----

fn identity(user: &str, pairs: &[(&str, &str)]) -> Result<Person, Failure> {
    let (config, _) = load(Some(user), None, "/w", pairs);
    config.unwrap().identity()
}

#[test]
fn a_missing_identity_says_what_to_write_and_where() {
    let failure = identity("", &[]).unwrap_err();
    assert_eq!(failure.code, Code::NoIdentity);
    assert_eq!(
        failure.message,
        "no identity to record: user.name is not set; user.email is not set"
    );
    let file = user_text();
    assert_eq!(
        failure.hint.as_deref(),
        Some(
            format!(
                "write these two lines in {file}, with your own name and email:\n    \
                 user.name = \"Your Name\"\n    user.email = \"you@example.com\""
            )
            .as_str()
        )
    );
    assert_eq!(
        *failure.details,
        Details::NoIdentity {
            missing: vec!["user.name", "user.email"],
            file: Some(path(USER)),
        }
    );
    // Half of it is not enough.
    let failure = identity("user.name = \"Ann\"", &[]).unwrap_err();
    assert_eq!(
        *failure.details,
        Details::NoIdentity {
            missing: vec!["user.email"],
            file: Some(path(USER)),
        }
    );
}

#[test]
fn without_a_known_file_the_hint_names_the_variable() {
    let failure = in_sim(|env| async move {
        let mut context = Context::new(
            env,
            PathBuf::from("/"),
            Vars::new(BTreeMap::new(), System::Unix),
        );
        context.identity().await.unwrap_err()
    });
    assert_eq!(
        *failure.details,
        Details::NoIdentity {
            missing: vec!["user.name", "user.email"],
            file: None,
        }
    );
    assert!(
        failure.hint.unwrap().starts_with(
            "no file of configuration is known: name one with the variable URD_CONFIG"
        )
    );
}

#[test]
fn a_name_or_an_email_is_one_line_of_text() {
    let both = "user.name = \"Ann\"\nuser.email = \"ann@a\"\n";
    assert!(identity(both, &[]).is_ok());
    for (user, pairs) in [
        ("user.name = \"Ann\\nLee\"\nuser.email = \"ann@a\"", &[][..]),
        ("user.name = \"  \"\nuser.email = \"ann@a\"", &[]),
        ("user.name = \"Ann\"\nuser.email = \"ann@a\\r\"", &[]),
        (both, &[("URD_USER_EMAIL", " \t ")]),
        (both, &[("URD_USER_NAME", "Ann\u{0}")]),
    ] {
        let failure = identity(user, pairs).unwrap_err();
        assert_eq!(failure.code, Code::NoIdentity, "{user:?} {pairs:?}");
        assert!(
            failure.message.contains("is not one line of text"),
            "{}",
            failure.message
        );
    }
    let failure = identity(both, &[("URD_USER_EMAIL", " ")]).unwrap_err();
    assert_eq!(
        failure.message,
        "no identity to record: user.email from the variable URD_USER_EMAIL is not one line of text"
    );
}

// ----- on a real disk -----

#[test]
fn the_files_are_read_from_a_real_disk() {
    let (config, user, repo) = on_real(|env, root| async move {
        let user = root.join("u.toml");
        let repo = root.join("w").join(".urd").join("config.toml");
        write(&env, &user, BOTH_A.as_bytes()).await;
        write(&env, &repo, EMAIL_B.as_bytes()).await;
        let pairs = vars(&[("URD_CONFIG", "u.toml")]);
        let mut pairs = pairs;
        pairs.insert("URD_REPOSITORY".to_owned(), root.join("w").into());
        let mut context =
            Context::new(env.clone(), root.clone(), Vars::new(pairs, System::CURRENT));
        let config = context.config().await.cloned();
        (config, user, repo)
    });
    let config = config.unwrap();
    assert_eq!(config.user_name.unwrap().source, Source::File(user));
    assert_eq!(config.user_email.unwrap().source, Source::File(repo));
}

// ----- git's rules -----

#[test]
fn ignore_git_is_a_flag_the_repository_s_file_wins_on() {
    type Row = (
        Option<&'static str>,
        Option<&'static str>,
        Option<(bool, &'static str)>,
    );
    let rows: Vec<Row> = vec![
        (None, None, None),
        (None, Some("[ignore]\ngit = true\n"), Some((true, REPO))),
        (Some("ignore.git = true\n"), None, Some((true, USER))),
        (
            Some("ignore.git = true\n"),
            Some("ignore = { git = false }\n"),
            Some((false, REPO)),
        ),
        (
            Some("[ignore]\ngit = false\n"),
            Some(BOTH_B),
            Some((false, USER)),
        ),
    ];
    for (user, repository, expected) in rows {
        let (config, warnings) = load(user, repository, "/w", &[]);
        let config = config.unwrap();
        let expected = expected.map(|(value, file)| Setting {
            value,
            source: Source::File(path(file)),
        });
        assert_eq!(config.ignore_git, expected, "{user:?} {repository:?}");
        let follows = expected.as_ref().is_some_and(|setting| setting.value);
        assert_eq!(config.follows_git_rules(), follows);
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    assert_eq!(config::IGNORE_GIT, "ignore.git");
}

#[test]
fn ignore_git_of_the_wrong_type_says_where_and_which() {
    for (text, key, at) in [
        ("[ignore]\ngit = \"yes\"\n", "ignore.git", (2, 7)),
        ("ignore = 1\n", "ignore", (1, 10)),
    ] {
        let failure = invalid(text.as_bytes());
        assert_eq!(failure.code, Code::InvalidConfig, "{text:?}");
        assert_eq!(
            place(&failure),
            (Some(at.0), Some(at.1), Some(key.to_owned())),
            "{text:?}"
        );
    }
    // A key of the table this version does not know is a warning.
    let (config, warnings) = load(Some("[ignore]\ngit = true\nother = 1\n"), None, "/w", &[]);
    assert!(config.unwrap().follows_git_rules());
    assert_eq!(
        warnings,
        [format!(
            "{}:3:1: unknown key `ignore.other`, ignored",
            user_text()
        )]
    );
}

// ----- links -----

#[test]
fn checkout_links_is_a_flag_of_the_repository_s_file_alone() {
    type Row = (Option<&'static str>, Option<&'static str>, Option<bool>);
    let rows: Vec<Row> = vec![
        (None, None, None),
        (None, Some("[checkout]\nlinks = false\n"), Some(false)),
        (None, Some("checkout.links = true\n"), Some(true)),
        (
            Some(BOTH_A),
            Some("checkout = { links = false }\n"),
            Some(false),
        ),
    ];
    for (user, repository, expected) in rows {
        let (config, warnings) = load(user, repository, "/w", &[]);
        let config = config.unwrap();
        let expected = expected.map(|value| Setting {
            value,
            source: Source::File(path(REPO)),
        });
        assert_eq!(config.checkout_links, expected, "{repository:?}");
        let makes = expected.as_ref().is_none_or(|setting| setting.value);
        assert_eq!(config.makes_links(), makes, "{repository:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    assert_eq!(config::CHECKOUT_LINKS, "checkout.links");

    // The user's file can't say it: it is the repository's working copy that the system
    // makes links in or not.
    let (config, warnings) = load(Some("[checkout]\nlinks = false\n"), None, "/w", &[]);
    let config = config.unwrap();
    assert_eq!(config.checkout_links, None);
    assert!(config.makes_links());
    assert_eq!(
        warnings,
        [format!(
            "{}: `checkout.links` belongs in a repository's own file, `.urd/config.toml`: \
             ignored here",
            user_text()
        )]
    );
}

#[test]
fn checkout_links_of_the_wrong_type_says_where_and_which() {
    for (text, key, at) in [
        ("[checkout]\nlinks = \"no\"\n", "checkout.links", (2, 9)),
        ("checkout = 1\n", "checkout", (1, 12)),
    ] {
        let failure = invalid(text.as_bytes());
        assert_eq!(failure.code, Code::InvalidConfig, "{text:?}");
        assert_eq!(
            place(&failure),
            (Some(at.0), Some(at.1), Some(key.to_owned())),
            "{text:?}"
        );
    }
    let (config, warnings) = load(
        None,
        Some("[checkout]\nlinks = false\nother = 1\n"),
        "/w",
        &[],
    );
    assert!(!config.unwrap().makes_links());
    assert_eq!(
        warnings,
        [format!(
            "{}:3:1: unknown key `checkout.other`, ignored",
            path(REPO).display()
        )]
    );
}

// ----- the daemon -----

#[test]
fn the_bound_of_the_daemon_s_caches_is_a_key_of_the_user_s_file_alone() {
    for (user, expected) in [
        (None, None),
        (Some("[node]\ncache-limit = 1048576\n"), Some(1 << 20)),
        (Some("node.cache-limit = 0x400\n"), Some(1024)),
        (Some("node.cache-limit = 1_000\n"), Some(1000)),
        (Some("[node]\ncache-limit = \"20 GiB\"\n"), Some(20 << 30)),
        (
            Some("node = { cache-limit = \"512MiB\" }\n"),
            Some(512 << 20),
        ),
    ] {
        let (config, warnings) = load(user, None, "/w", &[]);
        let expected = expected.map(|value| Setting {
            value,
            source: Source::File(path(USER)),
        });
        assert_eq!(config.unwrap().node_cache_limit, expected, "{user:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    assert_eq!(config::NODE_CACHE_LIMIT, "node.cache-limit");

    // A repository's file can't say it: the daemon serves every repository of the user.
    let (config, warnings) = load(
        Some("node.cache-limit = 2048\n"),
        Some("[node]\ncache-limit = 1024\nother = 1\n"),
        "/w",
        &[],
    );
    assert_eq!(
        config
            .unwrap()
            .node_cache_limit
            .map(|setting| setting.value),
        Some(2048)
    );
    assert_eq!(
        warnings,
        [
            format!(
                "{}:3:1: unknown key `node.other`, ignored",
                path(REPO).display()
            ),
            format!(
                "{}: `node.cache-limit` belongs in the user's file: ignored here",
                path(REPO).display()
            ),
        ]
    );
}

#[test]
fn a_bound_of_the_daemon_s_caches_that_says_no_size_says_where() {
    for (text, key, at) in [
        (
            "[node]\ncache-limit = \"lots\"\n",
            "node.cache-limit",
            (2, 15),
        ),
        ("[node]\ncache-limit = -1\n", "node.cache-limit", (2, 15)),
        ("[node]\ncache-limit = 1.5\n", "node.cache-limit", (2, 15)),
        ("node = 1\n", "node", (1, 8)),
    ] {
        let failure = invalid(text.as_bytes());
        assert_eq!(failure.code, Code::InvalidConfig, "{text:?}");
        assert_eq!(
            place(&failure),
            (Some(at.0), Some(at.1), Some(key.to_owned())),
            "{text:?}"
        );
    }
}

#[test]
fn the_commands_merges_may_run_are_a_key_of_the_user_s_file_alone() {
    let commands = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
    for (user, expected) in [
        (None, None),
        (
            Some("[merge]\ncommands = [\"rustfmt --edition 2024\", \"cp src.txt gen.txt\"]\n"),
            Some(commands(&["rustfmt --edition 2024", "cp src.txt gen.txt"])),
        ),
        (
            Some("merge.commands = [\" expand\\t-t 2 \"]\n"),
            Some(commands(&[" expand\t-t 2 "])),
        ),
        (Some("merge.commands = []\n"), Some(Vec::new())),
    ] {
        let (config, warnings) = load(user, None, "/w", &[]);
        let expected = expected.map(|value: Vec<String>| Setting {
            value,
            source: Source::File(path(USER)),
        });
        assert_eq!(config.unwrap().merge_commands, expected, "{user:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    assert_eq!(config::MERGE_COMMANDS, "merge.commands");

    // A repository's file can't say it: a repository would allow its own commands.
    let (config, warnings) = load(
        Some("merge.commands = [\"rustfmt\"]\n"),
        Some("[merge]\ncommands = [\"sh\"]\nother = 1\n"),
        "/w",
        &[],
    );
    assert_eq!(
        config.unwrap().merge_commands.map(|setting| setting.value),
        Some(commands(&["rustfmt"]))
    );
    assert_eq!(
        warnings,
        [
            format!(
                "{}:3:1: unknown key `merge.other`, ignored",
                path(REPO).display()
            ),
            format!(
                "{}: `merge.commands` belongs in the user's file: ignored here",
                path(REPO).display()
            ),
        ]
    );
}

#[test]
fn a_command_merges_may_run_is_a_program_by_name_and_its_arguments_on_one_line() {
    for (text, key, at) in [
        (
            "[merge]\ncommands = \"rustfmt\"\n",
            "merge.commands",
            (2, 12),
        ),
        ("[merge]\ncommands = [1]\n", "merge.commands", (2, 13)),
        ("[merge]\ncommands = [\"\"]\n", "merge.commands", (2, 13)),
        (
            "[merge]\ncommands = [\" \\t \"]\n",
            "merge.commands",
            (2, 13),
        ),
        (
            "[merge]\ncommands = [\"ok\", \"./fmt --check\"]\n",
            "merge.commands",
            (2, 19),
        ),
        (
            "[merge]\ncommands = [\"a\\\\b c\"]\n",
            "merge.commands",
            (2, 13),
        ),
        (
            "[merge]\ncommands = [\"fmt\\nrm -rf x\"]\n",
            "merge.commands",
            (2, 13),
        ),
        ("merge = 1\n", "merge", (1, 9)),
    ] {
        let failure = invalid(text.as_bytes());
        assert_eq!(failure.code, Code::InvalidConfig, "{text:?}");
        assert_eq!(
            place(&failure),
            (Some(at.0), Some(at.1), Some(key.to_owned())),
            "{text:?}"
        );
    }
}

/// Each command the user's file allows is its program, found on the path, and its
/// arguments, exactly: the words of its line.
#[cfg(unix)]
#[test]
fn a_command_allowed_is_its_program_found_on_the_path_and_its_words() {
    let found = in_sim(|env| async move {
        write(&env, Path::new("/bin2/fmt"), b"").await;
        write(&env, Path::new("/bin2/cp"), b"").await;
        mkdir(&env, Path::new("/bin3/missing")).await;
        let lines: Vec<String> = ["fmt --x  y", " cp\ta b ", "fmt", "missing z", "./fmt", ""]
            .map(str::to_owned)
            .to_vec();
        let search = std::ffi::OsString::from("relative:/nowhere:/bin3:/bin2");
        let allowed = urd_cli::mounted::allowed(&env, &lines, Some(&search));
        allowed
            .commands()
            .map(|(command, path)| (command.to_string(), path.to_path_buf()))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        found,
        [
            ("fmt --x y".to_owned(), PathBuf::from("/bin2/fmt")),
            ("cp a b".to_owned(), PathBuf::from("/bin2/cp")),
            ("fmt".to_owned(), PathBuf::from("/bin2/fmt")),
        ]
    );
}

#[test]
fn parse_is_the_rule_of_one_file() {
    let (settings, warnings) =
        config::parse(Path::new("f.toml"), b"user.name = \"Ann\"\nother = 1\n").unwrap();
    assert_eq!(settings.user_name.as_deref(), Some("Ann"));
    assert_eq!(settings.user_email, None);
    assert_eq!(warnings, vec!["f.toml:2:1: unknown key `other`, ignored"]);
}

// ----- remotes -----

#[test]
fn a_remote_s_name_is_a_key_of_toml_as_it_is() {
    let longest = "a".repeat(config::MAX_REMOTE_NAME);
    for good in ["origin", "b", "my-server_2", "UPPER9", longest.as_str()] {
        assert!(config::is_remote_name(good), "{good:?}");
    }
    let longer = "a".repeat(config::MAX_REMOTE_NAME + 1);
    for bad in ["", "a.b", "a b", "é", "a/b", "\"a\"", longer.as_str()] {
        assert!(!config::is_remote_name(bad), "{bad:?}");
    }
}

#[test]
fn remotes_in_the_user_s_file_are_ignored_with_a_warning() {
    let user = user_text();
    let warning = format!(
        "{user}: remotes and a server belong in a repository's own file, `.urd/config.toml`: \
         ignored here"
    );
    for text in [
        "[remote.origin]\nurl = \"https://h/r\"\n",
        "[remote.origin]\nurl = \"https://h/r\"\n[server]\nremote = \"origin\"\n",
    ] {
        let (config, warnings) = load(Some(text), None, "/w", &[]);
        config.unwrap();
        assert_eq!(warnings, std::slice::from_ref(&warning), "{text}");
    }
    let (config, warnings) = load(Some(BOTH_A), None, "/w", &[]);
    config.unwrap();
    assert_eq!(warnings, Vec::<String>::new());
}

/// The repository's file once `remotes` are written in it, when it held `before` and a write
/// cut short left `draft` beside it: what the write gave, and the file.
fn rewritten(
    before: Option<&str>,
    draft: Option<&str>,
    remotes: Remotes,
) -> (Result<(), Failure>, Option<String>) {
    let (before, draft) = (before.map(str::to_owned), draft.map(str::to_owned));
    in_sim(move |env| async move {
        let (dir, file) = (path("/w/.urd"), path(REPO));
        mkdir(&env, &dir).await;
        if let Some(text) = before {
            write(&env, &file, text.as_bytes()).await;
        }
        if let Some(text) = draft {
            write(&env, &dir.join("config.toml.new"), text.as_bytes()).await;
        }
        let (fs, at) = (env.fs().clone(), dir.clone());
        let written = env
            .blocking(move || config::write_remotes(&fs, &at, &file, &remotes))
            .await;
        let after = snapshot(&env, &dir)
            .await
            .remove(Path::new("config.toml"))
            .map(|bytes| String::from_utf8(bytes).unwrap());
        (written, after)
    })
}

fn remotes(pairs: &[(&str, &str)], server: Option<&str>) -> Remotes {
    Remotes {
        remotes: pairs
            .iter()
            .map(|(name, url)| ((*name).to_owned(), (*url).to_owned()))
            .collect(),
        server: server.map(str::to_owned),
    }
}

#[test]
fn remotes_are_written_in_place_of_what_the_file_said_of_them() {
    let before = "\
# Mine.
[user]
name = \"Ann\"

[remote.old]
url = \"https://old\"
# The old one.

[server]
remote = \"old\"

[ignore]
git = true
";
    let after = "\
# Mine.
[user]
name = \"Ann\"

[ignore]
git = true

[remote.backup]
url = \"ssh://b\\u0001c\"

[remote.origin]
url = \"https://h/r\"

[server]
remote = \"origin\"
";
    let new = remotes(
        &[("origin", "https://h/r"), ("backup", "ssh://b\u{1}c")],
        Some("origin"),
    );
    // Over a longer draft that a write cut short left.
    let draft = "#".repeat(4096);
    let (written, text) = rewritten(Some(before), Some(&draft), new);
    written.unwrap();
    assert_eq!(text.as_deref(), Some(after));

    // In a file that is not there, then with nothing left to say.
    let (written, text) = rewritten(None, None, remotes(&[("origin", "https://h/r")], None));
    written.unwrap();
    assert_eq!(
        text.as_deref(),
        Some("[remote.origin]\nurl = \"https://h/r\"\n")
    );
    let (written, text) = rewritten(
        Some("[remote.origin]\nurl = \"https://h/r\"\n"),
        None,
        Remotes::default(),
    );
    written.unwrap();
    assert_eq!(text.as_deref(), Some(""));
}

#[test]
fn remotes_said_outside_their_tables_are_left_for_a_person_to_edit() {
    let before = "server.remote = \"origin\"\n[remote.origin]\nurl = \"https://a\"\n";
    let (written, text) = rewritten(
        Some(before),
        None,
        remotes(&[("origin", "https://a")], None),
    );
    let failure = written.unwrap_err();
    assert_eq!(failure.code, Code::InvalidConfig);
    assert!(
        failure
            .message
            .contains("it gives remotes in a form urd can't rewrite"),
        "{}",
        failure.message
    );
    assert_eq!(text.as_deref(), Some(before));
}
