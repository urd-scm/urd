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
//! Nothing merges by syntax trees yet: [`workers`] makes the pool that the server's merges
//! will use, off until they do. The program calls [`run_worker_if_asked`] first thing in
//! `main`, so that it serves as its own worker.
//!
//! Built on Linux, where the sandbox is; on x86-64 and 64-bit Arm only.

use std::time::Duration;

use urd_syntax::sandbox::{Config, Pool, Unavailable};

/// How many workers a server keeps at most, by default: as many as its processors, up to
/// four.
pub fn default_workers() -> usize {
    Config::default().workers
}

/// How long a worker may take for one file, by default, past which it is killed and the
/// file is a conflict: two seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// The workers of the server's merges by syntax trees: at most `workers` at once, each file
/// at most `timeout`. None is started until a merge needs one.
///
/// # Errors
///
/// Why there can be none: the sandbox is not built for this system or processor. That a
/// worker can't start or lock itself down (a kernel without seccomp) is known at the first
/// merge, or with [`Pool::check`]; the pool says it in the log once.
pub fn workers(workers: usize, timeout: Duration) -> Result<Pool, Unavailable> {
    Pool::new(Config {
        workers,
        timeout,
        program: None,
        spares: 0,
    })
}

/// Makes this process a syntax worker, and never returns, if its first argument asks for
/// one; else returns at once.
pub fn run_worker_if_asked() {
    urd_syntax::sandbox::run_worker_if_asked();
}
