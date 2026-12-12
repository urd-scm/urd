//! The import of a history from git or from a `fast-import` stream, and its export as a
//! stream.
//!
//! An import reads every commit, tree and blob of a git repository once, parents before
//! children, and records each commit as a changeset of Urd, so that the history comes over
//! whole and can be checked id for id. It streams: what it holds at any time does not grow
//! with the history, so a repository of millions of commits imports on an ordinary machine.
//!
//! The pipeline, stage by stage:
//!
//! 1. **Reading** the repository: its references, its objects by id, and its commits
//!    parents first: [`source`].
//! 2. **Naming** its branches and tags as refs and tags of Urd: [`names`].
//! 3. **Converting** each commit: the changes of its tree against its first parent's, read
//!    only where the two trees differ, and the changeset they make: [`changes`],
//!    [`convert`], under a [`config`].
//! 4. **Uploading** the contents a changeset needs and the store does not have yet, each
//!    checked against the git blob id its tree names.
//! 5. **Recording** the changesets, parents first, each verified by its tree's id, and the
//!    map from each commit to its changeset, so that an import interrupted anywhere resumes
//!    where it stopped.
//! 6. **Moving the references** last, once everything they reach is recorded.
//!
//! Several readers work at once in the first stages, each on a thread of its own: reading
//! and hashing objects is where an import spends its time.
//!
//! # The import
//!
//! [`pipeline::import`] runs the stages together, over the interface of a repository of
//! Urd ([`RepoApi`](urd_engine::RepoApi)), as the one thing a user runs: the walk, the
//! readers, the contents, the conversion and the finish of each batch run at the same time,
//! joined by bounded queues, and a batch is made durable by a barrier the caller gives
//! before the next is put. The rules of an import hold by the order of its writes:
//! contents, then changesets, then the map, then the references, each naming only what is
//! durable; a commit mapped is never converted again; a commit is mapped only once its
//! changeset gives its tree's id; and the same source and configuration give the same ids.
//! It answers a [report](pipeline::Report) of what it did with each commit and each
//! reference, and of the time and bytes of each stage.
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
//! # What a commit becomes
//!
//! A commit becomes one changeset, and the conversion is a function: the same commit, with
//! the same parents' changesets and the same [configuration](config::Config), gives the same
//! changeset, so the same id, whenever and wherever it runs. That is what lets an import
//! resume, and a second import of a history change nothing.
//!
//! It loses nothing. The changeset's own fields hold what Urd means by a commit: its
//! parents, its author and committer, its times, its message, its file changes against the
//! first parent. What git's commit says beyond that is kept in the changeset's `extra`:
//! always the commit's id, and when needed the headers after the committer (a signature, an
//! encoding), a person's line or a message whose bytes the fields can't give back, the
//! entries of git's tree that Urd's tree does not hold (submodules, empty directories, names
//! Urd can't hold), and the modes git wrote otherwise. So [`convert::git_commit`] writes the
//! commit back from the changeset, byte for byte, with the same id; and git's tree can be
//! computed again from Urd's tree and what is kept outside it, with the same id too.
//!
//! [`changes`] gives the changes of a tree: it walks the two trees at once and opens only
//! the directories whose ids differ, so a commit that changes one file reads one tree per
//! level on each side, never a blob. [`convert`] makes the changeset from them, streaming
//! the file changes into a sharded list as they come, so that a first commit of a hundred
//! thousand files holds no more than a few trees and a few nodes at once.
//!
//! What can't be made exact (a name that is not UTF-8, a tree git itself calls broken, a time
//! out of Urd's range) fails the conversion by default, naming the commit; the configuration
//! may keep going instead, and each case then says what it becomes.
//!
//! # Checking an import again
//!
//! [`verify`] asks again, later, what the import asked of each commit as it recorded it:
//! whether the changeset the map names for a commit gives git's id of the commit's tree.
//!
//! # Any other system
//!
//! [`stream`] imports a `fast-import` stream, the format every version control system can
//! write (Subversion, Mercurial, Perforce, CVS and the others through their exporters, and
//! git through `git fast-export`): in the same stages and with the same rules, its commits
//! made changesets as the commits of git are, its `original-oid`s mapped, its marks carried
//! to the next stream.
//!
//! # The way out
//!
//! [`export`] writes a history back out, as the stream that `git fast-import` and every
//! other system reads, and says before it writes which commits imported from git won't
//! come back with the ids they had, and why: what the stream can't carry of them.
//!
//! The formats of git's objects are known by the crate `urd-git`; this crate gives them a
//! meaning for Urd and leaves the store of changesets to the engine.

pub mod changes;
pub mod config;
pub mod convert;
pub mod error;
pub mod export;
pub mod git;
pub mod memory;
pub mod names;
mod peel;
pub mod pipeline;
mod process;
pub mod source;
pub mod stream;
pub mod verify;
