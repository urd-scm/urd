//! The pool: the side of the program that starts workers, hands them requests, keeps time,
//! and replaces those that fail.
//!
//! The rest of the crate reads no clock and starts nothing; the pool is a part of a program
//! that runs real processes, so the calls that `clippy.toml` forbids elsewhere (starting a
//! process and a thread, reading the clock) are made here.

#![allow(
    clippy::disallowed_methods,
    reason = "the pool starts the worker processes and the thread that keeps their time"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::protocol::{
    self, FrameError, Hello, MAX_ANSWER, MAX_HELLO, MergeRequest, Reply, Request,
};
use super::{Answer, Config, Died, Failure, Stats, Unavailable, WORKER_ARG};
use crate::{Language, Limits, NotHandled};

/// How long a worker may take to start and say it is ready.
const START_LIMIT: Duration = Duration::from_secs(10);

/// The program a worker runs by default: the running program's own file, which the kernel
/// keeps even if it is replaced or removed on the disk meanwhile.
const OWN_PROGRAM: &str = "/proc/self/exe";

/// A worker that is ready: its process, and its two pipes.
struct Worker {
    id: u64,
    child: Arc<Mutex<Child>>,
    requests: ChildStdin,
    answers: ChildStdout,
}

/// What the pool's lock guards.
#[derive(Default)]
struct State {
    /// The workers that wait for a request.
    idle: Vec<Worker>,
    /// The workers that live: idle, busy, or starting.
    live: usize,
    /// Why no worker can be started, once that is known.
    unavailable: Option<Unavailable>,
    /// Whether a worker said it was ready, once.
    ready: bool,
}

/// What the pool's handles share.
struct Shared {
    program: PathBuf,
    workers: usize,
    timeout: Duration,
    state: Mutex<State>,
    /// Told when a worker is given back or a place frees.
    freed: Condvar,
    watchdog: Arc<Watchdog>,
    /// The key of the hashes of the tokens the pool counts in a clean answer, drawn for this
    /// pool: a worker can't aim a token at another's hash.
    #[allow(
        clippy::disallowed_types,
        reason = "a key no worker knows, for hashes whose order nothing reads"
    )]
    tokens: std::hash::RandomState,
    next_id: AtomicU64,
    counts: Counts,
}

#[derive(Default)]
struct Counts {
    started: AtomicU64,
    merges: AtomicU64,
    died: AtomicU64,
    timed_out: AtomicU64,
    garbage: AtomicU64,
    start_failed: AtomicU64,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.watchdog.stop();
        let idle = std::mem::take(&mut lock(&self.state).idle);
        for worker in idle {
            // Its input closed, a worker ends; killed, it ends at once.
            drop(worker.requests);
            let mut child = lock(&worker.child);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The pool: see [`Pool`](super::Pool).
pub(super) struct Inner(Arc<Shared>);

impl Clone for Inner {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl Inner {
    pub(super) fn new(config: Config) -> Self {
        #[allow(
            clippy::disallowed_types,
            reason = "a key no worker knows, for hashes whose order nothing reads"
        )]
        let tokens = std::hash::RandomState::new();
        Self(Arc::new(Shared {
            program: config.program.unwrap_or_else(|| PathBuf::from(OWN_PROGRAM)),
            workers: config.workers.max(1),
            timeout: config.timeout,
            state: Mutex::new(State::default()),
            freed: Condvar::new(),
            watchdog: Arc::new(Watchdog::default()),
            tokens,
            next_id: AtomicU64::new(0),
            counts: Counts::default(),
        }))
    }

    pub(super) fn merge(
        &self,
        language: Language,
        limits: &Limits,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
    ) -> Answer {
        if [base, ours, theirs]
            .iter()
            .any(|input| input.len() > limits.max_bytes.min(protocol::MAX_INPUT))
        {
            return Answer::NotHandled(NotHandled::TooLarge);
        }
        let limits = Limits {
            max_bytes: limits.max_bytes.min(protocol::MAX_INPUT),
            ..*limits
        };
        let frame = protocol::encode_request(&Request::Merge(MergeRequest {
            language,
            limits,
            base,
            ours,
            theirs,
        }));
        self.0.counts.merges.fetch_add(1, Ordering::Relaxed);
        let answered = self.request(&frame, |body| match protocol::decode_reply(body)? {
            Reply::Clean(merged) if self.keeps_tokens(base, ours, theirs, merged) => {
                Ok(Answer::Clean(merged.to_vec()))
            }
            // A clean answer that adds or drops what no merge would: not the merge's.
            Reply::Clean(_) => Err(FrameError::UnknownCode),
            Reply::Conflicts => Ok(Answer::Conflicts),
            Reply::NotHandled(why) => Ok(Answer::NotHandled(why)),
            #[cfg(feature = "sandbox-test")]
            Reply::Probed(_) => Err(FrameError::UnknownCode),
        });
        match answered {
            Ok(answer) => answer,
            Err(failure) => {
                tracing::warn!(
                    language = language.name(),
                    %failure,
                    "the syntax merge of a file failed: the file is left to the line merge"
                );
                Answer::Failed(failure)
            }
        }
    }

    #[cfg(feature = "sandbox-test")]
    pub(super) fn probe(&self, probe: protocol::Probe) -> Result<u64, Failure> {
        let frame = protocol::encode_request(&Request::Probe(probe));
        self.request(&frame, |body| match protocol::decode_reply(body)? {
            Reply::Probed(value) => Ok(value),
            _ => Err(FrameError::UnknownCode),
        })
    }

    pub(super) fn check(&self) -> Result<(), Unavailable> {
        {
            let state = lock(&self.0.state);
            if let Some(why) = state.unavailable {
                return Err(why);
            }
            if state.ready {
                return Ok(());
            }
        }
        match self.checkout() {
            Ok(worker) => {
                self.give_back(worker);
                Ok(())
            }
            Err(Failure::Unavailable(why)) => Err(why),
            Err(_) => Ok(()),
        }
    }

    pub(super) fn unavailable(&self) -> Option<Unavailable> {
        lock(&self.0.state).unavailable
    }

    pub(super) fn stats(&self) -> Stats {
        let counts = &self.0.counts;
        Stats {
            started: counts.started.load(Ordering::Relaxed),
            merges: counts.merges.load(Ordering::Relaxed),
            died: counts.died.load(Ordering::Relaxed),
            timed_out: counts.timed_out.load(Ordering::Relaxed),
            garbage: counts.garbage.load(Ordering::Relaxed),
            start_failed: counts.start_failed.load(Ordering::Relaxed),
            live: lock(&self.0.state).live,
        }
    }

    /// Sends `frame` to a worker, and reads its answer with `read`. A worker that dies
    /// before it reads the frame (it died while idle) is replaced, and the frame sent
    /// again, once.
    fn request<T>(
        &self,
        frame: &[u8],
        read: impl Fn(&[u8]) -> Result<T, FrameError>,
    ) -> Result<T, Failure> {
        let mut tries = 0;
        loop {
            tries += 1;
            let mut worker = self.checkout()?;
            let deadline = Instant::now() + self.0.timeout;
            if self
                .0
                .watchdog
                .arm(worker.id, Arc::clone(&worker.child), deadline)
                .is_err()
            {
                self.give_back(worker);
                return Err(Failure::Start(io::ErrorKind::OutOfMemory));
            }
            let sent = worker.requests.write_all(frame);
            let answer = match &sent {
                Ok(()) => protocol::read_frame(&mut worker.answers, MAX_ANSWER),
                Err(error) => Err(io::Error::from(error.kind())),
            };
            let late = self.0.watchdog.disarm(worker.id);
            let outcome = match answer {
                Ok(Some(body)) => read(&body).map_err(|_| Fault::Garbage),
                Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(Fault::Garbage),
                Ok(None) | Err(_) => Err(Fault::Died),
            };
            let outcome = match outcome {
                Err(_) if late => Err(Fault::TimedOut),
                outcome => outcome,
            };
            match outcome {
                Ok(value) if !late => {
                    self.give_back(worker);
                    return Ok(value);
                }
                Ok(value) => {
                    // It answered, and its time ran out as it did: the answer holds.
                    self.discard(worker, Fault::TimedOut);
                    return Ok(value);
                }
                Err(Fault::Died)
                    if tries == 1
                        && sent
                            .as_ref()
                            .is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
                {
                    // Dead before this request reached it: not this request's doing.
                    self.discard(worker, Fault::Died);
                }
                Err(fault) => return Err(self.discard(worker, fault)),
            }
        }
    }

    /// A worker that is ready: an idle one, or a new one if fewer than the bound live, or
    /// the next one given back.
    fn checkout(&self) -> Result<Worker, Failure> {
        let shared = &self.0;
        let mut state = lock(&shared.state);
        loop {
            if let Some(why) = state.unavailable {
                return Err(Failure::Unavailable(why));
            }
            if let Some(worker) = state.idle.pop() {
                return Ok(worker);
            }
            if state.live < shared.workers {
                state.live += 1;
                break;
            }
            state = shared
                .freed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(state);
        match self.start() {
            Ok(worker) => {
                lock(&shared.state).ready = true;
                Ok(worker)
            }
            Err(failure) => {
                let mut state = lock(&shared.state);
                state.live -= 1;
                if let Failure::Unavailable(why) = failure {
                    if state.unavailable.is_none() {
                        tracing::warn!(%why, "the syntax merge is off: its workers can't start");
                    }
                    state.unavailable = Some(why);
                }
                drop(state);
                shared.freed.notify_all();
                shared.counts.start_failed.fetch_add(1, Ordering::Relaxed);
                Err(failure)
            }
        }
    }

    fn give_back(&self, worker: Worker) {
        lock(&self.0.state).idle.push(worker);
        self.0.freed.notify_one();
    }

    /// Ends a worker that failed, counts and says why, and frees its place.
    fn discard(&self, worker: Worker, fault: Fault) -> Failure {
        let shared = &self.0;
        drop(worker.requests);
        drop(worker.answers);
        let status = {
            let mut child = lock(&worker.child);
            let _ = child.kill();
            child.wait().ok()
        };
        lock(&shared.state).live -= 1;
        shared.freed.notify_one();
        let (counter, failure) = match fault {
            Fault::Died => (&shared.counts.died, Failure::Died(died(status))),
            Fault::TimedOut => (&shared.counts.timed_out, Failure::TimedOut),
            Fault::Garbage => (&shared.counts.garbage, Failure::Garbage),
        };
        counter.fetch_add(1, Ordering::Relaxed);
        failure
    }

    /// Starts a worker and waits for its hello.
    fn start(&self) -> Result<Worker, Failure> {
        let shared = &self.0;
        let mut command = Command::new(&shared.program);
        command
            .arg(WORKER_ARG)
            // A worker inherits no variable (a token in one would be in its memory) and no
            // working directory (one in a mount would keep it busy).
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                Failure::Unavailable(Unavailable::Program(error.kind()))
            }
            kind => Failure::Start(kind),
        })?;
        let (Some(requests), Some(mut answers)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::Start(io::ErrorKind::BrokenPipe));
        };
        shared.counts.started.fetch_add(1, Ordering::Relaxed);
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        let child = Arc::new(Mutex::new(child));
        let end = |child: &Mutex<Child>| -> Option<ExitStatus> {
            let mut child = lock(child);
            let _ = child.kill();
            child.wait().ok()
        };
        if shared
            .watchdog
            .arm(id, Arc::clone(&child), Instant::now() + START_LIMIT)
            .is_err()
        {
            end(&child);
            return Err(Failure::Start(io::ErrorKind::OutOfMemory));
        }
        let hello = protocol::read_frame(&mut answers, MAX_HELLO);
        let late = shared.watchdog.disarm(id);
        let hello = match hello {
            Ok(Some(body)) => protocol::decode_hello(&body),
            Ok(None) | Err(_) if late => {
                end(&child);
                return Err(Failure::TimedOut);
            }
            Ok(None) | Err(_) => Err(FrameError::NotHello),
        };
        match hello {
            Ok(Hello::Ready) => Ok(Worker {
                id,
                child,
                requests,
                answers,
            }),
            Ok(Hello::Failed { step, errno }) => {
                end(&child);
                Err(Failure::Unavailable(Unavailable::Setup { step, errno }))
            }
            Err(_) => {
                end(&child);
                Err(Failure::Unavailable(Unavailable::NotAWorker))
            }
        }
    }

    /// Whether a clean answer keeps the tokens of the merge: each token as many times as
    /// some way of keeping the base's and adding each side's gives, as the merge checks its
    /// own result. A worker that a crafted file took over can't so write into a merged file
    /// text that none of the three versions holds, such as another file it merged before.
    fn keeps_tokens(&self, base: &[u8], ours: &[u8], theirs: &[u8], merged: &[u8]) -> bool {
        let hashes = |text: &[u8]| {
            let mut keys = Vec::new();
            crate::merger::for_each_token(text, |token| {
                let mut hasher = self.0.tokens.build_hasher();
                hasher.write(token);
                keys.push(hasher.finish());
            });
            keys.sort_unstable();
            keys
        };
        let counts = [hashes(base), hashes(ours), hashes(theirs), hashes(merged)];
        let mut cursors = [0usize; 4];
        loop {
            let Some(token) = (0..4)
                .filter_map(|at| counts[at].get(cursors[at]).copied())
                .min()
            else {
                return true;
            };
            let mut how_many = [0i64; 4];
            for at in 0..4 {
                while counts[at].get(cursors[at]) == Some(&token) {
                    how_many[at] += 1;
                    cursors[at] += 1;
                }
            }
            let [base, ours, theirs, result] = how_many;
            let (low, high) = crate::merger::bounds(base, ours, theirs);
            if result < low || result > high {
                return false;
            }
        }
    }
}

/// What went wrong with a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Died,
    TimedOut,
    Garbage,
}

fn died(status: Option<ExitStatus>) -> Died {
    Died {
        code: status.and_then(|status| status.code()),
        signal: status.and_then(|status| status.signal()),
    }
}

/// The thread that kills a worker past its time: each request arms it with the worker and
/// its deadline, and disarms it when answered. A worker killed, its pipe closes, and the
/// request that waits on it sees the end of its answers.
#[derive(Default)]
struct Watchdog {
    state: Mutex<Watch>,
    wake: Condvar,
}

#[derive(Default)]
struct Watch {
    armed: BTreeMap<u64, (Instant, Arc<Mutex<Child>>)>,
    /// The workers killed for their time, until disarmed.
    fired: BTreeSet<u64>,
    running: bool,
    stopped: bool,
}

impl Watchdog {
    /// Arms the watchdog for the worker `id`: past `deadline`, it is killed.
    ///
    /// # Errors
    ///
    /// If the thread can't be started.
    fn arm(
        self: &Arc<Self>,
        id: u64,
        child: Arc<Mutex<Child>>,
        deadline: Instant,
    ) -> io::Result<()> {
        let mut watch = lock(&self.state);
        watch.armed.insert(id, (deadline, child));
        if !watch.running {
            let watchdog = Arc::clone(self);
            if let Err(error) = std::thread::Builder::new()
                .name("urd-syntax-watchdog".to_owned())
                .spawn(move || watchdog.run())
            {
                watch.armed.remove(&id);
                return Err(error);
            }
            watch.running = true;
        }
        drop(watch);
        self.wake.notify_one();
        Ok(())
    }

    /// Disarms the watchdog for the worker `id`: whether it was killed for its time.
    fn disarm(&self, id: u64) -> bool {
        let mut watch = lock(&self.state);
        watch.armed.remove(&id);
        watch.fired.remove(&id)
    }

    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.wake.notify_all();
    }

    fn run(&self) {
        let mut watch = lock(&self.state);
        loop {
            if watch.stopped {
                return;
            }
            let next = watch
                .armed
                .iter()
                .min_by_key(|(_, (deadline, _))| *deadline)
                .map(|(&id, (deadline, _))| (id, *deadline));
            watch = match next {
                None => self
                    .wake
                    .wait(watch)
                    .unwrap_or_else(PoisonError::into_inner),
                Some((id, deadline)) => {
                    let now = Instant::now();
                    if now >= deadline {
                        if let Some((_, child)) = watch.armed.remove(&id) {
                            let _ = lock(&child).kill();
                            watch.fired.insert(id);
                        }
                        watch
                    } else {
                        self.wake
                            .wait_timeout(watch, deadline - now)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Inner;
    use crate::sandbox::Config;

    const BASE: &[u8] = b"fn one() {}\n";
    const OURS: &[u8] = b"fn one() {}\nfn two() {}\n";
    const THEIRS: &[u8] = b"fn one() {}\nfn three() {}\n";

    #[test]
    fn a_clean_answer_must_keep_the_tokens_of_the_merge() {
        let pool = Inner::new(Config::default());
        let keeps = |merged: &[u8]| pool.keeps_tokens(BASE, OURS, THEIRS, merged);
        assert!(keeps(b"fn one() {}\nfn two() {}\nfn three() {}\n"));
        assert!(keeps(b"fn one() {}\nfn three() {}\n\n\nfn two() {}\n"));
        // Text that none of the three holds: another file's, a secret.
        assert!(!keeps(
            b"fn one() {}\nfn two() {}\nfn three() {}\n// key: 0123\n"
        ));
        // A side's change dropped, the base dropped, a change repeated.
        assert!(!keeps(b"fn one() {}\nfn two() {}\n"));
        assert!(!keeps(b"fn two() {}\nfn three() {}\n"));
        assert!(!keeps(
            b"fn one() {}\nfn two() {}\nfn two() {}\nfn three() {}\n"
        ));
        // Every answer the merge in process gives passes.
        let crate::Merged::Clean(merged) = crate::merge(crate::Language::Rust, BASE, OURS, THEIRS)
        else {
            panic!("the merge in process settles it");
        };
        assert!(keeps(&merged));
    }
}
