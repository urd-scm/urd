//! `urd diff [--from REVISION] [--to REVISION] [--after PATH] [--limit N] [--context N]`:
//! what differs between two changesets, or between a changeset and the files on disk.
//!
//! The old side is `--from`, or `@` if it is absent; the new side is `--to`, or the files
//! on disk if it is absent. In a repository without history, an absent `--from` is the
//! tree of no file. The same changeset on both sides differs in nothing, and is answered at
//! once.
//!
//! - **Two changesets**: the files that differ between their trees, as the engine compares
//!   them, reading only where they differ ([`urd_view::diff`], which the server's diff
//!   shares).
//! - **A changeset and the disk**: the status that `urd status` takes, with the tree of
//!   `--from` as its base; the stat cache is saved as `urd status` saves it, and records
//!   which directories are level with the base only if `--from` is the head. The status
//!   can't be taken up again where a page stopped, as the files may move between two calls:
//!   **it is computed whole at each call, and the page is cut from it**. Its problems are
//!   warnings, one line each, and the array `problems` of the document, as `urd status`
//!   writes them; they don't change the exit code. The new side of a file is read with
//!   [`read_verified`]: a file that is no longer what the status said is
//!   `changed-during-read`, exit code 4, and the command is worth running again.
//!
//! **For a program**, a page of at most `--limit` files (100 if absent, 1,000 at most), in
//! the order of paths, after `--after` if given, each as `urd status` writes a change;
//! `more` says whether files follow, and the next page is asked with the last path as
//! `--after`. `from` is `null` for the tree of no file, `to` is `null` for the disk.
//!
//! **For a person**, the patch (see [`patch`]) of every file, or of
//! `--limit` files when given, written a file at a time, with only that file's two
//! contents in memory. Nothing differs: nothing is written. The exit code is 0 whether or
//! not something differs.
//!
//! **Regions**: the contents of a file are read in the region its path is in. A file of a
//! region the user doesn't read is shown restricted: its sizes and ids, never its bytes
//! (`restricted` in a document, a line `Restricted files … differ` in the patch).
//!
//! **In a virtual working copy**, the files are the mount's, and `@` is the changeset its
//! daemon keeps it on. Against the head, the status is the daemon's, the new side of a file
//! read through the mount, the old side from the server. Against another changeset, the
//! files that differ are those between its tree and the head's, read on the server, with
//! the daemon's status over them: a file the working copy changed is read through the
//! mount, one it did not from the server, and one it holds as that changeset does differs
//! in nothing. Two changesets are compared on the server, as in a materialized working
//! copy.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use urd_engine::{Error, RegionAccess, RepoApi};
use urd_env::Env;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_types::shard::Change;
use urd_types::tree::{File, Leaf};
use urd_view::diff::{ContentError, changed};
use urd_wc::{Change as WcChange, FileState, read_verified};

use crate::cli::DiffArgs;
use crate::commands::commit::read_failure;
use crate::commands::status::{
    ChangeEntry, ProblemEntry, bad_answer, change_entry, kind_word, mounted_wc_change,
    problem_entry, problem_text, state_entry,
};
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::mounted::{self, Mounted};
use crate::output::{Document, Parts, Stop};
use crate::patch::{self, Sealed, Side};
use crate::repo::{self, engine_failure, store_dir};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::revision;
use crate::url::RepoUrl;

/// The document of `urd diff`: a page of the files that differ.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Diff {
    /// The old side: `None` for the tree of no file.
    pub from: Option<String>,
    /// The new side: `None` for the files on disk.
    pub to: Option<String>,
    /// The files that differ, in the order of paths.
    pub changes: Vec<ChangeEntry>,
    /// Whether more files follow the last one.
    pub more: bool,
    /// Against the disk, what can't be tracked, as `urd status` lists it.
    pub problems: Vec<ProblemEntry>,
    /// Between two changesets, the paths of the page where a side holds a conflict, which
    /// `changes` leaves out, in the order of paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicted: Vec<ConflictedEntry>,
}

/// A path of a comparison of trees where a side holds a conflict, marked as such.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConflictedEntry {
    /// The path.
    pub path: String,
    /// What the old side holds there: a conflict, a file, or nothing.
    pub was: Option<LeafEntry>,
    /// What the new side holds there.
    pub now: Option<LeafEntry>,
}

/// What a side of a comparison holds at a path: `{"conflict": ID}`, or a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum LeafEntry {
    /// A conflict, by the id of its object.
    Conflict {
        /// The id.
        conflict: String,
    },
    /// A file.
    File {
        /// The id of its contents.
        content: String,
        /// Its size in bytes.
        size: u64,
        /// `regular`, `executable` or `symlink`.
        kind: &'static str,
    },
}

impl ConflictedEntry {
    /// The entry of `change` at `path`.
    pub fn of(path: &RepoPath, change: &Change<Leaf>) -> Self {
        let leaf = |leaf: Option<&Leaf>| {
            leaf.map(|leaf| match *leaf {
                Leaf::Conflict(id) => LeafEntry::Conflict {
                    conflict: id.to_string(),
                },
                Leaf::File(file) => LeafEntry::File {
                    content: file.content.to_string(),
                    size: file.size,
                    kind: kind_word(file.kind),
                },
            })
        };
        Self {
            path: path.as_str().to_owned(),
            was: leaf(change.before()),
            now: leaf(change.after()),
        }
    }
}

impl Document for Diff {
    const SCHEMA: &'static str = "urd.diff.v1";
}

/// The two sides of a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sides {
    /// Two changesets: the old one (`None` for the tree of no file) and the new one.
    Trees {
        /// The old side.
        from: Option<ChangesetId>,
        /// The new side.
        to: ChangesetId,
    },
    /// A changeset (`None` for the tree of no file) and the files on disk.
    Disk {
        /// The old side.
        from: Option<ChangesetId>,
    },
}

/// What a diff is asked for besides its sides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked<'a> {
    /// The files after this path only.
    pub after: Option<&'a RepoPath>,
    /// The most files: for a program, always given; for a person, `None` for all.
    pub limit: Option<usize>,
    /// How many unchanged lines the patch shows around each change.
    pub context: u32,
}

/// Runs `urd diff` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, of the revisions and of the
/// engine; against the disk, `io` if the working copy can't be read.
pub async fn document<E: Env>(args: &DiffArgs, context: &mut Context<E>) -> Result<Diff, Failure> {
    if let Some(mounted) = context.mounted().await? {
        return Box::pin(mounted_document(args, context, &mounted)).await;
    }
    let location = context.repository().await?;
    let rules = rules(args, context).await?;
    let env = context.env().clone();
    let cwd = context.cwd().to_path_buf();
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let asked = Asked {
        after: args.after.as_ref(),
        limit: Some(document_limit(args.limit)),
        context: args.context.unwrap_or(urd_text::CONTEXT),
    };
    let page = async {
        let sides = sides(&repo.engine, &location, args).await?;
        page(
            &env,
            &repo.engine,
            &location,
            &cwd,
            sides,
            &asked,
            &rules,
            &mut warnings,
        )
        .await
    }
    .await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    page
}

/// Runs `urd diff` for a person: the patch, written a file at a time to `parts`.
///
/// # Errors
///
/// The failures of [`document`]; `changed-during-read` if a file on disk is no longer what
/// the status said; the stops of the output.
pub async fn text<E: Env>(
    args: &DiffArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    if let Some(mounted) = context.mounted().await? {
        return Box::pin(mounted_text(args, context, &mounted, parts)).await;
    }
    let location = context.repository().await?;
    let rules = rules(args, context).await?;
    let env = context.env().clone();
    let cwd = context.cwd().to_path_buf();
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let asked = Asked {
        after: args.after.as_ref(),
        limit: args.limit,
        context: args.context.unwrap_or(urd_text::CONTEXT),
    };
    let written = async {
        let sides = sides(&repo.engine, &location, args).await?;
        write(
            &env,
            &repo.engine,
            &location,
            &cwd,
            sides,
            &asked,
            &rules,
            parts,
            &mut warnings,
        )
        .await
    }
    .await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The page of the diff of the virtual working copy `mounted` that `args` asks for.
///
/// # Errors
///
/// As [`document`]; `no-daemon` if the daemon of the working copy does not run; the
/// daemon's failures.
async fn mounted_document<E: Env>(
    args: &DiffArgs,
    context: &Context<E>,
    mounted: &Mounted,
) -> Result<Diff, Failure> {
    let (head, changes) = mounted_status(context, mounted).await?;
    let limit = document_limit(args.limit);
    let (from, changes) = if args.from.is_none() && args.to.is_none() {
        (head, Against::files(changes))
    } else {
        let location = Location::of_top(mounted.top.clone());
        let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
        match Box::pin(mounted_sides(&client, &location, args, head)).await? {
            Sides::Trees { from, to } => {
                let page = tree_page(&client, &location, from, to, args.after.as_ref(), limit);
                let (changes, more, conflicted) = page.await?;
                return Ok(Diff {
                    from: from.map(|id| id.to_string()),
                    to: Some(to.to_string()),
                    changes,
                    more,
                    problems: Vec::new(),
                    conflicted,
                });
            }
            Sides::Disk { from } => (
                from,
                against(&client, &location, from, head, changes).await?,
            ),
        }
    };
    let (changes, more) = cut(&changes.changes, args.after.as_ref(), Some(limit));
    Ok(Diff {
        from: from.map(|id| id.to_string()),
        to: None,
        changes: changes.iter().map(change_entry).collect(),
        more,
        problems: Vec::new(),
        conflicted: Vec::new(),
    })
}

/// The sides that `args` names for the virtual working copy at `location`, on the changeset
/// `head`, read on its server through `api`: `@` is `head`.
///
/// # Errors
///
/// As [`sides`].
async fn mounted_sides<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &DiffArgs,
    head: Option<ChangesetId>,
) -> Result<Sides, Failure> {
    sides_of(&mut Resolver::with_head(api, location, head), args).await
}

/// The changes between a side and the files of a virtual working copy, and those of them
/// whose new side is read on the server rather than through the mount.
#[derive(Debug, Default)]
struct Against {
    /// The changes, in the order of paths.
    changes: Vec<WcChange>,
    /// The files of `changes` the working copy holds as its head does: read on the server.
    served: BTreeSet<RepoPath>,
}

impl Against {
    /// `changes`, each read through the mount.
    fn files(changes: Vec<WcChange>) -> Self {
        Self {
            changes,
            served: BTreeSet::new(),
        }
    }
}

/// The changes between the tree of `from` (the tree of no file if `None`) and the files of
/// the virtual working copy at `location`, on the changeset `head`, whose changes its daemon
/// gives as `changes`: those between the trees of `from` and `head`, read on the server
/// through `api`, with the working copy's over them. A file it holds as `from` does differs
/// in nothing; one of a region the user doesn't read is left out, as the working copy
/// leaves it out.
///
/// # Errors
///
/// The failures of the engine; `io` if the daemon gave no head.
async fn against<A: RepoApi>(
    api: &A,
    location: &Location,
    from: Option<ChangesetId>,
    head: Option<ChangesetId>,
    changes: Vec<WcChange>,
) -> Result<Against, Failure> {
    if from == head {
        return Ok(Against::files(changes));
    }
    let head = head.ok_or_else(|| bad_answer(location, &"no changeset of the working copy"))?;
    let access = regions(api, location).await?;
    let state = |file: &File| FileState {
        content: file.content,
        size: file.size,
        kind: file.kind,
    };
    // Each file's side at `from` and now, and whether now is the head's.
    let mut sides: BTreeMap<RepoPath, (Option<FileState>, Option<FileState>, bool)> =
        BTreeMap::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = changed(api, from, head, after.as_ref(), person_page(None))
            .await
            .map_err(|error| engine_failure(&error, location))?;
        for (path, change) in &page.files {
            if access.unread(path).is_none() {
                let (was, now) = (change.before().map(state), change.after().map(state));
                sides.insert(path.clone(), (was, now, true));
            }
        }
        match page.files.last() {
            Some((last, _)) if page.more => after = Some(last.clone()),
            _ => break,
        }
    }
    for change in changes {
        let path = change.path().clone();
        let was = match sides.get(&path) {
            Some((was, _, _)) => *was,
            None => change.was().copied(),
        };
        sides.insert(path, (was, change.now().copied(), false));
    }
    let mut against = Against::default();
    for (path, (was, now, served)) in sides {
        let change = match (was, now) {
            (Some(was), Some(now)) if was.content == now.content && was.kind == now.kind => {
                continue;
            }
            (Some(was), Some(now)) => WcChange::Modified {
                path: path.clone(),
                was,
                now,
            },
            (None, Some(now)) => WcChange::Added {
                path: path.clone(),
                now,
            },
            (Some(was), None) => WcChange::Removed {
                path: path.clone(),
                was,
            },
            (None, None) => continue,
        };
        if served {
            against.served.insert(path);
        }
        against.changes.push(change);
    }
    Ok(against)
}

/// The head of the virtual working copy `mounted` and its changes, as its daemon gives
/// them.
///
/// # Errors
///
/// `no-daemon` if the daemon of the working copy does not run; the daemon's failures.
async fn mounted_status<E: Env>(
    context: &Context<E>,
    mounted: &Mounted,
) -> Result<(Option<ChangesetId>, Vec<WcChange>), Failure> {
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let answer = control
        .status(&mounted.workspace, None)
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    let head = match answer.workspace.as_option() {
        Some(workspace) => Some(mounted::held_of(workspace, &location)?.changeset),
        None => None,
    };
    let changes = answer
        .changes
        .iter()
        .map(mounted_wc_change)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| bad_answer(&location, &error))?;
    Ok((head, changes))
}

/// Writes the patch of the virtual working copy `mounted` as `args` says, to `parts`: the
/// old side of each file read from the server, the new side through the mount, but where
/// the working copy holds what its head does, read from the server too.
///
/// # Errors
///
/// As [`text`].
async fn mounted_text<E: Env>(
    args: &DiffArgs,
    context: &mut Context<E>,
    mounted: &Mounted,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let (head, changes) = mounted_status(context, mounted).await?;
    let location = Location::of_top(mounted.top.clone());
    let client = repo::client(context, &RepoUrl::parse(&mounted.url)?).await?;
    let env = context.env().clone();
    let cwd = context.cwd().to_path_buf();
    let asked = Asked {
        after: args.after.as_ref(),
        limit: args.limit,
        context: args.context.unwrap_or(urd_text::CONTEXT),
    };
    let mut warnings = Vec::new();
    let written = async {
        let changes = if args.from.is_none() && args.to.is_none() {
            Against::files(changes)
        } else {
            match Box::pin(mounted_sides(&client, &location, args, head)).await? {
                Sides::Trees { from, to } => {
                    let asked = &asked;
                    return write_trees(&client, &location, from, to, asked, parts, &mut warnings)
                        .await;
                }
                Sides::Disk { from } => against(&client, &location, from, head, changes).await?,
            }
        };
        // A mount holds links as links.
        let disk = (location.top.as_path(), cwd.as_path(), true);
        write_disk(
            &env,
            &client,
            &location,
            disk,
            (&changes.changes, &changes.served),
            &asked,
            parts,
            &mut warnings,
        )
        .await
    }
    .await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The ignore rules of a diff of `args`, as the configuration says: read only for a diff
/// against the disk, whose status follows them.
///
/// # Errors
///
/// The failures of reading the configuration.
async fn rules<E: Env>(args: &DiffArgs, context: &mut Context<E>) -> Result<IgnoreRules, Failure> {
    if args.to.is_some() {
        return Ok(IgnoreRules::urd());
    }
    context.ignore_rules().await
}

/// The sides that `args` names, read through `api`.
///
/// # Errors
///
/// `invalid-revision`, `unknown-revision`, `ambiguous-revision`; the failures of the
/// engine.
pub async fn sides<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &DiffArgs,
) -> Result<Sides, Failure> {
    sides_of(&mut Resolver::new(api, location), args).await
}

/// The sides that `args` names, read by `resolver`.
///
/// # Errors
///
/// As [`sides`].
async fn sides_of<A: RepoApi>(
    resolver: &mut Resolver<'_, A>,
    args: &DiffArgs,
) -> Result<Sides, Failure> {
    // Both texts are parsed before either is looked for.
    let from_text = args.from.as_deref();
    let to_text = args.to.as_deref();
    let from_revision = from_text.map(revision::revision).transpose()?;
    let to_revision = to_text.map(revision::revision).transpose()?;
    let from = match (from_text, from_revision) {
        (Some(text), Some(revision)) => Some(resolver.resolve(text, &revision).await?),
        _ => resolver.head().await?,
    };
    Ok(match (to_text, to_revision) {
        (Some(text), Some(revision)) => Sides::Trees {
            from,
            to: resolver.resolve(text, &revision).await?,
        },
        _ => Sides::Disk { from },
    })
}

/// The page of the diff of `sides` that `asked` says, through `api`, in the working copy
/// at `location`, whose status follows `rules`, for a call in `cwd`; warnings go to
/// `warnings`.
///
/// # Errors
///
/// As [`document`].
#[expect(
    clippy::too_many_arguments,
    reason = "the place of the call, its sides, what it asks, and the rules of the disk"
)]
pub async fn page<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    cwd: &Path,
    sides: Sides,
    asked: &Asked<'_>,
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> Result<Diff, Failure> {
    let limit = asked.limit.unwrap_or_else(|| document_limit(None));
    match sides {
        Sides::Trees { from, to } => {
            let page = tree_page(api, location, from, to, asked.after, limit).await?;
            let (changes, more, conflicted) = page;
            Ok(Diff {
                from: from.map(|id| id.to_string()),
                to: Some(to.to_string()),
                changes,
                more,
                problems: Vec::new(),
                conflicted,
            })
        }
        Sides::Disk { from } => {
            let status = repo::scan_against(env, api, location, from, rules, warnings).await?;
            warn_problems(&status, location, cwd, warnings);
            let (changes, more) = cut(&status.changes, asked.after, Some(limit));
            Ok(Diff {
                from: from.map(|id| id.to_string()),
                to: None,
                changes: changes.iter().map(change_entry).collect(),
                more,
                problems: status.problems.iter().map(problem_entry).collect(),
                conflicted: Vec::new(),
            })
        }
    }
}

/// Writes the patch of the diff of `sides` that `asked` says, through `api`, to `parts`; the
/// status of the disk follows `rules`; warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
#[expect(
    clippy::too_many_arguments,
    reason = "the place of the call, its sides, what it asks, the rules of the disk, and \
              where it writes"
)]
pub async fn write<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    cwd: &Path,
    sides: Sides,
    asked: &Asked<'_>,
    rules: &IgnoreRules,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    match sides {
        Sides::Trees { from, to } => {
            write_trees(api, location, from, to, asked, parts, warnings).await
        }
        Sides::Disk { from } => {
            let status = repo::scan_against(env, api, location, from, rules, warnings).await?;
            warn_problems(&status, location, cwd, warnings);
            let disk = (location.top.as_path(), cwd, rules.makes_links());
            write_disk(
                env,
                api,
                location,
                disk,
                (&status.changes, &BTreeSet::new()),
                asked,
                parts,
                warnings,
            )
            .await
        }
    }
}

/// Writes the patch of `changes`, the status of the files on disk, as `asked` says, to
/// `parts`: the old side of each file read through `api`, the new side from the disk at
/// `top`, links as links if the system makes them (`links`), but for the files of `served`,
/// read through `api` too; for a call in `cwd`.
///
/// # Errors
///
/// As [`text`].
#[expect(
    clippy::too_many_arguments,
    reason = "the place of the call, the disk, the changes, what it asks, and where it writes"
)]
async fn write_disk<E: Env, A: RepoApi>(
    env: &E,
    api: &A,
    location: &Location,
    (top, cwd, links): (&Path, &Path, bool),
    (changes, served): (&[WcChange], &BTreeSet<RepoPath>),
    asked: &Asked<'_>,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let access = regions(api, location).await?;
    let (changes, more) = cut(changes, asked.after, asked.limit);
    for change in changes {
        let path = change.path();
        let was = match change.was() {
            Some(was) => Some(content_at(api, location, &access, path, was.content).await?),
            None => None,
        };
        let now_served = match change.now() {
            Some(now) if served.contains(path) => {
                Some(content_at(api, location, &access, path, now.content).await?)
            }
            _ => None,
        };
        // A file the base holds in a region the user doesn't read.
        if matches!(was, Some(None)) || matches!(now_served, Some(None)) {
            let sealed = |state: &FileState| Sealed {
                kind: state.kind,
                size: state.size,
                content: state.content,
            };
            let (was, now) = (change.was().map(sealed), change.now().map(sealed));
            parts.write(|out| patch::write_restricted(out, path, was, now))?;
            continue;
        }
        let was = was.flatten();
        let now = match (change.now(), now_served) {
            (_, Some(bytes)) => bytes,
            (Some(now), None) => Some(
                read_verified(env, top, path, now, links)
                    .await
                    .map_err(|error| read_failure(error, path, location, cwd, "diff"))?,
            ),
            (None, None) => None,
        };
        let was = change.was().zip(was.as_deref()).map(|(state, bytes)| Side {
            kind: state.kind,
            bytes,
        });
        let now = change.now().zip(now.as_deref()).map(|(state, bytes)| Side {
            kind: state.kind,
            bytes,
        });
        parts.write(|out| patch::write_file(out, path, was, now, asked.context))?;
    }
    if more && let Some(last) = changes.last() {
        warnings.push(more_files(last.path()));
    }
    Ok(())
}

/// The changes of `changes` after `after`, at most `limit`, and whether more follow them.
fn cut<'c>(
    changes: &'c [WcChange],
    after: Option<&RepoPath>,
    limit: Option<usize>,
) -> (&'c [WcChange], bool) {
    let start = after.map_or(0, |after| {
        changes.partition_point(|change| change.path() <= after)
    });
    let rest = changes.get(start..).unwrap_or_default();
    match limit {
        Some(limit) if rest.len() > limit => (&rest[..limit], true),
        _ => (rest, false),
    }
}

/// Pushes a warning for each problem of `status`, for a call in `cwd`.
fn warn_problems(
    status: &urd_wc::Status,
    location: &Location,
    cwd: &Path,
    warnings: &mut Vec<String>,
) {
    for problem in &status.problems {
        warnings.push(problem_text(problem, location, cwd));
    }
}

/// The page of the files that differ between the trees of `from` and `to`, after `after`,
/// at most `limit`, as a document writes them; and whether more follow.
///
/// # Errors
///
/// The failures of the engine.
pub(crate) async fn tree_page<A: RepoApi>(
    api: &A,
    location: &Location,
    from: Option<ChangesetId>,
    to: ChangesetId,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<(Vec<ChangeEntry>, bool, Vec<ConflictedEntry>), Failure> {
    let page = changed(api, from, to, after, limit)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    let access = regions(api, location).await?;
    let entries = page
        .files
        .iter()
        .map(|(path, change)| {
            let mut entry = file_entry(path, change);
            entry.restricted = access.unread(path).is_some();
            entry
        })
        .collect();
    let conflicted = page
        .conflicted
        .iter()
        .map(|(path, change)| ConflictedEntry::of(path, change))
        .collect();
    Ok((entries, page.more, conflicted))
}

/// Writes the patch of the files that differ between the trees of `from` and `to`, as
/// `asked` says, to `parts`, a file at a time.
///
/// # Errors
///
/// The failures of the engine; the stops of the output.
pub(crate) async fn write_trees<A: RepoApi>(
    api: &A,
    location: &Location,
    from: Option<ChangesetId>,
    to: ChangesetId,
    asked: &Asked<'_>,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let mut after = asked.after.cloned();
    let mut left = asked.limit;
    let access = regions(api, location).await?;
    loop {
        let page = changed(api, from, to, after.as_ref(), person_page(left))
            .await
            .map_err(|error| engine_failure(&error, location))?;
        for (path, change) in &page.files {
            // `Some(None)`: a side the user doesn't read.
            let was = match change.before() {
                Some(file) => Some(content_at(api, location, &access, path, file.content).await?),
                None => None,
            };
            let now = match change.after() {
                Some(file) => Some(content_at(api, location, &access, path, file.content).await?),
                None => None,
            };
            if matches!(was, Some(None)) || matches!(now, Some(None)) {
                let sealed = |file: &File| Sealed {
                    kind: file.kind,
                    size: file.size,
                    content: file.content,
                };
                let (was, now) = (change.before().map(sealed), change.after().map(sealed));
                parts.write(|out| patch::write_restricted(out, path, was, now))?;
                continue;
            }
            let (was, now) = (was.flatten(), now.flatten());
            let was = side(change.before(), was.as_deref());
            let now = side(change.after(), now.as_deref());
            parts.write(|out| patch::write_file(out, path, was, now, asked.context))?;
        }
        for (path, change) in &page.conflicted {
            let entry = ConflictedEntry::of(path, change);
            parts.write(|out| patch::write_conflicted(out, path, entry.was, entry.now))?;
        }
        left = left.map(|left| left.saturating_sub(page.files.len()));
        let Some((last, _)) = page.files.last() else {
            return Ok(());
        };
        if !page.more {
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(more_files(last));
            return Ok(());
        }
        after = Some(last.clone());
    }
}

/// The side of a patch of `file`, which holds `bytes`, if it is there.
fn side<'a>(file: Option<&File>, bytes: Option<&'a [u8]>) -> Option<Side<'a>> {
    file.zip(bytes).map(|(file, bytes)| Side {
        kind: file.kind,
        bytes,
    })
}

/// The warning that more files follow a person's answer cut by `--limit`, the last of which
/// was `last`.
pub(crate) fn more_files(last: &RepoPath) -> String {
    format!("more files follow: `--after {last}` goes on")
}

/// The regions as the repository of a command gives them: those its working copy knows,
/// for a repository on a server.
///
/// # Errors
///
/// The failures of the engine.
pub(crate) async fn regions<A: RepoApi>(
    api: &A,
    location: &Location,
) -> Result<RegionAccess, Failure> {
    api.region_access()
        .await
        .map_err(|error| engine_failure(&error, location))
}

/// The contents `id` of the file at `path`, which a tree names, read in the namespace the
/// regions `access` give the path; `None` if the user doesn't read them. Regions newer than
/// `access`, which a working copy learns at its next sync, are asked of the repository
/// where the contents are not found.
///
/// # Errors
///
/// The failures of the engine; `damaged-repository` if the repository lacks them.
pub(crate) async fn content_at<A: RepoApi>(
    api: &A,
    location: &Location,
    access: &RegionAccess,
    path: &RepoPath,
    id: ContentId,
) -> Result<Option<Vec<u8>>, Failure> {
    if access.unread(path).is_some() {
        return Ok(None);
    }
    let ns = access.namespace_of(path);
    let read = match urd_view::diff::content_in(api, &ns, id).await {
        Err(ContentError::Missing) => {
            let now = api
                .regions()
                .await
                .map_err(|error| engine_failure(&error, location))?
                .namespace_of(path);
            if now == ns {
                Err(ContentError::Missing)
            } else {
                urd_view::diff::content_in(api, &now, id).await
            }
        }
        read => read,
    };
    match read {
        Ok(bytes) => Ok(Some(bytes)),
        Err(ContentError::Failed(Error::Refused(urd_engine::Refusal::NotReader { .. }))) => {
            Ok(None)
        }
        Err(ContentError::Failed(error)) => Err(engine_failure(&error, location)),
        Err(ContentError::Missing) => Err(Failure::new(
            format!("the repository is damaged: the contents {id} of `{path}` are missing"),
            None,
            Details::DamagedRepository {
                path: store_dir(location),
            },
        )),
    }
}

/// The entry of a file that differs between two trees, as `urd status` writes a change.
pub(crate) fn file_entry(path: &RepoPath, change: &Change<File>) -> ChangeEntry {
    let word = match change {
        Change::Added(_) => "added",
        Change::Removed(_) => "removed",
        Change::Changed { .. } => "modified",
    };
    let state = |file: &File| {
        state_entry(&FileState {
            content: file.content,
            size: file.size,
            kind: file.kind,
        })
    };
    ChangeEntry {
        path: path.as_str().to_owned(),
        change: word,
        was: change.before().map(state),
        now: change.after().map(state),
        restricted: false,
        region: None,
    }
}
