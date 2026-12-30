//! Finding the repository, by a table of layouts, on the simulated disk and on a real one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use support::{in_sim, mkdir, on_real, symlink, write};
use urd_cli::repository::{DIR_NAME, Location};
use urd_cli::{Context, Details, Failure, System, Vars};
use urd_env::Env;

/// A directory named in a case: under the root of the layout, or as given, from the
/// working directory.
#[derive(Clone, Copy, Debug)]
enum Named {
    /// Under the root of the layout.
    Root(&'static str),
    /// As given: relative, from the working directory.
    Relative(&'static str),
}

/// A layout, where the command runs, what names a directory, and what is found.
#[derive(Debug)]
struct Case {
    name: &'static str,
    dirs: &'static [&'static str],
    files: &'static [&'static str],
    /// Links and their targets, under the root; a target that starts with `..` is kept
    /// relative.
    links: &'static [(&'static str, &'static str)],
    cwd: &'static str,
    option: Option<Named>,
    variable: Option<Named>,
    /// The top found, under the root; or where the search started and what named it.
    found: Result<&'static str, (Named, &'static str)>,
}

const CASES: &[Case] = &[
    Case {
        name: "at the top",
        dirs: &["w/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: None,
        variable: None,
        found: Ok("w"),
    },
    Case {
        name: "three levels down",
        dirs: &["w/.urd", "w/a/b/c"],
        files: &[],
        links: &[],
        cwd: "w/a/b/c",
        option: None,
        variable: None,
        found: Ok("w"),
    },
    Case {
        name: "none",
        dirs: &["w/a"],
        files: &[],
        links: &[],
        cwd: "w/a",
        option: None,
        variable: None,
        found: Err((Named::Root("w/a"), "working-directory")),
    },
    Case {
        name: "a file .urd below a real one is passed over",
        dirs: &["w/.urd", "w/a/b"],
        files: &["w/a/.urd"],
        links: &[],
        cwd: "w/a/b",
        option: None,
        variable: None,
        found: Ok("w"),
    },
    Case {
        name: "the nearest of two",
        dirs: &["w/.urd", "w/a/.urd", "w/a/b"],
        files: &[],
        links: &[],
        cwd: "w/a/b",
        option: None,
        variable: None,
        found: Ok("w/a"),
    },
    Case {
        name: "a link to a directory",
        dirs: &["w/store", "w/x/y"],
        files: &[],
        links: &[("w/x/.urd", "w/store")],
        cwd: "w/x/y",
        option: None,
        variable: None,
        found: Ok("w/x"),
    },
    Case {
        name: "a relative link to a directory",
        dirs: &["w/store", "w/x"],
        files: &[],
        links: &[("w/x/.urd", "../store")],
        cwd: "w/x",
        option: None,
        variable: None,
        found: Ok("w/x"),
    },
    Case {
        name: "a link to a file is passed over",
        dirs: &["w/.urd", "w/x"],
        files: &["w/f"],
        links: &[("w/x/.urd", "w/f")],
        cwd: "w/x",
        option: None,
        variable: None,
        found: Ok("w"),
    },
    Case {
        name: "a link to nothing is passed over",
        dirs: &["w/.urd", "w/x"],
        files: &[],
        links: &[("w/x/.urd", "w/missing")],
        cwd: "w/x",
        option: None,
        variable: None,
        found: Ok("w"),
    },
    Case {
        name: "-R names the top",
        dirs: &["w/.urd", "o/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: Some(Named::Root("o")),
        variable: None,
        found: Ok("o"),
    },
    Case {
        name: "-R relative to the working directory",
        dirs: &["w/.urd", "w/sub/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: Some(Named::Relative("sub")),
        variable: None,
        found: Ok("w/sub"),
    },
    Case {
        name: "-R does not search up",
        dirs: &["o/.urd", "o/deep"],
        files: &[],
        links: &[],
        cwd: "o",
        option: Some(Named::Root("o/deep")),
        variable: None,
        found: Err((Named::Root("o/deep"), "--repository")),
    },
    Case {
        name: "the variable names the top",
        dirs: &["w/.urd", "p/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: None,
        variable: Some(Named::Root("p")),
        found: Ok("p"),
    },
    Case {
        name: "the variable, relative",
        dirs: &["w/sub/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: None,
        variable: Some(Named::Relative("sub")),
        found: Ok("w/sub"),
    },
    Case {
        name: "the variable names a directory without a repository",
        dirs: &["w/.urd", "p"],
        files: &[],
        links: &[],
        cwd: "w",
        option: None,
        variable: Some(Named::Root("p")),
        found: Err((Named::Root("p"), "URD_REPOSITORY")),
    },
    Case {
        // Below the top: taken as set, it would name the working directory.
        name: "the variable, empty, is not set",
        dirs: &["w/.urd", "w/a"],
        files: &[],
        links: &[],
        cwd: "w/a",
        option: None,
        variable: Some(Named::Relative("")),
        found: Ok("w"),
    },
    Case {
        name: "both: the option wins",
        dirs: &["w", "o/.urd", "p/.urd"],
        files: &[],
        links: &[],
        cwd: "w",
        option: Some(Named::Root("o")),
        variable: Some(Named::Root("p")),
        found: Ok("o"),
    },
];

/// `relative` under `root`, joined name by name as the code joins paths.
fn under(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|name| !name.is_empty())
        .fold(root.to_path_buf(), |path, name| path.join(name))
}

fn named(root: &Path, named: Named) -> PathBuf {
    match named {
        Named::Root(path) => under(root, path),
        Named::Relative(path) => PathBuf::from(path),
    }
}

/// Lays `case` out under `root`, finds the repository, and checks what was found. Returns
/// `false` if the system refused to make a link.
async fn check<E: Env>(env: E, root: PathBuf, case: &Case) -> bool {
    for dir in case.dirs {
        mkdir(&env, &under(&root, dir)).await;
    }
    for file in case.files {
        write(&env, &under(&root, file), b"not a repository").await;
    }
    for (link, target) in case.links {
        // A relative target is written with the system's separator, as a person or the
        // working copy would write it: Windows does not follow a relative link whose
        // target holds `/`.
        let target = if target.starts_with("..") {
            target.split('/').collect::<PathBuf>()
        } else {
            under(&root, target)
        };
        if !symlink(&env, &target, &under(&root, link)).await {
            return false;
        }
    }
    let cwd = under(&root, case.cwd);
    let mut vars = std::collections::BTreeMap::new();
    if let Some(variable) = case.variable {
        vars.insert(
            "URD_REPOSITORY".to_owned(),
            OsString::from(named(&root, variable)),
        );
    }
    let mut context = Context::new(env, cwd.clone(), Vars::new(vars, System::CURRENT))
        .with_repository_option(case.option.map(|option| named(&root, option)));
    let found = context.repository().await;
    let expected = match case.found {
        Ok(top) => Ok(Location {
            top: under(&root, top),
            dir: under(&root, top).join(DIR_NAME),
        }),
        Err((start, from)) => Err((
            match start {
                Named::Root(path) => under(&root, path),
                Named::Relative(path) => cwd.join(path),
            },
            from,
        )),
    };
    let found = found.map_err(|failure: Failure| match *failure.details {
        Details::NotARepository { start, from } => (start, from),
        other => panic!("{}: {other:?}", case.name),
    });
    assert_eq!(found, expected, "{}", case.name);
    true
}

#[test]
fn every_layout_on_the_simulated_disk() {
    for case in CASES {
        assert!(in_sim(|env| async move {
            check(env, PathBuf::from("/"), case).await
        }));
    }
}

#[test]
fn every_layout_on_a_real_disk() {
    for case in CASES {
        if !on_real(|env, root| async move { check(env, root, case).await }) {
            eprintln!("{}: skipped, the system refused to make a link", case.name);
        }
    }
}

/// A repository at the root of the disk, which only the simulated disk can have.
#[test]
fn at_the_root_of_the_disk() {
    let case = Case {
        name: "at the root",
        dirs: &[".urd", "a/b/c"],
        files: &[],
        links: &[],
        cwd: "a/b/c",
        option: None,
        variable: None,
        found: Ok(""),
    };
    assert!(in_sim(move |env| async move {
        check(env, PathBuf::from("/"), &case).await
    }));
}

#[test]
fn not_a_repository_reads_well() {
    let failure = in_sim(|env| async move {
        mkdir(&env, Path::new("/w")).await;
        let vars = Vars::new(std::collections::BTreeMap::new(), System::CURRENT);
        Context::new(env, PathBuf::from("/w"), vars)
            .repository()
            .await
            .unwrap_err()
    });
    let start = Path::new("/w");
    assert_eq!(
        failure.message,
        format!(
            "not in a repository: no .urd directory in {} or above it",
            start.display()
        )
    );
    assert_eq!(
        failure.hint.as_deref(),
        Some("run the command in a working copy, or name its top with -R DIR")
    );
}
