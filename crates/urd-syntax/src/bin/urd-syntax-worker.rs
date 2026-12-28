//! A syntax worker and nothing else, for the tests of the sandbox: the program a test's
//! pool starts, as `urd` and `urdd` start themselves.

fn main() {
    urd_syntax::sandbox::run_worker_if_asked();
    eprintln!(
        "urd-syntax-worker: a worker of the tests of the sandbox, started by a pool with `{}`",
        urd_syntax::sandbox::WORKER_ARG
    );
    std::process::exit(2);
}
