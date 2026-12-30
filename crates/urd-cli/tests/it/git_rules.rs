//! Git's ignore rules in a git checkout: where git's files are (its exclusions, and the
//! user's global file as git's configuration names it), a status that follows them, and the
//! law against `git status` itself on a real disk.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::{Config, TestRunner};
use support::{Ran, in_sim, mkdir, no_vars, on_real, urd, vars, write};
use urd_cli::git::{self, Outside};
use urd_cli::{Exit, System, Vars};
use urd_env::{EntryKind, Env, Fs, RealEnv};

/// The path `text`, joined name by name from the root, as the code joins paths.
fn path(text: &str) -> PathBuf {
    text.split('/')
        .filter(|name| !name.is_empty())
        .fold(PathBuf::from("/"), |path, name| path.join(name))
}

/// Writes `files` on the simulated disk, then finds git's files for the working copy `/w`
/// with the variables `pairs`, on a system of the Unix family: what was found, and the
/// warnings.
fn find(files: &[(&str, &str)], pairs: &[(&str, &str)]) -> (Outside, Vec<String>) {
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let vars = Vars::new(vars(pairs), System::Unix);
    in_sim(move |env| async move {
        mkdir(&env, Path::new("/w")).await;
        for (at, text) in &files {
            write(&env, &path(at), text.as_bytes()).await;
        }
        let fs = env.fs().clone();
        env.blocking(move || {
            let mut warnings = Vec::new();
            let found = git::outside_files(&fs, &vars, Path::new("/w"), &mut warnings);
            (found, warnings)
        })
        .await
    })
}

/// The global file found from `files` with the variables `pairs`, `HOME` being `/home/u`
/// unless they set it.
fn global(files: &[(&str, &str)], pairs: &[(&str, &str)]) -> Option<PathBuf> {
    let mut all = vec![("HOME", "/home/u")];
    all.extend_from_slice(pairs);
    let (found, warnings) = find(files, &all);
    assert!(warnings.is_empty(), "{warnings:?}");
    found.global
}

#[test]
fn the_global_file_is_where_git_looks_without_a_word_of_its_configuration() {
    let home = Path::new("/home/u");
    assert_eq!(
        global(&[], &[]),
        Some(home.join(".config").join("git").join("ignore"))
    );
    assert_eq!(
        global(&[], &[("XDG_CONFIG_HOME", "/x")]),
        Some(Path::new("/x").join("git").join("ignore"))
    );
    // No home, no variable: none.
    let (found, _) = find(&[], &[]);
    assert_eq!(found.global, None);
}

/// A case of the global file: the files written, the variables, and the file found.
type Row = (
    Vec<(&'static str, String)>,
    Vec<(&'static str, &'static str)>,
    Option<PathBuf>,
);

/// The user's file of git's configuration in the home.
const GITCONFIG: &str = "/home/u/.gitconfig";

/// A file of git's configuration that names `value` as the global file.
fn named(value: &str) -> String {
    format!("[core]\n\texcludesFile = {value}\n")
}

/// The global file where git looks without a word of its configuration.
#[allow(clippy::unnecessary_wraps, reason = "the tables compare options")]
fn default_global() -> Option<PathBuf> {
    Some(
        Path::new("/home/u")
            .join(".config")
            .join("git")
            .join("ignore"),
    )
}

fn check(rows: Vec<Row>) {
    for (files, pairs, expected) in rows {
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(at, text)| (*at, text.as_str()))
            .collect();
        assert_eq!(global(&files, &pairs), expected, "{files:?} {pairs:?}");
    }
}

#[test]
fn the_global_file_is_the_one_git_s_configuration_names() {
    let gitconfig = GITCONFIG;
    let rows: Vec<Row> = vec![
        // Absolute, from the user's file.
        (
            vec![(gitconfig, named("/abs/ignore"))],
            vec![],
            Some(path("/abs/ignore")),
        ),
        // In the home.
        (
            vec![(gitconfig, named("~/my-ignore"))],
            vec![],
            Some(Path::new("/home/u").join("my-ignore")),
        ),
        // From the top of the working copy, as git runs there.
        (
            vec![(gitconfig, named("rel/ignore"))],
            vec![],
            Some(Path::new("/w").join("rel/ignore")),
        ),
        // Quoted, with escapes, a comment after.
        (
            vec![(gitconfig, named("\"/a b/i\\\"x\" ; mine"))],
            vec![],
            Some(path("/a b/i\"x")),
        ),
        // Names of sections and keys are read without regard to case.
        (
            vec![(gitconfig, "[CORE]\nEXCLUDESFILE=/c\n".to_owned())],
            vec![],
            Some(path("/c")),
        ),
        // A key on the line of its section, and a value that goes on the next line.
        (
            vec![(
                gitconfig,
                "[core] excludesFile = /con\\\ntinued\n".to_owned(),
            )],
            vec![],
            Some(path("/continued")),
        ),
        // Another section, or a subsection, is not it.
        (
            vec![(
                gitconfig,
                "[core \"x\"]\nexcludesFile = /no\n[other]\nexcludesFile = /no\n".to_owned(),
            )],
            vec![],
            default_global(),
        ),
        // Set, and empty: no global file at all, not even where git looks without one.
        (vec![(gitconfig, named(""))], vec![], None),
    ];
    check(rows);
}

#[test]
fn the_last_of_git_s_files_of_configuration_wins() {
    let (gitconfig, xdg) = (GITCONFIG, "/home/u/.config/git/config");
    let rows: Vec<Row> = vec![
        // The last of the user's files wins: `~/.gitconfig` over the one in `~/.config`.
        (
            vec![(xdg, named("/one")), (gitconfig, named("/two"))],
            vec![],
            Some(path("/two")),
        ),
        (vec![(xdg, named("/one"))], vec![], Some(path("/one"))),
        // A file of configuration named by the variable is the user's, alone.
        (
            vec![(gitconfig, named("/two")), ("/g/config", named("/three"))],
            vec![("GIT_CONFIG_GLOBAL", "/g/config")],
            Some(path("/three")),
        ),
        (
            vec![(gitconfig, named("/two"))],
            vec![("GIT_CONFIG_GLOBAL", "/g/none")],
            default_global(),
        ),
        // A relative one is from the top of the working copy, where git runs.
        (
            vec![("/w/g.conf", named("/from-top"))],
            vec![("GIT_CONFIG_GLOBAL", "g.conf")],
            Some(path("/from-top")),
        ),
        // The system's file, under the user's.
        (
            vec![("/etc/gitconfig", named("/sys"))],
            vec![],
            Some(path("/sys")),
        ),
        (
            vec![
                ("/etc/gitconfig", named("/sys")),
                (gitconfig, named("/two")),
            ],
            vec![],
            Some(path("/two")),
        ),
        (
            vec![("/etc/gitconfig", named("/sys"))],
            vec![("GIT_CONFIG_NOSYSTEM", "1")],
            default_global(),
        ),
        (
            vec![("/s/config", named("/other-sys"))],
            vec![("GIT_CONFIG_SYSTEM", "/s/config")],
            Some(path("/other-sys")),
        ),
        // The repository's own file, over the user's.
        (
            vec![
                (gitconfig, named("/two")),
                ("/w/.git/config", named("/repo")),
            ],
            vec![],
            Some(path("/repo")),
        ),
        // A file it includes, from the directory of the file that includes it.
        (
            vec![
                (gitconfig, "[include]\n\tpath = more\n".to_owned()),
                ("/home/u/more", named("/included")),
            ],
            vec![],
            Some(path("/included")),
        ),
        // That directory, not the home, wherever the including file is: here the
        // repository's own file includes `extra`, beside it in `.git`.
        (
            vec![
                ("/w/.git/config", "[include]\n\tpath = extra\n".to_owned()),
                ("/w/.git/extra", named("/beside")),
                ("/home/u/extra", named("/in-the-home")),
            ],
            vec![],
            Some(path("/beside")),
        ),
    ];
    check(rows);
}

#[test]
fn a_line_of_git_s_configuration_that_does_not_parse_is_a_warning() {
    let (found, warnings) = find(
        &[(
            "/home/u/.gitconfig",
            "[core]\nexcludesFile = /before\n[core\nx = 1\n",
        )],
        &[("HOME", "/home/u")],
    );
    assert_eq!(found.global, Some(path("/before")));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    // Its name as the code makes it: joined to the home as the variable gives it.
    let file = Path::new("/home/u").join(".gitconfig");
    assert!(
        warnings[0].contains(&file.display().to_string()) && warnings[0].contains("line 3"),
        "{warnings:?}"
    );
}

#[test]
fn git_s_exclusions_are_in_its_common_directory() {
    // `.git` a directory; a file that names one; one whose directory names a common one.
    let (found, _) = find(&[("/w/.git/HEAD", "ref")], &[]);
    assert_eq!(found.exclude, Some(path("/w/.git/info/exclude")));
    let (found, _) = find(
        &[
            ("/w/.git", "gitdir: /m/.git/modules/w\n"),
            ("/m/.git/modules/w/HEAD", "ref"),
        ],
        &[],
    );
    assert_eq!(found.exclude, Some(path("/m/.git/modules/w/info/exclude")));
    let (found, _) = find(
        &[
            ("/w/.git", "gitdir: ../m/.git/worktrees/w\r\n"),
            ("/m/.git/worktrees/w/commondir", "../..\n"),
        ],
        &[],
    );
    assert_eq!(found.exclude, Some(path("/m/.git/info/exclude")));
    // No `.git`: none; a `.git` file that names nothing: none, and a warning.
    let (found, warnings) = find(&[], &[]);
    assert_eq!((found.exclude, warnings), (None, vec![]));
    let (found, warnings) = find(&[("/w/.git", "not a link to a directory")], &[]);
    assert_eq!(found.exclude, None);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// The paths of the changes of a status's document.
fn changed(ran: &Ran) -> Vec<String> {
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    document["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_status_follows_git_s_files_while_the_key_says_so() {
    in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, &w.join(".git")).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        let user = vars(&[
            ("HOME", "/home/u"),
            ("GIT_CONFIG_GLOBAL", "/home/u/git.conf"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        write(
            &env,
            Path::new("/home/u/git.conf"),
            b"[core]\n\texcludesFile = ~/global\n",
        )
        .await;
        write(&env, Path::new("/home/u/global"), b"*.bak\n/top\n").await;
        write(
            &env,
            &w.join(".git").join("info").join("exclude"),
            b"/.urd/\n*.tmp\n",
        )
        .await;
        write(&env, &w.join(".gitignore"), b"*.log\n!keep.tmp\n").await;
        write(&env, &w.join(".urdignore"), b"!keep.log\n").await;
        for name in [
            "a", "x.log", "keep.log", "x.tmp", "keep.tmp", "x.bak", "top", "d/top",
        ] {
            write(&env, &w.join(name), b"x").await;
        }
        let ran = urd(&env, w, &user, &["status", "--json"]).await;
        assert_eq!(
            changed(&ran),
            [
                ".gitignore",
                ".urdignore",
                "a",
                "d/top",
                "keep.log",
                "keep.tmp"
            ]
        );
        // Each status reads git's files again.
        write(&env, Path::new("/home/u/global"), b"").await;
        let ran = urd(&env, w, &user, &["status", "--json"]).await;
        assert_eq!(
            changed(&ran),
            [
                ".gitignore",
                ".urdignore",
                "a",
                "d/top",
                "keep.log",
                "keep.tmp",
                "top",
                "x.bak"
            ]
        );
        // The key taken out by hand: `.urdignore` alone, and `.git` is a directory again.
        write(&env, &w.join(".urd").join("config.toml"), b"").await;
        let ran = urd(&env, w, &user, &["status", "--json"]).await;
        let found = changed(&ran);
        assert!(found.contains(&".git/info/exclude".to_owned()), "{found:?}");
        assert!(found.contains(&"x.log".to_owned()), "{found:?}");
    });
}

#[test]
fn a_file_of_git_s_that_cannot_be_applied_fails_the_status() {
    let ran = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, &w.join(".git")).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        write(
            &env,
            &w.join(".git").join("info").join("exclude"),
            b"*.o\n\xff\n",
        )
        .await;
        urd(&env, w, &no_vars(), &["status", "--json"]).await
    });
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["code"], "invalid-config", "{ran:?}");
    // Its name as the code makes it: joined to the top as the working directory gives it.
    let file = Path::new("/w").join(".git").join("info").join("exclude");
    assert_eq!(document["details"]["file"], file.display().to_string());
    assert_eq!(document["details"]["line"], 2);
}

// ----- the law, against git itself -----

/// Names of files and directories; `Q` the one capital.
const NAMES: [&str; 7] = ["a", "b", "c.o", "d", "x.log", "Q", "sub"];

/// One line of an ignore file: `!` or not, an anchor or not, one or two names or wildcards,
/// a `/` at the end or not.
fn line() -> impl Strategy<Value = String> {
    let name = prop_oneof![
        3 => (0..NAMES.len()).prop_map(|i| NAMES[i].to_owned()),
        1 => Just("*".to_owned()),
        1 => Just("*.o".to_owned()),
        1 => Just("?".to_owned()),
        1 => Just("**".to_owned()),
    ];
    (
        any::<bool>(),
        0..3_usize,
        prop::collection::vec(name, 1..3),
        any::<bool>(),
    )
        .prop_map(|(negative, start, names, dir)| {
            let mut line = String::new();
            if negative {
                line.push('!');
            }
            match start {
                0 => line.push('/'),
                1 => line.push_str("**/"),
                _ => {}
            }
            line.push_str(&names.join("/"));
            if dir {
                line.push('/');
            }
            line
        })
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(line(), 0..4).prop_map(|lines| {
        lines.iter().fold(String::new(), |mut text, line| {
            writeln!(text, "{line}").unwrap();
            text
        })
    })
}

/// A tree, its ignore files of both kinds by directory, git's exclusions and the global file,
/// and whether git's configuration names the global file.
#[derive(Clone, Debug)]
struct Case {
    files: BTreeSet<String>,
    gitignores: BTreeMap<String, String>,
    urdignores: BTreeMap<String, String>,
    exclude: String,
    global: String,
    named: bool,
}

fn case() -> impl Strategy<Value = Case> {
    let path = prop::collection::vec(0..NAMES.len(), 1..4).prop_map(|names| {
        names
            .iter()
            .map(|&i| NAMES[i])
            .collect::<Vec<_>>()
            .join("/")
    });
    (
        prop::collection::vec(path, 1..16),
        prop::collection::vec((0..4_usize, text()), 1..4),
        prop::collection::vec((0..4_usize, text()), 0..3),
        text(),
        text(),
        any::<bool>(),
    )
        .prop_map(|(paths, gitignores, urdignores, exclude, global, named)| {
            let mut files = BTreeSet::new();
            for path in paths {
                let clash = files.iter().any(|file: &String| {
                    *file == path
                        || path.starts_with(&format!("{file}/"))
                        || file.starts_with(&format!("{path}/"))
                });
                if !clash {
                    files.insert(path);
                }
            }
            let mut dirs = vec![String::new()];
            for file in &files {
                let mut at = file.as_str();
                while let Some((dir, _)) = at.rsplit_once('/') {
                    if !dirs.iter().any(|known| known == dir) {
                        dirs.push(dir.to_owned());
                    }
                    at = dir;
                }
            }
            let by_dir = |pairs: Vec<(usize, String)>| -> BTreeMap<String, String> {
                pairs
                    .into_iter()
                    .map(|(at, text)| (dirs[at % dirs.len()].clone(), text))
                    .collect()
            };
            Case {
                files,
                gitignores: by_dir(gitignores),
                urdignores: by_dir(urdignores),
                exclude,
                global,
                named,
            }
        })
}

/// `relative`, with `/` between names, under `root`.
fn under(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|name| !name.is_empty())
        .fold(root.to_path_buf(), |at, name| at.join(name))
}

fn in_dir(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Runs git in `dir` with `args`, with the variables `env` and nothing else of git's: its
/// output, or `None` if git is not installed.
#[allow(
    clippy::disallowed_methods,
    reason = "runs git, the one program that says what its ignore rules mean"
)]
fn git(dir: &Path, args: &[&str], env: &BTreeMap<String, OsString>) -> Option<Vec<u8>> {
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    command
        .envs(env)
        .current_dir(dir)
        .args([
            "-c",
            "core.ignorecase=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("git: {error}"),
    };
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(output.stdout)
}

/// The files under `root`, by their paths with `/`, but git's and Urd's directories at the
/// root.
fn files_under(env: &RealEnv, root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut todo = vec![String::new()];
    while let Some(dir) = todo.pop() {
        for entry in env.fs().read_dir(&under(root, &dir)).unwrap() {
            let name = entry.name.to_str().unwrap();
            if dir.is_empty() && (name == ".git" || name == ".urd") {
                continue;
            }
            let path = in_dir(&dir, name);
            if entry.kind == EntryKind::Dir {
                todo.push(path);
            } else {
                found.insert(path);
            }
        }
    }
    found
}

/// Writes the case in a new git checkout under `scratch`, makes a repository there with
/// `urd init`, and asks `urd status` and `git status` which files each leaves in and out.
/// The variables are the same for both: a home, git's configuration of the user, none of
/// the system's. In one directory `.urdignore` decides before `.gitignore`, and in one file
/// the last line that matches decides: so git is given, as `.gitignore`, the tree's
/// followed by the lines of `.urdignore`, in a second copy of the tree, with the same paths.
/// How many files the working copy holds, and how many of them both leave out; or what
/// disagreed.
async fn compare(
    env: &RealEnv,
    scratch: &Path,
    n: usize,
    case: &Case,
) -> Result<(usize, usize), String> {
    let (mine, theirs, home) = (
        scratch.join(format!("m{n}")),
        scratch.join(format!("t{n}")),
        scratch.join(format!("h{n}")),
    );
    let variables = home_of(env, &home, case).await;
    for root in [&mine, &theirs] {
        mkdir(env, root).await;
        git(root, &["init", "-q", "--template="], &variables).unwrap();
        for file in &case.files {
            write(env, &under(root, file), file.as_bytes()).await;
        }
    }
    let ran = urd(env, &mine, &variables, &["init"]).await;
    if ran.exit != Exit::Ok {
        return Err(format!("urd init: {ran:?}"));
    }
    write_ignore_files(env, &mine, &theirs, case).await;

    let ran = urd(env, &mine, &variables, &["status", "--json"]).await;
    if ran.exit != Exit::Ok {
        return Err(format!("urd status: {ran:?}"));
    }
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    let added: BTreeSet<String> = document["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap().to_owned())
        .collect();
    let all = files_under(env, &mine);
    let left_out: BTreeSet<String> = all.difference(&added).cloned().collect();
    let (untracked, ignored) = git_status_of(env, &theirs, &variables)?;
    if added == untracked && left_out == ignored && document["problems"] == serde_json::json!([]) {
        return Ok((all.len(), left_out.len()));
    }
    Err(format!(
        "{case:#?}\nadded by urd alone: {:?}\nuntracked for git alone: {:?}\nleft out by urd \
         alone: {:?}\nignored by git alone: {:?}\nproblems: {}",
        added.difference(&untracked).collect::<Vec<_>>(),
        untracked.difference(&added).collect::<Vec<_>>(),
        left_out.difference(&ignored).collect::<Vec<_>>(),
        ignored.difference(&left_out).collect::<Vec<_>>(),
        document["problems"]
    ))
}

/// The variables of both programs, with `home` as the home, and what it holds: git's
/// configuration of the user, which names the global file or not, the global file, and in
/// the place git does not read then, a file that leaves out everything.
async fn home_of(env: &RealEnv, home: &Path, case: &Case) -> BTreeMap<String, OsString> {
    let mut variables = BTreeMap::new();
    for (name, value) in [
        ("HOME", home.as_os_str().to_owned()),
        ("XDG_CONFIG_HOME", home.join("xdg").into_os_string()),
        ("GIT_CONFIG_GLOBAL", home.join("gitconfig").into_os_string()),
        ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ("URD_CONFIG", home.join("urd.toml").into_os_string()),
    ] {
        variables.insert(name.to_owned(), value);
    }
    let global = home.join("global");
    let xdg = home.join("xdg").join("git").join("ignore");
    let config = if case.named {
        let value = global.display().to_string().replace('\\', "\\\\");
        format!("[core]\n\texcludesFile = \"{value}\"\n")
    } else {
        String::new()
    };
    write(env, &home.join("gitconfig"), config.as_bytes()).await;
    let (read, unread) = if case.named {
        (&global, &xdg)
    } else {
        (&xdg, &global)
    };
    write(env, read, case.global.as_bytes()).await;
    write(env, unread, b"*\n").await;
    variables
}

/// Writes the ignore files of the case in the checkouts `mine` and `theirs`, and git's
/// exclusions: in `mine`, `init` made them, and the case's lines follow.
async fn write_ignore_files(env: &RealEnv, mine: &Path, theirs: &Path, case: &Case) {
    let snapshot = support::snapshot(env, &mine.join(".git").join("info")).await;
    let mut exclude = snapshot
        .get(Path::new("exclude"))
        .cloned()
        .unwrap_or_default();
    exclude.extend_from_slice(case.exclude.as_bytes());
    for root in [mine, theirs] {
        write(
            env,
            &root.join(".git").join("info").join("exclude"),
            &exclude,
        )
        .await;
    }
    let dirs: BTreeSet<&String> = case
        .gitignores
        .keys()
        .chain(case.urdignores.keys())
        .collect();
    for dir in dirs {
        let gitignore = case.gitignores.get(dir).cloned().unwrap_or_default();
        write(
            env,
            &under(mine, &in_dir(dir, ".gitignore")),
            gitignore.as_bytes(),
        )
        .await;
        let mut theirs_text = gitignore;
        if let Some(own) = case.urdignores.get(dir) {
            write(
                env,
                &under(mine, &in_dir(dir, ".urdignore")),
                own.as_bytes(),
            )
            .await;
            write(
                env,
                &under(theirs, &in_dir(dir, ".urdignore")),
                own.as_bytes(),
            )
            .await;
            theirs_text.push_str(own);
        }
        write(
            env,
            &under(theirs, &in_dir(dir, ".gitignore")),
            theirs_text.as_bytes(),
        )
        .await;
    }
}

/// What `git status` says of its checkout `theirs`: the files it finds untracked, and those
/// it leaves out, an ignored directory standing for every file in it; or a line of another
/// kind.
fn git_status_of(
    env: &RealEnv,
    theirs: &Path,
    variables: &BTreeMap<String, OsString>,
) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
    let listed = git(
        theirs,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--ignored",
            "--untracked-files=all",
        ],
        variables,
    )
    .unwrap();
    let (mut untracked, mut ignored_entries) = (BTreeSet::new(), Vec::new());
    for entry in listed
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry = String::from_utf8(entry.to_vec()).unwrap();
        if let Some(path) = entry.strip_prefix("? ") {
            untracked.insert(path.to_owned());
        } else if let Some(path) = entry.strip_prefix("! ") {
            ignored_entries.push(path.to_owned());
        } else {
            return Err(format!("git status: {entry:?}"));
        }
    }
    let ignored: BTreeSet<String> = files_under(env, theirs)
        .into_iter()
        .filter(|path| {
            ignored_entries
                .iter()
                .any(|entry| match entry.strip_suffix('/') {
                    Some(dir) => path.starts_with(&format!("{dir}/")),
                    None => path == entry,
                })
        })
        .collect();
    Ok((untracked, ignored))
}

/// How many generated cases git is asked about.
const CASES: u32 = 64;

#[test]
fn a_status_with_git_s_rules_leaves_out_what_git_status_leaves_out() {
    let git_found = on_real(|_, dir| async move { git(&dir, &["--version"], &BTreeMap::new()) });
    if git_found.is_none() {
        assert!(
            std::env::var_os("CI").is_none(),
            "git is not installed, and CI is set: the law must be compared with git"
        );
        eprintln!("git is not installed: the law of git's rules was not compared with git");
        return;
    }
    on_real(|env, scratch| async move {
        let mut runner = TestRunner::new(Config {
            failure_persistence: None,
            ..Config::default()
        });
        // Each case drawn from the runner's generator, then compared: the comparison waits
        // on the disk, which the runner's test can't.
        let strategy = case();
        let (mut files, mut left_out, mut cases_left_out) = (0, 0, 0);
        for n in 0..CASES {
            let case = strategy.new_tree(&mut runner).unwrap().current();
            match compare(&env, &scratch, n as usize, &case).await {
                Ok((all, out)) => {
                    files += all;
                    left_out += out;
                    cases_left_out += usize::from(out > 0);
                }
                Err(disagreement) => panic!("case {n}: {disagreement}"),
            }
        }
        eprintln!(
            "git status was asked about {CASES} cases: both left out {left_out} of their \
             {files} files, in {cases_left_out} of the cases"
        );
        // The cases reach the rules: files are left out in many, and kept in many. A
        // quarter of the cases is far below what the generator gives (about two thirds),
        // so that a run drawn at random does not fail for being unlucky.
        assert!(
            cases_left_out * 4 >= CASES as usize,
            "{cases_left_out} cases"
        );
        assert!(
            left_out * 8 >= files && left_out * 8 <= files * 7,
            "{left_out} of {files}"
        );
    });
}
