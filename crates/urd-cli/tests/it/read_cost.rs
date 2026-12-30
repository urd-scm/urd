//! What the reading commands cost, in calls to the store of objects that count them: on a
//! history of 10,000 changesets, and on a tree of 10,000 files, made through the engine in
//! the simulation. Nothing grows with the history or with the tree: a page of history
//! reads its changesets and a few records; a diff reads the contents that differ and the
//! tree nodes where the trees differ; a recursive listing reads from its place to the end
//! of its directory. Each bound is asserted beside what was measured, which is printed.
//!
//! The times of `log --limit 10`, `show @` and `diff` against an unchanged working copy of
//! 10,000 files, on a real disk, are measured by an ignored test, to run in a release
//! build.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};

use support::counting::Counting;
use support::history::{self, Files, Meta, path};
use support::spy::{Spy, Trick};
use support::{identity, in_sim, init, no_vars, urd};
use urd_cli::cli::{LogArgs, LsArgs};
use urd_cli::commands::diff::{self, Asked};
use urd_cli::commands::{PERSON_PAGE, log, ls};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, Parts, repo};
use urd_engine::Engine;
use urd_env::sim::SimEnv;
use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::changeset::FileKind;
use urd_types::object::ObjectType;

/// The length of the long history.
const HISTORY: usize = 10_000;

/// The directories of the large tree, and the files in each: 10,000 files.
const DIRS: usize = 200;
const FILES_PER_DIR: usize = 50;

/// The nodes of the large tree: its top, of two levels, is a root over 5 shards; each of its
/// directories, whose 50 files take 2,050 bytes, past the flat limit, a root over 2.
const TOP_LEVELS: u64 = 2;
const TOP_NODES: u64 = 6;
const DIR_NODES: u64 = 3;

/// The large tree: `DIRS` directories of `FILES_PER_DIR` files, each with its own content.
fn large() -> Files {
    let mut files = Files::new();
    for d in 0..DIRS {
        for f in 0..FILES_PER_DIR {
            files.insert(
                path(&format!("d{d:03}/f{f:02}")),
                (format!("file {d} {f}\n").into_bytes(), FileKind::Regular),
            );
        }
    }
    files
}

/// Runs `$work` with `$engine`, an engine over the repository at `/w` whose store of
/// objects counts its calls, and `$location`; gives what it gave and the calls it made. A
/// macro, as the type of the store of metadata can't be named.
macro_rules! counted {
    ($env:expr, |$engine:ident, $location:ident| $work:expr) => {{
        let env: &SimEnv = $env;
        let $location = Location::of_top(PathBuf::from("/w"));
        let opened = repo::open(env, &$location).await.unwrap();
        let objects = Counting::new(opened.local.clone());
        let $engine = Engine::open(env.clone(), objects.clone(), opened.local.meta().clone())
            .await
            .unwrap();
        objects.reset();
        let given = $work;
        let calls = objects.calls();
        opened.local.close().await.unwrap();
        (given, calls)
    }};
}

#[test]
fn log_of_a_page_reads_the_page_and_a_person_asks_bounded_pages() {
    let (page_calls, cut, person) = in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        history::line(&opened.engine, None, HISTORY).await;
        opened.local.close().await.unwrap();

        // A page of ten, for a program.
        let args = LogArgs {
            limit: Some(10),
            ..LogArgs::default()
        };
        let (page, page_calls) = counted!(&env, |engine, location| {
            log::page(&engine, &location, &args).await.unwrap()
        });
        assert_eq!(page.changesets.len(), 10);
        assert!(page.rest.is_some());

        // A limit over the bound is cut to it.
        let ran = urd(&env, &w, &no_vars(), &["log", "--limit", "5000", "--json"]).await;
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        let cut = document["changesets"].as_array().unwrap().len();
        // No limit is a limit of 100.
        let ran = urd(&env, &w, &no_vars(), &["log", "--json"]).await;
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["changesets"].as_array().unwrap().len(), 100);
        assert!(document["rest"].is_object());

        // The whole history, for a person.
        let (person, _) = counted!(&env, |engine, location| {
            let spy = Spy::new(&engine, Trick::None);
            let mut out = Vec::new();
            let mut warnings = Vec::new();
            log::write(
                &spy,
                &location,
                &LogArgs::default(),
                &mut Parts::new(&mut out),
                &mut warnings,
            )
            .await
            .unwrap();
            let shown = String::from_utf8(out)
                .unwrap()
                .matches("changeset ")
                .count();
            (shown, spy.calls())
        });
        // Part of it, for a person who gives a limit over a page.
        let (limited, _) = counted!(&env, |engine, location| {
            let spy = Spy::new(&engine, Trick::None);
            let mut out = Vec::new();
            let mut warnings = Vec::new();
            let args = LogArgs {
                limit: Some(2500),
                ..LogArgs::default()
            };
            log::write(
                &spy,
                &location,
                &args,
                &mut Parts::new(&mut out),
                &mut warnings,
            )
            .await
            .unwrap();
            let shown = String::from_utf8(out)
                .unwrap()
                .matches("changeset ")
                .count();
            (shown, spy.calls())
        });
        (page_calls, cut, (person, limited))
    });
    println!("log --limit 10 on {HISTORY} changesets: {page_calls:?}");
    // The ten changesets, and about a record of the graph for each. Measured: 10 and 12.
    assert_eq!(page_calls.got(ObjectType::Changeset), 10, "{page_calls:?}");
    assert!(page_calls.records <= 20, "{page_calls:?}");
    assert!(page_calls.all() <= 30, "{page_calls:?}");
    assert_eq!(cut, 1000);
    let ((shown, calls), (limited, limited_calls)) = person;
    println!("a person's log of {HISTORY} changesets: {calls:?}");
    assert_eq!(shown, HISTORY);
    assert_eq!(calls.history, (HISTORY / PERSON_PAGE) as u64);
    assert_eq!(calls.largest_history, PERSON_PAGE as u64);
    // A limit of 2,500 is asked in pages of a hundred too, not in pages of the engine's
    // largest.
    assert_eq!(limited, 2500);
    assert_eq!(limited_calls.history, 25, "{limited_calls:?}");
    assert_eq!(limited_calls.largest_history, PERSON_PAGE as u64);
}

/// Against the disk the page is cut from the status, not asked of the engine: a limit over
/// the bound is cut to it there too.
#[test]
fn a_limit_over_the_bound_is_cut_against_the_disk() {
    let document = support::on_real(|env, dir| async move {
        let w = dir.join("w");
        init(&env, &w).await;
        for n in 0..1001 {
            support::write(&env, &w.join(format!("f{n:04}")), b"x\n").await;
        }
        let ran = urd(&env, &w, &no_vars(), &["diff", "--json", "--limit", "5000"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        serde_json::from_str::<serde_json::Value>(&ran.out).unwrap()
    });
    let changes = document["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1000);
    assert_eq!(changes[999]["path"], "f0999");
    assert_eq!(document["more"], true);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the costs of one tree of 10,000 files, made once"
)]
fn diff_and_ls_read_what_differs_and_what_they_give() {
    let (diff_calls, json_calls, ls_calls, ls_entries) = in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let base = large();
        let first = history::make(
            &opened.engine,
            &[],
            &Files::new(),
            &base,
            &Meta::message("large"),
        )
        .await;
        // Ten files changed, in ten directories.
        let mut edited = base.clone();
        for d in 0..10 {
            edited.insert(
                path(&format!("d{:03}/f07", d * 17)),
                (format!("edited {d}\n").into_bytes(), FileKind::Regular),
            );
        }
        let second = history::make(
            &opened.engine,
            &[first],
            &base,
            &edited,
            &Meta::message("ten"),
        )
        .await;
        opened.local.close().await.unwrap();

        let sides = diff::Sides::Trees {
            from: Some(first),
            to: second,
        };
        let asked = Asked {
            after: None,
            limit: None,
            context: 3,
        };
        let ((patch, spy), diff_calls) = counted!(&env, |engine, location| {
            let spy = Spy::new(&engine, Trick::None);
            let mut out = Vec::new();
            let mut warnings = Vec::new();
            diff::write(
                &env,
                &spy,
                &location,
                Path::new("/w"),
                sides,
                &asked,
                &IgnoreRules::urd(),
                &mut Parts::new(&mut out),
                &mut warnings,
            )
            .await
            .unwrap();
            (String::from_utf8(out).unwrap(), spy.calls())
        });
        assert_eq!(patch.matches("diff --git ").count(), 10, "{patch}");
        assert_eq!(spy.read_content, 20);

        let asked = Asked {
            limit: Some(100),
            ..asked
        };
        let (document, json_calls) = counted!(&env, |engine, location| {
            let mut warnings = Vec::new();
            diff::page(
                &env,
                &engine,
                &location,
                Path::new("/w"),
                sides,
                &asked,
                &IgnoreRules::urd(),
                &mut warnings,
            )
            .await
            .unwrap()
        });
        assert_eq!(document.changes.len(), 10);

        // Every file of a directory of 50, from its place to its end.
        let args = LsArgs {
            dir: Some(format!("{second}:d100")),
            recursive: true,
            ..LsArgs::default()
        };
        let (listed, ls_calls) = counted!(&env, |engine, location| {
            ls::page(&engine, &location, &args).await.unwrap()
        });
        // A larger limit reads no further past the directory.
        let args = LsArgs {
            limit: Some(1000),
            ..args
        };
        let (wide, wide_calls) = counted!(&env, |engine, location| {
            ls::page(&engine, &location, &args).await.unwrap()
        });
        assert_eq!(wide, listed);
        assert_eq!(wide_calls, ls_calls);
        (diff_calls, json_calls, ls_calls, listed.entries.len())
    });
    println!("the patch of 10 files in a tree of 10,000: {diff_calls:?}");
    println!("the document of the same diff: {json_calls:?}");
    println!("ls --recursive of a directory of 50 files: {ls_calls:?}");
    // The contents of each side of the ten files, and nothing else.
    assert_eq!(diff_calls.got(ObjectType::Content), 20, "{diff_calls:?}");
    // The nodes where the trees differ: those of the two tops, and in the directory of each
    // file, on each side, its root and the shard of the file. Measured: 50.
    let differ = 2 * TOP_NODES + 2 * 10 * 2;
    assert!(diff_calls.tree_nodes() <= differ, "{diff_calls:?}");
    assert_eq!(json_calls.got(ObjectType::Content), 0, "{json_calls:?}");
    assert!(json_calls.tree_nodes() <= differ, "{json_calls:?}");
    assert_eq!(ls_entries, FILES_PER_DIR);
    // The top's path to the directory and the directory's root, to find it and its total of
    // files; then the top's path again and the directory, to read its files, and no further
    // than one file past it, in the next node of the top. Measured: 9.
    let listed = TOP_LEVELS + 1 + TOP_LEVELS + DIR_NODES + 1;
    assert!(ls_calls.tree_nodes() <= listed, "{ls_calls:?}");
    assert_eq!(ls_calls.got(ObjectType::Content), 0, "{ls_calls:?}");
}

/// A status against a tree of 10,000 files in 200 directories reads each node of the tree
/// once: the top's, then each directory's, by the id its parent's listing gave; never the
/// tree again from its top for each directory.
#[test]
fn a_status_reads_each_node_of_its_base_once() {
    let ((listings, removed), calls) = in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let opened = repo::open(&env, &Location::of_top(w.clone()))
            .await
            .unwrap();
        let head = history::make(
            &opened.engine,
            &[],
            &Files::new(),
            &large(),
            &Meta::message("large"),
        )
        .await;
        opened.local.close().await.unwrap();
        // No file on the disk: every file of the base is removed, and every directory of
        // the base is listed.
        counted!(&env, |engine, location| {
            let spy = Spy::new(&engine, Trick::None);
            let mut warnings = Vec::new();
            let status = repo::scan_against(
                &env,
                &spy,
                &location,
                Some(head),
                &IgnoreRules::urd(),
                &mut warnings,
            )
            .await
            .unwrap();
            (spy.calls(), status.changes.len())
        })
    });
    println!("a status against a tree of {DIRS} directories: {listings:?}, {calls:?}");
    assert_eq!(removed, DIRS * FILES_PER_DIR);
    // The top by its changeset, every directory by its id.
    assert_eq!((listings.list_dir, listings.list_tree), (1, DIRS as u64));
    // Each node once: the top's, and those of each directory. Measured: 606.
    assert!(
        calls.tree_nodes() <= TOP_NODES + DIR_NODES * DIRS as u64,
        "{calls:?}"
    );
}

/// Writes `count` small files in `w`, `FILES_PER_DIR` to a directory, each with its own
/// contents.
async fn files<E: Env>(env: &E, w: &Path, count: usize) {
    let (fs, w) = (env.fs().clone(), w.to_path_buf());
    env.blocking(move || {
        for d in 0..count.div_ceil(FILES_PER_DIR) {
            let dir = w.join(format!("d{d:03}"));
            fs.create_dir_all(&dir)?;
            for f in 0..FILES_PER_DIR.min(count - d * FILES_PER_DIR) {
                let file = fs.open(&dir.join(format!("f{f:02}")), &OpenOptions::create())?;
                file.write_all_at(format!("file {d} {f}\n").as_bytes(), 0)?;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .unwrap();
}

/// The times of `log --limit 10` on a history of 10,000 changesets, of `show @` of a
/// changeset of 10 files, and of `diff` against an unchanged working copy of 10,000 files,
/// on a real disk. Run it in a release build:
/// `cargo test --release -p urd-cli --test it -- --ignored --nocapture read_cost::`.
#[test]
#[ignore = "a measure, for a release build"]
fn times_on_a_real_disk() {
    support::on_real(|env, dir| async move {
        let w = dir.join("w");
        init(&env, &w).await;
        files(&env, &w, DIRS * FILES_PER_DIR).await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "large"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let head = support::head(&env, &w).await;
        let location = Location::of_top(w.clone());
        let opened = repo::open(&env, &location).await.unwrap();
        let line = history::line(&opened.engine, head, HISTORY - 2).await;
        opened.local.close().await.unwrap();
        assert_eq!(line.len(), HISTORY - 2);
        for d in 0..10 {
            support::write(
                &env,
                &w.join(format!("d{:03}", d * 17)).join("f07"),
                format!("edited {d}\n").as_bytes(),
            )
            .await;
        }
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "ten"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        // Twice each: the first fills the caches of the system.
        for line in [
            &["log", "--limit", "10"][..],
            &["show", "@"],
            &["diff"],
            &["log", "--limit", "10"],
            &["show", "@"],
            &["diff"],
        ] {
            let start = tokio::time::Instant::now();
            let ran = urd(&env, &w, &no_vars(), line).await;
            let took = start.elapsed();
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            println!("{line:?}: {took:?}, {} bytes", ran.out.len());
        }
        let ran = urd(&env, &w, &no_vars(), &["log", "--json", "--limit", "1000"]).await;
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["changesets"].as_array().unwrap().len(), 1000);
    });
}
