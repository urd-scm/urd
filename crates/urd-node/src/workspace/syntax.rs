//! The syntax-tree merge of the moves of the virtual working copies: step 4 of the ladder
//! of `urd-text`, by `urd-syntax`, with every language it builds, in sandboxed workers.
//!
//! The files a move merges come from the server, written by anyone: the grammars, which
//! are C, parse them in worker processes that can do nothing but compute (see
//! [`urd_syntax::sandbox`]), never in the daemon. Where no worker can run (the sandbox is
//! not built for the system or processor, the kernel refuses the filter, the program is
//! not one that serves as a worker), the moves go without the syntax step: their conflicts
//! are left to the lines, and no file is said to be settled by syntax. The daemon says why
//! in its log, and `urd node status` says it too.

use std::path::PathBuf;

use urd_syntax::sandbox::{Config, Pool};

/// The workers of the daemon's moves, which run `program` (the running program if
/// `None`), started as merges need them; or why there can be none, which the daemon logs.
///
/// A file in a language `urd-syntax` does not know, one a grammar can't parse, one past its
/// limits (larger than 4 MiB, a merge that needs too much work or more than two seconds:
/// see [`urd_syntax::Limits`]), one its merge leaves with conflicts, and one whose worker
/// fails settle nothing here: the ladder goes on with the conflicts by lines. The move runs
/// it outside its lock, as it does a formatter (see `urd_vfs::Merging`).
pub(crate) fn workers(program: Option<PathBuf>) -> Result<Pool, String> {
    Pool::new(Config {
        program,
        ..Config::default()
    })
    .map_err(|why| {
        tracing::warn!(%why, "the moves merge without the syntax step");
        why.to_string()
    })
}

/// Why the moves go without the syntax step of `workers`, if they do: known once a worker
/// was ready or failed for good, else a worker is started to know.
pub(crate) fn off(workers: &Result<Pool, String>) -> Option<String> {
    match workers {
        Ok(pool) => pool.check().err().map(|why| why.to_string()),
        Err(why) => Some(why.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use urd_text::SyntaxMerge;

    use super::{off, workers};

    const BASE: &str = "fn one() -> u32 {\n    1\n}\n";
    const OURS: &str = "fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n";
    const THEIRS: &str = "fn one() -> u32 {\n    1\n}\n\nfn three() -> u32 {\n    3\n}\n";

    #[test]
    fn without_a_worker_the_syntax_step_settles_nothing_and_says_why() {
        let missing = workers(Some(PathBuf::from("/nonexistent/urd")));
        if let Ok(pool) = &missing {
            let merged = SyntaxMerge::merge(
                pool,
                "src/lib.rs",
                BASE.as_bytes(),
                OURS.as_bytes(),
                THEIRS.as_bytes(),
            );
            assert_eq!(merged, None);
        }
        let why = off(&missing).unwrap();
        assert!(
            why.contains("can't run") || why.contains("built on Linux only"),
            "{why}"
        );
        // The test program is no worker: it doesn't answer as one.
        let why = off(&workers(None)).unwrap();
        assert!(
            why.contains("did not answer as a worker") || why.contains("built on Linux only"),
            "{why}"
        );
    }
}
