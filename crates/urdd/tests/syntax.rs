//! The program `urdd` serves as its own worker of the merge by syntax trees: started with
//! the worker's argument, it locks itself down and merges, before it parses its arguments.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#![allow(clippy::unwrap_used, reason = "a test, which panics on a failure")]

use std::path::PathBuf;
use std::time::Duration;

use urd_syntax::sandbox::{Answer, Config, Pool};

#[test]
fn urdd_started_as_a_worker_merges_in_its_sandbox() {
    let pool = Pool::new(Config {
        workers: 1,
        timeout: Duration::from_secs(10),
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_urdd"))),
        spares: 0,
    })
    .unwrap();
    assert_eq!(pool.check(), Ok(()));
    let base = b"fn one() {}\n";
    let ours = b"fn one() {}\nfn two() {}\n";
    let theirs = b"fn one() {}\nfn three() {}\n";
    assert_eq!(
        pool.merge_path("src/lib.rs", base, ours, theirs),
        Answer::Clean(b"fn one() {}\nfn two() {}\nfn three() {}\n".to_vec())
    );
    assert_eq!(pool.stats().started, 1);
    // The server's own pool starts none until a merge needs one.
    let server = urdd::syntax::workers(
        urdd::syntax::default_workers(),
        urdd::syntax::DEFAULT_TIMEOUT,
    )
    .unwrap();
    assert_eq!(server.stats().started, 0);
}
