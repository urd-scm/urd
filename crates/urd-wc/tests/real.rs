//! The status on the real disk of the machine that runs the tests, in a temporary
//! directory: every scenario, and what only a real system makes (special files, sparse
//! files, names a system refuses).
//!
//! Real times are coarse, and no test here relies on two writes having different times:
//! the scenarios trust entries as soon as they are read (a `settle` of zero).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod scenarios;
mod support;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use urd_env::{Env, File, Fs, OpenOptions, RealEnv};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_wc::{ExcludeNothing, Options, ProblemKind, StatCache};

use support::{Wc, added, base, file, remove_tree};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Runs `test` on a working copy in a new temporary directory, removed after.
fn with_wc<F, Fut>(test: F)
where
    F: FnOnce(Wc<RealEnv>) -> Fut,
    Fut: Future<Output = ()>,
{
    let env = RealEnv::new();
    let mut name = String::from("urd-wc-");
    for byte in env.random_u64().unwrap().to_le_bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    let root: PathBuf = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&root).unwrap();
    let wc = Wc {
        env: env.clone(),
        root: root.clone(),
        options: Options::default().with_settle(Duration::ZERO),
        wait: Duration::ZERO,
    };
    let runtime = runtime();
    runtime.block_on(test(wc));
    drop(runtime);
    remove_tree(env.fs(), &root);
}

macro_rules! on_the_real_disk {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[test]
            fn $scenario() {
                with_wc(|wc| async move { scenarios::$scenario(&wc).await });
            }
        )*
    };
}

on_the_real_disk!(
    changes_against_the_base,
    files_where_directories_were,
    empty_directories_are_nothing,
    the_filter_is_asked_only_about_what_the_base_lacks,
    the_administrative_directory_is_left_out,
    links_are_their_targets,
    the_executable_bit,
    a_file_gone_during_the_scan_is_absent,
    a_file_whose_directory_became_a_file_during_the_scan_is_absent,
    the_cache_saves_reading_once_settled,
    reading_for_a_commit_checks_the_content,
    a_missing_root_fails,
);

#[test]
fn a_file_too_large_is_a_problem_and_is_not_read() {
    with_wc(|wc| async move {
        wc.write("big", b"");
        let size = u64::from(MAX_PAYLOAD_LEN) + 1;
        // Sparse where the system can: nothing is written.
        let big = wc.env.fs().open(&wc.at("big"), &OpenOptions::read_write());
        big.unwrap().set_len(size).unwrap();
        let old = base(&[("big", file(b"small"))]);
        let status = wc
            .status(&old, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, []);
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::TooLarge { size });
        assert_eq!(status.stats.read, 0);
    });
}

/// A socket is neither a file, a directory nor a link: a problem, never a change.
#[cfg(unix)]
#[test]
fn a_special_file_is_a_problem() {
    with_wc(|wc| async move {
        let _socket = std::os::unix::net::UnixListener::bind(wc.at("sock")).unwrap();
        wc.write("f", b"f");
        let old = base(&[("sock", file(b"was a file"))]);
        let status = wc
            .status(&old, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, [added("f", file(b"f"))]);
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].path(), Some(support::p("sock")));
        assert_eq!(status.problems[0].kind, ProblemKind::Special);
    });
}

/// A name or a link target that is not UTF-8 is a problem. Some systems (macOS) refuse
/// such names: then there is nothing to see.
#[cfg(unix)]
#[test]
fn names_and_targets_that_are_not_utf8_are_problems() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    with_wc(|wc| async move {
        let fs = wc.env.fs();
        let odd = OsStr::from_bytes(b"caf\xe9");
        let mut expected = Vec::new();
        match fs.open(&wc.root.join(odd), &OpenOptions::create()) {
            Ok(_) => expected.push((odd.to_os_string(), ProblemKind::NotUtf8)),
            Err(error) => println!("this system refuses a name that is not UTF-8: {error}"),
        }
        let target = std::path::Path::new(OsStr::from_bytes(b"\xff"));
        match fs.symlink(target, &wc.at("l")) {
            Ok(()) => expected.push(("l".into(), ProblemKind::LinkTargetNotUtf8)),
            Err(error) => println!("this system refuses a target that is not UTF-8: {error}"),
        }
        let status = wc
            .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, []);
        let found: Vec<_> = status
            .problems
            .iter()
            .map(|problem| (problem.name.clone(), problem.kind))
            .collect();
        assert_eq!(found, expected);
    });
}
