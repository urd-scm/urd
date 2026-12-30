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

use crate::scenarios;
use crate::support;

use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_wc::{ExcludeNothing, GitRules, ProblemKind, StatCache};

#[cfg(unix)]
use support::added;
use support::{base, file, with_real_wc};

macro_rules! on_the_real_disk {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[test]
            fn $scenario() {
                with_real_wc(|wc| async move { scenarios::$scenario(&wc).await });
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
    without_links_a_file_where_the_base_has_a_link_is_the_link,
    the_executable_bit,
    a_file_gone_during_the_scan_is_absent,
    a_file_whose_directory_became_a_file_during_the_scan_is_absent,
    the_cache_saves_reading_once_settled,
    reading_for_a_commit_checks_the_content,
    a_missing_root_fails,
    a_deeper_ignore_file_decides_first,
    a_directory_left_out_is_not_entered,
    a_base_directory_left_out_keeps_only_the_base_s_files,
    an_ignore_file_takes_effect_at_once,
    an_ignore_file_left_out_still_applies,
    a_link_or_a_directory_named_as_the_ignore_file_applies_nothing,
    an_ignore_file_that_cannot_be_applied_is_a_problem,
    a_file_that_becomes_a_directory_is_judged_again,
    ignore_files_can_be_named_or_turned_off,
    the_filter_and_the_ignore_files_both_apply,
    git_rules_decide_in_git_s_order,
    without_git_s_rules_git_s_files_are_files,
    a_nested_repository_is_not_entered,
    a_link_named_as_the_administrative_directory_makes_a_repository,
    with_git_s_rules_a_git_checkout_inside_is_a_repository,
);

/// A status beside a repository of 10,000 files, in 100 directories, reads nothing of it, by
/// the status's own counts: left out, it is not even listed; otherwise its top is listed, and
/// nothing below it, no file of it read. The same for a git checkout with git's rules.
#[test]
fn a_status_beside_a_nested_repository_of_ten_thousand_files_reads_nothing_of_it() {
    with_real_wc(|wc| async move {
        wc.write("a", b"a");
        for d in 0..100 {
            for f in 0..100 {
                wc.write(&format!("inner/d{d}/f{f}"), b"x");
            }
        }
        wc.write("inner/.urd/config.toml", b"");
        wc.write("clone/.git/HEAD", b"ref: refs/heads/main\n");
        wc.write("clone/b", b"b");
        let git = wc.options.clone().with_git_rules(GitRules::new());
        // Directories listed, files read, problems.
        for (ignore, options, expected) in [
            // The root, the top of `inner`; `clone` and `clone/.git`, directories like the
            // others without git's rules. `a`, `clone/b` and `clone/.git/HEAD`.
            (false, &wc.options, (4, 3, 1)),
            // The root, the tops of `inner` and `clone`. `a`.
            (false, &git, (3, 1, 2)),
            // The root. `a` and `.urdignore`.
            (true, &git, (1, 2, 0)),
        ] {
            if ignore {
                wc.write(".urdignore", b"inner/\nclone/\n");
            }
            let mut cache = StatCache::new();
            let status = urd_wc::status(
                &wc.env,
                &wc.root,
                &base(&[]),
                &ExcludeNothing,
                &mut cache,
                options,
            )
            .await
            .unwrap();
            let found = (status.stats.dirs, status.stats.read, status.problems.len());
            assert_eq!(found, expected, "{:?} {:?}", status.stats, status.problems);
        }
    });
}

#[test]
fn a_file_too_large_is_a_problem_and_is_not_read() {
    with_real_wc(|wc| async move {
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
    with_real_wc(|wc| async move {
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

/// What a load and a save of a stat cache cost on the real disk: the cache file that
/// `URD_WC_CACHE` names, as a status left it, is loaded, then saved beside itself, twenty
/// times; the fastest and the median of each are printed. A measure, not a check: run it in
/// release, with `--ignored --nocapture`.
#[test]
#[ignore = "a measure, of a cache file given"]
#[allow(
    clippy::disallowed_methods,
    reason = "measures the real time a load and a save take"
)]
fn the_costs_of_a_load_and_a_save() {
    let Some(path) = std::env::var_os("URD_WC_CACHE").map(std::path::PathBuf::from) else {
        println!("no cache to measure: set URD_WC_CACHE to the path of one");
        return;
    };
    let env = urd_env::RealEnv::new();
    let beside = path.with_file_name("stat-cache.measured");
    let (mut loads, mut saves) = (Vec::new(), Vec::new());
    let mut files = 0;
    support::runtime().block_on(async {
        for _ in 0..20 {
            let start = std::time::Instant::now();
            let cache = StatCache::load(&env, &path).await.unwrap();
            loads.push(start.elapsed());
            files = cache.len();
            let start = std::time::Instant::now();
            cache.save(&env, &beside).await.unwrap();
            saves.push(start.elapsed());
        }
    });
    let bytes = env.fs().metadata(&beside).unwrap().len;
    env.fs().remove_file(&beside).unwrap();
    loads.sort();
    saves.sort();
    println!(
        "a cache of {files} files, {bytes} bytes: load {:?} fastest, {:?} median; save {:?} \
         fastest, {:?} median",
        loads[0], loads[10], saves[0], saves[10]
    );
}

/// A name or a link target that is not UTF-8 is a problem. Some systems (macOS) refuse
/// such names: then there is nothing to see.
#[cfg(unix)]
#[test]
fn names_and_targets_that_are_not_utf8_are_problems() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    with_real_wc(|wc| async move {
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
