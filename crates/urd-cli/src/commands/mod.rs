//! The commands: one module each, with its function and its answer.
//!
//! The commands that read a repository share how they bound a listing: for a program, at
//! most `--limit` items ([`DEFAULT_LIMIT`] if absent, cut to [`MAX_LIMIT`]); for a person,
//! everything, or `--limit` items when given, asked of the engine [`PERSON_PAGE`] at a
//! time.

pub mod amend;
pub mod apply;
pub mod attach;
pub mod attest;
pub mod cat;
pub mod clone;
pub mod commit;
pub mod commit_files;
pub mod diff;
pub mod export;
pub mod export_git;
pub mod help;
pub mod import;
pub mod import_stream;
pub mod init;
pub mod key;
pub mod land;
pub mod log;
pub mod login;
pub mod ls;
pub mod node;
pub mod promote;
pub mod publish;
pub mod redirect;
pub mod ref_rules;
pub mod refs;
pub mod region;
pub mod remote;
pub mod resolve;
pub mod show;
pub mod status;
pub mod switch;
pub mod sync;
pub mod tags;
pub mod undo;
pub mod unmount;
pub mod verify;
pub mod version;
pub mod ws;

/// How many items a listing for a program gives when `--limit` is absent.
pub const DEFAULT_LIMIT: usize = 100;

/// The most items a listing for a program gives, whatever `--limit` says: a larger limit is
/// cut to it.
pub const MAX_LIMIT: usize = 1000;

/// How many items a command asks the engine for at a time when it writes for a person.
pub const PERSON_PAGE: usize = 100;

/// The bound of a listing for a program whose `--limit` is `limit`.
pub(crate) fn document_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// How many items to ask for next, for a person who wants `left` more (`None`: all).
pub(crate) fn person_page(left: Option<usize>) -> usize {
    left.map_or(PERSON_PAGE, |left| left.clamp(1, PERSON_PAGE))
}
