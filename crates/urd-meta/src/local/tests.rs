//! What only the inside of the store can show: the syncs of the commit that makes a store,
//! and the refusal of files that `redb` opens but that aren't stores.

use std::cell::RefCell;
use std::rc::Rc;

use urd_env::sim::{Sim, SimEnv, Trace};

use super::*;

/// Runs `test` as the one client of a simulation of `seed`, and returns what it returned,
/// with the trace.
fn run<T, Fut>(seed: u64, test: impl FnOnce(SimEnv) -> Fut) -> (T, Trace)
where
    T: 'static,
    Fut: Future<Output = T> + 'static,
{
    let mut sim = Sim::new(seed);
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    let value = out.borrow_mut().take().unwrap();
    (value, sim.trace())
}

#[test]
fn making_a_store_commits_its_first_state_in_two_phases() {
    // `redb` syncs the file a few times of its own when it makes a database and when it
    // closes one: a database made and closed without a commit says how many.
    let ((), trace) = run(1, |env| async move {
        let fs = env.fs().clone();
        env.blocking(move || {
            let bare = PathBuf::from("/bare");
            fs.create_dir_all(&bare).unwrap();
            let file = fs
                .open(&bare.join(NEW_FILE), &OpenOptions::create_new())
                .unwrap();
            let db = Db::start(file, LocalOptions::default().cache_bytes).unwrap();
            db.close().unwrap();
        })
        .await;
        let meta = LocalMeta::open(env, Path::new("/made"), LocalOptions::default())
            .await
            .unwrap();
        meta.close().await.unwrap();
    });
    let syncs = |dir: &str| {
        // The path as the store joins it: the separator is the system's.
        let file = Path::new("/").join(dir).join(NEW_FILE);
        let sync = format!("sync {} ->", file.display());
        trace
            .events()
            .iter()
            .filter(|event| event.detail.starts_with(&sync))
            .count()
    };
    let (made, bare) = (syncs("made"), syncs("bare"));
    // The store's first commit syncs twice, in two phases. At its close, the bare database
    // shrinks its file after its last commit, and syncs the new length before it marks its
    // header clean; the store has written nothing since its last commit synced, and skips
    // that sync.
    assert_eq!(
        made,
        bare + 2 - 1,
        "{made} syncs to make a store, {bare} to make and close a database"
    );
}

/// Opens the store in a file whose one commit `write` wrote, and says its revision.
fn open_written(write: impl FnOnce(&WriteTransaction) + Send + 'static) -> Result<u64, MetaError> {
    let (opened, _) = run(2, |env| async move {
        let fs = env.fs().clone();
        let dir = PathBuf::from("/data");
        let at = dir.clone();
        env.blocking(move || {
            fs.create_dir_all(&at).unwrap();
            let file = fs
                .open(&at.join(LOCAL_FILE), &OpenOptions::create_new())
                .unwrap();
            let db = Db::start(file, LocalOptions::default().cache_bytes).unwrap();
            let txn = begin_write(db.database.writer().unwrap()).unwrap();
            write(&txn);
            txn.commit().unwrap();
            db.close().unwrap();
        })
        .await;
        let meta = LocalMeta::open(env, &dir, LocalOptions::default()).await?;
        let revision = meta.get(b"").await?.revision;
        meta.close().await?;
        Ok(revision)
    });
    opened
}

/// What a store's first commit writes, with the format and the revision given, or none.
fn state(format: Option<u64>, revision: Option<u64>) -> impl FnOnce(&WriteTransaction) + Send {
    move |write| {
        write.open_table(ENTRIES).unwrap();
        let mut state = write.open_table(STATE).unwrap();
        if let Some(format) = format {
            state.insert(FORMAT_KEY, format).unwrap();
        }
        if let Some(revision) = revision {
            state.insert(REVISION_KEY, revision).unwrap();
        }
    }
}

#[test]
fn a_file_of_the_format_opens_at_its_revision() {
    let opened = open_written(state(Some(FORMAT), Some(7)));
    assert!(matches!(opened, Ok(7)), "{opened:?}");
}

#[test]
fn a_file_in_another_format_or_in_none_is_refused() {
    for format in [Some(FORMAT + 1), Some(0), None] {
        let opened = open_written(state(format, Some(0)));
        assert!(
            matches!(opened, Err(MetaError::Corrupt(_))),
            "format {format:?}: {opened:?}"
        );
    }
}

#[test]
fn a_file_without_a_revision_is_refused() {
    let opened = open_written(state(Some(FORMAT), None));
    assert!(matches!(opened, Err(MetaError::Corrupt(_))), "{opened:?}");
}

#[test]
fn a_file_without_the_state_table_or_the_entries_table_is_refused() {
    let no_state = open_written(|write| {
        write.open_table(ENTRIES).unwrap();
    });
    let no_entries = open_written(|write| {
        let mut state = write.open_table(STATE).unwrap();
        state.insert(FORMAT_KEY, FORMAT).unwrap();
        state.insert(REVISION_KEY, 0).unwrap();
    });
    assert!(
        matches!(no_state, Err(MetaError::Corrupt(_)))
            && matches!(no_entries, Err(MetaError::Corrupt(_))),
        "without the state: {no_state:?}; without the entries: {no_entries:?}"
    );
}
