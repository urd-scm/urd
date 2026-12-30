//! Scenarios that hold on any `Env`: `tests/sim.rs` runs each in the simulation, and
//! `tests/real.rs` on the real disk.

#![allow(dead_code, reason = "each test crate uses a part of the scenarios")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::sync::Mutex;

use urd_env::Env;
use urd_types::path::{Name, RepoPath};
use urd_wc::ignore::{MAX_LEN, Patterns};
use urd_wc::{
    Change, ExcludeNothing, GitRules, MemBase, Options, ProblemKind, StatCache, Status,
    StatusError, VerifyError, read_verified,
};

use crate::support::{Wc, added, base, exe, file, link, modified, p, removed};

/// Files added, removed, modified and unchanged, at the root and deep, in the order of
/// paths; the same answer twice.
pub(crate) async fn changes_against_the_base<E: Env>(wc: &Wc<E>) {
    let old = base(&[
        ("a", file(b"1")),
        ("d/b", file(b"2")),
        ("d/e/f", file(b"3")),
        ("d/e/g", file(b"4")),
        ("z", file(b"5")),
    ]);
    wc.write("a", b"1");
    wc.write("d/b", b"2 changed");
    wc.write("d/e/g", b"4");
    wc.write("d/e/h", b"new");
    wc.write("a.b", b"6");
    wc.write("n/o/p", b"7");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            added("a.b", file(b"6")),
            modified("d/b", file(b"2"), file(b"2 changed")),
            removed("d/e/f", file(b"3")),
            added("d/e/h", file(b"new")),
            added("n/o/p", file(b"7")),
            removed("z", file(b"5")),
        ]
    );
    assert!(status.problems.is_empty(), "{:?}", status.problems);
    assert_eq!(status.stats.read, 6);
    assert_eq!(status.stats.trusted, 0);
    let again = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(again, status);
}

/// A directory of the base that is a file on the disk is every file under it removed and
/// one added; and the other way round; at the root and deep.
pub(crate) async fn files_where_directories_were<E: Env>(wc: &Wc<E>) {
    let old = base(&[
        ("x/1", file(b"1")),
        ("x/y/2", file(b"2")),
        ("z", file(b"z")),
        ("deep/q/1", file(b"q")),
        ("deep/r", file(b"r")),
    ]);
    wc.write("x", b"x is a file");
    wc.write("z/1", b"z is a directory");
    wc.write("deep/q", b"q is a file");
    wc.write("deep/r/s/t", b"r is a directory");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            added("deep/q", file(b"q is a file")),
            removed("deep/q/1", file(b"q")),
            removed("deep/r", file(b"r")),
            added("deep/r/s/t", file(b"r is a directory")),
            added("x", file(b"x is a file")),
            removed("x/1", file(b"1")),
            removed("x/y/2", file(b"2")),
            removed("z", file(b"z")),
            added("z/1", file(b"z is a directory")),
        ]
    );
}

/// An empty directory is nothing, and a directory of the base whose files are gone is
/// them removed.
pub(crate) async fn empty_directories_are_nothing<E: Env>(wc: &Wc<E>) {
    let old = base(&[("d/f", file(b"f"))]);
    wc.mkdir("d");
    wc.mkdir("e/f/g");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(status.changes, [removed("d/f", file(b"f"))]);
}

/// The filter is asked only about what the base lacks, and a directory it excludes is not
/// entered.
pub(crate) async fn the_filter_is_asked_only_about_what_the_base_lacks<E: Env>(wc: &Wc<E>) {
    let old = base(&[("keep/a.log", file(b"tracked")), ("t.log", file(b"t"))]);
    wc.write("keep/a.log", b"tracked, changed");
    wc.write("keep/b.log", b"ignored");
    wc.write("keep/c", b"seen");
    wc.write("t.log", b"t");
    wc.write("out/x", b"never entered");
    wc.write("out/y/z", b"never entered");
    wc.write("new.log", b"ignored");
    let asked = Mutex::new(Vec::new());
    let filter = |path: &RepoPath, is_dir: bool| {
        asked.lock().unwrap().push((path.to_string(), is_dir));
        path.name().strip_suffix(".log").is_some() || (is_dir && path.name() == "out")
    };
    let status = wc.status(&old, &filter, &mut StatCache::new()).await;
    assert_eq!(
        status.changes,
        [
            modified("keep/a.log", file(b"tracked"), file(b"tracked, changed")),
            added("keep/c", file(b"seen")),
        ]
    );
    let mut asked = asked.into_inner().unwrap();
    asked.sort();
    let expected = [
        ("keep/b.log", false),
        ("keep/c", false),
        ("new.log", false),
        ("out", true),
    ];
    assert_eq!(asked, expected.map(|(path, dir)| (path.to_owned(), dir)));
    assert_eq!(status.stats.excluded, 3);
}

/// The administrative directory is left out, on the disk and in the base, at the root; below
/// it, a directory that holds one is a repository of its own. The options name it.
pub(crate) async fn the_administrative_directory_is_left_out<E: Env>(wc: &Wc<E>) {
    let old = base(&[(".urd/x", file(b"base")), ("a/.urd/y", file(b"y"))]);
    wc.write(".urd/cache", b"mine");
    wc.write("a/.urd/y", b"y");
    wc.write("a/.urd/z", b"z");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(status.changes, []);
    assert_eq!(
        problems(&status),
        [("a".to_owned(), ProblemKind::NestedRepository)]
    );

    let options = Options::default().with_admin_dir(&Name::new("a").unwrap());
    let mut cache = StatCache::new();
    let status = urd_wc::status(
        &wc.env,
        &wc.root,
        &old,
        &ExcludeNothing,
        &mut cache,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(
        status.changes,
        [
            added(".urd/cache", file(b"mine")),
            removed(".urd/x", file(b"base")),
        ]
    );
}

/// A link is never followed: its content is its target, as text; a link to a directory is
/// a link.
pub(crate) async fn links_are_their_targets<E: Env>(wc: &Wc<E>) {
    wc.write("d/f", b"data");
    if !wc.link("d/f", "to_file") {
        return;
    }
    assert!(wc.link("d", "to_dir"));
    assert!(wc.link("../nowhere", "d/dangling"));
    assert!(wc.link("w", "was_file"));
    wc.write("was_link", b"x");
    let old = base(&[
        ("d/f", file(b"data")),
        ("to_file", link("d/f")),
        ("was_file", file(b"w")),
        ("was_link", link("x")),
    ]);
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            added("d/dangling", link("../nowhere")),
            added("to_dir", link("d")),
            modified("was_file", file(b"w"), link("w")),
            modified("was_link", link("x"), file(b"x")),
        ]
    );
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// Where the system makes no links ([`Options::without_links`]), a regular file at a path
/// where the base has a link is that link, its content the file's bytes: holding the
/// target it is unchanged, holding another text the link changed its target. The cache
/// vouches for it as it was read, its directory is found level again, and a commit reads
/// it back as the link. Where links are made, the same file is a change of kind.
pub(crate) async fn without_links_a_file_where_the_base_has_a_link_is_the_link<E: Env>(wc: &Wc<E>) {
    let old = base(&[
        ("d/f", file(b"data")),
        ("d/l", link("f")),
        ("other", link("d/f")),
        ("plain", file(b"d/f")),
    ]);
    // Made first: the cache saved in it later changes nothing of the root's entries.
    wc.mkdir(".urd");
    wc.write("d/f", b"data");
    wc.write("d/l", b"f");
    wc.write("other", b"d/g");
    wc.write("plain", b"d/f");
    wc.write("new", b"d/f");
    let made = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        made.changes,
        [
            modified("d/l", link("f"), file(b"f")),
            added("new", file(b"d/f")),
            modified("other", link("d/f"), file(b"d/g")),
        ]
    );

    let none = Wc {
        env: wc.env.clone(),
        root: wc.root.clone(),
        options: wc.options.clone().without_links().against_head(),
        wait: wc.wait,
    };
    assert!(!none.options.makes_links());
    assert!(wc.options.makes_links());
    let expected = [
        added("new", file(b"d/f")),
        modified("other", link("d/f"), link("d/g")),
    ];
    let mut cache = StatCache::new();
    let first = none.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(first.changes, expected);
    assert!(first.problems.is_empty(), "{:?}", first.problems);
    // Read again if the entries were not settled yet, then vouched for by the cache, with
    // `d` level with the base: the same answer, nothing read. So again once the cache was
    // saved and loaded.
    none.settle().await;
    none.status(&old, &ExcludeNothing, &mut cache).await;
    let saved = wc.at(".urd/stat");
    for _ in 0..2 {
        let vouched = none.status(&old, &ExcludeNothing, &mut cache).await;
        assert_eq!(vouched.changes, expected);
        assert_eq!(
            (vouched.stats.read, vouched.stats.level),
            (0, 1),
            "{vouched:?}"
        );
        cache.save(&wc.env, &saved).await.unwrap();
        cache = StatCache::load(&wc.env, &saved).await.unwrap();
        assert!(!cache.is_empty());
    }
    // The same cache, where links are made: the kinds are the files' again.
    let again = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(again.changes, made.changes);

    let read = |path: &str, expected, links| {
        let (env, root, path) = (wc.env.clone(), wc.root.clone(), p(path));
        async move { read_verified(&env, &root, &path, &expected, links).await }
    };
    assert_eq!(read("d/l", link("f"), false).await.unwrap(), b"f");
    assert_eq!(read("other", link("d/g"), false).await.unwrap(), b"d/g");
    assert_eq!(read("plain", file(b"d/f"), false).await.unwrap(), b"d/f");
    assert_eq!(read("d/l", file(b"f"), true).await.unwrap(), b"f");
    for (path, expected) in [
        ("d/l", link("f")),
        ("other", link("d/f")),
        ("other", link("d/g")),
    ] {
        assert!(
            matches!(read(path, expected, true).await, Err(VerifyError::Changed)),
            "{path}"
        );
    }
    assert!(matches!(
        read("other", link("d/f"), false).await,
        Err(VerifyError::Changed)
    ));
}

/// The kind of a file comes from its executable bit, or from the base where the system
/// keeps none.
pub(crate) async fn the_executable_bit<E: Env>(wc: &Wc<E>) {
    let bit = wc.has_executable_bit();
    let old = base(&[
        ("run", exe(b"#!")),
        ("plain", file(b"p")),
        ("flip", file(b"f")),
    ]);
    wc.write("run", b"#!");
    wc.write("plain", b"p");
    wc.write("flip", b"f");
    wc.write("new", b"n");
    wc.set_executable("flip", true);
    wc.set_executable("new", true);
    let mut cache = StatCache::new();
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    if bit {
        assert_eq!(
            status.changes,
            [
                modified("flip", file(b"f"), exe(b"f")),
                added("new", exe(b"n")),
                modified("run", exe(b"#!"), file(b"#!")),
            ]
        );
    } else {
        println!("no executable bit here: the kinds come from the base");
        assert_eq!(status.changes, [added("new", file(b"n"))]);
    }

    // The bit is the file's own even where the cache vouches for its content.
    wc.settle().await;
    wc.status(&old, &ExcludeNothing, &mut cache).await;
    wc.set_executable("plain", true);
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(status.stats.read, 0);
    if bit {
        assert_eq!(status.changes.len(), 4);
        assert_eq!(status.changes[2], modified("plain", file(b"p"), exe(b"p")));
    }
}

/// A file that was listed and is gone when it is read was removed meanwhile, and is absent.
pub(crate) async fn a_file_gone_during_the_scan_is_absent<E: Env>(wc: &Wc<E>) {
    let old = base(&[("b", file(b"b"))]);
    wc.write("a", b"a");
    wc.write("b", b"b");
    wc.write("c", b"c");
    // The filter is asked about `a` once the root is listed and before anything is read:
    // it removes `b`, of the base, and `c`.
    let filter = |path: &RepoPath, _is_dir: bool| {
        if path.as_str() == "a" {
            wc.remove("b");
            wc.remove("c");
        }
        false
    };
    let status = wc.status(&old, &filter, &mut StatCache::new()).await;
    assert_eq!(
        status.changes,
        [added("a", file(b"a")), removed("b", file(b"b"))]
    );
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// A file whose directory became a file once it was listed is absent too.
pub(crate) async fn a_file_whose_directory_became_a_file_during_the_scan_is_absent<E: Env>(
    wc: &Wc<E>,
) {
    let old = base(&[("d/f", file(b"f"))]);
    wc.write("d/e", b"e");
    wc.write("d/f", b"f");
    // The filter is asked about `d/e` once `d` is listed and before anything in it is
    // read: it makes `d` a file.
    let filter = |path: &RepoPath, _is_dir: bool| {
        if path.as_str() == "d/e" {
            wc.remove_tree("d");
            wc.write("d", b"d");
        }
        false
    };
    let status = wc.status(&old, &filter, &mut StatCache::new()).await;
    assert_eq!(status.changes, [removed("d/f", file(b"f"))]);
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// A status with the cache answers as one without; once its entries are settled, an
/// unchanged working copy is answered without reading a file; a change is still seen.
pub(crate) async fn the_cache_saves_reading_once_settled<E: Env>(wc: &Wc<E>) {
    let old = base(&[("a", file(b"a")), ("d/b", file(b"b"))]);
    wc.write("a", b"a");
    wc.write("d/b", b"b");
    wc.write("d/c", b"c");
    let files = if wc.link("a", "l") { 4 } else { 3 };
    let mut cache = StatCache::new();
    let first = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!((first.stats.read, first.stats.trusted), (files, 0));
    assert_eq!(cache.len(), usize::try_from(files).unwrap());
    wc.settle().await;
    // Read again if the entries were not settled yet, then settled for good.
    let second = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(second.changes, first.changes);
    let third = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(third.changes, first.changes);
    assert_eq!((third.stats.read, third.stats.trusted), (0, files));

    wc.write("d/c", b"c, longer");
    let fourth = wc.status(&old, &ExcludeNothing, &mut cache).await;
    let fresh = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(fourth.changes, fresh.changes);
    assert!(fourth.changes.contains(&added("d/c", file(b"c, longer"))));
    assert_eq!((fourth.stats.read, fourth.stats.trusted), (1, files - 1));
}

/// Reading a file for a commit gives its bytes only if it still holds what the status said.
pub(crate) async fn reading_for_a_commit_checks_the_content<E: Env>(wc: &Wc<E>) {
    let read = |path: &str, expected| {
        let (env, root, path) = (wc.env.clone(), wc.root.clone(), p(path));
        async move { read_verified(&env, &root, &path, &expected, true).await }
    };
    wc.write("f", b"one");
    assert_eq!(read("f", file(b"one")).await.unwrap(), b"one");
    wc.write("f", b"two");
    assert!(matches!(
        read("f", file(b"one")).await,
        Err(VerifyError::Changed)
    ));
    assert!(matches!(
        read("g", file(b"one")).await,
        Err(VerifyError::Changed)
    ));
    wc.mkdir("dir");
    assert!(matches!(
        read("dir", file(b"")).await,
        Err(VerifyError::Changed)
    ));
    if wc.has_executable_bit() {
        wc.set_executable("f", true);
        assert!(matches!(
            read("f", file(b"two")).await,
            Err(VerifyError::Changed)
        ));
        assert_eq!(read("f", exe(b"two")).await.unwrap(), b"two");
    } else {
        // The kind that the status reported stands.
        assert_eq!(read("f", exe(b"two")).await.unwrap(), b"two");
    }
    if wc.link("f", "l") {
        assert_eq!(read("l", link("f")).await.unwrap(), b"f");
        assert!(matches!(
            read("l", file(b"f")).await,
            Err(VerifyError::Changed)
        ));
        assert!(matches!(
            read("l", file(b"two")).await,
            Err(VerifyError::Changed)
        ));
    }
}

/// A root that can't be listed fails the status.
pub(crate) async fn a_missing_root_fails<E: Env>(wc: &Wc<E>) {
    let missing = Wc {
        env: wc.env.clone(),
        root: wc.at("missing"),
        options: wc.options.clone(),
        wait: wc.wait,
    };
    let mut cache = StatCache::new();
    let found = missing
        .try_status(&base(&[]), &ExcludeNothing, &mut cache)
        .await;
    assert!(matches!(found, Err(StatusError::Io { .. })), "{found:?}");
}

/// The paths of the changes of `status`, which must all be files added.
fn added_paths(status: &Status) -> Vec<String> {
    status
        .changes
        .iter()
        .map(|change| match change {
            Change::Added { path, .. } => path.to_string(),
            other => panic!("not an added file: {other:?}"),
        })
        .collect()
}

/// The status of `wc` against `old`, with no filter, a new cache, and `options`.
async fn status_with<E: Env>(wc: &Wc<E>, old: &MemBase, options: &Options) -> Status {
    let mut cache = StatCache::new();
    urd_wc::status(&wc.env, &wc.root, old, &ExcludeNothing, &mut cache, options)
        .await
        .unwrap()
}

/// Ignore files at the root and in `d`: the deeper decides first, in its directory and
/// below, from its own directory.
pub(crate) async fn a_deeper_ignore_file_decides_first<E: Env>(wc: &Wc<E>) {
    wc.write(".urdignore", b"*.log\n!special\n");
    wc.write("d/.urdignore", b"!keep.log\nspecial\n/top\n");
    for path in [
        "a.log",
        "special",
        "top",
        "d/keep.log",
        "d/x.log",
        "d/special",
        "d/top",
        "d/e/keep.log",
        "d/e/special",
        "d/e/top",
    ] {
        wc.write(path, b"x");
    }
    let status = wc
        .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        added_paths(&status),
        [
            ".urdignore",
            "d/.urdignore",
            "d/e/keep.log",
            "d/e/top",
            "d/keep.log",
            "special",
            "top",
        ]
    );
    // `a.log`, `d/x.log`, `d/special`, `d/top`, `d/e/special`.
    assert_eq!(status.stats.excluded, 5);
    assert_eq!(status.stats.ignore_files, 2);
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// A directory left out is not entered, and nothing below it can be included again.
pub(crate) async fn a_directory_left_out_is_not_entered<E: Env>(wc: &Wc<E>) {
    wc.write(".urdignore", b"build/\n!build/keep\n!keep\n");
    wc.write("build/keep", b"k");
    wc.write("build/sub/x", b"x");
    wc.write("src/a", b"a");
    wc.write("src/build", b"a file, not a directory");
    let status = wc
        .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(added_paths(&status), [".urdignore", "src/a", "src/build"]);
    // The root and `src`: `build` was never listed.
    assert_eq!(status.stats.dirs, 2);
    assert_eq!(status.stats.excluded, 1);
}

/// A directory of the base that the ignore files leave out is entered for the base's files,
/// and everything below it that the base lacks is left out: no ignore file below it applies,
/// and no line includes anything again.
pub(crate) async fn a_base_directory_left_out_keeps_only_the_base_s_files<E: Env>(wc: &Wc<E>) {
    let old = base(&[
        ("vendor/lib.c", file(b"lib")),
        ("vendor/sub/old.c", file(b"old")),
    ]);
    wc.write(".urdignore", b"vendor/\n!vendor/new.c\n!new.c\n");
    wc.write("vendor/lib.c", b"lib, changed");
    wc.write("vendor/new.c", b"new");
    wc.write("vendor/.urdignore", b"!*\n");
    wc.write("vendor/sub/old.c", b"old");
    wc.write("vendor/sub/new.c", b"new");
    wc.write("vendor/other/x", b"x");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            added(".urdignore", file(b"vendor/\n!vendor/new.c\n!new.c\n")),
            modified("vendor/lib.c", file(b"lib"), file(b"lib, changed")),
        ]
    );
    // `vendor/.urdignore`, `vendor/new.c`, `vendor/other` and `vendor/sub/new.c`.
    assert_eq!(status.stats.excluded, 4);
    assert_eq!(status.stats.ignore_files, 1);
    // The root, `vendor` and `vendor/sub`.
    assert_eq!(status.stats.dirs, 3);
}

/// An ignore file added, changed and removed between statuses that keep one cache: each
/// status follows it at once, even once the cache vouches for every other file.
pub(crate) async fn an_ignore_file_takes_effect_at_once<E: Env>(wc: &Wc<E>) {
    let old = base(&[("a.txt", file(b"a"))]);
    wc.write("a.txt", b"a");
    wc.write("b.log", b"b");
    wc.write("c.tmp", b"c");
    let mut cache = StatCache::new();
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(added_paths(&status), ["b.log", "c.tmp"]);
    assert_eq!(status.stats.ignore_files, 0);

    wc.write(".urdignore", b"*.log\n");
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(added_paths(&status), [".urdignore", "c.tmp"]);
    assert_eq!(status.stats.ignore_files, 1);

    // Once every entry has settled, only the ignore file is read.
    wc.settle().await;
    wc.status(&old, &ExcludeNothing, &mut cache).await;
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(added_paths(&status), [".urdignore", "c.tmp"]);
    assert_eq!(
        (
            status.stats.read,
            status.stats.trusted,
            status.stats.ignore_files
        ),
        (1, 2, 1)
    );

    // Changed in place, with the same size: only its bytes tell.
    wc.overwrite(".urdignore", b"*.tmp\n");
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(
        status.changes,
        [
            added(".urdignore", file(b"*.tmp\n")),
            added("b.log", file(b"b"))
        ]
    );

    wc.remove(".urdignore");
    let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(added_paths(&status), ["b.log", "c.tmp"]);
    assert_eq!(status.stats.ignore_files, 0);
}

/// An ignore file that a shallower one leaves out still applies, whether or not the base
/// holds it; one that the base holds is reported as any file is.
pub(crate) async fn an_ignore_file_left_out_still_applies<E: Env>(wc: &Wc<E>) {
    let rules = b"*.log\n.urdignore\n";
    let old = base(&[(".urdignore", file(b"older rules"))]);
    wc.write(".urdignore", rules);
    wc.write("d/.urdignore", b"*.tmp\n");
    wc.write("a.log", b"a");
    wc.write("d/x.tmp", b"x");
    wc.write("d/y", b"y");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            modified(".urdignore", file(b"older rules"), file(rules)),
            added("d/y", file(b"y")),
        ]
    );
    // `a.log`, `d/.urdignore` and `d/x.tmp`.
    assert_eq!(status.stats.excluded, 3);
    assert_eq!(status.stats.ignore_files, 2);
}

/// A link or a directory named as the ignore file applies nothing: it is a link, or a
/// directory, like any other.
pub(crate) async fn a_link_or_a_directory_named_as_the_ignore_file_applies_nothing<E: Env>(
    wc: &Wc<E>,
) {
    wc.write("rules", b"*\n");
    let links = wc.link("../rules", "l/.urdignore");
    wc.write("l/a", b"a");
    wc.write("m/.urdignore/x", b"x");
    wc.write("m/a", b"a");
    let status = wc
        .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
        .await;
    let mut expected = Vec::new();
    if links {
        expected.push(added("l/.urdignore", link("../rules")));
    }
    expected.extend([
        added("l/a", file(b"a")),
        added("m/.urdignore/x", file(b"x")),
        added("m/a", file(b"a")),
        added("rules", file(b"*\n")),
    ]);
    assert_eq!(status.changes, expected);
    assert_eq!(status.stats.ignore_files, 0);
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// An ignore file that is not UTF-8, or larger than the limit, is a problem, applies
/// nothing, and is still tracked as the file it is; one of exactly the limit applies.
pub(crate) async fn an_ignore_file_that_cannot_be_applied_is_a_problem<E: Env>(wc: &Wc<E>) {
    let limit = usize::try_from(MAX_LEN).unwrap();
    // A comment, then a line that leaves out everything.
    let rules = |len: usize| {
        let mut rules = vec![b'#'; len - 2];
        rules.extend_from_slice(b"\n*");
        rules
    };
    let (big, fit) = (rules(limit + 1), rules(limit));
    let bad = b"*\n\xff\n";
    let old = base(&[("bad/.urdignore", file(b"old"))]);
    wc.write("bad/.urdignore", bad);
    wc.write("bad/a", b"a");
    wc.write("big/.urdignore", &big);
    wc.write("big/a", b"a");
    wc.write("fit/.urdignore", &fit);
    wc.write("fit/a", b"a");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(
        status.changes,
        [
            modified("bad/.urdignore", file(b"old"), file(bad)),
            added("bad/a", file(b"a")),
            added("big/.urdignore", file(&big)),
            added("big/a", file(b"a")),
        ]
    );
    let problems: Vec<_> = status
        .problems
        .iter()
        .map(|problem| (problem.path().unwrap().to_string(), problem.kind))
        .collect();
    assert_eq!(
        problems,
        [
            ("bad/.urdignore".to_owned(), ProblemKind::IgnoreNotUtf8),
            (
                "big/.urdignore".to_owned(),
                ProblemKind::IgnoreTooLarge { size: MAX_LEN + 1 }
            ),
        ]
    );
    assert_eq!(status.stats.ignore_files, 3);
}

/// A file that becomes a directory while the scan runs is judged again as a directory.
pub(crate) async fn a_file_that_becomes_a_directory_is_judged_again<E: Env>(wc: &Wc<E>) {
    wc.write(".urdignore", b"x/\n");
    wc.write("a", b"a");
    wc.write("x", b"a file when listed");
    // The filter is asked about `a` once the root is listed and before `x` is read: it
    // makes `x` a directory, which `x/` leaves out.
    let filter = |path: &RepoPath, _is_dir: bool| {
        if path.as_str() == "a" {
            wc.remove("x");
            wc.write("x/inner", b"inner");
        }
        false
    };
    let status = wc.status(&base(&[]), &filter, &mut StatCache::new()).await;
    assert_eq!(added_paths(&status), [".urdignore", "a"]);
    assert_eq!(status.stats.excluded, 1);
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// Without ignore files, a file of their name is a file like the others; with another name,
/// the files of that name apply and those of the default name don't.
pub(crate) async fn ignore_files_can_be_named_or_turned_off<E: Env>(wc: &Wc<E>) {
    wc.write(".urdignore", b"*.log\n");
    wc.write("rules", b"*.tmp\n");
    wc.write("a.log", b"a");
    wc.write("b.tmp", b"b");
    let old = base(&[]);
    let off = wc.options.clone().without_ignore_files();
    assert_eq!(off.ignore_file(), None);
    let status = status_with(wc, &old, &off).await;
    assert_eq!(
        added_paths(&status),
        [".urdignore", "a.log", "b.tmp", "rules"]
    );
    assert_eq!(status.stats.ignore_files, 0);
    let named = wc
        .options
        .clone()
        .with_ignore_file(&Name::new("rules").unwrap());
    assert_eq!(named.ignore_file(), Some("rules"));
    let status = status_with(wc, &old, &named).await;
    assert_eq!(added_paths(&status), [".urdignore", "a.log", "rules"]);
    assert_eq!(
        Options::default().ignore_file(),
        Some(Options::DEFAULT_IGNORE_FILE)
    );
}

/// The caller's filter and the ignore files both leave out what the base lacks, and neither
/// what it holds.
pub(crate) async fn the_filter_and_the_ignore_files_both_apply<E: Env>(wc: &Wc<E>) {
    let old = base(&[("kept.log", file(b"k")), ("kept.tmp", file(b"k"))]);
    wc.write(".urdignore", b"*.log\n");
    wc.write("a.log", b"a");
    wc.write("b.tmp", b"b");
    wc.write("c", b"c");
    wc.write("tmp/x", b"x");
    wc.write("kept.log", b"changed");
    wc.write("kept.tmp", b"changed");
    let filter = |path: &RepoPath, is_dir: bool| {
        path.name().strip_suffix(".tmp").is_some() || is_dir && path.name() == "tmp"
    };
    let status = wc.status(&old, &filter, &mut StatCache::new()).await;
    assert_eq!(
        status.changes,
        [
            added(".urdignore", file(b"*.log\n")),
            added("c", file(b"c")),
            modified("kept.log", file(b"k"), file(b"changed")),
            modified("kept.tmp", file(b"k"), file(b"changed")),
        ]
    );
    // `a.log`, `b.tmp` and `tmp`.
    assert_eq!(status.stats.excluded, 3);
}

/// The problems of `status`, each by its path and its kind.
fn problems(status: &Status) -> Vec<(String, ProblemKind)> {
    status
        .problems
        .iter()
        .map(|problem| (problem.path().unwrap().to_string(), problem.kind))
        .collect()
}

/// Git's rules with the patterns of `exclude`, then of `global`, from outside the tree.
fn git_rules(exclude: &str, global: &str) -> GitRules {
    GitRules::new()
        .with_patterns(Patterns::parse(exclude))
        .with_patterns(Patterns::parse(global))
}

/// The tree of the scenarios of git's rules: ignore files of both kinds at the root and in
/// `d`, git's directory at the root, and a file for each case.
fn git_tree<E: Env>(wc: &Wc<E>) {
    // In one directory, its own file decides before `.gitignore`.
    wc.write(".urdignore", b"!own.log\nown.txt\n");
    wc.write(".gitignore", b"*.log\n!own.txt\n!x.tmp\n");
    wc.write("d/.gitignore", b"!deep.log\n");
    wc.write(".git/HEAD", b"ref: refs/heads/main\n");
    wc.write(".git/info/exclude", b"*.tmp\n");
    for path in [
        "own.log",
        "own.txt",
        "a.log",
        "x.tmp",
        "y.tmp",
        "z.bak",
        "w.bak",
        "top",
        "d/top",
        "d/mid",
        "e/d/mid",
        "d/deep.log",
        "d/other.log",
    ] {
        wc.write(path, b"x");
    }
}

/// With git's rules: in each directory its own ignore file, then `.gitignore`, the deeper
/// directory first; then the patterns from outside the tree, the first given first, from
/// the root only; and git's directory at the root left out, in the base too.
pub(crate) async fn git_rules_decide_in_git_s_order<E: Env>(wc: &Wc<E>) {
    git_tree(wc);
    let old = base(&[(".git/old", file(b"old"))]);
    let rules = git_rules("*.tmp\n!z.bak\nd/mid\n", "*.bak\n/top\n");
    let options = wc.options.clone().with_git_rules(rules);
    let status = status_with(wc, &old, &options).await;
    assert_eq!(
        added_paths(&status),
        [
            ".gitignore",
            ".urdignore",
            "d/.gitignore",
            "d/deep.log",
            "d/top",
            "e/d/mid",
            "own.log",
            "x.tmp",
            "z.bak",
        ]
    );
    assert!(status.problems.is_empty(), "{:?}", status.problems);
    // `a.log`, `own.txt`, `y.tmp`, `w.bak`, `top`, `d/mid` and `d/other.log`.
    assert_eq!(status.stats.excluded, 7);
    assert_eq!(status.stats.ignore_files, 3);
    assert_eq!(options.git_rules().unwrap().outside().len(), 2);
}

/// Without git's rules, git's files are files like the others: `.gitignore` applies nothing,
/// and git's directory is a directory.
pub(crate) async fn without_git_s_rules_git_s_files_are_files<E: Env>(wc: &Wc<E>) {
    git_tree(wc);
    wc.write("g/.git/HEAD", b"ref: refs/heads/main\n");
    let status = status_with(wc, &base(&[]), &wc.options).await;
    assert!(wc.options.git_rules().is_none());
    assert_eq!(
        added_paths(&status),
        [
            ".git/HEAD",
            ".git/info/exclude",
            ".gitignore",
            ".urdignore",
            "a.log",
            "d/.gitignore",
            "d/deep.log",
            "d/mid",
            "d/other.log",
            "d/top",
            "e/d/mid",
            "g/.git/HEAD",
            "own.log",
            "top",
            "w.bak",
            "x.tmp",
            "y.tmp",
            "z.bak",
        ]
    );
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}

/// A directory below the root that holds `.urd`, whole or not, is a repository of its own:
/// never entered, nothing if an ignore line leaves it out, a problem otherwise, even where
/// the base holds it, whose files below it are not reported removed. A file named `.urd` is a
/// file.
pub(crate) async fn a_nested_repository_is_not_entered<E: Env>(wc: &Wc<E>) {
    let old = base(&[("held/f", file(b"f")), ("held/sub/g", file(b"g"))]);
    wc.write(".urdignore", b"skipped/\n");
    wc.write("inner/.urd/config.toml", b"");
    wc.write("inner/a", b"a");
    wc.write("inner/d/b", b"b");
    wc.write("skipped/.urd/x", b"x");
    wc.write("skipped/a", b"a");
    wc.write("held/f", b"changed");
    wc.mkdir("held/.urd");
    wc.write("held/new", b"new");
    wc.write("deep/er/.urd/store/x", b"x");
    wc.write("deep/er/a", b"a");
    wc.write("plain/a", b"a");
    wc.write("file/.urd", b"not a directory");
    let status = status_with(wc, &old, &wc.options).await;
    assert_eq!(added_paths(&status), [".urdignore", "file/.urd", "plain/a"]);
    assert_eq!(
        problems(&status),
        [
            ("deep/er".to_owned(), ProblemKind::NestedRepository),
            ("held".to_owned(), ProblemKind::NestedRepository),
            ("inner".to_owned(), ProblemKind::NestedRepository),
        ]
    );
    // The root, `deep`, `deep/er`, `file`, `held`, `inner` and `plain`: each repository's
    // top is listed, which is how it is known to be one, and nothing below it.
    assert_eq!(status.stats.dirs, 7);
    assert_eq!(status.stats.read, 3);
    // `skipped`.
    assert_eq!(status.stats.excluded, 1);
}

/// A link named as the administrative directory, below the root, makes its directory a
/// repository of its own, as commands find a repository through such a link: with git's
/// rules and without. Where it leads is not looked at.
pub(crate) async fn a_link_named_as_the_administrative_directory_makes_a_repository<E: Env>(
    wc: &Wc<E>,
) {
    if !wc.link("../kept", "linked/.urd") {
        return;
    }
    wc.write("kept/a", b"a");
    wc.write("linked/a", b"a");
    let git = wc.options.clone().with_git_rules(GitRules::new());
    for options in [&wc.options, &git] {
        let status = status_with(wc, &base(&[]), options).await;
        assert_eq!(added_paths(&status), ["kept/a"]);
        assert_eq!(
            problems(&status),
            [("linked".to_owned(), ProblemKind::NestedRepository)]
        );
    }
}

/// With git's rules, a directory below the root that holds `.git`, as a directory, as a
/// file (a worktree's, a submodule's) or as a link, is a repository of its own too; without
/// them it is not.
pub(crate) async fn with_git_s_rules_a_git_checkout_inside_is_a_repository<E: Env>(wc: &Wc<E>) {
    wc.write("clone/.git/HEAD", b"ref: refs/heads/main\n");
    wc.write("clone/a", b"a");
    wc.write("worktree/.git", b"gitdir: ../clone/.git/worktrees/w\n");
    wc.write("worktree/a", b"a");
    wc.write("left/.git/HEAD", b"ref: refs/heads/main\n");
    wc.write("left/a", b"a");
    wc.write(".gitignore", b"left/\n");
    let links = wc.link("../clone/.git", "linked/.git");
    wc.write("linked/a", b"a");
    let options = wc.options.clone().with_git_rules(GitRules::new());
    let status = status_with(wc, &base(&[]), &options).await;
    assert_eq!(added_paths(&status), [".gitignore"]);
    let mut expected = vec!["clone"];
    if links {
        expected.push("linked");
    }
    expected.push("worktree");
    assert_eq!(
        problems(&status),
        expected
            .iter()
            .map(|path| ((*path).to_owned(), ProblemKind::NestedRepository))
            .collect::<Vec<_>>()
    );
    let status = status_with(wc, &base(&[]), &wc.options).await;
    let mut expected = vec![
        ".gitignore",
        "clone/.git/HEAD",
        "clone/a",
        "left/.git/HEAD",
        "left/a",
    ];
    if links {
        expected.extend(["linked/.git", "linked/a"]);
    }
    expected.extend(["worktree/.git", "worktree/a"]);
    assert_eq!(added_paths(&status), expected);
    assert!(status.problems.is_empty(), "{:?}", status.problems);
}
