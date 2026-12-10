//! The import of a history from git.
//!
//! An import reads every commit, tree and blob of a git repository once, parents before
//! children, and records each commit as a changeset of Urd, so that the history comes over
//! whole and can be checked id for id. It streams: what it holds at any time does not grow
//! with the history, so a repository of millions of commits imports on an ordinary machine.
//!
//! The pipeline, stage by stage:
//!
//! 1. **Reading** the repository: its references, its objects by id, and its commits
//!    parents first. This crate holds this stage today: [`source`].
//! 2. **Converting** each commit: the changes of its tree against its first parent's, read
//!    only where the two trees differ, and the changeset they make.
//! 3. **Uploading** the contents a changeset needs and the store does not have yet.
//! 4. **Recording** the changesets, parents first, and the map from each commit to its
//!    changeset, so that an import interrupted anywhere resumes where it stopped.
//! 5. **Moving the references** last, once everything they reach is recorded.
//!
//! Several readers work at once in the first stages, each on a thread of its own: reading
//! and hashing objects is where an import spends its time.
//!
//! # What reads a repository
//!
//! [`source::Repository`] is a repository of git as the import sees it, read-only. It has
//! two implementations:
//!
//! - [`git::GitRepository`] asks `git` itself, so that every layout of repository git can
//!   make is read the way git reads it (packs, alternates, reference tables, partial
//!   clones). Each object it reads is hashed again and compared with the id asked for: a
//!   broken repository fails the import, it never imports quietly.
//! - [`memory::MemoryRepository`] holds a repository in memory and answers as the first
//!   does on the same objects and references, so that the later stages are tested without
//!   a disk or a process.
//!
//! The formats of git's objects are known by the crate `urd-git`; this crate gives them a
//! meaning for Urd and leaves the store of changesets to the engine.

pub mod changes;
pub mod config;
pub mod convert;
pub mod error;
pub mod git;
pub mod memory;
mod peel;
mod process;
pub mod source;
