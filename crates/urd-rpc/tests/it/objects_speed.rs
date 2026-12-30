//! How fast a tree comes through the service of objects: 10,000 files of text in 200
//! directories, about 100 MB, source from a store on disk and fetched into an empty one on
//! the loopback; beside `git clone --depth 1` of the same files over `file://`. Run by hand,
//! built for release:
//!
//! ```text
//! cargo test --release -p urd-rpc --test it -- --ignored --nocapture objects_speed::
//! ```
//!
//! It prints the round trips of a fetch through one expansion and level by level, its time
//! and its throughput, into a store that makes each object durable and into one that defers
//! durability to the end, and into one in memory; the time of the contents stored through
//! `Put` into a repository on disk; and git's clone, with its checkout and without. Each is the median of a few runs. It measures, and
//! fails only if a fetch is wrong: timings on a shared machine vary too much for a verdict.
//!
//! Git runs with nothing from the machine: no variable of its own, no configuration of the
//! system or the user. If it is not installed, its side is left out.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "sizes and timings, for a person to read"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement beside git: it reads the real clock, writes the files git reads, \
              and runs git"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::trees::{Rng, whole};
use common::{Repo, Scratch, Server};
use urd_engine::{Engine, MAX_CALL_BYTES, MAX_ITEMS};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_rpc::{Fetched, Trees};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::Name;
use urd_types::tree::{Entry, Tree};

/// The directories at the top, each with [`SUBDIRS`] below it: 200 directories in all.
const TOP: usize = 20;
const SUBDIRS: usize = 9;

/// The files of each directory: 10,000 in all.
const FILES: usize = 50;

/// The runs of each measure, of which the median is given.
const RUNS: usize = 3;

/// Words that files of text are made of.
const WORDS: &[&str] = &[
    "fn", "let", "mut", "self", "return", "match", "Some", "None", "Ok", "Err", "impl", "struct",
    "pub", "use", "crate", "where", "async", "await", "for", "in", "if", "else", "while", "loop",
    "the", "tree", "of", "a", "content", "frame", "store", "id", "hash", "bytes", "len", "into",
    "from", "map", "iter", "collect", "Vec", "String", "u64", "usize", "&", "=>", "{", "}", "(",
    ")", ";", "::", "->", "//", "0", "1", "42",
];

/// The tree: every object, by id, with its type and bytes; its root; and its files, by path.
struct Synthetic {
    root: TreeId,
    objects: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    files: Vec<(String, Vec<u8>)>,
    /// The bytes of the contents.
    bytes: u64,
}

/// A file of text of about `len` bytes, in lines of words.
fn text(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 80);
    let mut indent = 0;
    while out.len() < len {
        out.extend(std::iter::repeat_n(b' ', indent * 4));
        for _ in 0..3 + rng.below(9) {
            out.extend_from_slice(WORDS[rng.below(WORDS.len() as u64) as usize].as_bytes());
            out.push(b' ');
        }
        out.extend_from_slice(format!("{}\n", rng.below(100_000)).as_bytes());
        indent = (indent + rng.below(3) as usize).saturating_sub(1).min(5);
    }
    out
}

fn synthetic() -> Synthetic {
    let mut rng = Rng::new(2026);
    let mut objects = BTreeMap::new();
    let mut files = Vec::new();
    let mut bytes = 0;
    let keep = |tree: &Tree, objects: &mut BTreeMap<Hash, (ObjectType, Vec<u8>)>| {
        tree.build(|object| {
            objects.insert(object.hash, (object.ty, object.bytes));
        })
    };
    let mut root = Tree::default();
    for top in 0..TOP {
        let mut upper = Tree::default();
        for sub in 0..=SUBDIRS {
            let mut dir = Tree::default();
            // The top directory holds files too: one of its ten directories.
            let path = if sub == SUBDIRS {
                format!("d{top:02}")
            } else {
                format!("d{top:02}/s{sub}")
            };
            for file in 0..FILES {
                // From a few hundred bytes to some 40 KB: 10 KB on average.
                let len = 200 + rng.below(19_600) as usize;
                let content = text(&mut rng, len);
                let id = ContentId::of(&content);
                let name = format!("f{file:02}.rs");
                dir.entries.insert(
                    Name::new(name.clone()).unwrap(),
                    Entry::File {
                        content: id,
                        size: content.len() as u64,
                        kind: FileKind::Regular,
                    },
                );
                bytes += content.len() as u64;
                files.push((format!("{path}/{name}"), content.clone()));
                objects.insert(id.hash(), (ObjectType::Content, content));
            }
            if sub == SUBDIRS {
                upper.entries.extend(dir.entries);
            } else {
                let tree = keep(&dir, &mut objects);
                upper.entries.insert(
                    Name::new(format!("s{sub}")).unwrap(),
                    Entry::Dir {
                        tree,
                        rollup: dir.rollup(),
                    },
                );
            }
        }
        let tree = keep(&upper, &mut objects);
        root.entries.insert(
            Name::new(format!("d{top:02}")).unwrap(),
            Entry::Dir {
                tree,
                rollup: upper.rollup(),
            },
        );
    }
    let root_id = keep(&root, &mut objects);
    Synthetic {
        root: root_id,
        objects,
        files,
        bytes,
    }
}

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn mb_per_s(bytes: u64, time: Duration) -> f64 {
    bytes as f64 / 1e6 / time.as_secs_f64()
}

/// A store on disk in a new directory under `scratch`.
async fn local(scratch: &Path, name: &str, defer: bool) -> Local<RealEnv> {
    let dir = scratch.join(name);
    Local::init(RealEnv::new(), &dir, Options::default().with_defer(defer))
        .await
        .unwrap()
}

/// Puts every object of `tree` into `store`, a thousand at a time.
async fn fill<B: ObjectBackend>(tree: &Synthetic, store: &B) {
    let objects: Vec<_> = tree.objects.iter().collect();
    for chunk in objects.chunks(1_000) {
        let puts = chunk
            .iter()
            .map(|(id, (ty, bytes))| store.put(*ty, **id, bytes.clone()));
        for put in futures_util::future::join_all(puts).await {
            put.unwrap();
        }
    }
}

#[test]
#[ignore = "a measurement, run by hand"]
fn a_tree_of_100_mb_fetched_through_the_service_of_objects() {
    let tree = synthetic();
    let scratch = Scratch::new();
    let trees = tree
        .objects
        .values()
        .filter(|(ty, _)| *ty != ObjectType::Content)
        .count();
    eprintln!(
        "{} files, {} nodes of trees, {:.1} MB of contents",
        tree.files.len(),
        trees,
        tree.bytes as f64 / 1e6
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let source = local(&scratch.dir, "served", true).await;
        fill(&tree, &source).await;
        source.barrier().await.unwrap();
        let repo = Repo::new(env.clone()).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), source.clone())],
        )
        .await;
        let client = server.client(&env, "mono").objects();
        // Into a store in memory: what the network and the checks cost, without a disk.
        let mut times = Vec::new();
        let mut last = Fetched::default();
        for _ in 0..RUNS {
            let store = urd_store::MemObjects::new();
            let start = Instant::now();
            last = client
                .fetch(tree.root, &store, Trees::Expand)
                .await
                .unwrap();
            times.push(start.elapsed());
        }
        let time = median(times);
        eprintln!(
            "fetch, trees Expand, into memory: {} round trips, {:.0} ms, {:.0} MB/s",
            last.round_trips,
            time.as_secs_f64() * 1e3,
            mb_per_s(last.bytes, time)
        );
        for (run, (trees, defer)) in [
            (Trees::Expand, false),
            (Trees::Expand, true),
            (Trees::Levels, false),
            (Trees::Levels, true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut times = Vec::new();
            let mut last = Fetched::default();
            for again in 0..RUNS {
                let name = format!("fetched-{run}-{again}");
                let store = local(&scratch.dir, &name, defer).await;
                let start = Instant::now();
                last = client.fetch(tree.root, &store, trees).await.unwrap();
                store.barrier().await.unwrap();
                times.push(start.elapsed());
                assert_eq!(
                    last.trees + last.contents,
                    tree.objects.len() as u64,
                    "{last:?}"
                );
                store.close().await.unwrap();
            }
            let time = median(times);
            eprintln!(
                "fetch, trees {trees:?}, {}: {} round trips, {:.0} ms, {:.0} MB/s",
                if defer {
                    "durable at the end"
                } else {
                    "each object durable"
                },
                last.round_trips,
                time.as_secs_f64() * 1e3,
                mb_per_s(last.bytes, time)
            );
        }
        put_contents(&tree, &env, &scratch.dir).await;
        server.stop().await;
        source.close().await.unwrap();
    });
    git_clones(&tree, &scratch.dir);
}

/// Times the contents of `tree` stored through `Put`, in calls of the most a call takes,
/// into a new repository on disk under `scratch`.
async fn put_contents(tree: &Synthetic, env: &RealEnv, scratch: &Path) {
    let mut times = Vec::new();
    for run in 0..RUNS {
        let store = local(scratch, &format!("put-{run}"), true).await;
        let (engine, _) = Engine::init(env.clone(), store.clone(), store.meta().clone())
            .await
            .unwrap();
        let server =
            Server::with_objects(env, vec![("mono", Arc::new(engine), store.clone())]).await;
        let client = server.client(env, "mono").objects();
        let frames: Vec<Vec<u8>> = tree
            .objects
            .iter()
            .filter(|(_, (ty, _))| *ty == ObjectType::Content)
            .map(|(id, (ty, bytes))| whole(*id, *ty, bytes))
            .collect();
        let start = Instant::now();
        let mut calls = Vec::new();
        let mut call: Vec<Vec<u8>> = Vec::new();
        let mut size = 0;
        for frame in frames {
            if call.len() == MAX_ITEMS || (size + frame.len()) as u64 > MAX_CALL_BYTES {
                calls.push(std::mem::take(&mut call));
                size = 0;
            }
            size += frame.len();
            call.push(frame);
        }
        calls.push(call);
        let puts = calls.into_iter().map(|call| client.put(call));
        for put in futures_util::future::join_all(puts).await {
            put.unwrap();
        }
        store.barrier().await.unwrap();
        times.push(start.elapsed());
        server.stop().await;
        store.close().await.unwrap();
    }
    let time = median(times);
    eprintln!(
        "put of the contents, {MAX_ITEMS} at most a call: {:.0} ms, {:.0} MB/s",
        time.as_secs_f64() * 1e3,
        mb_per_s(tree.bytes, time)
    );
}

/// Git, in `dir`, with nothing from the machine.
fn git(dir: &Path) -> Command {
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
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("GIT_CEILING_DIRECTORIES", dir)
        .env("GIT_AUTHOR_NAME", "a")
        .env("GIT_AUTHOR_EMAIL", "a@a")
        .env("GIT_COMMITTER_NAME", "a")
        .env("GIT_COMMITTER_EMAIL", "a@a")
        .current_dir(dir);
    git
}

/// Runs `command`; false if it could not start or failed.
fn ran(command: &mut Command) -> bool {
    command.status().is_ok_and(|status| status.success())
}

/// The times of `git clone --depth 1` over `file://` of a repository of the files of
/// `tree`, with its checkout and without.
fn git_clones(tree: &Synthetic, scratch: &Path) {
    let dir = scratch.join("git");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gitconfig"), b"").unwrap();
    let source = dir.join("source");
    if !ran(git(&dir).args(["init", "-q"]).arg(&source)) {
        eprintln!("git: not installed, left out");
        return;
    }
    for (path, bytes) in &tree.files {
        let file = source.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }
    assert!(ran(git(&source).args(["add", "-A"])));
    assert!(ran(git(&source).args(["commit", "-q", "-m", "files"])));
    assert!(ran(git(&source).args(["repack", "-adq"])));
    let url = format!("file://{}", source.display());
    for (what, checkout) in [("with its checkout", true), ("without checkout", false)] {
        let mut times = Vec::new();
        for run in 0..RUNS {
            let into: PathBuf = dir.join(format!("clone-{checkout}-{run}"));
            let mut clone = git(&dir);
            clone.args(["clone", "-q", "--depth", "1"]);
            if !checkout {
                clone.arg("--no-checkout");
            }
            clone.arg(&url).arg(&into);
            let start = Instant::now();
            assert!(ran(&mut clone));
            times.push(start.elapsed());
        }
        let time = median(times);
        eprintln!(
            "git clone --depth 1 file://, {what}: {:.0} ms, {:.0} MB/s",
            time.as_secs_f64() * 1e3,
            mb_per_s(tree.bytes, time)
        );
    }
}
