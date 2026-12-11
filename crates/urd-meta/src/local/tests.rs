//! What only the inside of the store can show: the syncs of the commit that makes a store,
//! the cost of an opening against that of its database, the record that a store's name is
//! durable, and the refusal of files that `redb` opens but that aren't stores.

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

/// The index of the first event of `trace` at or after `from` that begins with `start`.
fn find(trace: &Trace, from: usize, start: &str) -> usize {
    trace.events()[from..]
        .iter()
        .position(|event| event.detail.starts_with(start))
        .map(|at| from + at)
        .unwrap()
}

/// How many times the events of `trace` between `from` and `to` synced the file `path`,
/// wrote to it, and synced a directory.
fn costs(trace: &Trace, from: usize, to: usize, path: &Path) -> (usize, usize, usize) {
    let count = |start: &str| {
        trace.events()[from..to]
            .iter()
            .filter(|event| event.detail.starts_with(start))
            .count()
    };
    (
        count(&format!("sync {} ->", path.display())),
        count(&format!("write {} ", path.display())),
        count("sync_dir "),
    )
}

#[test]
fn opening_a_placed_store_costs_what_opening_its_database_costs() {
    // `redb` writes and syncs its file when it opens a database for writing: a database
    // made, closed, and opened again says how much. An opening of a store whose name is
    // known durable adds nothing to it: no sync of its directory, no transaction.
    let ((), trace) = run(3, |env| async move {
        let fs = env.fs().clone();
        let bare = PathBuf::from("/bare").join(LOCAL_FILE);
        env.blocking(move || {
            fs.create_dir_all(bare.parent().unwrap()).unwrap();
            let file = fs.open(&bare, &OpenOptions::create_new()).unwrap();
            Db::start(file, LocalOptions::default().cache_bytes)
                .unwrap()
                .close()
                .unwrap();
            fs.create_dir_all(Path::new("/bare-opening")).unwrap();
            let file = fs.open(&bare, &OpenOptions::read_write()).unwrap();
            let db = Db::start(file, LocalOptions::default().cache_bytes).unwrap();
            fs.create_dir_all(Path::new("/bare-opened")).unwrap();
            db.close().unwrap();
        })
        .await;
        let made = Path::new("/made");
        let meta = LocalMeta::open(env.clone(), made, LocalOptions::default())
            .await
            .unwrap();
        meta.close().await.unwrap();
        env.fs().create_dir_all(Path::new("/opening")).unwrap();
        let meta = LocalMeta::open(env.clone(), made, LocalOptions::default())
            .await
            .unwrap();
        env.fs().create_dir_all(Path::new("/opened")).unwrap();
        meta.close().await.unwrap();
    });
    let between = |from: &str, to: &str, file: &Path| {
        let from = find(&trace, 0, &format!("create_dir_all {from} "));
        let to = find(&trace, from, &format!("create_dir_all {to} "));
        costs(&trace, from, to, file)
    };
    let bare = between(
        "/bare-opening",
        "/bare-opened",
        &Path::new("/bare").join(LOCAL_FILE),
    );
    let store = between("/opening", "/opened", &Path::new("/made").join(LOCAL_FILE));
    assert_eq!(
        store, bare,
        "file syncs, file writes and directory syncs: of an opening of a store, of the \
         opening of a bare database"
    );
}

/// The bytes of a store made by the code from before the store recorded that its name is
/// durable.
const OLD_STORE: &[u8] = include_bytes!("../../tests/fixtures/unplaced.redb");

/// Whether the store in `dir` says that its name is durable.
async fn placed_in(env: &SimEnv, dir: &Path) -> bool {
    let (fs, path) = (env.fs().clone(), dir.join(LOCAL_FILE));
    env.blocking(move || {
        let file = fs.open(&path, &OpenOptions::read_only()).unwrap();
        let db = Db::start_reading(file, LocalOptions::default().cache_bytes)
            .unwrap()
            .unwrap();
        let read = db.database.begin_read().unwrap();
        let placed = read
            .open_table(STATE)
            .unwrap()
            .get(PLACED_KEY)
            .unwrap()
            .is_some();
        drop(read);
        db.close().unwrap();
        placed
    })
    .await
}

#[test]
fn an_old_store_is_placed_by_its_first_opening_for_writing_and_not_by_one_for_reading() {
    let (placed, _) = run(4, |env| async move {
        let dir = PathBuf::from("/old");
        let fs = env.fs().clone();
        let at = dir.clone();
        env.blocking(move || {
            fs.create_dir_all(&at).unwrap();
            let file = fs
                .open(&at.join(LOCAL_FILE), &OpenOptions::create_new())
                .unwrap();
            file.write_all_at(OLD_STORE, 0).unwrap();
            file.sync_data().unwrap();
        })
        .await;
        let mut placed = vec![placed_in(&env, &dir).await];
        let reader = LocalMeta::open_reading(env.clone(), &dir, LocalOptions::default())
            .await
            .unwrap()
            .unwrap();
        reader.close().await.unwrap();
        placed.push(placed_in(&env, &dir).await);
        let meta = LocalMeta::open(env.clone(), &dir, LocalOptions::default())
            .await
            .unwrap();
        meta.close().await.unwrap();
        placed.push(placed_in(&env, &dir).await);
        placed
    });
    assert_eq!(
        placed,
        [false, false, true],
        "placed as made, after an opening for reading, after one for writing"
    );
}

#[test]
fn a_new_store_is_placed() {
    let (placed, _) = run(5, |env| async move {
        let dir = PathBuf::from("/new");
        let meta = LocalMeta::open(env.clone(), &dir, LocalOptions::default())
            .await
            .unwrap();
        meta.close().await.unwrap();
        placed_in(&env, &dir).await
    });
    assert!(placed);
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
fn a_file_whose_state_holds_a_key_unknown_to_this_code_opens() {
    // A later version may record more in the state table: this one reads only the keys it
    // knows, as the versions before it did.
    let opened = open_written(|write| {
        state(Some(FORMAT), Some(7))(write);
        write
            .open_table(STATE)
            .unwrap()
            .insert("unknown", 1)
            .unwrap();
    });
    assert!(matches!(opened, Ok(7)), "{opened:?}");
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
