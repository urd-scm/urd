//! Specification of the simulation harness: hosts and clients, crashes and restarts, the
//! network's faults, seeded randomness, the clock and the trace.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_env::sim::{EventKind, Sim, SimBuilder, SimError};
use urd_env::{Env, File, Fs, Listener, Net, OpenOptions};

#[test]
fn a_crashed_host_restarts_its_software() {
    let boots = Rc::new(Cell::new(0));
    let counter = boots.clone();
    let mut sim = Sim::new(1);
    sim.host("server", move |_env| {
        counter.set(counter.get() + 1);
        std::future::pending()
    })
    .unwrap();
    sim.run_for(Duration::from_millis(5)).unwrap();
    assert_eq!(boots.get(), 1);
    assert!(sim.is_running("server").unwrap());

    sim.crash("server").unwrap();
    assert!(!sim.is_running("server").unwrap());
    sim.run_for(Duration::from_millis(5)).unwrap();
    assert_eq!(boots.get(), 1, "a crashed host stays down");

    sim.restart("server").unwrap();
    assert!(sim.is_running("server").unwrap());
    sim.run_for(Duration::from_millis(5)).unwrap();
    assert_eq!(boots.get(), 2);

    // Restarting a running host restarts its software: a process restart.
    sim.restart("server").unwrap();
    assert_eq!(boots.get(), 3);
}

#[test]
fn a_host_whose_software_fails_stops_without_failing_the_run() {
    let mut sim = Sim::new(1);
    sim.host("server", |_env| async {
        tokio::time::sleep(Duration::from_millis(3)).await;
        Err(io::Error::other("disk on fire"))
    })
    .unwrap();
    sim.client("client", |_env| async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    assert!(!sim.is_running("server").unwrap());
    let stopped = sim
        .trace()
        .events()
        .iter()
        .any(|event| event.host == "server" && event.detail.contains("disk on fire"));
    assert!(stopped, "the trace says why the host stopped");

    sim.restart("server").unwrap();
    assert!(sim.is_running("server").unwrap());
}

#[test]
fn a_host_whose_software_returned_is_gone_with_its_tasks() {
    // The process is gone: the tasks it spawned never run again (turmoil stops ticking the
    // host's runtime), and its environment goes stale.
    let survived = Arc::new(AtomicBool::new(false));
    let flag = survived.clone();
    let kept = Rc::new(RefCell::new(None));
    let keep = kept.clone();
    let mut sim = Sim::new(1);
    sim.host("server", move |env| {
        let flag = flag.clone();
        *keep.borrow_mut() = Some(env.clone());
        async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                flag.store(true, Ordering::Relaxed);
            });
            tokio::time::sleep(Duration::from_millis(2)).await;
            env.random_u64()?;
            Ok(())
        }
    })
    .unwrap();
    sim.client("client", |_env| async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    assert!(
        !survived.load(Ordering::Relaxed),
        "a task outlived its process"
    );
    assert!(!sim.is_running("server").unwrap());
    let env = kept.borrow_mut().take().unwrap();
    assert!(
        env.random_u64().is_err(),
        "the environment of a process that exited"
    );
    assert!(
        env.fs()
            .open(Path::new("/f"), &OpenOptions::create())
            .is_err()
    );

    // It still restarts as usual.
    sim.restart("server").unwrap();
    assert!(sim.is_running("server").unwrap());
}

#[test]
fn a_failing_or_panicking_client_fails_the_run() {
    let mut sim = Sim::new(1);
    sim.client("client", |_env| async { Err(io::Error::other("boom")) })
        .unwrap();
    let err = sim.run().unwrap_err();
    assert!(matches!(err, SimError::Failed(_)), "{err}");
    assert!(err.to_string().contains("boom"), "{err}");

    let mut sim = Sim::new(1);
    sim.client("client", |_env| async { panic!("a bug") })
        .unwrap();
    assert!(matches!(sim.run(), Err(SimError::Failed(_))));
}

#[test]
fn a_run_that_never_ends_runs_out_of_time() {
    let mut sim = SimBuilder::new(1).duration(Duration::from_secs(2)).build();
    sim.client("client", |_env| std::future::pending()).unwrap();
    let err = sim.run().unwrap_err();
    assert!(matches!(err, SimError::Failed(_)), "{err}");
    assert!(sim.elapsed() >= Duration::from_secs(2));
}

#[test]
fn names_are_checked() {
    let mut sim = Sim::new(1);
    sim.host("a", |_env| std::future::pending()).unwrap();
    sim.client("c", |_env| async { Ok(()) }).unwrap();
    assert!(matches!(
        sim.host("a", |_env| std::future::pending()),
        Err(SimError::DuplicateHost(_))
    ));
    assert!(matches!(
        sim.client("a", |_env| async { Ok(()) }),
        Err(SimError::DuplicateHost(_))
    ));
    assert!(matches!(sim.crash("x"), Err(SimError::UnknownHost(_))));
    assert!(matches!(
        sim.partition("a", "x"),
        Err(SimError::UnknownHost(_))
    ));
    assert!(matches!(sim.crash("c"), Err(SimError::NotAHost(_))));
    assert!(matches!(sim.restart("c"), Err(SimError::NotAHost(_))));
}

/// A server that answers each connection with `pong`.
async fn pong_server(env: urd_env::sim::SimEnv) -> io::Result<()> {
    let listener = env.net().bind(9000).await?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let mut buf = [0; 4];
            if stream.read_exact(&mut buf).await.is_ok() {
                let _ = stream.write_all(b"pong").await;
            }
        });
    }
}

async fn ping(env: &urd_env::sim::SimEnv) -> io::Result<()> {
    let mut stream = env.net().connect("server", 9000).await?;
    stream.write_all(b"ping").await?;
    let mut buf = [0; 4];
    tokio::time::timeout(Duration::from_secs(1), stream.read_exact(&mut buf))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    assert_eq!(&buf, b"pong");
    Ok(())
}

#[test]
fn a_partition_cuts_the_network_until_repaired() {
    let results = Rc::new(RefCell::new(Vec::new()));
    let out = results.clone();
    let mut sim = Sim::new(1);
    sim.host("server", pong_server).unwrap();
    sim.client("client", move |env| async move {
        for _ in 0..3 {
            let answered = ping(&env).await.is_ok();
            out.borrow_mut().push(answered);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    })
    .unwrap();

    // Before the first ping: healthy. Then split before the second, and heal before the
    // third.
    sim.run_for(Duration::from_secs(1)).unwrap();
    sim.partition("client", "server").unwrap();
    sim.run_for(Duration::from_secs(2)).unwrap();
    sim.repair("client", "server").unwrap();
    sim.run().unwrap();
    assert_eq!(*results.borrow(), [true, false, true]);
    let partitioned = sim
        .trace()
        .events()
        .iter()
        .any(|event| event.kind == EventKind::Fault && event.detail.contains("partition"));
    assert!(partitioned);
}

#[test]
fn a_crash_breaks_connections_and_the_server_comes_back() {
    let results = Rc::new(RefCell::new(Vec::new()));
    let out = results.clone();
    let mut sim = Sim::new(1);
    sim.host("server", pong_server).unwrap();
    sim.client("client", move |env| async move {
        for _ in 0..3 {
            let answered = ping(&env).await.is_ok();
            out.borrow_mut().push(answered);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    })
    .unwrap();
    sim.run_for(Duration::from_secs(1)).unwrap();
    sim.crash("server").unwrap();
    sim.run_for(Duration::from_secs(2)).unwrap();
    sim.restart("server").unwrap();
    sim.run().unwrap();
    assert_eq!(*results.borrow(), [true, false, true]);
}

fn random_bytes(seed: u64, hosts: &[&str], of: &str) -> [u8; 16] {
    let drawn = Rc::new(Cell::new([0; 16]));
    let mut sim = Sim::new(seed);
    for &name in hosts {
        let out = drawn.clone();
        let mine = name == of;
        sim.client(name, move |env| async move {
            let mut buf = [0; 16];
            env.fill_random(&mut buf)?;
            if mine {
                out.set(buf);
            }
            Ok(())
        })
        .unwrap();
    }
    sim.run().unwrap();
    drawn.get()
}

#[test]
fn each_host_draws_from_its_own_seeded_stream() {
    let a = random_bytes(7, &["a", "b"], "a");
    assert_eq!(
        a,
        random_bytes(7, &["a", "b"], "a"),
        "the same seed, the same bytes"
    );
    assert_eq!(
        a,
        random_bytes(7, &["z", "a", "c", "b"], "a"),
        "other hosts don't shift the stream"
    );
    assert_ne!(a, random_bytes(8, &["a", "b"], "a"), "another seed");
    assert_ne!(a, random_bytes(7, &["a", "b"], "b"), "another host");
}

#[test]
fn the_sim_rng_is_seeded_and_named() {
    let sim = Sim::new(5);
    let draw = |sim: &Sim<'_>, purpose: &str| {
        let mut rng = sim.rng(purpose);
        [rng.next_u64(), rng.next_u64()]
    };
    assert_eq!(draw(&sim, "nemesis"), draw(&Sim::new(5), "nemesis"));
    assert_ne!(draw(&sim, "nemesis"), draw(&Sim::new(6), "nemesis"));
    assert_ne!(draw(&sim, "nemesis"), draw(&sim, "other"));

    let mut rng = sim.rng("ranges");
    for bound in [1, 2, 3, 1000] {
        for _ in 0..100 {
            assert!(rng.below(bound) < bound);
        }
    }
    let heads = (0..1000).filter(|_| rng.chance(0.25)).count();
    assert!((180..320).contains(&heads), "{heads}");
    assert!(!rng.chance(0.0));
    assert!(rng.chance(1.0));
    let (low, high) = (Duration::from_millis(3), Duration::from_millis(9));
    for _ in 0..100 {
        let d = rng.duration(low, high);
        assert!(low <= d && d <= high, "{d:?}");
    }
}

#[test]
fn the_wall_clock_is_the_epoch_plus_simulated_time() {
    let epoch = UNIX_EPOCH + Duration::from_hours(500_000);
    let seen = Rc::new(Cell::new(SystemTime::UNIX_EPOCH));
    let out = seen.clone();
    let mut sim = SimBuilder::new(1).epoch(epoch).build();
    sim.client("client", move |env| async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        out.set(env.now());
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let offset = seen.get().duration_since(epoch).unwrap();
    assert!(
        offset >= Duration::from_secs(5) && offset < Duration::from_millis(5010),
        "{offset:?}"
    );
}

/// What a host reads of its two clocks during each of `steps` steps of a simulation that
/// ticks by `tick`: the simulated time before and after the step, and each reading made
/// during it, of the wall clock ([`Env::now`]) and of tokio's clock, both from the start.
#[allow(
    clippy::type_complexity,
    reason = "one row per step: its bounds, then its readings"
)]
fn clock_readings(
    tick: Duration,
    steps: usize,
) -> Vec<(Duration, Duration, Vec<(Duration, Duration)>)> {
    let epoch = UNIX_EPOCH + Duration::from_hours(500_000);
    let readings: Rc<RefCell<Vec<(Duration, Duration)>>> = Rc::default();
    let out = readings.clone();
    let mut sim = SimBuilder::new(1).tick(tick).epoch(epoch).build();
    sim.host("h", move |env| {
        let out = out.clone();
        async move {
            let wall = |env: &urd_env::sim::SimEnv| env.now().duration_since(epoch).unwrap();
            let (start, at_start) = (tokio::time::Instant::now(), wall(&env));
            loop {
                let monotonic = at_start + start.elapsed();
                out.borrow_mut().push((wall(&env), monotonic));
                tokio::time::sleep(tick).await;
            }
        }
    })
    .unwrap();
    (0..steps)
        .map(|_| {
            let before = sim.elapsed();
            sim.step().unwrap();
            (before, sim.elapsed(), readings.take())
        })
        .collect()
}

#[test]
fn a_hosts_clocks_keep_to_the_simulated_time_at_every_tick_it_allows() {
    // A host that reads its clocks at each step, and the harness that reads the simulated
    // time around it, agree after a thousand steps: each reading falls within its step.
    for tick in [
        Duration::from_millis(1),
        Duration::from_millis(2),
        Duration::from_millis(10),
    ] {
        let steps = clock_readings(tick, 1000);
        assert!(
            steps.iter().all(|(_, _, seen)| !seen.is_empty()),
            "{tick:?}"
        );
        for (before, after, seen) in steps {
            for &(wall, monotonic) in &seen {
                assert!(
                    before <= wall && wall <= after && before <= monotonic && monotonic <= after,
                    "a tick of {tick:?}: in the step from {before:?} to {after:?}, the wall \
                     clock read {wall:?} and tokio's {monotonic:?}"
                );
            }
        }
    }
}

#[test]
fn a_tick_that_the_hosts_clocks_cannot_follow_is_refused() {
    // tokio's timers count in whole milliseconds: with a tick of 100 µs, a host sleeping a
    // tick at each step saw tokio's clock move 1 ms a step, while the simulated time and
    // the host's wall clock moved 100 µs.
    for tick in [
        Duration::ZERO,
        Duration::from_micros(100),
        Duration::from_micros(999),
        Duration::from_micros(1500),
        Duration::from_nanos(2_000_001),
    ] {
        let refused = std::panic::catch_unwind(|| drop(SimBuilder::new(1).tick(tick).build()))
            .expect_err(&format!("a tick of {tick:?} was taken"));
        let message = refused
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            message.contains(&format!("{tick:?}")) && message.contains("whole milliseconds"),
            "{tick:?}: {message}"
        );
    }
}

#[test]
fn the_trace_records_what_crosses_the_door() {
    let mut sim = Sim::new(1);
    sim.host("server", pong_server).unwrap();
    sim.client("client", |env| async move {
        env.now();
        env.random_u64()?;
        let file = env.fs().open(Path::new("/f"), &OpenOptions::create())?;
        file.write_all_at(b"x", 0)?;
        ping(&env).await
    })
    .unwrap();
    sim.run().unwrap();
    sim.crash("server").unwrap();

    let trace = sim.trace();
    let kinds: Vec<EventKind> = trace.events().iter().map(|e| e.kind).collect();
    for kind in [
        EventKind::Host,
        EventKind::Clock,
        EventKind::Random,
        EventKind::Disk,
        EventKind::Net,
        EventKind::Fault,
    ] {
        assert!(kinds.contains(&kind), "{kind:?} in {trace}");
    }
    let write = trace
        .events()
        .iter()
        .find(|e| e.kind == EventKind::Disk && e.detail.contains("write"))
        .unwrap();
    assert_eq!(write.host, "client");
    assert!(write.detail.contains("/f"), "{write}");

    // Times never go backwards on one host.
    for host in ["client", "server"] {
        let times: Vec<Duration> = trace
            .events()
            .iter()
            .filter(|e| e.host == host)
            .map(|e| e.at)
            .collect();
        assert!(times.is_sorted(), "{host}: {times:?}");
    }

    // One line per event, as its display.
    let bytes = trace.to_bytes();
    let lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    assert_eq!(lines.len(), trace.len() + 1, "a newline after each event");
    for (line, event) in lines.iter().zip(trace.events()) {
        assert_eq!(*line, event.to_string().as_bytes());
    }
}
