//! The law of the patch, against `git apply` itself, by property, on a real disk: with the
//! files of the old side in a plain directory, `git apply` of the patch gives the files of
//! the new side, kinds included, for every pair of trees where no file that changed is
//! binary. Between two changesets (`urd diff --from --to`, and `urd show`), and between a
//! changeset and the disk (`urd diff`).
//!
//! The trees hold text files with and without a last newline, empty files, lines that end
//! with `\r\n`, executable files and links where the system has them, files added and
//! removed, a file that becomes a directory and the reverse, and names with spaces, quotes,
//! backslashes and letters beyond ASCII, those that the system accepts. No link points to
//! itself: `git apply` can't create a path below a link that leads to such a loop, whatever
//! the patch.
//!
//! Git sees no configuration of the user or of the system, no attributes, no variable of
//! its own, and no repository above the directory: what it does depends on the patch
//! alone. If git is not installed, the test fails when the variable `CI` is set, and
//! passes with a message otherwise.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
// The one test of the crate that starts another process: it needs a real tool reading
// real files.
#![allow(
    clippy::disallowed_methods,
    reason = "runs git, which nothing else in this crate does"
)]

use crate::support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use proptest::prelude::*;
use support::history::Files;
use support::{executable, identity, init, mkdir, no_vars, symlink, urd, urd_raw, write};
use urd_cli::Exit;
use urd_env::{EntryKind, Env, File, Fs, OpenOptions, RealEnv};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

/// The names of the files of the trees. `f` is a file in some trees and a directory in
/// others; a name with a quote or a backslash is one Windows refuses.
const NAMES: [&str; 12] = [
    "plain",
    "with space",
    "quo\"te",
    "back\\slash",
    "café",
    "d/x",
    "d/sub/y",
    "d.x",
    "f",
    "f/g",
    "e/a b/c",
    "tab\there",
];

const TEXTS: [&[u8]; 8] = [
    b"",
    b"a\n",
    b"a\nb\nc\n",
    b"a\nb\nc",
    b"x\r\ny\r\n",
    b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
    b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n11\ntwelve\n",
    b"-a line that starts like a hunk\n@@ -1 +1 @@\n\\ no\n",
];

const TARGETS: [&str; 3] = ["plain", "../up", "a b"];

/// Whether this system accepts `name` as a path of files.
fn accepted(name: &str) -> bool {
    !cfg!(windows) || !name.contains(['"', '\\', '\t'])
}

fn tree() -> impl Strategy<Value = Files> {
    prop::collection::vec(
        prop::option::weighted(0.5, (0..TEXTS.len(), 0..3usize, 0..TARGETS.len())),
        NAMES.len(),
    )
    .prop_map(|chosen| {
        let mut files = Files::new();
        for (name, choice) in NAMES.iter().zip(chosen) {
            let Some((text, kind, target)) = choice else {
                continue;
            };
            if !accepted(name) {
                continue;
            }
            // Executable files and links only where the system has them.
            let kind = match kind {
                1 if cfg!(unix) => FileKind::Executable,
                2 if cfg!(unix) => FileKind::Symlink,
                _ => FileKind::Regular,
            };
            let bytes = if kind == FileKind::Symlink {
                // Never a link to itself: below another link to it, a path's `lstat`
                // fails with "too many levels of symbolic links", which `git apply` takes
                // for an error when it creates that path, even from git's own patch.
                let target = match TARGETS[target] {
                    target if target == *name => "keep",
                    target => target,
                };
                target.as_bytes().to_vec()
            } else {
                TEXTS[text].to_vec()
            };
            files.insert(RepoPath::new(*name).unwrap(), (bytes, kind));
        }
        if files.contains_key(&RepoPath::new("f").unwrap()) {
            files.remove(&RepoPath::new("f/g").unwrap());
        }
        // Every tree holds a file, so that each can be committed.
        files.insert(
            RepoPath::new("keep").unwrap(),
            (b"kept\n".to_vec(), FileKind::Regular),
        );
        files
    })
}

/// The system path of `path` under `dir`.
fn at(dir: &Path, path: &RepoPath) -> PathBuf {
    path.components()
        .fold(dir.to_path_buf(), |dir, name| dir.join(name))
}

/// Writes the files of `files` under `dir`, with their kinds.
async fn lay_out(env: &RealEnv, dir: &Path, files: &Files) {
    for (path, (bytes, kind)) in files {
        let full = at(dir, path);
        if *kind == FileKind::Symlink {
            let target = std::str::from_utf8(bytes).unwrap();
            let target: PathBuf = target.split('/').collect();
            assert!(symlink(env, &target, &full).await);
        } else {
            write(env, &full, bytes).await;
            if *kind == FileKind::Executable {
                executable(env, &full, true).await;
            }
        }
    }
}

/// Removes everything under `dir` but the repository's own directory.
fn clear(env: &RealEnv, dir: &Path, top: bool) {
    let fs = env.fs();
    for entry in fs.read_dir(dir).unwrap() {
        if top && entry.name == ".urd" {
            continue;
        }
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => {
                clear(env, &path, false);
                fs.remove_dir(&path).unwrap();
            }
            _ => fs.remove_file(&path).unwrap(),
        }
    }
}

/// The files under `dir`, with their kinds: as `urd` would record them, but for `.urd`.
fn read_back(env: &RealEnv, dir: &Path) -> Files {
    let fs = env.fs();
    let mut files = Files::new();
    let mut todo: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), String::new())];
    while let Some((here, prefix)) = todo.pop() {
        for entry in fs.read_dir(&here).unwrap() {
            let name = entry.name.to_str().unwrap().to_owned();
            if prefix.is_empty() && name == ".urd" {
                continue;
            }
            let path = format!("{prefix}{name}");
            let full = here.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => todo.push((full, format!("{path}/"))),
                EntryKind::Symlink => {
                    let target = fs.read_link(&full).unwrap();
                    let target: Vec<String> = target
                        .components()
                        .map(|name| name.as_os_str().to_str().unwrap().to_owned())
                        .collect();
                    files.insert(
                        RepoPath::new(path).unwrap(),
                        (target.join("/").into_bytes(), FileKind::Symlink),
                    );
                }
                _ => {
                    let file = fs.open(&full, &OpenOptions::read_only()).unwrap();
                    let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
                    file.read_exact_at(&mut bytes, 0).unwrap();
                    let kind = if fs.metadata(&full).unwrap().executable == Some(true) {
                        FileKind::Executable
                    } else {
                        FileKind::Regular
                    };
                    files.insert(RepoPath::new(path).unwrap(), (bytes, kind));
                }
            }
        }
    }
    files
}

/// What `git apply` makes of the files `old` with `patch`, in a new plain directory under
/// `scratch`: the files after, or why git refused; `None` if git is not installed.
async fn git_apply(
    env: &RealEnv,
    scratch: &Path,
    old: &Files,
    patch: &[u8],
    context: u32,
) -> Option<Result<Files, String>> {
    let dir = scratch.join("plain");
    mkdir(env, &dir).await;
    clear(env, &dir, false);
    lay_out(env, &dir, old).await;
    if patch.is_empty() {
        return Some(Ok(read_back(env, &dir)));
    }
    let config = scratch.join("gitconfig");
    write(env, &config, b"").await;
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            git.env_remove(name);
        }
    }
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("HOME", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("GIT_CEILING_DIRECTORIES", scratch)
        .current_dir(&dir)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.symlinks=true",
            "apply",
            "--whitespace=nowarn",
        ]);
    if context == 0 {
        git.arg("--unidiff-zero");
    }
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match git.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("git: {error}"),
    };
    // Git reads the whole patch before it writes anything.
    let wrote = child.stdin.take().unwrap().write_all(patch);
    let output = child.wait_with_output().unwrap();
    if !output.status.success() || wrote.is_err() {
        return Some(Err(format!(
            "git apply: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    Some(Ok(read_back(env, &dir)))
}

/// Whether git is there, or else the test may pass without it.
fn without_git() -> bool {
    assert!(
        std::env::var_os("CI").is_none(),
        "git is not installed, and CI is set: the patches must be given to git apply"
    );
    eprintln!("git is not installed: the patches were not given to git apply");
    true
}

/// Checks the law for the trees `old` and `new`, with `context` lines: the patch of the
/// disk against `old`, of the two changesets, and of `show`, each applied by git to `old`.
/// Gives `false` if git is not installed.
async fn law(env: RealEnv, scratch: PathBuf, old: Files, new: Files, context: u32) -> bool {
    let w = scratch.join("w");
    init(&env, &w).await;
    let me = identity();
    let context_arg = context.to_string();
    lay_out(&env, &w, &old).await;
    let ran = urd(&env, &w, &me, &["commit", "-m", "old"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    clear(&env, &w, true);
    lay_out(&env, &w, &new).await;
    assert_eq!(read_back(&env, &w), new, "the working copy as laid out");

    let mut patches = Vec::new();
    let (exit, disk, err) =
        urd_raw(&env, &w, &no_vars(), &["diff", "--context", &context_arg]).await;
    assert_eq!(
        (exit, err.as_str()),
        (Exit::Ok, ""),
        "the diff against the disk"
    );
    patches.push(("against the disk", disk));
    let ran = urd(&env, &w, &me, &["commit", "-m", "new"]).await;
    let committed = ran.exit == Exit::Ok;
    assert!(committed || old == new, "{ran:?}");
    let from = if committed { "@~1" } else { "@" };
    let (exit, trees, _) = urd_raw(
        &env,
        &w,
        &no_vars(),
        &[
            "diff",
            "--from",
            from,
            "--to",
            "@",
            "--context",
            &context_arg,
        ],
    )
    .await;
    assert_eq!(exit, Exit::Ok);
    patches.push(("between two changesets", trees.clone()));
    if committed {
        let (exit, shown, _) =
            urd_raw(&env, &w, &no_vars(), &["show", "--context", &context_arg]).await;
        assert_eq!(exit, Exit::Ok);
        // The changeset's own text first, then the patch: what `diff` gives.
        assert!(shown.ends_with(&trees), "show ends with the patch of diff");
        patches.push(("of show", shown));
    }
    for (what, patch) in patches {
        let Some(applied) = git_apply(&env, &scratch, &old, &patch, context).await else {
            return !without_git();
        };
        assert_eq!(
            applied.as_ref(),
            Ok(&new),
            "the patch {what}, applied by git:\n{}",
            String::from_utf8_lossy(&patch)
        );
    }
    true
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn git_apply_of_the_patch_gives_the_new_tree(
        old in tree(),
        new in tree(),
        context in prop_oneof![4 => Just(3u32), 1 => 0..=2u32],
    ) {
        support::on_real(|env, dir| law(env, dir, old, new, context));
    }
}

/// Two trees chosen by hand: every kind of change at once.
#[test]
fn git_apply_of_every_kind_of_change() {
    let file = |bytes: &[u8], kind| (bytes.to_vec(), kind);
    let mut old = Files::new();
    let mut new = Files::new();
    let mut both =
        |name: &str, was: Option<(Vec<u8>, FileKind)>, now: Option<(Vec<u8>, FileKind)>| {
            if !accepted(name) {
                return;
            }
            let path = RepoPath::new(name).unwrap();
            if let Some(was) = was {
                old.insert(path.clone(), was);
            }
            if let Some(now) = now {
                new.insert(path, now);
            }
        };
    let regular = FileKind::Regular;
    both(
        "keep",
        Some(file(b"kept\n", regular)),
        Some(file(b"kept\n", regular)),
    );
    both(
        "edited",
        Some(file(TEXTS[5], regular)),
        Some(file(TEXTS[6], regular)),
    );
    both(
        "no newline",
        Some(file(b"a\nb", regular)),
        Some(file(b"a\nc", regular)),
    );
    both("gone", Some(file(b"bye\n", regular)), None);
    both("born", None, Some(file(b"hi\n", regular)));
    both("empty born", None, Some(file(b"", regular)));
    both("empty gone", Some(file(b"", regular)), None);
    both("f", Some(file(b"a file\n", regular)), None);
    both("f/now/below", None, Some(file(b"below\n", regular)));
    both("dir/was/below", Some(file(b"below\n", regular)), None);
    both("dir", None, Some(file(b"now a file\n", regular)));
    both(
        "quo\"te é",
        Some(file(b"q\n", regular)),
        Some(file(b"Q\n", regular)),
    );
    if cfg!(unix) {
        let (exec, link) = (FileKind::Executable, FileKind::Symlink);
        both(
            "bit set",
            Some(file(b"x\n", regular)),
            Some(file(b"x\n", exec)),
        );
        both(
            "bit and text",
            Some(file(b"x\n", exec)),
            Some(file(b"y\n", regular)),
        );
        both(
            "link moved",
            Some(file(b"keep", link)),
            Some(file(b"edited", link)),
        );
        both(
            "to a link",
            Some(file(b"text\n", regular)),
            Some(file(b"keep", link)),
        );
        both(
            "from a link",
            Some(file(b"keep", link)),
            Some(file(b"keep", exec)),
        );
    }
    let ran = support::on_real(|env, dir| law(env, dir, old, new, 3));
    assert!(ran || std::env::var_os("CI").is_none());
}
