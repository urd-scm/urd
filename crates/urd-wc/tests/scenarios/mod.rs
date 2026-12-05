//! Scenarios that hold on any `Env`: `tests/sim.rs` runs each in the simulation, and
//! `tests/real.rs` on the real disk.

#![allow(dead_code, reason = "each test crate uses a part of the scenarios")]

use std::sync::Mutex;

use urd_env::Env;
use urd_types::path::{Name, RepoPath};
use urd_wc::{ExcludeNothing, Options, StatCache, StatusError, VerifyError, read_verified};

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

/// The administrative directory is left out, on the disk and in the base, and only at the
/// root; the options name it.
pub(crate) async fn the_administrative_directory_is_left_out<E: Env>(wc: &Wc<E>) {
    let old = base(&[(".urd/x", file(b"base")), ("a/.urd/y", file(b"y"))]);
    wc.write(".urd/cache", b"mine");
    wc.write("a/.urd/y", b"y");
    wc.write("a/.urd/z", b"z");
    let status = wc
        .status(&old, &ExcludeNothing, &mut StatCache::new())
        .await;
    assert_eq!(status.changes, [added("a/.urd/z", file(b"z"))]);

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
        async move { read_verified(&env, &root, &path, &expected).await }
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
