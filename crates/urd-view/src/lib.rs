//! Readable views of a repository, through its interface ([`RepoApi`](urd_engine::RepoApi)):
//! what a person names, and what a person reads.
//!
//! The command line and a server both show a repository to someone who reads it, and both
//! go through the same interface, local or remote. What they show is computed here, once,
//! so that `urd diff` on a terminal and a forge's page of the same changeset agree:
//!
//! - [`revision`]: the grammar of revisions, how a person names a changeset (`main~2`,
//!   `1a2b3c4d`, `git#1a2b3c4`);
//! - [`resolve`]: what a revision names in a repository, or why it names nothing, or more
//!   than one thing;
//! - [`changeset`]: a changeset decoded, with how many files it changes;
//! - [`history`]: a page of history, decoded, optionally only the changesets that change a
//!   path;
//! - [`diff`]: the files that differ between two changesets, and the hunks of each, with
//!   the line diff of `urd-text`.
//!
//! What this crate leaves to its callers is how they say it: the text of a failure and its
//! hint, a patch for `git apply`, a document, a message of a protocol. Its values are plain
//! and complete, so each caller writes them its own way without asking the repository
//! again.

pub mod changeset;
pub mod diff;
pub mod history;
mod paths;
pub mod resolve;
pub mod revision;
