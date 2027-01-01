//! A publish cut anywhere, by a split of the network or a crash of the server, is finished
//! by running it again: the server then holds the history as it is here, and each run
//! sends exactly the objects the server lacks, none it holds.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use urd_auth::Token;
use urd_cli::Exit;
use urd_env::sim::{SimBuilder, SimEnv};
use urd_rpc::RemoteClient;
use urd_types::Hash;
use urd_types::object::ObjectType;

use super::common::{ok, person, urd, urd_in};
use super::server::{HOST, Minted, sim_server, sim_url};
use crate::support::{mkdir, write};

/// How many objects of `ids` the server lacks, asked until the network lets it answer.
async fn lacking(env: &SimEnv, token: &Token, ids: &[Hash]) -> usize {
    loop {
        let client = RemoteClient::new(env, &sim_url())
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .with_token(token);
        if let Ok(held) = client.objects().has(ids).await {
            return held.iter().filter(|held| !**held).count();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The number that follows `"key":` in the document `json`.
fn number(json: &str, key: &str) -> usize {
    let at = json.find(&format!(r#""{key}":"#)).unwrap() + key.len() + 3;
    json[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// The client of a run: a history made, then published until a publish succeeds, faults
/// or not; `started` set once the faults may start, `done` once it is all checked.
async fn publish_until_done(
    env: SimEnv,
    minted: Minted,
    started: Rc<Cell<bool>>,
    done: Rc<Cell<bool>>,
    cut: Rc<Cell<usize>>,
) {
    let (token, _) = minted.wait().await;
    let root = Path::new("/w");
    let a = root.join("a");
    let vars = person(&root.join("home"), true);
    mkdir(&env, &a).await;
    ok(&env, &a, &vars, &["init"]).await;
    let mut contents = BTreeSet::new();
    for commit in 0..12_usize {
        for file in 0..3_usize {
            let name = format!("f{}.txt", (commit * 3 + file) % 8);
            let text = format!("commit {commit}, file {file}\n").repeat(40 + commit);
            contents.insert(ObjectType::Content.hash(text.as_bytes()));
            write(&env, &a.join("src").join(name), text.as_bytes()).await;
        }
        ok(
            &env,
            &a,
            &vars,
            &["commit", "-m", &format!("commit {commit}")],
        )
        .await;
    }
    let log = ok(&env, &a, &vars, &["log", "--json"]).await;
    let log = log.replacen(r#""refs":[]"#, r#""refs":["main"]"#, 1);
    let tree = ok(&env, &a, &vars, &["ls", "--recursive", "--json"]).await;
    ok(&env, &a, &vars, &["remote", "add", "origin", &sim_url()]).await;
    let login = urd_in(
        &env,
        &a,
        &vars,
        &["login", "origin", "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(login.exit, Exit::Ok, "{login:?}");
    let ids: Vec<Hash> = contents.into_iter().collect();

    started.set(true);
    let mut failed = 0;
    loop {
        let lack = lacking(&env, &token, &ids).await;
        let ran = urd(&env, &a, &vars, &["publish", "--json"]).await;
        if ran.exit == Exit::Ok {
            // Exactly what the server lacked, once each.
            assert_eq!(number(&ran.out, "objects_sent"), lack, "{ran:?}");
            break;
        }
        // Cut by a fault, and saying so: the repository stays local, to publish again.
        let transient = ["unreachable", "server-failed"]
            .iter()
            .any(|code| ran.out.contains(&format!(r#""code":"{code}""#)));
        assert!(transient, "{ran:?}");
        failed += 1;
        cut.set(cut.get() + 1);
        assert!(failed < 40, "the publish never got through: {ran:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    done.set(true);
    // A fault may have cut the server off after its last answer, and last a while yet: once
    // it answers again, it holds every object.
    assert_eq!(lacking(&env, &token, &ids).await, 0);
    assert_eq!(ok(&env, &a, &vars, &["log", "--json"]).await, log);
    assert_eq!(
        ok(&env, &a, &vars, &["ls", "--recursive", "--json"]).await,
        tree
    );
    assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
    // Run again, it has nothing left to do.
    let again = urd(&env, &a, &vars, &["publish", "--json"]).await;
    assert_eq!(again.exit, Exit::Error, "{again:?}");
    assert!(
        again.out.contains(r#""code":"already-remote""#),
        "{again:?}"
    );
}

#[test]
fn a_publish_cut_by_splits_and_crashes_is_finished_by_running_it_again() {
    let (cut, mut faulted) = (Rc::new(Cell::new(0)), 0);
    for seed in 0..6 {
        let mut sim = SimBuilder::new(seed)
            .tick(Duration::from_millis(1))
            .duration(Duration::from_secs(7200))
            .build();
        let minted = Minted::default();
        let host = minted.clone();
        sim.host(HOST, move |env| sim_server(env, host.clone()))
            .unwrap();
        let (started, done) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let (s, d, c) = (started.clone(), done.clone(), cut.clone());
        sim.client("test", move |env| {
            let run = publish_until_done(env, minted, s, d, c);
            async move {
                run.await;
                Ok(())
            }
        })
        .unwrap();
        let mut rng = sim.rng("faults");
        let mut faults = 0;
        // The fault in force, and when it ends.
        let mut healing: Option<(bool, Duration)> = None;
        loop {
            if sim.step().unwrap() {
                break;
            }
            if let Some((split, at)) = healing {
                if sim.elapsed() >= at {
                    if split {
                        sim.repair("test", HOST).unwrap();
                    } else {
                        sim.restart(HOST).unwrap();
                    }
                    healing = None;
                }
                continue;
            }
            // A fault now and then, a few in all, while the publishes run.
            if !started.get() || done.get() || faults >= 6 || rng.below(150) != 0 {
                continue;
            }
            faults += 1;
            faulted += 1;
            let lasts = Duration::from_millis(50 + rng.below(1500));
            if rng.below(2) == 0 {
                sim.partition("test", HOST).unwrap();
                healing = Some((true, sim.elapsed() + lasts));
            } else {
                sim.crash(HOST).unwrap();
                healing = Some((false, sim.elapsed() + lasts));
            }
        }
    }
    // The faults cut publishes indeed, not only the time between them.
    assert!(
        faulted > 0 && cut.get() > 0,
        "{faulted} faults, {} publishes cut",
        cut.get()
    );
    eprintln!("{faulted} faults, {} publishes cut", cut.get());
}
