//! The metadata of each repository as a group of one voter: the server's node is a number of
//! its data folder, made once; a repository is made as a group; one made before is
//! converted in place at its first opening, once, said once in the log, and answers as it
//! did.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use common::{Running, commit, default_workspace, folder_with, read_file, store_of};
use urd_engine::{Engine, RefName, RefRules, RepoApi};
use urd_env::{Env, Fs, RealEnv};
use urd_local::{Local, Options as LocalOptions};
use urd_meta::{Entry, Key, KeyRange, MetaBackend};
use urd_types::id::{ChangesetId, ContentId};
use urdd::{Config, folder};

/// Writes every event of level info or above that this thread logs to `log`, until the
/// guard it returns is dropped.
///
/// tracing keeps, for each place that logs, whether any subscriber wants its events. While
/// only one subscriber exists, it asks only the subscriber of the thread that logs there
/// first: a test on another thread, which has none, would then mark the place as wanted by
/// none, and this thread's events from there would be dropped. A second subscriber, which
/// wants nothing, makes tracing ask every subscriber instead.
pub(crate) fn logging_to(log: &Written) -> Logging {
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    Logging {
        _default: tracing::subscriber::set_default(subscriber),
        _second: second,
    }
}

/// What [`logging_to`] holds, until it is dropped.
pub(crate) struct Logging {
    _default: tracing::subscriber::DefaultGuard,
    _second: tracing::Dispatch,
}

/// Runs `future` on a runtime of one thread, every event it logs written to `log`.
fn run_logged<T>(log: &Written, future: impl Future<Output = T>) -> T {
    let _logging = logging_to(log);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// What a log wrote.
#[derive(Clone, Default)]
pub(crate) struct Written(Arc<Mutex<Vec<u8>>>);

impl io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Written {
    /// The lines written so far that hold `part`.
    pub(crate) fn lines_with(&self, part: &str) -> Vec<String> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|line| line.contains(part))
            .map(str::to_owned)
            .collect()
    }
}

/// Logs the mark of the test of the capture, always from this one place.
fn log_the_mark() {
    tracing::info!("the mark of the capture");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "another thread of the process, as another test's, is what the capture must bear"
)]
fn a_capture_keeps_what_its_thread_logs_where_another_thread_logged_first() {
    let log = Written::default();
    let _logging = logging_to(&log);
    std::thread::spawn(log_the_mark).join().unwrap();
    log_the_mark();
    assert_eq!(log.lines_with("the mark of the capture").len(), 1);
}

/// The node written in the data folder `dir`.
fn node_in(dir: &Path) -> u64 {
    let text = String::from_utf8(read_file(&dir.join(folder::NODE_FILE)).unwrap()).unwrap();
    u64::from_str_radix(text.trim_end(), 16).unwrap()
}

#[test]
fn a_server_takes_its_node_from_its_data_folder_made_once() {
    common::run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let server = Running::start(&dir).await;
        server.stop().await;
        let node = node_in(&dir);
        assert_ne!(node, 0);
        let server = Running::start(&dir).await;
        server.stop().await;
        assert_eq!(node_in(&dir), node);
        assert_eq!(folder::node(&RealEnv::new(), &dir).await.unwrap(), node);
    });
}

#[test]
fn a_repository_is_made_as_a_group() {
    common::run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let store = store_of(&dir, "mono").await;
        let local = Local::open(RealEnv::new(), &store, LocalOptions::default())
            .await
            .unwrap();
        assert!(local.is_group());
        assert!(!local.converted());
        local.close().await.unwrap();
    });
}

/// What a client reads of the repository the test wrote.
#[derive(Debug, PartialEq)]
struct Answers {
    workspace: (Option<ChangesetId>, u64),
    main: Option<(ChangesetId, u64)>,
    loose: Option<Vec<u8>>,
    known: Vec<bool>,
}

/// What `repo` answers of what [`write_plain`] wrote.
async fn answers<A: RepoApi>(repo: &A, written: &Wrote) -> Answers {
    let workspace = repo.workspace(&default_workspace()).await.unwrap().unwrap();
    let main = repo.reference(&main_ref()).await.unwrap();
    Answers {
        workspace: (workspace.head, workspace.version),
        main: main.map(|now| (now.head, now.version)),
        loose: repo.read_content(written.loose).await.unwrap(),
        known: repo
            .changesets(&written.changesets)
            .await
            .unwrap()
            .iter()
            .map(Option::is_some)
            .collect(),
    }
}

/// What [`write_plain`] wrote.
struct Wrote {
    changesets: Vec<ChangesetId>,
    loose: ContentId,
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// Makes the stores of the repository at `store` again, as a version of before groups made
/// them, with two changesets, a ref and a loose content.
async fn write_plain(store: &Path) -> (Wrote, Answers) {
    let env = RealEnv::new();
    let mut aside = store.as_os_str().to_owned();
    aside.push(".group");
    env.fs().rename(store, Path::new(&aside)).unwrap();
    let local = Local::init(env.clone(), store, LocalOptions::default())
        .await
        .unwrap();
    assert!(!local.is_group());
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    let (first, version) = commit(&engine, None, 1, "a.txt", b"one\n", 1).await;
    let (second, _) = commit(&engine, Some(first), version, "a.txt", b"two\n", 2).await;
    let made = engine
        .make_ref(&main_ref(), first, RefRules::default())
        .await
        .unwrap();
    engine
        .move_ref(&main_ref(), second, made.version)
        .await
        .unwrap();
    let loose = engine
        .put_contents(vec![b"loose\n".to_vec()])
        .await
        .unwrap()[0];
    let written = Wrote {
        changesets: vec![first, second],
        loose,
    };
    let answers = answers(&engine, &written).await;
    drop(engine);
    local.close().await.unwrap();
    (written, answers)
}

/// Every entry of the metadata of the repository at `store`.
async fn entries_of(store: &Path) -> BTreeMap<Key, Entry> {
    let local = Local::open(RealEnv::new(), store, LocalOptions::default())
        .await
        .unwrap();
    let read = local
        .meta()
        .scan(KeyRange::all(), usize::MAX)
        .await
        .unwrap();
    local.close().await.unwrap();
    read.value.into_iter().collect()
}

#[test]
fn a_repository_made_before_is_converted_at_its_first_opening_once_and_answers_the_same() {
    let log = Written::default();
    run_logged(&log, async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let store = store_of(&dir, "mono").await;
        let (written, before) = write_plain(&store).await;
        let entries = entries_of(&store).await;

        for _start in 0..2 {
            let server = Running::start(&dir).await;
            assert_eq!(answers(&server.client("mono"), &written).await, before);
            server.stop().await;
        }
        let converted = log.lines_with("converted");
        assert_eq!(converted.len(), 1, "{converted:?}");
        assert!(converted[0].contains("mono"), "{converted:?}");

        let local = Local::open(RealEnv::new(), &store, LocalOptions::default())
            .await
            .unwrap();
        assert!(local.is_group());
        local.close().await.unwrap();
        let after = entries_of(&store).await;
        for (key, entry) in &entries {
            assert_eq!(after.get(key), Some(entry), "{key:?}");
        }
    });
}
