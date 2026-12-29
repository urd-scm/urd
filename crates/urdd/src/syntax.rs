//! The merge by syntax trees of the files the server merges, in sandboxed workers.
//!
//! The files a server merges come from anyone who can push. The grammars that parse them
//! are C: so the server never parses one in its own process, which holds every repository
//! of its folder. It parses them in workers of the program itself, started with a hidden
//! argument, that close every descriptor but their two pipes, limit their memory, and lock
//! themselves down with a seccomp filter that kills them at any system call but reading
//! their requests, writing their answers, managing their memory and ending (see
//! [`urd_syntax::sandbox`]). There is no merge in the server's process to fall back to:
//! where workers can't run, the server's merges go without the syntax step.
//!
//! The server's lands merge by syntax trees through a [`Merger`]: each land that merges
//! files takes a lease of the pool, whose worker serves that land alone and is retired once
//! the land's files are merged, so that a worker a crafted file took over never sees the
//! files of another land, of any repository. The pool keeps spares started ahead
//! (`land.spares` of the configuration), each fresh, so that a land does not wait for a
//! worker to start; a worker that dies, takes longer than its time or answers garbage
//! leaves its file to the merge by lines, and a conflict if that does not settle it, never a
//! failed land. The program calls [`run_worker_if_asked`] first thing in `main`, so that it
//! serves as its own worker.
//!
//! Built on Linux, where the sandbox is; on x86-64 and 64-bit Arm only.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use urd_engine::{LandMerger, SyntaxFuture, SyntaxMerge};
use urd_syntax::sandbox::{Config, Pool, Stats, Unavailable};

/// How many workers a server keeps at most, by default: as many as its processors, up to
/// four.
pub fn default_workers() -> usize {
    Config::default().workers
}

/// How long a worker may take for one file, by default, past which it is killed and the
/// file is a conflict: two seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// The workers of the server's merges by syntax trees: at most `workers` at once, `spares`
/// of them started ahead for the leases of lands, each file at most `timeout`, each running
/// `program` (the server's own if `None`). None is started until a land takes a lease, or
/// [`Pool::prepare`] starts the spares.
///
/// # Errors
///
/// Why there can be none: the sandbox is not built for this system or processor. That a
/// worker can't start or lock itself down (a kernel without seccomp) is known at the first
/// start; the pool says it in the log once.
pub fn workers(
    workers: usize,
    timeout: Duration,
    spares: usize,
    program: Option<PathBuf>,
) -> Result<Pool, Unavailable> {
    Pool::new(Config {
        workers,
        timeout,
        program,
        spares,
    })
}

/// The syntax-tree step of the merges of the server's lands: a lease of a worker of the
/// pool for each land, which the engine drops once the land's files are merged. Where no
/// worker can run, the lands merge without the step.
pub struct Merger {
    /// The workers, or why there are none.
    workers: Result<Pool, String>,
}

impl std::fmt::Debug for Merger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merger")
            .field("off", &self.off())
            .finish_non_exhaustive()
    }
}

impl Merger {
    /// The merger of the lands with `workers`, or without the syntax step, said once in the
    /// log, where there can be none.
    pub fn new(workers: Result<Pool, Unavailable>) -> Self {
        if let Err(why) = &workers {
            tracing::warn!(%why, "lands merge without the syntax step");
        }
        Self {
            workers: workers.map_err(|why| why.to_string()),
        }
    }

    /// The merger of lands without the syntax step, for the reason `why`: a server that
    /// was not given workers.
    pub fn without(why: &str) -> Self {
        Self {
            workers: Err(why.to_owned()),
        }
    }

    /// Starts the spares of the pool, and waits until they are ready or none can start: a
    /// server calls it once, at its start, on a thread that may block.
    pub fn prepare(&self) {
        if let Ok(pool) = &self.workers {
            pool.prepare();
        }
    }

    /// Why the lands merge without the syntax step, if they do: known once a worker
    /// started or failed to.
    pub fn off(&self) -> Option<String> {
        match &self.workers {
            Ok(pool) => pool.unavailable().map(|why| why.to_string()),
            Err(why) => Some(why.clone()),
        }
    }

    /// What the pool did since the server started, if there is one.
    pub fn stats(&self) -> Option<Stats> {
        self.workers.as_ref().ok().map(Pool::stats)
    }
}

impl LandMerger for Merger {
    fn syntax(&self) -> SyntaxFuture {
        let lease = match &self.workers {
            Ok(pool) if pool.unavailable().is_none() => {
                Some(Arc::new(pool.checkout()) as Arc<dyn SyntaxMerge>)
            }
            _ => None,
        };
        Box::pin(std::future::ready(lease))
    }
}

/// Makes this process a syntax worker, and never returns, if its first argument asks for
/// one; else returns at once.
pub fn run_worker_if_asked() {
    urd_syntax::sandbox::run_worker_if_asked();
}
