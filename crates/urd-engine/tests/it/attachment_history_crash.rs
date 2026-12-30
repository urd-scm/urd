//! A set, a removal and a redaction of an attachment cut by a power loss, at moments spread
//! over each: on a repository of `urd-local` in the simulation, the host loses its power,
//! boots and opens the repository. Whatever the moment, the attachment, the entries of the
//! log that name it and its history agree: the write is in all three, or in none.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use urd_engine::{
    AttachSubject, AttachmentAction, AttachmentKind, AttachmentName, AttachmentVersion, Engine,
    RepoApi,
};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder};
use urd_local::{Local, Options};
use urd_types::id::{ChangeId, ContentId};

const HOST: &str = "repo";

/// What is cut.
#[derive(Clone, Copy, Debug)]
enum Write {
    /// A set of a second version.
    Set,
    /// A removal.
    Remove,
    /// A redaction.
    Redact,
}

fn subject() -> AttachSubject {
    AttachSubject::Change(ChangeId::from_bytes([4; 16]))
}

fn kind() -> AttachmentKind {
    AttachmentKind::plan()
}

fn name() -> AttachmentName {
    AttachmentName::new("plan.md").unwrap()
}

const FIRST: &[u8] = b"# plan\n\n1. tests\n";
const SECOND: &[u8] = b"# plan\n\n1. tests\n2. code\n";

/// What the host and the test share.
#[derive(Default)]
struct Shared {
    /// 1 once the repository holds the first version, 2 once the write is done.
    phase: AtomicUsize,
    /// 1 once the test lets the write start.
    go: AtomicUsize,
    /// The boots of the host so far.
    boots: AtomicUsize,
    /// What the check after the power loss found: how many entries of the log name the
    /// attachment, or how its parts disagree; `None` until it ran.
    verdict: Mutex<Option<Result<usize, String>>>,
}

/// A simulation of the host: at its first boot, it makes the repository and sets the first
/// version of the attachment, then makes `write` once the test says so; at each later boot,
/// it opens the repository and checks it.
fn simulation(shared: &Arc<Shared>, write: Write) -> Sim<'static> {
    let mut sim = SimBuilder::new(11)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let local = Local::init(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                let engine = engine.acting_for("ada");
                engine
                    .put_contents(vec![FIRST.to_vec(), SECOND.to_vec()])
                    .await
                    .unwrap();
                let set = engine
                    .set_attachment(&subject(), &kind(), &name(), ContentId::of(FIRST), None)
                    .await
                    .unwrap();
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                match write {
                    Write::Set => {
                        engine
                            .set_attachment(
                                &subject(),
                                &kind(),
                                &name(),
                                ContentId::of(SECOND),
                                Some(set.version),
                            )
                            .await
                            .unwrap();
                    }
                    Write::Remove => {
                        engine
                            .remove_attachment(&subject(), &kind(), &name(), Some(set.version))
                            .await
                            .unwrap();
                    }
                    Write::Redact => {
                        engine
                            .clone()
                            .acting_for("root")
                            .redact_attachment(&subject(), &kind(), &name(), "a secret")
                            .await
                            .unwrap();
                    }
                }
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let local = Local::open(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let engine = Engine::open(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                let verdict = check(&engine).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Whether the attachment, the entries of the log that name it and its history agree, as
/// the module says: if so, how many entries name it.
async fn check<A: RepoApi>(engine: &A) -> Result<usize, String> {
    let error = |e: urd_engine::Error| e.to_string();
    let log = engine.attachment_log(None, 100).await.map_err(error)?;
    let entries: Vec<_> = log
        .entries
        .iter()
        .filter(|entry| entry.subject == subject())
        .collect();
    let mut history: Vec<AttachmentVersion> = engine
        .attachment_history(&subject(), &kind(), &name(), None, 100)
        .await
        .map_err(error)?
        .versions;
    history.reverse();
    if history.len() != entries.len() {
        return Err(format!(
            "{} entries of the log, {} versions in the history",
            entries.len(),
            history.len()
        ));
    }
    for (version, entry) in history.iter().zip(&entries) {
        let item = &entry.attachments[0];
        if version.version != entry.sequence
            || item.version != entry.sequence
            || version.action != entry.action
            || version.content != item.content
            || version.redaction != item.redaction
        {
            return Err(format!("{version:?} is not the entry {entry:?}"));
        }
    }
    let there = engine
        .attachment(&subject(), &kind(), &name())
        .await
        .map_err(error)?;
    let last = history.last().ok_or("no history")?;
    match (&there, last.action) {
        (Some(there), AttachmentAction::Set)
            if there.version == last.version && Some(there.content) == last.content => {}
        (None, AttachmentAction::Removed | AttachmentAction::Redacted) => {}
        _ => {
            return Err(format!(
                "the attachment is {there:?}, and its last version {last:?}"
            ));
        }
    }
    Ok(entries.len())
}

/// Steps `sim` until the host is at `phase`.
fn until(sim: &mut Sim<'_>, shared: &Shared, phase: usize) {
    while shared.phase.load(Ordering::SeqCst) < phase {
        assert!(
            sim.step().unwrap(),
            "the simulation ended before phase {phase}"
        );
    }
}

/// Cuts `write` at moments spread over it, and checks the repository after each.
fn cut_everywhere(write: Write) {
    // The write whole, to know how many events it takes.
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared, write);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 5, "{length} events");
    drop(sim);

    let points = 16;
    // How many cuts left the write out, and how many found it whole.
    let (mut before, mut after) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared, write);
            until(&mut sim, &shared, 1);
            shared.go.store(1, Ordering::SeqCst);
            let at = start + length * point / points;
            while sim.trace().len() < at && shared.phase.load(Ordering::SeqCst) < 2 {
                assert!(sim.step().unwrap());
            }
            let faults = DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            };
            sim.set_disk_faults(HOST, faults).unwrap();
            sim.crash(HOST).unwrap();
            sim.restart(HOST).unwrap();
            let verdict = loop {
                if let Some(verdict) = shared.verdict.lock().unwrap().take() {
                    break verdict;
                }
                assert!(sim.step().unwrap(), "the check never ran");
            };
            match verdict {
                Ok(1) => before += 1,
                Ok(2) => after += 1,
                Ok(n) => panic!("{write:?} cut at {point}/{points} ({mode:?}): {n} entries"),
                Err(why) => panic!("{write:?} cut at {point}/{points} ({mode:?}): {why}"),
            }
        }
    }
    // The cuts land before the write, and after.
    assert!(before > 0 && after > 0, "{before} before, {after} after");
}

#[test]
fn a_set_cut_at_any_moment_is_in_the_attachment_its_log_and_its_history_or_in_none() {
    cut_everywhere(Write::Set);
}

#[test]
fn a_removal_cut_at_any_moment_is_in_the_attachment_its_log_and_its_history_or_in_none() {
    cut_everywhere(Write::Remove);
}

#[test]
fn a_redaction_cut_at_any_moment_is_in_the_attachment_its_log_and_its_history_or_in_none() {
    cut_everywhere(Write::Redact);
}
