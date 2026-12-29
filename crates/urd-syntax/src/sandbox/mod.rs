//! The merge in sandboxed child processes, for files from anyone.
//!
//! The grammars are C. A crafted file that hits a memory bug in one must not reach the
//! process that holds a store or a user's daemon: so a program that merges files it did not
//! write merges them in *workers*, child processes that can do nothing but compute.
//!
//! # The worker
//!
//! A worker is the program itself, started with the hidden first argument [`WORKER_ARG`]:
//! a program that uses a [`Pool`] calls [`run_worker_if_asked`] first thing in `main`, before
//! it starts a runtime or a thread. The worker then:
//!
//! 1. closes every descriptor but its two pipes, its standard input and output;
//! 2. does once what the merge and the runtime would do lazily (the seed of a hash map, a
//!    first parse);
//! 3. limits its memory to [`ADDRESS_SPACE`], and forbids itself core files, writing any
//!    byte to a file, and any new descriptor;
//! 4. sets `no_new_privs` and a seccomp filter that allows reading its input, writing its
//!    output, managing its memory (never memory that runs code, nor memory a file backs),
//!    and ending, and **kills the process at any other system call**: no file, no network,
//!    no program, no signal to another process.
//!
//! Then it says it is ready, and merges request after request on its one thread, with the
//! code of this crate, until its input ends. It inherits no variable of the environment
//! and no working directory.
//!
//! # The pool
//!
//! A [`Pool`] starts up to [`Config::workers`] workers, lazily, each serving many requests,
//! and implements [`urd_text::SyntaxMerge`], so that a merge ladder takes it as it takes
//! the merge in process. Each request has a limit of time ([`Config::timeout`]), on top of
//! the limit of steps of the merge: past it, the worker is killed. A worker that dies, is
//! killed, or answers what doesn't decode gives [`Answer::Failed`]: the caller treats the
//! file as a conflict (the ladder leaves it to the line merge); the worker is replaced,
//! and the event is counted ([`Pool::stats`]) and logged, never with the file's contents.
//! A clean answer is checked as the merge checks its own: it must hold each token of the
//! three versions as many times as some way of keeping and adding them gives, so that a
//! worker taken over can't write into a merged file text none of them holds.
//!
//! # Leases
//!
//! A program that merges for many callers who don't trust each other (a server, for the
//! lands of everyone who pushes) gives each its own worker: [`Pool::checkout`] gives a
//! [`Lease`], whose first merge that needs a grammar takes a worker that served nothing (a
//! spare started ahead, or a new one), whose next merges use that worker alone, and whose
//! end retires it. A worker taken over by a crafted file of one caller so never sees
//! another's file. The pool keeps [`Config::spares`] fresh workers started ahead, so that a
//! lease does not wait for one to start: [`Pool::prepare`] starts them, and the pool starts
//! a new one as a lease takes one or a worker of a lease is retired, but not again at once
//! after a start that failed, nor for a lease that merged nothing; the spares count toward
//! [`Config::workers`]. A lease waits at most [`Config::timeout`] for a
//! place; past it, its merge fails as a worker that fails does.
//!
//! The frames over the pipes are length-prefixed and bounded, with strict decoders on both
//! sides: see [`protocol`].
//!
//! # Where it is built
//!
//! On Linux, on x86-64 and 64-bit Arm. Elsewhere [`Pool::new`] answers
//! [`Unavailable::Unsupported`], and there is no merge in process to fall back to: the
//! caller goes without the syntax step.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::{Language, Limits, NotHandled};

pub mod protocol;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod filter;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod pool;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod worker;

#[cfg(feature = "sandbox-test")]
pub use protocol::Probe;

/// The hidden first argument that makes the program a worker.
pub const WORKER_ARG: &str = "__syntax-worker";

/// The argument after [`WORKER_ARG`] that makes the filter log the calls it would forbid,
/// and let them be made: the way to find what a worker calls. Only in builds with the
/// feature `sandbox-test`.
#[cfg(feature = "sandbox-test")]
pub const LOG_CALLS_ARG: &str = "--log-calls";

/// The most memory a worker may map, in bytes: the program and its grammars, its stack and
/// its heap. A merge that needs more fails to allocate, and the worker dies.
pub const ADDRESS_SPACE: u64 = 1 << 30;

/// Whether the sandbox is built on this system and processor.
pub const SUPPORTED: bool = cfg!(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
));

/// Makes this process a worker, and never returns, if its first argument is
/// [`WORKER_ARG`]; else returns at once. A program that uses a [`Pool`] calls it first thing
/// in `main`.
pub fn run_worker_if_asked() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == WORKER_ARG) {
        #[cfg(feature = "sandbox-test")]
        let log_calls = args.next().is_some_and(|arg| arg == LOG_CALLS_ARG);
        #[cfg(not(feature = "sandbox-test"))]
        let log_calls = false;
        worker_main(log_calls);
    }
}

/// Locks the process down and serves requests; never returns. Where the sandbox isn't
/// built, ends the process at once.
fn worker_main(log_calls: bool) -> ! {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    worker::main(log_calls);
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = log_calls;
        std::process::exit(70)
    }
}

/// How a [`Pool`] works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The most workers that live at once; requests past them wait for one. At least 1.
    pub workers: usize,
    /// How long one request may take, past which its worker is killed.
    pub timeout: Duration,
    /// The program the workers run, with [`WORKER_ARG`]; `None` for the running program
    /// itself, which must call [`run_worker_if_asked`] first thing in `main`.
    pub program: Option<PathBuf>,
    /// How many fresh workers the pool keeps started ahead for its leases (see
    /// [`Pool::checkout`]); never more than [`workers`](Self::workers). None for a pool
    /// whose workers serve request after request.
    pub spares: usize,
}

impl Default for Config {
    /// Four workers at most, fewer on a machine with fewer processors; two seconds a
    /// request; the running program; no spare.
    fn default() -> Self {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            workers: processors.min(4),
            timeout: Duration::from_secs(2),
            program: None,
            spares: 0,
        }
    }
}

/// What a pool answers for a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The merged file.
    Clean(Vec<u8>),
    /// The merge leaves conflicts.
    Conflicts,
    /// The merge is not for the syntax step: the caller falls back to the line merge.
    NotHandled(NotHandled),
    /// No worker answered: the file is a conflict for the caller.
    Failed(Failure),
}

/// Why no worker answered for a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Failure {
    /// No worker can run here (see [`Unavailable`]).
    Unavailable(Unavailable),
    /// A worker could not be started this time: the system's error.
    Start(io::ErrorKind),
    /// The worker ended without answering.
    Died(Died),
    /// The worker took longer than [`Config::timeout`], and was killed.
    TimedOut,
    /// The worker answered what doesn't decode, or a clean merge that can't be the merge
    /// of the three versions.
    Garbage,
}

/// How a worker ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Died {
    /// Its exit code, if it exited.
    pub code: Option<i32>,
    /// The signal that killed it, if one did: `SIGSYS` (31) for a system call its filter
    /// forbids.
    pub signal: Option<i32>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "{why}"),
            Self::Start(kind) => write!(f, "a worker could not be started: {kind}"),
            Self::Died(Died {
                signal: Some(signal),
                ..
            }) => write!(f, "the worker was killed by signal {signal}"),
            Self::Died(Died {
                code: Some(code), ..
            }) => write!(f, "the worker ended with code {code} without answering"),
            Self::Died(_) => write!(f, "the worker ended without answering"),
            Self::TimedOut => write!(f, "the worker ran out of time and was killed"),
            Self::Garbage => write!(f, "the worker's answer is not a merge"),
        }
    }
}

impl std::error::Error for Failure {}

/// Why no worker can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Unavailable {
    /// The sandbox is not built for this system or processor.
    Unsupported,
    /// The program of the workers can't be run.
    Program(io::ErrorKind),
    /// The worker could not lock itself down: the kernel refused a step (a kernel without
    /// seccomp refuses the filter).
    Setup {
        /// The step.
        step: protocol::SetupStep,
        /// The error number the system gave.
        errno: i32,
    },
    /// The program started did not answer as a worker: it doesn't call
    /// [`run_worker_if_asked`], or it is of another version.
    NotAWorker,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(
                f,
                "the sandbox of the syntax merge is built on Linux only, on x86-64 and 64-bit Arm"
            ),
            Self::Program(kind) => write!(f, "the program of the syntax workers can't run: {kind}"),
            Self::Setup { step, errno } => write!(
                f,
                "a syntax worker could not lock itself down: {step} failed with error {errno}"
            ),
            Self::NotAWorker => write!(
                f,
                "the program started for the syntax merge did not answer as a worker"
            ),
        }
    }
}

impl std::error::Error for Unavailable {}

/// What a pool did, since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Workers started.
    pub started: u64,
    /// Merges asked of workers (whole-file cases that need no grammar are not).
    pub merges: u64,
    /// Workers that ended without answering.
    pub died: u64,
    /// Workers killed for their time.
    pub timed_out: u64,
    /// Workers whose answer didn't decode or couldn't be the merge.
    pub garbage: u64,
    /// Workers that could not be started.
    pub start_failed: u64,
    /// Workers that live now: idle, spare, leased or busy.
    pub live: usize,
    /// Workers handed to leases, each fresh: one for each lease that merged with a grammar,
    /// and one more each time its worker failed.
    pub leases: u64,
    /// Workers ended once their lease ended, or to give their place to a lease.
    pub retired: u64,
    /// Workers handed to a lease after they served a request: none, ever. Counted so that
    /// a program can show it.
    pub reused: u64,
    /// The time the workers started took to say they were ready, all together.
    pub start_time: Duration,
}

/// Workers that merge files in sandboxed processes: see the [module documentation](self).
///
/// A handle: clones share the workers. The workers end when the last handle is dropped.
#[derive(Clone)]
pub struct Pool {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    inner: pool::Inner,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool").finish_non_exhaustive()
    }
}

impl Pool {
    /// A pool that works as `config` says. It starts no worker yet.
    ///
    /// # Errors
    ///
    /// [`Unavailable::Unsupported`] where the sandbox isn't built.
    pub fn new(config: Config) -> Result<Self, Unavailable> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            Ok(Self {
                inner: pool::Inner::new(config),
            })
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = config;
            Err(Unavailable::Unsupported)
        }
    }

    /// Merges `ours` and `theirs`, two versions of `base`, as source files in `language`,
    /// with the default limits, in a worker. See [`crate::merge`].
    pub fn merge(&self, language: Language, base: &[u8], ours: &[u8], theirs: &[u8]) -> Answer {
        if let Some(merged) = crate::trivial(base, ours, theirs) {
            return answer_of(merged);
        }
        self.merge_one(language, &Limits::default(), base, ours, theirs)
    }

    /// Merges `ours` and `theirs`, two versions of `base`, as source files of the language
    /// that `path` names, in workers: the same answers as [`crate::merge_path`] gives in
    /// process, but for [`Answer::Failed`].
    pub fn merge_path(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Answer {
        merge_path_with(path, base, ours, theirs, |language, limits| {
            self.merge_one(language, limits, base, ours, theirs)
        })
    }

    /// A lease of a worker of its own, for the merges of one caller: see the [module
    /// documentation](self#leases). It takes no worker until a merge needs a grammar.
    pub fn checkout(&self) -> Lease {
        Lease {
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            inner: pool::Leased::new(self.inner.clone()),
        }
    }

    /// Starts the spares the pool keeps ([`Config::spares`]) on this thread, and waits
    /// until they are ready, or until none can start. A program calls it once, as it
    /// starts, so that its first leases don't wait for a worker; after that, the pool
    /// starts spares on a thread of its own as leases take them.
    pub fn prepare(&self) {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        self.inner.prepare();
    }

    fn merge_one(
        &self,
        language: Language,
        limits: &Limits,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
    ) -> Answer {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner
                .merge(pool::Holder::Shared, language, limits, base, ours, theirs)
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = (language, limits, base, ours, theirs);
            Answer::Failed(Failure::Unavailable(Unavailable::Unsupported))
        }
    }

    /// Whether workers can run here: known once a worker said it was ready, or once a start
    /// failed for good; else a worker is started to know (and kept for the merges).
    ///
    /// # Errors
    ///
    /// Why no worker can run. A failure that may pass (the system out of processes for a
    /// moment) is no error.
    pub fn check(&self) -> Result<(), Unavailable> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner.check()
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            Err(Unavailable::Unsupported)
        }
    }

    /// Why no worker can run, once a start failed for good.
    pub fn unavailable(&self) -> Option<Unavailable> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner.unavailable()
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            Some(Unavailable::Unsupported)
        }
    }

    /// What the pool did since it was made.
    pub fn stats(&self) -> Stats {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner.stats()
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            Stats::default()
        }
    }

    /// Sends a request that tests the sandbox to a worker: its answer, or how it failed.
    /// Only in builds with the feature `sandbox-test`.
    ///
    /// # Errors
    ///
    /// How the worker failed: [`Failure::Died`] with `SIGSYS` for a call its filter
    /// forbids.
    #[cfg(feature = "sandbox-test")]
    pub fn probe(&self, probe: Probe) -> Result<u64, Failure> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner.probe(pool::Holder::Shared, probe)
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = probe;
            Err(Failure::Unavailable(Unavailable::Unsupported))
        }
    }
}

/// A worker of a [`Pool`] for the merges of one caller alone, taken at its first merge that
/// needs a grammar, and retired when the lease is dropped: see the [module
/// documentation](self#leases).
pub struct Lease {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    inner: pool::Leased,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease").finish_non_exhaustive()
    }
}

impl Lease {
    /// Merges `ours` and `theirs`, two versions of `base`, as source files of the language
    /// that `path` names, in the lease's worker: the same answers as
    /// [`Pool::merge_path`].
    pub fn merge_path(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Answer {
        merge_path_with(path, base, ours, theirs, |language, limits| {
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            {
                self.inner.merge(language, limits, base, ours, theirs)
            }
            #[cfg(not(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )))]
            {
                let _ = (language, limits);
                Answer::Failed(Failure::Unavailable(Unavailable::Unsupported))
            }
        })
    }

    /// Sends a request that tests the sandbox to the lease's worker: its answer, or how it
    /// failed. Only in builds with the feature `sandbox-test`.
    ///
    /// # Errors
    ///
    /// How the worker failed.
    #[cfg(feature = "sandbox-test")]
    pub fn probe(&self, probe: Probe) -> Result<u64, Failure> {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            self.inner.probe(probe)
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = probe;
            Err(Failure::Unavailable(Unavailable::Unsupported))
        }
    }
}

/// The syntax-tree step of a merge ladder, in the lease's worker, as [`Pool`] is.
impl urd_text::SyntaxMerge for Lease {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        match self.merge_path(path, base, ours, theirs) {
            Answer::Clean(merged) => Some(merged),
            Answer::Conflicts | Answer::NotHandled(_) | Answer::Failed(_) => None,
        }
    }
}

/// The merge of the file at `path`, as [`crate::merge_path`] merges it, with `one` merging
/// as one language within limits.
fn merge_path_with(
    path: &str,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    one: impl FnMut(Language, &Limits) -> Answer,
) -> Answer {
    if let Some(merged) = crate::trivial(base, ours, theirs) {
        return answer_of(merged);
    }
    crate::by_path(path, one, |answer| match answer {
        Answer::NotHandled(why) => Some(*why),
        _ => None,
    })
    .unwrap_or_else(Answer::NotHandled)
}

fn answer_of(merged: crate::Merged) -> Answer {
    match merged {
        crate::Merged::Clean(merged) => Answer::Clean(merged),
        crate::Merged::Conflicts(_) => Answer::Conflicts,
        crate::Merged::NotHandled(why) => Answer::NotHandled(why),
    }
}

/// The syntax-tree step of a merge ladder, in workers: a clean merge settles the file;
/// conflicts, a merge not handled, and a worker that fails settle nothing, and the ladder
/// goes on with the conflicts by lines.
impl urd_text::SyntaxMerge for Pool {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        match self.merge_path(path, base, ours, theirs) {
            Answer::Clean(merged) => Some(merged),
            Answer::Conflicts | Answer::NotHandled(_) | Answer::Failed(_) => None,
        }
    }
}
