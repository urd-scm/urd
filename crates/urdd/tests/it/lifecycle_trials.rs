//! The life of a repository, cut anywhere: a delete, a restore, a rename, a rename or a
//! making that takes another repository's old name, and a purge, each by the command of the
//! program on the folder, its file system cut at each change in turn. After the cut, and
//! after the start that follows it: the repository is live, in the trash or gone, whole;
//! never gone while a user's file still names it; never purged unless a purge was asked; a
//! name never on two records. And the sweep of the trash, in simulated time: a repository
//! deleted is purged once it stayed the configured days, and not before; one restored
//! before then is kept whole.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use common::cut::{Cut, CutEnv, copy_dir, entries};
use common::signin::{list_trashed, restore_repo};
use common::{Scratch, folder_with, read_file, run};
use urd_auth::{Op, Repos};
use urd_engine::RepoApi as _;
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{Env as _, File as _, Fs as _, Net as _, OpenOptions, RealEnv};
use urd_rpc::RemoteClient;
use urdd::registry::{Registry, RepoId};
use urdd::users::{self, Access};
use urdd::{Config, Limits, Options, Server, admin, folder, tokens};

/// A folder of `web` and `docs`, the user ada writing `web` with a key of its scope, and
/// bob administering `docs` and reading `web`.
async fn folder_of_two() -> (Scratch, PathBuf) {
    let (scratch, dir) = folder_with(&Config::default(), &["web", "docs"]).await;
    let env = RealEnv::new();
    for user in ["ada", "bob"] {
        users::add(&env, &dir, user, users::PROGRAM).await.unwrap();
    }
    for (user, repo, op) in [
        ("ada", "web", Op::Write),
        ("bob", "docs", Op::Admin),
        ("bob", "web", Op::Read),
    ] {
        users::grant(&env, &dir, user, repo, Access::Op(op), "urdd")
            .await
            .unwrap();
    }
    (scratch, dir)
}

/// What the records of the folder `dir` say, read as a start reads them: the start refuses
/// a name two records hold.
async fn records(dir: &Path) -> Registry {
    Registry::load(&RealEnv::new(), dir).await.unwrap()
}

/// The ids every user's file of the folder `dir` names.
fn named(dir: &Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for user in entries(&users::users_dir(dir)) {
        let text = read_file(&users::users_dir(dir).join(user)).unwrap();
        let text = String::from_utf8(text).unwrap();
        for word in text.split(|c: char| !c.is_ascii_hexdigit()) {
            if word.len() == 32 && word.parse::<RepoId>().is_ok() {
                ids.insert(word.to_owned());
            }
        }
    }
    ids
}

/// Checks what holds after a cut and after the start that follows: the records read, no
/// user's file names a repository that is gone, and the start leaves `tmp/` empty and a
/// directory for each record alone. Gives the table the start read.
async fn check_whole(dir: &Path) -> Arc<Registry> {
    records(dir).await;
    let there: BTreeSet<String> = entries(&dir.join(folder::REPOS_DIR)).into_iter().collect();
    for id in named(dir) {
        assert!(
            there.contains(&id),
            "a user's file names {id}, which is gone"
        );
    }
    let registry = folder::prepare(&RealEnv::new(), dir).await.unwrap();
    assert_eq!(entries(&dir.join(folder::TMP_DIR)), Vec::<String>::new());
    let there: BTreeSet<String> = entries(&dir.join(folder::REPOS_DIR)).into_iter().collect();
    for id in named(dir) {
        assert!(
            there.contains(&id),
            "after the start, a user's file names {id}"
        );
    }
    let mut ids: Vec<String> = Vec::new();
    for trashed in [false, true] {
        let (listed, _) = registry.list((None, usize::MAX), trashed, |_| true);
        ids.extend(listed.iter().map(|entry| entry.record.id.to_string()));
    }
    ids.sort_unstable();
    assert_eq!(entries(&dir.join(folder::REPOS_DIR)), ids);
    registry
}

/// Runs `change` on a copy of the folder `folder` cut at each change in turn, until one is
/// not cut; checks each with `check`, after the cut and its start. Gives how many cuts
/// there were.
async fn cut_everywhere<C, F>(
    scratch: &Scratch,
    folder: &Path,
    change: C,
    check: impl Fn(&Registry, bool),
) -> usize
where
    C: Fn(CutEnv, PathBuf) -> F,
    F: Future<Output = Result<admin::Done, urdd::CommandError>>,
{
    for n in 0.. {
        let dir = scratch.dir.join(format!("cut-{n}"));
        copy_dir(folder, &dir);
        let cut = CutEnv::new(Cut::From(n));
        let answer = change(cut.clone(), dir.clone()).await;
        let reached = cut.fs.reached();
        let registry = check_whole(&dir).await;
        if !reached {
            answer.unwrap();
            check(&registry, true);
            return n;
        }
        assert!(answer.is_err(), "cut at {n}");
        check(&registry, false);
    }
    unreachable!()
}

/// The id of the repository `name` of the folder `dir`.
async fn id_of(dir: &Path, name: &str) -> RepoId {
    records(dir).await.get(name).unwrap().record.id
}

#[test]
fn a_delete_cut_anywhere_leaves_the_repository_live_or_in_the_trash() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let web = id_of(&folder, "web").await;
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::delete(&env, &dir, "web").await },
            |registry, done| {
                let entry = registry.by_id(web).expect("never gone");
                assert!(entry.is_live() || entry.is_trashed());
                assert!(!done || entry.is_trashed());
            },
        )
        .await;
        assert!(cuts >= 3, "{cuts}");
    });
}

#[test]
fn a_restore_cut_anywhere_leaves_the_repository_in_the_trash_or_live() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let web = id_of(&folder, "web").await;
        admin::delete(&RealEnv::new(), &folder, "web")
            .await
            .unwrap();
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::restore(&env, &dir, "web").await },
            |registry, done| {
                let entry = registry.by_id(web).expect("never gone");
                assert!(entry.is_live() || entry.is_trashed());
                assert!(!done || entry.is_live());
                assert_eq!(entry.record.name.as_str(), "web");
            },
        )
        .await;
        assert!(cuts >= 3, "{cuts}");
    });
}

#[test]
fn a_rename_cut_anywhere_leaves_one_name_or_the_other_and_the_old_one_with_it() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let web = id_of(&folder, "web").await;
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::rename(&env, &dir, "web", "site").await },
            |registry, done| {
                let entry = registry.by_id(web).expect("never gone");
                assert!(entry.is_live());
                let record = &entry.record;
                match record.name.as_str() {
                    "web" => assert!(!done && record.old_names.is_empty()),
                    "site" => assert_eq!(record.old_names, [urdd::RepoName::new("web").unwrap()]),
                    other => panic!("named {other}"),
                }
                assert_eq!(registry.resolve("web").unwrap().record.id, web);
            },
        )
        .await;
        assert!(cuts >= 3, "{cuts}");
    });
}

/// Checks that the old name `web` of the folder's first repository, `web` renamed `site`,
/// taken by the repository `taker` if given, is on one record at most, and where it is.
fn web_once(registry: &Registry, site: RepoId, taker: Option<RepoId>, done: bool) {
    let site_holds = registry
        .by_id(site)
        .unwrap()
        .record
        .old_names
        .iter()
        .any(|old| old.as_str() == "web");
    let holder = registry.get("web").map(|entry| entry.record.id);
    assert!(!(site_holds && holder.is_some()), "`web` on two records");
    if let Some(id) = holder {
        assert_eq!(Some(id), taker.or(Some(id)));
    }
    if done {
        assert!(!site_holds && holder.is_some());
    }
}

#[test]
fn a_rename_that_takes_an_old_name_cut_anywhere_leaves_it_on_one_record_at_most() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let (site, docs) = (id_of(&folder, "web").await, id_of(&folder, "docs").await);
        admin::rename(&RealEnv::new(), &folder, "web", "site")
            .await
            .unwrap();
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::rename(&env, &dir, "docs", "web").await },
            |registry, done| {
                web_once(registry, site, Some(docs), done);
                let docs = registry.by_id(docs).unwrap();
                assert!(["docs", "web"].contains(&docs.record.name.as_str()));
            },
        )
        .await;
        assert!(cuts >= 3, "{cuts}");
    });
}

#[test]
fn a_making_that_takes_an_old_name_cut_anywhere_leaves_it_on_one_record_at_most() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let site = id_of(&folder, "web").await;
        admin::rename(&RealEnv::new(), &folder, "web", "site")
            .await
            .unwrap();
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::create(&env, &dir, "web").await },
            |registry, done| web_once(registry, site, None, done),
        )
        .await;
        assert!(cuts >= 10, "{cuts}");
    });
}

#[test]
fn a_purge_cut_anywhere_leaves_the_repository_whole_or_gone_with_its_grants() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let web = id_of(&folder, "web").await;
        admin::rename(&RealEnv::new(), &folder, "web", "site")
            .await
            .unwrap();
        admin::delete(&RealEnv::new(), &folder, "site")
            .await
            .unwrap();
        let (whole, gone) = (Cell::new(0), Cell::new(0));
        let cuts = cut_everywhere(
            &scratch,
            &folder,
            |env, dir| async move { admin::purge(&env, &dir, "site").await },
            |registry, done| {
                if let Some(entry) = registry.by_id(web) {
                    assert!(!done && entry.is_trashed());
                    whole.set(whole.get() + 1);
                } else {
                    assert!(registry.holder("site").is_none() && registry.holder("web").is_none());
                    gone.set(gone.get() + 1);
                }
            },
        )
        .await;
        let (whole, gone) = (whole.get(), gone.get());
        assert!(
            cuts >= 5 && whole >= 1 && gone >= 2,
            "{cuts} cuts: {whole} whole, {gone} gone"
        );
    });
}

// ---------------------------------------------------------------------------------------
// The sweep, in simulated time.

const SERVER: &str = "server";
const PORT: u16 = 7700;
const ADMIN_PORT: u16 = 7701;
const DAY: Duration = Duration::from_hours(24);

/// How long before the start of the trial of the sweep `web` and `kept` were deleted: 29
/// days and 23 and a half hours, so that they reach 30 days in the trash half an hour in.
const AGO: Duration = Duration::from_mins(30 * 24 * 60 - 30);

/// What the server of the simulation shares with its client: the token of its admin.
type Shared = Arc<Mutex<Option<urd_auth::Token>>>;

/// Rewrites the record of the repository `name` of the folder `dir` as deleted `ago` before
/// now: as a folder whose repository stayed that long in the trash holds it.
async fn deleted_ago(env: &SimEnv, dir: &Path, name: &str, ago: Duration) -> std::io::Result<()> {
    let registry = Registry::load(env, dir)
        .await
        .map_err(std::io::Error::other)?;
    let mut record = registry.get(name).unwrap().record.clone();
    record.deleted = Some(record.deleted.unwrap() - ago.as_secs());
    let file = dir
        .join(folder::REPOS_DIR)
        .join(record.id.to_string())
        .join(urdd::registry::RECORD_FILE);
    let (fs, text) = (env.fs().clone(), record.to_toml());
    env.blocking(move || {
        let out = fs.open(&file, &OpenOptions::create())?;
        out.set_len(0)?;
        out.write_all_at(text.as_bytes(), 0)
    })
    .await
}

/// The server of the trial of the sweep: a folder whose trash holds `web` and `kept`,
/// deleted [`AGO`], and `young`, deleted now, served until the simulation ends.
async fn sweeping_server(env: SimEnv, shared: Shared) -> std::io::Result<()> {
    let dir = PathBuf::from("/data");
    // The library of calls sets a call's deadline by the real clock, and waits for it on
    // the simulated one, which runs hours ahead: the limit is past the end of the trial.
    let config = Config {
        limits: Limits {
            call_time: 10 * DAY,
            ..Limits::default()
        },
        ..Config::default()
    };
    folder::init(&env, &dir, &config)
        .await
        .map_err(std::io::Error::other)?;
    for name in ["web", "kept", "young"] {
        admin::create(&env, &dir, name)
            .await
            .map_err(std::io::Error::other)?;
        admin::delete(&env, &dir, name)
            .await
            .map_err(std::io::Error::other)?;
    }
    for name in ["web", "kept"] {
        deleted_ago(&env, &dir, name, AGO).await?;
    }
    let token = tokens::mint(&env, &dir, "trial", &Repos::All, Op::Admin, DAY)
        .await
        .map_err(std::io::Error::other)?;
    *shared.lock().unwrap() = Some(token);
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(std::io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    server
        .run(listener, admin, std::future::pending())
        .await
        .map_err(std::io::Error::other)
}

/// The names in the trash, as `client`'s token lists them.
async fn trash(client: &RemoteClient) -> Vec<String> {
    let listed = list_trashed(client).await.unwrap();
    listed.into_iter().map(|repo| repo.name).collect()
}

/// What the client of the trial of the sweep saw.
#[derive(Debug, Default)]
struct Seen {
    /// The names in the trash at the start, and 20 minutes in.
    before: Vec<Vec<String>>,
    /// The names in the trash two hours in.
    after: Vec<String>,
    /// What `kept`, restored at the start, answered two hours in; and `web`.
    answered: (Option<String>, Option<String>),
}

/// The client of the trial of the sweep: restores `kept` at the start, and looks at the
/// trash before and after `web` stayed 30 days in it.
async fn sweep_client(env: SimEnv, shared: Shared, seen: Arc<Mutex<Seen>>) -> std::io::Result<()> {
    let token = loop {
        if let Some(token) = shared.lock().unwrap().clone() {
            break token;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let at = |name: &str| {
        RemoteClient::new(&env, &format!("http://{SERVER}:{PORT}/{name}"))
            .unwrap()
            .with_timeout(Duration::from_mins(30))
            .with_token(&token)
    };
    let catalog = at("nothing");
    let mut listed = None;
    for _ in 0..600 {
        if let Ok(names) = list_trashed(&catalog).await {
            listed = Some(names.into_iter().map(|repo| repo.name).collect::<Vec<_>>());
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    seen.lock()
        .unwrap()
        .before
        .push(listed.expect("the server answers"));
    restore_repo(&catalog, "kept").await.unwrap();
    tokio::time::sleep(Duration::from_mins(20)).await;
    let names = trash(&catalog).await;
    seen.lock().unwrap().before.push(names);
    tokio::time::sleep(Duration::from_mins(100)).await;
    let names = trash(&catalog).await;
    let failed = |answer: Result<_, urd_engine::Error>| answer.err().map(|error| error.to_string());
    let answered = (
        failed(at("kept").refs(None, 1).await),
        failed(at("web").refs(None, 1).await),
    );
    let mut seen = seen.lock().unwrap();
    (seen.after, seen.answered) = (names, answered);
    Ok(())
}

#[test]
fn the_sweep_purges_at_the_configured_days_and_not_before() {
    let mut sim = SimBuilder::new(7)
        .epoch(SystemTime::UNIX_EPOCH + Duration::from_hours(500_000))
        .duration(Duration::from_hours(3))
        .tick(Duration::from_millis(200))
        .build();
    let shared: Shared = Arc::default();
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| sweeping_server(env, Arc::clone(&host)))
        .unwrap();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (client_shared, client_seen) = (Arc::clone(&shared), Arc::clone(&seen));
    sim.client("client", move |env| {
        sweep_client(env, client_shared, client_seen)
    })
    .unwrap();
    sim.run().unwrap();
    let seen = seen.lock().unwrap();
    let all = ["kept", "web", "young"].map(str::to_owned);
    assert_eq!(
        seen.before,
        [all.to_vec(), vec!["web".to_owned(), "young".to_owned()]]
    );
    assert_eq!(seen.after, ["young"], "{seen:?}");
    assert_eq!(seen.answered.0, None, "{seen:?}");
    let web = seen.answered.1.as_deref().unwrap_or_default();
    assert!(web.contains("no repository named \"web\""), "{seen:?}");
}
