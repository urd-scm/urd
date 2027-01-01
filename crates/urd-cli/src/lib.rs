//! The `urd` command: how a command line becomes an answer.
//!
//! The binary `urd` gathers what its process was given into a [`Call`], and hands it to
//! [`run`], which does everything else. The library never reads the process itself: not
//! its arguments, its variables or its working directory, not the real clock, not the
//! standard streams; and it reaches the disk only through an [`Env`]. So a test runs any
//! command in process, on the simulated disk or on a real one, and looks at its exit code
//! and at what it wrote.
//!
//! This crate holds what every command shares: how a line is read, how an answer is
//! printed, what a failure is and how the process exits, where the repository is, and
//! what the configuration says. The commands themselves are thin: the work is the
//! engine's and the working copy's, in other crates.
//!
//! # A command
//!
//! A command is three things:
//!
//! 1. **Its arguments**: a variant of [`cli::Command`], which `clap` parses. The definition
//!    is the one source of the parser, of the help, and of the tree that
//!    `urd help --json` gives, so the three never disagree.
//! 2. **Its function**: `async fn run<E: Env>(args, &mut Context<E>) -> Result<A, Failure>`,
//!    in a module of [`commands`]. The [`Context`] gives what the command may use of its
//!    call: the environment, the working directory, the variables, and the repository,
//!    looked up when first asked for.
//! 3. **Its answer** `A`, which implements [`Answer`]: a [`Document`] (a `Serialize` and the
//!    name of its schema) for a program, and [`Answer::write_text`] for a person. One trait
//!    asks for both, so a command can't have one without the other.
//!
//! Such an answer is **built whole**: the command prints nothing as it goes, and [`run`]
//! prints its answer, or its failure, once it is done. That is the rule, and the right
//! choice for an answer whose size is bounded: a status, a commit, a file.
//!
//! A command whose answer for a person has no bound (a history, a patch, a listing) writes
//! it **in parts** instead, as it reads what it shows, so that only a page of it is in
//! memory and its reader sees it come. Such a command has two functions, one per output,
//! and the dispatch calls the one the call asks for, so it can't have one without the
//! other:
//!
//! - **for a program**, `async fn document<E: Env>(args, &mut Context<E>) -> Result<D,
//!   Failure>`, whose [`Document`] `D` is one page, bounded, that says where to go on;
//! - **for a person**, `async fn text<E: Env>(args, &mut Context<E>, &mut Parts<'_>) ->
//!   Result<(), Stop>`, which writes its answer in [`Parts`], a page at a time. A reader
//!   that goes away ends it quietly wherever that happens ([`Stop::Gone`], exit code 0). A
//!   failure after some parts leaves them written, and follows them on standard error with
//!   its exit code ([`Stop::Failed`]).
//!
//! Either way a command is never interactive: no question, no pager, no editor, whatever
//! the terminal. To add one: its variant in [`cli::Command`], its module in [`commands`],
//! its arm in the dispatch of [`run`], and a test that freezes its document.
//!
//! # The two outputs
//!
//! - **For a program**, with `--json`: exactly one JSON document on standard output, on one
//!   line, ended by a newline, whatever happens: the answer, or the failure. Nothing else
//!   is ever written there. The first key is `"schema"`, `"urd.<name>.v1"`; the others come
//!   in the order the code declares them; ids are lowercase hex strings; sizes and counts
//!   are numbers. A schema is a contract: adding a key keeps `v1`, but removing or renaming
//!   one, or changing what a value means, needs `v2`. Each schema is frozen by a test that
//!   compares whole documents. `--json` counts even on a line that does not parse: it is
//!   looked for among the arguments before any `--`.
//! - **For a person**, without `--json`: text on standard output, written to be read, and
//!   free to change. No colour. A listing is whole unless `--limit` bounds it, and is
//!   written as it is read.
//! - **Standard error** is for a person, in both modes: warnings, one line each after
//!   `warning: `, and failures.
//! - **A closed pipe is not an error**: when standard output fails because its reader went
//!   away (`urd log | head`), the command stops quietly, with exit code 0.
//!
//! A listing for a program is bounded: `--limit N` items, 100 if absent, cut to 1,000; 0 is
//! a usage failure. Its document says where to go on: `more`, and the last path as
//! `--after` of the next call, for a listing in the order of paths; `rest`, a range of
//! history, for `urd log`. The next call is an ordinary call: nothing is kept between two.
//!
//! # Failures and exit codes
//!
//! A command that can't do what it was asked returns a [`Failure`]: a stable [`Code`], a
//! message of one line for a person, maybe a hint of what to do about it, and [`Details`]
//! that a program can act on. On standard error it reads `urd: <message>`, then
//! `hint: <hint>`; with `--json`, standard output also gets the document
//!
//! ```json
//! {"schema":"urd.error.v1","code":"usage","exit":1,"message":"...","hint":"...","details":{...}}
//! ```
//!
//! The exit code tells a script what kind of outcome it was:
//!
//! | Exit | Meaning |
//! |---|---|
//! | 0 | done |
//! | 1 | failed |
//! | 2 | a conflict that the user must resolve |
//! | 3 | refused by a rule of the repository |
//! | 4 | worth trying again as it is: the repository was in use, or something was overloaded |
//!
//! Each code has one exit code. A test checks this table against [`Code`]:
//!
//! | Code | Exit | When |
//! |---|---|---|
//! | `usage` | 1 | the command line does not parse |
//! | `not-a-repository` | 1 | no repository where one was looked for |
//! | `invalid-config` | 1 | a file of configuration is not valid TOML, gives a known key a value of the wrong type, or is larger than 1 MiB |
//! | `no-identity` | 1 | a command records who made a change, and the name or the email is missing |
//! | `invalid-revision` | 1 | a revision does not follow the grammar of revisions |
//! | `unknown-revision` | 1 | a revision names no changeset: `@` without history, digits that start no id, a name of no ref or tag, an id of no commit of the source, or `~N` past the root |
//! | `ambiguous-revision` | 1 | the digits of a revision start the ids of several changesets or commits, or it names a ref and a tag, or a name and an id |
//! | `no-such-path` | 1 | the tree of a changeset has nothing at the path asked for |
//! | `not-a-file` | 1 | the path asked for is a directory, where a file is needed |
//! | `io` | 1 | the system failed to read or write something |
//! | `incomplete-repository` | 1 | the repository's making did not finish: `urd init` run again finishes it |
//! | `already-a-repository` | 1 | `init` where a whole repository is |
//! | `in-use` | 4 | another command held the repository's lock for the whole wait, 5 seconds (up to twice that for a command that only reads and finds the repository left by a crash) |
//! | `unknown-format` | 1 | a later version made the repository |
//! | `damaged-repository` | 1 | the repository holds something wrong, or lacks a part it must have |
//! | `empty-message` | 1 | a commit was given a message with nothing in it |
//! | `problems` | 1 | the working copy holds what can't be tracked, so a commit can't record it |
//! | `nothing-to-commit` | 1 | no file differs from the head; for `urd commit --amend`, no file differs and no message is given |
//! | `changed-during-read` | 4 | a file changed while a command read it: run the command again |
//! | `workspace-moved` | 2 | another command moved the workspace while a commit ran |
//! | `rejected` | 3 | the repository refused what a command sent it: a changeset that breaks its rules, a region over a folder with files in history, an attestation with a note too long or the revocation of one that is not there, a land that breaks a rule of lands (a merge or a snapshot in the stack, a changeset landed already, a file or a stack too large), an attachment of more than 4 MiB, of a subject that holds 64, or of a name no attachment has or several kinds hold without `--kind`, a version of an attachment no set made or one redacted |
//! | `not-a-git-repository` | 1 | the path given as a repository of git is none, or not its top |
//! | `git-failed` | 1 | git could not be run, is too old, refuses the repository or can't read it whole, or failed while reading it |
//! | `other-configuration` | 3 | the source of an import was imported with another configuration: nothing was written |
//! | `no-such-reference` | 1 | a branch or a tag named with `--ref` or `--tag`, or the ref `urd sync --onto`, `urd land --onto`, `urd ws new --onto` or `urd ws set-onto` names, is not there |
//! | `unknown-source` | 1 | nothing was imported from the source named |
//! | `import-failed` | 1 | a commit or a tag of the history can't be imported as it is; what was imported before it stays |
//! | `not-verified` | 1 | a commit checked again does not give its tree: the mismatches are listed |
//! | `not-exact` | 1 | `urd export --exact` found what would come back with another id: nothing was written |
//! | `export-failed` | 1 | a changeset can't be written in the stream of an export, or to a repository of git: a tree written is not its changeset's, or a reference set is moved before it is read again |
//! | `stream-refused` | 1 | a stream says what an import can't take: its line and command are named; what was imported before its batch stays |
//! | `invalid-marks` | 1 | a file given to `--import-marks` does not read as marks: its line is named |
//! | `invalid-url` | 1 | a URL can't name a repository on a server: not `http` or `https`, no host, no repository's name; or plain `http` to a host off the loopback, unless `URD_INSECURE_PLAIN` is set |
//! | `unknown-remote` | 1 | a remote named is not one the repository's configuration gives; or none is named, and the repository has no remote, or several |
//! | `remote-exists` | 1 | `urd remote add` of a name given already |
//! | `invalid-token` | 1 | `urd login --token` found no token on standard input, or text that does not read as one |
//! | `cannot-sign` | 1 | `urd login`, `urd key add` or `urd key remove` found no SSH key that signs in, only keys of other types than Ed25519 and ECDSA P-256, no `ssh-keygen`, or `ssh-keygen` could not sign: a passphrase not given, a key the agent does not hold, a security key not touched |
//! | `unreachable` | 4 | the server could not be reached, the connection broke during a call, or no answer came in time |
//! | `unauthenticated` | 1 | the server takes no call without a good token, and the command had none: none kept for the server, or one expired, revoked or of another server; with none, a server answers reads of its public repositories alone |
//! | `denied` | 3 | the token is good, and does not allow the call: a write with a token that reads, a change of the regions without a token that administers the repository, a read of a region by a user who is not of its readers, a write by one not of its writers, the revocation of another's attestation without a token that administers the repository, a write of another's workspace (a commit, `urd undo`, `urd ws delete`, `urd ws set-onto`) or of an attachment of it, or of the repository or a redaction, without a token that administers it |
//! | `server-failed` | 1 | the server has no repository of the URL's name, or none the token reads, which it answers alike; refused the call for a reason of its own, or gave an answer the command can't read |
//! | `already-remote` | 1 | `urd publish` in a repository that has a server already |
//! | `not-remote` | 1 | `urd sync` or `urd region` in a repository without a server |
//! | `not-published` | 1 | the check that ends `urd publish` found a ref whose head or tree differ on the server: the repository stays local |
//! | `uncommitted-changes` | 1 | `urd sync`, `urd switch`, `urd undo`, `urd restore` or `urd land` of a working copy that holds changes, or `urd revert`, `urd graft` or `urd commit-files` on the workspace it follows: commit them first; `urd unmount` of one without `--discard` |
//! | `diverged` | 2 | `urd sync` where the working copy and the ref it follows went separate ways, neither ahead of the other |
//! | `not-empty` | 1 | `urd clone` into a directory that holds files |
//! | `no-such-workspace` | 1 | a workspace named is not there, or the one the working copy follows is gone |
//! | `workspace-exists` | 1 | `urd ws new` of a name a workspace has, or `urd ws undelete` of one |
//! | `workspace-dropped` | 1 | a call on a workspace that was deleted, or dropped at its expiry: `urd ws undelete` brings it back while the trash holds it, and is refused after |
//! | `not-forward` | 3 | `urd promote` to a changeset that does not descend from the ref's head |
//! | `ref-moved` | 2 | another moved the ref while `urd promote` ran: the ref is named as it is |
//! | `no-such-version` | 1 | `urd restore` of a version the log of the workspace does not hold |
//! | `nothing-to-undo` | 1 | `urd undo` of a workspace whose log holds nothing before its making |
//! | `not-a-workspace` | 1 | `urd undo`, `urd restore`, `urd land`, `urd revert`, `urd graft` or `urd commit-files` without `--workspace` in a working copy that follows a ref |
//! | `followed` | 1 | `urd ws delete` of the workspace the working copy follows |
//! | `no-such-region` | 1 | `urd region show` or `urd region remove` of a region the repository does not have |
//! | `changed-during-call` | 4 | the repository changed under a call each time it was tried, as when a region is set while changesets are made known: nothing was written, and the command run again goes through |
//! | `regions-changed` | 2 | a commit made for the regions the working copy knew, which changed on the server since: nothing was committed, and the working copy follows them for the commit run again |
//! | `virtual-working-copy` | 1 | a command that does not run yet in a virtual working copy, one the machine's daemon mounts: there, `urd status`, `urd diff`, `urd commit`, `urd resolve`, `urd sync`, `urd switch`, `urd land` and `urd unmount` do |
//! | `no-daemon` | 1 | `urd clone` of a virtual working copy, or `urd unmount`, with no daemon of the machine running to mount it, or the daemon turned off |
//! | `not-mounted` | 1 | a command in a virtual working copy that is not mounted: its daemon does not run, has not mounted it again, could not, or keeps it no more; `urd unmount` of one its daemon could not mount, without `--discard`, as its changes can't be read |
//! | `redirect-refused` | 1 | `urd redirect add` of a path the working copy holds anything at, tracked or not, of `.urd`, or of a path inside or above a redirected one; `urd redirect remove` of a path that is not redirected |
//! | `conflict` | 2 | `urd land` of a stack that changed paths the ref changed since its base, or whose new names clash in case or are reserved by some systems: each path is named, with the changesets that landed and touched it; nothing landed |
//! | `merge-conflicts` | 2 | `urd revert` or `urd graft` where the head changed files the changeset changed, and the merge, by the rules that need no program, does not settle them: nothing changed, and the first 1,000 are named with why |
//! | `no-such-parent` | 1 | `urd revert` or `urd graft` with `--parent` past the parents of the changeset |
//! | `merge-needs-parent` | 1 | `urd graft` or `urd revert` of a merge without `--parent`, which names the parent its changes are taken against |
//! | `not-in-stack` | 1 | `urd commit --amend --into` of a changeset that is not in the workspace's stack: not below its head, or in the ref the stack lands onto |
//! | `rebase-conflict` | 2 | `urd commit --amend` lower in the stack, where a changeset above changed a file the amend changes and the merge does not settle it, or `--into` with changes to files that changesets above it changed: nothing changed, and each path is named with the changesets above that changed it |
//! | `conflicted` | 2 | `urd commit` or `urd commit --amend` of a change at a path the head holds a conflict at, or at a side file written for one, in a materialized or a virtual working copy: `urd resolve` settles it, in the changeset that holds it; nothing was sent |
//! | `conflicts-left` | 2 | `urd resolve` that left conflicts in the head: a file that still holds markers, side files still there, or paths not named; those it resolved are in the changesets amended |
//!
//! A panic is a bug, not a failure: nothing catches it.
//!
//! # Where the repository is
//!
//! A local repository is the directory `.urd` at the top of the working copy (see
//! [`repository`]). It is searched for from the working directory up to the root: the
//! first directory that holds an entry `.urd` which is a directory, or a link to one. An
//! entry `.urd` that is something else is passed over. `-R DIR`, or else the variable
//! `URD_REPOSITORY`, names the top of the working copy instead: there is no search then,
//! and `DIR/.urd` must be there. A relative `DIR` is taken from the working directory. A
//! variable set to the empty string counts as not set.
//!
//! Only a command that needs the repository looks for it, with
//! [`Context::repository`]. Finding it opens nothing. What `.urd` holds, and how a command
//! opens it, is in [`repo`]: a command that writes holds a repository open alone, and
//! commands that only read hold it together.
//!
//! # The commands
//!
//! - `urd init [DIR]` makes a repository whose working copy is `DIR`, or the working
//!   directory, anywhere, inside another working copy too; run again after a crash, it
//!   finishes it. In a git checkout the repository follows git's ignore rules, and git
//!   leaves `.urd` out (see [`commands::init`]).
//! - `urd status [--since TOKEN]` lists the files that differ from the head of the
//!   workspace, and what can't be tracked; it is computed whole, never paged (see
//!   [`commands::status`]). In a virtual working copy the daemon answers it, and `--since`
//!   gives only the files that changed since an earlier answer.
//! - `urd commit -m <MESSAGE>...` records every change of the working copy as a changeset,
//!   the new head (see [`commands::commit`]). With `--amend [--into REVISION]`, the
//!   repository folds them into the head, or a changeset lower in the workspace's stack, as
//!   a new version that keeps its change id, and rebases those above (see
//!   [`commands::amend`]).
//! - `urd log [REVISION]... [--exclude REVISION]...` shows the history, each changeset
//!   before its parents (see [`commands::log`]).
//! - `urd show [REVISION]` shows a changeset, and the patch of what it changed against its
//!   first parent; with `--versions`, the versions of its change (see [`commands::show`]).
//! - `urd diff [--from REVISION] [--to REVISION]` shows the patch of what differs between
//!   two changesets, or between one (`@` if absent) and the files on disk (see
//!   [`commands::diff`]). The patch is the format `git apply` reads, and a contract (see
//!   [`patch`]).
//! - `urd cat REVISION:PATH` prints the bytes of a file of a changeset (see
//!   [`commands::cat`]).
//! - `urd ls [REVISION[:PATH]] [--recursive]` lists a directory of a changeset (see
//!   [`commands::ls`]).
//! - `urd refs` lists the refs, each with its changeset (see [`commands::refs`]); `urd tags`
//!   the tags, with what an annotated one says (see [`commands::tags`]).
//! - `urd import git PATH` imports the branches and tags of a repository of git, and run
//!   again, what is new; a run stopped anywhere goes on from where it stopped (see
//!   [`commands::import`]).
//! - `urd import stream [FILE]` imports the history a `fast-import` stream holds, from git or
//!   any other system, read from `FILE` or standard input; given again, it writes nothing
//!   twice (see [`commands::import_stream`]).
//! - `urd import verify git PATH` checks each commit imported from it again, by its tree
//!   (see [`commands::verify`]).
//! - `urd export` writes refs and tags, and their history, as a stream that `git
//!   fast-import` reads, and reports first which commits won't come back with the ids they
//!   had (see [`commands::export`]).
//! - `urd export git PATH` writes them to a repository of git as git's own objects, every
//!   commit, tree, blob and tag of an imported history at the id it had (see
//!   [`commands::export_git`]).
//!
//! The commands that read write nothing to the store, which they open for reading only:
//! only `urd diff` against the disk saves the stat cache, as `urd status` does; and `urd
//! export`, `urd export git` and `urd import verify`, which need git's id of the tree of each
//! changeset, open it for writing to store that id where it was never derived (a changeset
//! made in Urd).
//! `urd import git` and `urd import stream` hold the repository alone for their whole run. Ids are
//! whole for a program and their first 12 digits for a person; paths are from the top for a
//! program, and from the working directory for a person, but in a patch, whose paths are
//! from the top. A path given to a command (`--after`, or after the `:` of a revision) is
//! from the top, whatever the working directory.
//!
//! # Configuration
//!
//! Two files of TOML, both optional (see [`config`]): the user's, then the repository's,
//! `.urd/config.toml`, which wins key by key. The user's file is the one the variable
//! `URD_CONFIG` names; else `$XDG_CONFIG_HOME/urd/config.toml` if that variable is an
//! absolute path, else `$HOME/.config/urd/config.toml`, on Linux and macOS alike; on
//! Windows, `%APPDATA%\urd\config.toml`. A file larger than 1 MiB is not valid.
//!
//! The keys are `user.name` and `user.email`, and the variables `URD_USER_NAME` and
//! `URD_USER_EMAIL` win over both files; and `ignore.git`, `true` for a status that follows
//! git's ignore rules too (`.gitignore` files, git's own exclusions and the user's global
//! file: see [`git`]), which `urd init` sets in a git checkout; and `checkout.links`, in the
//! repository's file only, `false` where the system makes no symbolic links in the working
//! copy, which a clone, a sync or a switch sets when the system refused them (see
//! [`materialize`]). A key that this version does not know is a warning, with the file, the
//! line and the key. The configuration is read
//! only by a command that needs it ([`Context::config`], [`Context::identity`],
//! [`Context::ignore_rules`]), and nothing is guessed from the system: no login name, no
//! host name.
//!
//! # The daemon of the machine
//!
//! `urd node` runs the daemon of the machine: one cache of objects for every working copy
//! and agent of its user, and the refs of the repositories they read, which their servers
//! push as they move. A command that reads a repository on a server finds the daemon in its
//! folder, the one `URD_NODE_DIR` names, else `urd/node` in the user's folder of caches, and
//! reads and fetches through it; it writes to the server. With `URD_NODE=off`, or without a
//! daemon, a command goes to the server; a daemon that fails a call leaves the rest of the
//! command to the server (see [`node`]).
//!
//! On Linux the daemon also mounts virtual working copies: `urd clone URL [DIR]` without
//! `--materialized` asks it to mount the repository at `DIR`, whose files it fetches as they
//! are read, into the one cache, and whose changes it keeps in its folder; it mounts them
//! again when it starts. In one, `urd status` and `urd diff` ask the daemon, `urd commit`
//! (`--amend` too) has it record the changes on the server, `urd sync` and `urd switch` have it move the
//! working copy with its changes, the conflicts the head holds shown as a materialized
//! working copy writes them, `urd resolve` has it settle them, `urd unmount` ends it, `urd redirect` serves paths of it,
//! as the output of a build, from folders of the daemon's on the local disk, and the other
//! commands that need a repository refuse with `virtual-working-copy` (see [`mounted`]).
//! Elsewhere, a clone is
//! `--materialized`. Under the mount, the folder holds `.urd/unmounted`, which names the
//! working copy: a command run there while it is not mounted finds it, and refuses with
//! `not-mounted`, rather than look for a working copy in the folders above; `urd init` too,
//! rather than make a repository under the mount. `urd redirect` works in one its daemon
//! keeps and could not mount, on the daemon's record of it.
//!
//! # Revisions
//!
//! A command that takes a changeset reads it in this grammar (see [`revision`]; `urd help
//! revisions` tells a person):
//!
//! ```text
//! revision  =  base { "~" [ count ] }
//! base      =  "@"                          ; the changeset of the working copy
//!           |  hex                          ; 4 to 64 hex digits: the start of a changeset's id
//!           |  name                         ; a ref, else a tag
//!           |  "ref#" name  |  "tag#" name  ; a ref only, a tag only
//!           |  source "#" id                ; a commit of an imported source, by its id there
//! count     =  a decimal number             ; absent: 1
//! at-path   =  revision ":" [ path ]        ; names separated by "/", from the top
//! ```
//!
//! `@` is the changeset the working copy is at: the head of the workspace `default`; `~N`
//! goes `N` first parents back, and several add up. A name is a ref's or a tag's
//! (lowercase); hex digits written in lowercase may be one too, in upper case they are an id
//! only. `git#1a2b3c4` is the changeset the commit of the source `git` whose id starts with
//! those digits became. A text that does not parse is the failure `invalid-revision`, which
//! says at which character, and what was expected there.
//!
//! What a revision names is asked of the repository (see [`resolve`]): `@` without history,
//! digits that start no id, a name that no ref or tag has, an id that no commit of the
//! source has, and `~N` past the first changeset of the line are `unknown-revision`, with
//! the reason; digits that start the ids of several changesets, or of several commits of a
//! source, are `ambiguous-revision`, with the first ten: never the first of them. So is a
//! name of both a ref and a tag, or hex digits that are a name and start an id: the failure
//! gives each form that names one alone (`ref#main`, `tag#main`).
//!
//! `urd log` and `urd show` give the refs and tags at each changeset they show, and the id
//! in git of the commit an imported one came from (see [`names`]).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use clap::error::ErrorKind;
use urd_env::Env;

pub mod access;
pub mod agent;
pub mod api;
pub mod changeset;
pub mod checkout;
pub mod cli;
pub mod commands;
pub mod config;
pub mod conflicts;
pub mod context;
pub mod failure;
pub mod follow;
pub mod git;
pub mod logins;
pub mod materialize;
pub mod mounted;
pub mod names;
pub mod node;
pub mod output;
pub mod patch;
pub mod progress;
pub mod remote;
pub mod repo;
pub mod repository;
pub mod resolve;
pub mod revision;
mod ssh;
#[cfg(test)]
mod testing;
pub mod tokens;
pub mod url;

pub use context::{Context, Stdin, System, Vars};
pub use failure::{Code, Details, Exit, Failure};
pub use output::{Answer, Document, Parts, Stop};

use cli::{
    Cli, Command, ExportArgs, ExportCommand, ImportCommand, KeyCommand, NodeCommand,
    RedirectCommand, RegionCommand, RemoteCommand, VerifyCommand, WsCommand,
};
use output::{Json, Reply};

/// What the process was given. The library reads nothing else of the process.
#[derive(Clone, Debug)]
pub struct Call {
    /// The arguments, without the program's name.
    pub args: Vec<OsString>,
    /// The working directory: an absolute path.
    pub cwd: PathBuf,
    /// The environment variables, as given.
    pub vars: BTreeMap<String, OsString>,
    /// Whether standard output is a terminal: `urd export` writes no stream to one. No
    /// colour, and never a pager.
    pub stdout_is_terminal: bool,
    /// Whether standard error is a terminal: `urd import` shows its progress there only
    /// then.
    pub stderr_is_terminal: bool,
    /// Tells the offset of the local time zone from UTC now, in minutes, east positive;
    /// `None` if it can't tell it. Only a commit calls it, to record the offset with its
    /// time: looking the zone up is a large part of the start of the program.
    pub utc_offset: fn() -> Option<i16>,
    /// Standard input: only `urd import stream` reads it, given no file.
    pub stdin: Stdin,
}

/// Runs one command: writes its answer to `out`, and what is for a person's eyes only to
/// `err`, and returns the exit code.
///
/// Writing to `err` may fail: that is ignored, as there is nowhere left to tell.
pub async fn run<E: Env>(
    env: E,
    call: Call,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Exit {
    let parsed = cli::parse(&call.args);
    let json = match &parsed {
        Ok(line) => line.json,
        Err(_) => cli::json_requested(&call.args),
    };
    let repository = parsed
        .as_ref()
        .ok()
        .and_then(|line| line.repository.clone());
    let vars = Vars::new(call.vars, System::CURRENT);
    let mut context = Context::new(env, call.cwd, vars)
        .with_repository_option(repository)
        .with_utc_offset(call.utc_offset)
        .with_terminals(call.stdout_is_terminal, call.stderr_is_terminal)
        .with_stdin(call.stdin);
    let outcome = match parsed {
        // Boxed: it holds the largest future of every command, which `run` would hold too.
        Ok(line) => Box::pin(dispatch(line, &mut context, out, err)).await,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            let path = cli::command_path(&call.args);
            reply(commands::help::run(&path, &mut context).await)
        }
        Err(error) => Err(cli::usage_failure(&error, &cli::command_path(&call.args)).into()),
    };
    for warning in context.warnings() {
        let _ = writeln!(err, "warning: {warning}");
    }
    match outcome {
        Ok(Given::Whole(answer)) => write_answer(
            |out| {
                if json {
                    answer.json(out)
                } else {
                    answer.text(out)
                }
            },
            out,
            err,
        ),
        Ok(Given::Document(document)) => write_answer(|out| document.json(out), out, err),
        // What is left is in the buffers of `out`.
        Ok(Given::Written) => write_answer(|_| Ok(()), out, err),
        Err(Stop::Gone) => Exit::Ok,
        Err(Stop::Failed(failure)) => report(&failure, json, out, err),
    }
}

/// The commands that run their work on several threads at once: an import, an export, and
/// the commands that send or fetch many objects, or move many files.
const THREADED: &[&str] = &[
    "import",
    "export",
    "publish",
    "clone",
    "sync",
    "switch",
    "undo",
    "restore",
    "node",
    "land",
    "revert",
    "graft",
    "commit-files",
];

/// Whether the command of the arguments `args` runs its work on several threads at once,
/// as an import and an export do: the program then gives it a runtime of several threads,
/// and every other command one thread, which starts faster.
pub fn wants_threads(args: &[OsString]) -> bool {
    // A command's name is one of its arguments: most lines are told by that alone.
    args.iter()
        .any(|arg| THREADED.iter().any(|command| arg == command))
        && cli::command_path(args)
            .first()
            .is_some_and(|command| THREADED.contains(&command.as_str()))
}

/// Runs one of the commands of remote repositories: `remote`, `login`, `logout`, `key`,
/// `publish`, `clone`, `sync`, `unmount` and `redirect`; and `node`, the daemon that serves
/// them.
async fn dispatch_remote<E: Env>(
    command: Command,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Given, Stop> {
    match command {
        Command::Remote(args) => match args.command {
            RemoteCommand::Add { name, url } => {
                reply(commands::remote::add(&name, &url, context).await)
            }
            RemoteCommand::Remove { name } => reply(commands::remote::remove(&name, context).await),
            RemoteCommand::SetUrl { name, url } => {
                reply(commands::remote::set_url(&name, &url, context).await)
            }
            RemoteCommand::List => reply(commands::remote::list(context).await),
        },
        Command::Login {
            server,
            user,
            key,
            token,
        } => {
            let args = commands::login::LoginArgs { user, key, token };
            reply(commands::login::login(&server, &args, context).await)
        }
        Command::Logout { server } => reply(commands::login::logout(&server, context).await),
        Command::Key(args) => match args.command {
            KeyCommand::Add {
                server,
                file,
                user,
                key,
            } => reply(
                commands::key::add(&server, &file, user.as_deref(), key.as_deref(), context).await,
            ),
            KeyCommand::List { server, user } => {
                reply(commands::key::list(&server, user.as_deref(), context).await)
            }
            KeyCommand::Remove {
                server,
                fingerprint,
                user,
                key,
            } => reply(
                commands::key::remove(
                    &server,
                    &fingerprint,
                    user.as_deref(),
                    key.as_deref(),
                    context,
                )
                .await,
            ),
        },
        Command::Publish(args) => reply(commands::publish::run(&args, context, err).await),
        Command::Clone(args) => reply(Box::pin(commands::clone::run(&args, context, err)).await),
        Command::Sync(args) => reply(Box::pin(commands::sync::run(&args, context, err)).await),
        Command::Unmount(args) => reply(commands::unmount::run(&args, context).await),
        Command::Redirect(args) => match args.command {
            RedirectCommand::Add { path, kind } => {
                reply(commands::redirect::add(&path, kind.as_deref(), context).await)
            }
            RedirectCommand::Remove { path, discard } => {
                reply(commands::redirect::remove(&path, discard, context).await)
            }
            RedirectCommand::List => reply(commands::redirect::list(context).await),
        },
        Command::Node(args) => match args.command {
            None => reply(commands::node::run(context, err).await),
            Some(NodeCommand::Status) => reply(commands::node::status(context).await),
        },
        _ => Err(Stop::Failed(Failure::new(
            "not a command of remote repositories",
            None,
            Details::Usage {
                problem: "other",
                argument: None,
                value: None,
                suggestions: Vec::new(),
            },
        ))),
    }
}

/// Runs `urd import` or `urd export`, for a program if `json`; a listing for a person
/// writes to `out`, progress to `err`. Boxed by its caller, as their futures are large.
async fn dispatch_import_export<E: Env>(
    command: Command,
    json: bool,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<Given, Stop> {
    match command {
        Command::Import(args) => match args.command {
            ImportCommand::Git(args) => reply(commands::import::run(&args, context, err).await),
            ImportCommand::Stream(args) => {
                reply(commands::import_stream::run(&args, context, err).await)
            }
            ImportCommand::Verify(args) => match args.command {
                VerifyCommand::Git(args) if json => {
                    document(commands::verify::document(&args, context).await)
                }
                VerifyCommand::Git(args) => {
                    written(commands::verify::text(&args, context, &mut Parts::new(out)).await)
                }
            },
        },
        Command::Export(ExportArgs {
            command: Some(ExportCommand::Git(args)),
            ..
        }) => reply(commands::export_git::run(&args, context).await),
        Command::Export(args) if json => document(commands::export::document(&args, context).await),
        Command::Export(args) => written(commands::export::text(&args, context, out, err).await),
        _ => Err(Stop::Failed(Failure::new(
            "not a command of imports or exports",
            None,
            Details::Usage {
                problem: "other",
                argument: None,
                value: None,
                suggestions: Vec::new(),
            },
        ))),
    }
}

/// Runs one of the commands of workspaces, for a program if `json`; a listing for a person
/// writes to `out`, progress to `err`. Boxed by its caller, as their futures are large.
async fn dispatch_workspaces<E: Env>(
    command: Command,
    json: bool,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<Given, Stop> {
    let command = match command {
        Command::Ws(args) => args.command,
        Command::Switch(args) => {
            return reply(Box::pin(commands::switch::run(&args, context, err)).await);
        }
        Command::Undo => return reply(commands::undo::undo(context, err).await),
        Command::Restore { number } => {
            return reply(commands::undo::restore(number, context, err).await);
        }
        Command::Promote {
            reference,
            revision,
        } => return reply(commands::promote::run(&reference, &revision, context).await),
        Command::Land(args) => return reply(commands::land::run(&args, context, err).await),
        Command::Revert { revision, parent } => {
            return reply(commands::apply::revert(&revision, parent, context, err).await);
        }
        Command::Graft { revision, parent } => {
            return reply(commands::apply::graft(&revision, parent, context, err).await);
        }
        Command::CommitFiles(args) => {
            return reply(commands::commit_files::run(&args, context, err).await);
        }
        _ => {
            return Err(Stop::Failed(Failure::new(
                "not a command of workspaces",
                None,
                Details::Usage {
                    problem: "other",
                    argument: None,
                    value: None,
                    suggestions: Vec::new(),
                },
            )));
        }
    };
    dispatch_ws(command, json, context, out).await
}

/// Runs one of the commands of `urd ws`, for a program if `json`; a listing for a person
/// writes to `out`.
async fn dispatch_ws<E: Env>(
    command: WsCommand,
    json: bool,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
) -> Result<Given, Stop> {
    use commands::ws;
    match command {
        WsCommand::New {
            name,
            from,
            onto,
            expires,
        } => reply(Box::pin(ws::new(&name, (&from, onto.as_ref()), expires, context)).await),
        WsCommand::List {
            mine,
            unused_for,
            after,
            limit,
        } => {
            let args = ws::ListArgs {
                mine,
                after,
                limit,
                unused_for,
            };
            if json {
                document(ws::list_document(&args, context).await)
            } else {
                written(ws::list_text(&args, context, &mut Parts::new(out)).await)
            }
        }
        WsCommand::Show { name } => reply(ws::show(name.as_ref(), context).await),
        WsCommand::SetOnto { name, reference } => {
            reply(Box::pin(ws::set_onto(&name, &reference, context)).await)
        }
        WsCommand::Log {
            name,
            before,
            limit,
        } => {
            let args = ws::LogArgs {
                name,
                before,
                limit,
            };
            if json {
                document(ws::log_document(&args, context).await)
            } else {
                written(ws::log_text(&args, context, &mut Parts::new(out)).await)
            }
        }
        WsCommand::Watch { names } => {
            written(Box::pin(ws::watch(&names, json, context, &mut Parts::new(out))).await)
        }
        WsCommand::Delete { name } => reply(ws::delete(&name, context).await),
        WsCommand::Undelete { name } => reply(Box::pin(ws::undelete(&name, context)).await),
        WsCommand::SetExpiry { name, expiry } => {
            reply(Box::pin(ws::set_expiry(&name, expiry, context)).await)
        }
    }
}

/// Runs one of the commands of `urd region`, for a program if `json`; the log for a person
/// writes to `out`, the progress of a wait to `err`.
async fn dispatch_region<E: Env>(
    command: RegionCommand,
    json: bool,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<Given, Stop> {
    use commands::region;
    match command {
        RegionCommand::Set {
            id,
            folder,
            readers,
            writers,
            wait,
        } => {
            let args = region::SetArgs {
                id,
                folder,
                readers,
                writers,
                wait,
            };
            reply(region::set(&args, context, err).await)
        }
        RegionCommand::List => reply(region::list(context).await),
        RegionCommand::Show { id } => reply(region::show(&id, context).await),
        RegionCommand::Log { id, after, limit } => {
            let args = region::LogArgs { id, after, limit };
            if json {
                document(region::log_document(&args, context).await)
            } else {
                written(region::log_text(&args, context, &mut Parts::new(out)).await)
            }
        }
        RegionCommand::Remove { id } => reply(region::remove(&id, context).await),
    }
}

/// What a command gave.
enum Given {
    /// An answer built whole, to print for a person or for a program.
    Whole(Box<dyn Reply>),
    /// The document of a command that writes for a person in parts: for a program.
    Document(Box<dyn Json>),
    /// An answer for a person, written in parts already.
    Written,
}

/// Runs the command of a line that parsed. A command that writes in parts writes to `out`.
#[allow(clippy::too_many_lines, reason = "one arm per command")]
async fn dispatch<E: Env>(
    line: Cli,
    context: &mut Context<E>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<Given, Stop> {
    if line.version {
        return reply(commands::version::run(context).await);
    }
    let json = line.json;
    match line.command {
        Some(Command::Init { dir }) => reply(commands::init::run(dir, context).await),
        Some(Command::Status(args)) => reply(Box::pin(commands::status::run(&args, context)).await),
        Some(Command::Commit {
            messages,
            paths,
            amend: true,
            into,
            onto,
            provenance,
        }) => {
            let asked = commands::amend::Asked {
                messages: &messages,
                paths: &paths,
                into: into.as_deref(),
                onto: onto.as_ref(),
                provenance: &provenance,
            };
            reply(Box::pin(commands::amend::run(asked, context)).await)
        }
        Some(Command::Commit {
            messages,
            paths,
            provenance,
            ..
        }) => reply(commands::commit::run(&messages, &paths, &provenance, context).await),
        Some(Command::Log(args)) if json => document(commands::log::document(&args, context).await),
        Some(Command::Log(args)) => {
            written(commands::log::text(&args, context, &mut Parts::new(out)).await)
        }
        Some(Command::Show(args)) if args.versions => {
            reply(Box::pin(commands::show::versions(&args, context)).await)
        }
        Some(Command::Show(args)) if json => {
            document(Box::pin(commands::show::document(&args, context)).await)
        }
        Some(Command::Show(args)) => {
            written(Box::pin(commands::show::text(&args, context, &mut Parts::new(out))).await)
        }
        Some(Command::Diff(args)) if json => {
            document(Box::pin(commands::diff::document(&args, context)).await)
        }
        Some(Command::Diff(args)) => {
            written(Box::pin(commands::diff::text(&args, context, &mut Parts::new(out))).await)
        }
        Some(Command::Cat(args)) => reply(Box::pin(commands::cat::run(&args, context)).await),
        Some(Command::Ls(args)) if json => {
            document(Box::pin(commands::ls::document(&args, context)).await)
        }
        Some(Command::Ls(args)) => {
            written(Box::pin(commands::ls::text(&args, context, &mut Parts::new(out))).await)
        }
        Some(Command::Refs(args)) if json => {
            document(commands::refs::document(&args, context).await)
        }
        Some(Command::Refs(args)) => {
            written(commands::refs::text(&args, context, &mut Parts::new(out)).await)
        }
        // Boxed, as the commands of attestations below.
        Some(Command::Ref(args)) => match args.command {
            cli::RefCommand::Rules(args) => {
                reply(Box::pin(commands::ref_rules::run(&args, context)).await)
            }
        },
        Some(Command::Tags(args)) if json => {
            document(commands::tags::document(&args, context).await)
        }
        Some(Command::Tags(args)) => {
            written(commands::tags::text(&args, context, &mut Parts::new(out)).await)
        }
        // The commands of attestations and attachments, and `show`, which lists both, are
        // boxed: inline, they made the future of `run` outgrow its bound on Windows.
        Some(Command::Attest(args)) => reply(Box::pin(commands::attest::run(&args, context)).await),
        Some(Command::Attestations(args)) => {
            reply(Box::pin(commands::attest::list(&args, context)).await)
        }
        Some(Command::Attach(args)) => {
            match Box::pin(commands::attach::run(&args, context)).await {
                Ok(commands::attach::AttachAnswer::Attached(attached)) => reply(Ok(*attached)),
                Ok(commands::attach::AttachAnswer::Shown(shown)) => reply(Ok(*shown)),
                Ok(commands::attach::AttachAnswer::History(history)) => reply(Ok(*history)),
                Err(failure) => reply::<commands::attach::Attached>(Err(failure)),
            }
        }
        Some(Command::Attachments(args)) if args.log => {
            reply(Box::pin(commands::attach::log(&args, json, context)).await)
        }
        Some(Command::Attachments(args)) => {
            reply(Box::pin(commands::attach::list(&args, context)).await)
        }
        Some(command @ (Command::Import(_) | Command::Export(_))) => {
            Box::pin(dispatch_import_export(command, json, context, out, err)).await
        }
        Some(
            command @ (Command::Remote(_)
            | Command::Login { .. }
            | Command::Logout { .. }
            | Command::Key(_)
            | Command::Publish(_)
            | Command::Clone(_)
            | Command::Sync(_)
            | Command::Unmount(_)
            | Command::Redirect(_)
            | Command::Node(_)),
        ) => Box::pin(dispatch_remote(command, context, err)).await,
        Some(
            command @ (Command::Ws(_)
            | Command::Switch(_)
            | Command::Undo
            | Command::Restore { .. }
            | Command::Promote { .. }
            | Command::Land(_)
            | Command::Revert { .. }
            | Command::Graft { .. }
            | Command::CommitFiles(_)),
        ) => Box::pin(dispatch_workspaces(command, json, context, out, err)).await,
        Some(Command::Resolve(args)) if args.list => {
            reply(Box::pin(commands::resolve::list(context)).await)
        }
        Some(Command::Resolve(args)) => {
            let asked = commands::resolve::Asked {
                paths: &args.paths,
                take: args.take.as_deref(),
                force: args.force,
            };
            reply(Box::pin(commands::resolve::run(asked, context)).await)
        }
        Some(Command::Region(args)) => {
            Box::pin(dispatch_region(args.command, json, context, out, err)).await
        }
        Some(Command::Version) => reply(commands::version::run(context).await),
        Some(Command::Help { command }) if commands::help::is_topic(&command) => {
            reply(commands::help::topic(&command, context).await)
        }
        Some(Command::Help { command }) => reply(commands::help::run(&command, context).await),
        None => {
            if let Some(help) = cli::help_text(&[]) {
                let _ = writeln!(err, "{help}");
            }
            Err(Failure::new(
                "no command given",
                Some(format!("`{}` lists the commands", cli::help_command(&[]))),
                Details::Usage {
                    problem: "missing-command",
                    argument: None,
                    value: None,
                    suggestions: Vec::new(),
                },
            )
            .into())
        }
    }
}

/// What a command built whole gave.
fn reply<A: Answer + 'static>(outcome: Result<A, Failure>) -> Result<Given, Stop> {
    Ok(Given::Whole(Box::new(outcome?)))
}

/// What a command written in parts gave for a program.
fn document<D: Document + 'static>(outcome: Result<D, Failure>) -> Result<Given, Stop> {
    Ok(Given::Document(Box::new(outcome?)))
}

/// What a command written in parts gave for a person.
fn written(outcome: Result<(), Stop>) -> Result<Given, Stop> {
    outcome.map(|()| Given::Written)
}

/// Writes an answer with `write`, and flushes `out`. A reader that went away is not a
/// failure.
fn write_answer(
    write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Exit {
    match write(out).and_then(|()| out.flush()) {
        Ok(()) => Exit::Ok,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Exit::Ok,
        Err(error) => {
            // `out` is what failed: the failure can only go to `err`.
            let failure = Failure::io("can't write the answer", None, &error);
            output::write_failure_text(&failure, err);
            failure.code.exit()
        }
    }
}

/// Reports `failure`: on `err` for a person, and with `json` on `out` as the document
/// `urd.error.v1` too. Returns its exit code.
///
/// It is what [`run`] does with a failure; the binary uses it for the few that happen
/// before it can call [`run`].
pub fn report(
    failure: &Failure,
    json: bool,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Exit {
    output::write_failure_text(failure, err);
    if json {
        // The exit code says what happened, even if the document could not be written.
        let _ = output::write_failure_json(failure, out).and_then(|()| out.flush());
    }
    failure.code.exit()
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use urd_env::sim::SimEnv;

    use super::*;

    /// The size of the future a function of two arguments gives: the function is not called.
    fn size2<A, B, F: Future>(_: impl FnOnce(A, B) -> F) -> usize {
        size_of::<F>()
    }

    /// The size of the future a function of four arguments gives: the function is not
    /// called.
    fn size4<A, B, C, D, F: Future>(_: impl FnOnce(A, B, C, D) -> F) -> usize {
        size_of::<F>()
    }

    /// A command's future is held by each frame of the stack that polls it, in a build for
    /// tests several times over: one that grows, as when a call of the engine grows inline,
    /// can overflow a thread's stack, first where frames are larger, as on Windows. The
    /// bounds are the sizes measured when they were set, and an eighth more, rounded up to
    /// 256 bytes. A future over its bound is made smaller by boxing the large future inside
    /// it that grew, not by raising the bound.
    #[test]
    fn the_futures_of_the_commands_stay_small() {
        for (name, size, bound) in [
            ("run", size4(run::<SimEnv>), 8_704),
            ("dispatch", size4(dispatch::<SimEnv>), 7_680),
            ("commit", size4(commands::commit::run::<SimEnv>), 6_144),
            ("resolve", size2(commands::resolve::run::<SimEnv>), 6_144),
        ] {
            assert!(
                size <= bound,
                "the future of {name} has {size} bytes, over its bound of {bound}"
            );
        }
    }
}
