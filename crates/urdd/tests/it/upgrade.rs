//! The first start of this version on a folder an older version served, shaped like a real
//! one: repositories renamed, deleted and public; users with keys scoped to repositories
//! and to what a user made, capped or not, one user's file from before ids; a mint
//! credential by id; revoked tokens. Every token held from before gets, after the import,
//! the rights the older version gave it from the files; the files are left as they were,
//! read no more, with a note beside them; a second start imports nothing; and an import cut
//! by a power loss at any step is finished by the next start, whole.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;
use crate::live_rights::most;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::keys::TestKey;
use common::{Running, Scratch, run};
use urd_auth::{MintedBy, Op, Person, Repos, Rights, Token, Via};
use urd_engine::RepoApi as _;
use urd_env::sim::{CrashMode, DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File as _, Fs as _, OpenOptions, RealEnv};
use urdd::registry::{Record, RepoId};
use urdd::users;
use urdd::{Config, RepoName, folder, tokens};

/// When the older version made the repositories, in seconds since 1970.
const MADE: u64 = 1_790_000_000;

/// The lifetime of every token of the trial.
const TTL: Duration = Duration::from_hours(24);

/// The keys of the users: ada's laptop, ci and bot, and bob's.
fn keys() -> [TestKey; 4] {
    [
        TestKey::new(1, "ada@laptop"),
        TestKey::new(2, "ada@ci"),
        TestKey::new(3, "ada@bot"),
        TestKey::new(4, "bob@laptop"),
    ]
}

/// Writes `bytes` to the file `path` of `env`, durably.
fn write<E: Env>(env: &E, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file = env.fs().open(path, &OpenOptions::create())?;
    file.set_len(0)?;
    file.write_all_at(bytes, 0)?;
    file.sync_data()?;
    env.fs().sync_dir(path.parent().unwrap())
}

/// The repositories of the folder, each with its record: `web`, made by the program;
/// `docs`, bob's, once named `manual`; `tools`, ada's; `site`, public; and `gone`, ada's,
/// in the trash.
fn records<E: Env>(env: &E) -> Vec<Record> {
    let record = |name: &str, by: &str| {
        let id = RepoId::draw(env).unwrap();
        Record::first(id, RepoName::new(name).unwrap(), false, by, MADE)
    };
    let mut docs = record("docs", "bob");
    docs.old_names = vec![RepoName::new("manual").unwrap()];
    let mut site = record("site", "");
    site.public = true;
    let mut gone = record("gone", "ada");
    gone.deleted = Some(MADE + 1_000);
    vec![record("web", ""), docs, record("tools", "ada"), site, gone]
}

/// The files of ada, bob and carol, as the older version wrote them: ada's and bob's by
/// the ids of `ids`, carol's from before ids, by name.
fn user_files(ids: &BTreeMap<String, RepoId>) -> [(&'static str, String); 3] {
    let [laptop, ci, bot, bob] = keys();
    let (web, docs) = (&ids["web"], &ids["docs"]);
    let ada = format!(
        "format = 2\n\nusers = [\n    \"{docs}\", # docs\n]\n\n[grants]\n\"*\" = \"read\"\n\
         \"{web}\" = \"write\" # web\n\n[[keys]]\nkey = \"{}\"\nscope = [\"*\"]\n\
         added_by = \"urdd\"\nadded = {}\n\n[[keys]]\nkey = \"{}\"\nscope = [\n    \"{web}\", # web\n]\n\
         max_op = \"read\"\nadded_by = \"urdd\"\nadded = {}\n\n[[keys]]\nkey = \"{}\"\n\
         scope = [\"+created:ada\"]\nadded_by = \"urdd\"\nadded = {}\n",
        laptop.line(),
        MADE + 100,
        ci.line(),
        MADE + 200,
        bot.line(),
        MADE + 300,
    );
    let bob = format!(
        "format = 2\n\n[grants]\n\"{docs}\" = \"admin\" # docs\n\n[[keys]]\nkey = \"{}\"\n\
         scope = [\n    \"{docs}\", # docs\n]\nadded_by = \"ada\"\nadded = {}\n",
        bob.line(),
        MADE + 400,
    );
    let carol = "[grants]\nsite = \"write\"\n".to_owned();
    [("ada", ada), ("bob", bob), ("carol", carol)]
}

/// The tokens held from before the upgrade, each with a name.
struct Held {
    tokens: Vec<(&'static str, Token)>,
}

impl Held {
    fn get(&self, name: &str) -> &Token {
        &self.tokens.iter().find(|(n, _)| *n == name).unwrap().1
    }
}

/// A person's token, signed with the folder's key as the older server signed it.
async fn person<E: Env>(env: &E, dir: &Path, user: &str, via: Via, by: Option<&Token>) -> Token {
    let person = Person {
        user: user.to_owned(),
        via,
        by: by.map(|token| MintedBy {
            token: token.ids().unwrap()[0].clone(),
            agent: None,
        }),
        expires: env.now() + TTL,
    };
    folder::read_key(env, dir)
        .await
        .unwrap()
        .mint_person(env, &person)
        .unwrap()
}

/// Builds in `dir` a folder as an older version left it, durably: its repositories, its
/// users' files, and its revoked tokens. Gives the ids of the repositories by name, and
/// the tokens held from before.
async fn old_folder<E: Env>(env: &E, dir: &Path) -> (BTreeMap<String, RepoId>, Held) {
    folder::init(env, dir, &Config::default()).await.unwrap();
    // The node the older version drew at its first start.
    folder::node(env, dir).await.unwrap();
    let mut ids = BTreeMap::new();
    for record in records(env) {
        urdd::older::repo(env, dir, &record).await.unwrap();
        ids.insert(record.name.as_str().to_owned(), record.id);
    }
    let users_dir = dir.join(users::USERS_DIR);
    env.fs().create_dir_all(&users_dir).unwrap();
    for (name, text) in user_files(&ids) {
        write(
            env,
            &users_dir.join(format!("{name}.toml")),
            text.as_bytes(),
        )
        .unwrap();
    }
    let held = held_tokens(env, dir, &ids).await;
    let revoked = [held.get("revoked"), held.get("forge revoked")];
    let mut text = "# Revoked tokens: the id of a token per line, in hexadecimal.\n".to_owned();
    for token in revoked {
        text.push_str(&token.ids().unwrap()[0]);
        text.push('\n');
    }
    write(env, &dir.join(folder::REVOKED_FILE), text.as_bytes()).unwrap();
    env.fs().sync_fs(dir).unwrap();
    (ids, held)
}

/// The tokens minted on the folder `dir` before the upgrade: of written rights, of the
/// mint right by id, of a sign-in with each key, and minted at a forge's call.
async fn held_tokens<E: Env>(env: &E, dir: &Path, ids: &BTreeMap<String, RepoId>) -> Held {
    let web = Repos::One("web".to_owned());
    let mut tokens = Vec::new();
    for name in ["written", "revoked"] {
        let token = tokens::mint(env, dir, "ci", &web, Op::Write, TTL)
            .await
            .unwrap();
        tokens.push((name, token));
    }
    // Written with what the token's user made, as a forge's service had them made.
    let rights = Rights {
        user: "ada".to_owned(),
        grants: vec![(Repos::Created, Op::Read)],
        users: vec![],
        mint: vec![],
        manage: Vec::new(),
        create: false,
        by: None,
        expires: env.now() + TTL,
    };
    let key = folder::read_key(env, dir).await.unwrap();
    tokens.push(("created", key.mint_rights(env, &rights).unwrap()));
    let by_id = [
        Repos::of_id(&ids["web"].to_string(), "web"),
        Repos::of_id(&ids["docs"].to_string(), "manual"),
    ];
    for name in ["forge", "forge revoked"] {
        let forge = tokens::mint_right(env, dir, "forge", &by_id, TTL)
            .await
            .unwrap();
        let asked = Via::Asked {
            repos: by_id.to_vec(),
            op: Op::Write,
        };
        let minted = person(env, dir, "ada", asked, Some(&forge)).await;
        tokens.push((
            if name == "forge" {
                "minted"
            } else {
                "minted revoked"
            },
            minted,
        ));
        tokens.push((name, forge));
    }
    let [laptop, ci, bot, bob] = keys();
    for (name, user, key) in [
        ("laptop", "ada", laptop),
        ("ci", "ada", ci),
        ("bot", "ada", bot),
        ("bob", "bob", bob),
    ] {
        let token = person(env, dir, user, Via::Key(key.fingerprint()), None).await;
        tokens.push((name, token));
    }
    Held { tokens }
}

/// What each token held from before does on `web`, `docs`, `tools`, `site`, `manual` and
/// `gone`, as the older version answered from the files: `-` for unauthenticated.
const RIGHTS: [(&str, [&str; 6]); 10] = [
    ("written", ["write", "none", "none", "read", "none", "none"]),
    ("revoked", ["-", "-", "-", "-", "-", "-"]),
    ("created", ["none", "none", "read", "read", "none", "none"]),
    ("minted", ["write", "read", "none", "read", "read", "none"]),
    ("minted revoked", ["-", "-", "-", "-", "-", "-"]),
    ("laptop", ["write", "read", "read", "read", "read", "none"]),
    ("ci", ["read", "none", "none", "read", "none", "none"]),
    ("bot", ["none", "none", "read", "read", "none", "none"]),
    ("bob", ["none", "write", "none", "read", "write", "none"]),
    ("forge", ["none", "none", "none", "read", "none", "none"]),
];

/// Checks that each token held from before does what [`RIGHTS`] says through `running`.
async fn check_rights(running: &Running, held: &Held) {
    for (name, wanted) in RIGHTS {
        let token = held.get(name);
        let repos = ["web", "docs", "tools", "site", "manual", "gone"];
        for (repo, wanted) in repos.into_iter().zip(wanted) {
            let got = most(&running.bare_client(repo).with_token(token)).await;
            let got = if got.starts_with("unauthenticated") {
                "-"
            } else {
                got.as_str()
            };
            assert_eq!(got, wanted, "the token {name:?} on {repo}");
        }
    }
    // With no token, the public repository alone reads.
    assert!(running.bare_client("site").refs(None, 1).await.is_ok());
    assert!(running.bare_client("web").refs(None, 1).await.is_err());
}

/// The files of a registry among `files`: the records, the users' files and the revoked
/// tokens.
fn registry_files(mut files: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    files.retain(|path, _| {
        path == folder::REVOKED_FILE
            || (path.starts_with("users/")
                && Path::new(path).extension().is_some_and(|it| it == "toml"))
            || path.ends_with(urdd::registry::RECORD_FILE)
    });
    files
}

/// Waits until the server of `running` answers from its directory: its import done.
async fn imported(running: &Running) {
    for _ in 0..500 {
        if running.admin().list().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the server never answered from its directory");
}

#[test]
fn the_tokens_held_from_before_the_upgrade_keep_their_rights() {
    run(async {
        let scratch = Scratch::new();
        let dir = scratch.dir.join("data");
        let env = RealEnv::new();
        let (_ids, held) = old_folder(&env, &dir).await;
        let before = common::cut::files(&dir);
        let running = Running::start(&dir).await;
        imported(&running).await;
        check_rights(&running, &held).await;
        // The trash and the names are as the records said.
        let mut names = running.admin().list().await.unwrap();
        names.sort_unstable();
        assert_eq!(names, ["docs", "site", "tools", "web"]);
        let trashed = running.admin().list_trashed().await.unwrap();
        assert_eq!(trashed.len(), 1);
        running.stop().await;
        // Every file of the registry is as it was, the notes and the folder's mark beside
        // them.
        let after = common::cut::files(&dir);
        for note in ["imported", "repos/README", "users/README"] {
            assert!(after.contains_key(note), "no {note}");
        }
        let before = registry_files(before);
        assert_eq!(before.len(), 5 + 3 + 1, "{:?}", before.keys());
        assert_eq!(registry_files(after), before);
    });
}

#[test]
fn a_second_start_imports_nothing_and_the_files_are_read_no_more() {
    run(async {
        let scratch = Scratch::new();
        let dir = scratch.dir.join("data");
        let env = RealEnv::new();
        let (ids, held) = old_folder(&env, &dir).await;
        let first = urdd::older::registry(&env, &dir).await.unwrap();
        // Files changed by hand, after the import: ada's grant of web lowered, a user
        // added, a record renamed, the revoked tokens emptied.
        let users_dir = dir.join(users::USERS_DIR);
        let ada = users_dir.join("ada.toml");
        let text = String::from_utf8(common::read_file(&ada).unwrap()).unwrap();
        let lowered = text.replace(
            &format!("\"{}\" = \"write\"", ids["web"]),
            &format!("\"{}\" = \"read\"", ids["web"]),
        );
        assert_ne!(lowered, text);
        common::write_file(&ada, lowered.as_bytes());
        common::write_file(
            &users_dir.join("dave.toml"),
            b"[grants]\n\"*\" = \"admin\"\n",
        );
        let record = folder::repo_dir(&dir, ids["web"]).join(urdd::registry::RECORD_FILE);
        let text = String::from_utf8(common::read_file(&record).unwrap()).unwrap();
        common::write_file(&record, text.replace("\"web\"", "\"www\"").as_bytes());
        common::write_file(&dir.join(folder::REVOKED_FILE), b"");
        assert_eq!(urdd::older::registry(&env, &dir).await.unwrap(), first);
        // And the server started again answers as the import left it.
        let running = Running::start(&dir).await;
        imported(&running).await;
        check_rights(&running, &held).await;
        let listed = users::list(&env, &dir).await.unwrap();
        assert!(!listed.iter().any(|name| name == "dave"), "{listed:?}");
        running.stop().await;
    });
}

/// What the trial of a power cut shares with the server's software.
#[derive(Default)]
struct Trial {
    /// Whether the older folder is built, durably.
    built: AtomicBool,
    /// How many times the software booted.
    boots: AtomicUsize,
    /// The registry the import left, once it was read.
    registry: Mutex<Option<BTreeMap<Vec<u8>, Vec<u8>>>>,
}

/// The data folder on the simulated disk.
fn data() -> PathBuf {
    PathBuf::from("/data")
}

/// The software of the server, at each boot: builds the older folder the first time, then
/// opens the folder as a command of a server alone does, which imports it if it was not,
/// and keeps what its registry holds.
async fn importer(env: SimEnv, trial: Arc<Trial>) -> io::Result<()> {
    trial.boots.fetch_add(1, Ordering::SeqCst);
    if !trial.built.load(Ordering::SeqCst) {
        old_folder(&env, &data()).await;
        trial.built.store(true, Ordering::SeqCst);
    }
    let registry = loop {
        match urdd::older::registry(&env, &data()).await {
            Ok(registry) => break registry,
            Err(error) => {
                tracing::info!(%error, "not opened yet");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    for note in ["imported", "users/README", "repos/README"] {
        env.fs().metadata(&data().join(note))?;
    }
    *trial.registry.lock().unwrap() = Some(registry);
    Ok(())
}

/// The disk: an operation takes 10 to 100 µs and a sync 1 to 4 ms; a power loss keeps
/// what is durable and, of the rest, what `mode` says.
fn disk(mode: CrashMode) -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        crash_mode: mode,
        ..DiskFaults::default()
    }
}

/// Imports the older folder of the seed on a simulated server, its power cut once the
/// import ran `cut` steps if given: the registry the import left, at the boot after the
/// cut if there was one, and how many steps the import ran.
fn import_cut(seed: u64, cut: Option<(usize, CrashMode)>) -> (BTreeMap<Vec<u8>, Vec<u8>>, usize) {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .tick(Duration::from_millis(1))
        .build();
    let trial = Arc::new(Trial::default());
    let host = Arc::clone(&trial);
    sim.host("server", move |env| importer(env, Arc::clone(&host)))
        .unwrap();
    let mode = cut.map_or(CrashMode::Prefix, |(_, mode)| mode);
    sim.set_disk_faults("server", disk(mode)).unwrap();
    let done = |trial: &Trial| trial.registry.lock().unwrap().is_some();
    while !trial.built.load(Ordering::SeqCst) {
        sim.step().unwrap();
    }
    let mut steps = 0;
    while !done(&trial) && cut.is_none_or(|(at, _)| steps < at) {
        sim.step().unwrap();
        steps += 1;
    }
    if !done(&trial) {
        sim.crash("server").unwrap();
        sim.restart("server").unwrap();
        while !done(&trial) {
            sim.step().unwrap();
        }
        assert_eq!(trial.boots.load(Ordering::SeqCst), 2);
    }
    let registry = trial.registry.lock().unwrap().take().unwrap();
    (registry, steps)
}

#[test]
fn an_import_cut_by_a_power_loss_at_any_step_is_finished_whole_by_the_next_start() {
    let seed = 7;
    let (whole, steps) = import_cut(seed, None);
    assert!(
        whole.keys().filter(|key| key.starts_with(b"a/")).count() > 10,
        "{whole:?}"
    );
    assert!(steps > 20, "{steps} steps");
    eprintln!("the import cut after each of its {steps} steps, in two ways");
    for at in 0..steps {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let (registry, _) = import_cut(seed, Some((at, mode)));
            assert_eq!(registry, whole, "cut after {at} steps, {mode:?}");
        }
    }
    // The users as the import gives them: by the ids of their repositories, carol's too.
    let carol = whole.get(b"a/u/carol".as_slice()).unwrap();
    assert!(String::from_utf8_lossy(carol).contains("format = 2"));
}
