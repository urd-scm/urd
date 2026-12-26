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
//! **In a virtual working copy**, the diff is of the head and the files: the status is the
//! daemon's, the new side of a file read through the mount, the old side from the server.
//! `--from` and `--to` are refused with `virtual-working-copy`.

use std::path::Path;

use serde::Serialize;
use urd_engine::{Error, RegionAccess, RepoApi};
use urd_env::Env;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_types::shard::Change;
use urd_types::tree::File;
use urd_view::diff::{ContentError, changed};
use urd_wc::{Change as WcChange, FileState, read_verified};

use crate::cli::DiffArgs;
use crate::commands::commit::read_failure;
use crate::commands::status::{
    ChangeEntry, ProblemEntry, bad_answer, change_entry, mounted_wc_change, problem_entry,
    problem_text, state_entry,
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
        let (head, changes) = Box::pin(mounted_status(args, context, &mounted)).await?;
        let limit = document_limit(args.limit);
        let (changes, more) = cut(&changes, args.after.as_ref(), Some(limit));
        return Ok(Diff {
            from: head.map(|id| id.to_string()),
            to: None,
            changes: changes.iter().map(change_entry).collect(),
            more,
            problems: Vec::new(),
        });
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

/// The head of the virtual working copy `mounted` and its changes, as its daemon gives
/// them, for a diff of `args`.
///
/// # Errors
///
/// `virtual-working-copy` with `--from` or `--to`; `no-daemon` if the daemon of the working
/// copy does not run; the daemon's failures.
async fn mounted_status<E: Env>(
    args: &DiffArgs,
    context: &Context<E>,
    mounted: &Mounted,
) -> Result<(Option<ChangesetId>, Vec<WcChange>), Failure> {
    if args.from.is_some() || args.to.is_some() {
        let mut failure = mounted::refused(&mounted.top);
        failure.message = format!(
            "{} is a virtual working copy, where `urd diff` compares the head with the files: \
             --from and --to are not taken there yet",
            mounted.top.display()
        );
        failure.hint = Some("clone with --materialized to compare changesets".to_owned());
        return Err(failure);
    }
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
/// old side of each file read from the server, the new side through the mount.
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
    let (_, changes) = mounted_status(args, context, mounted).await?;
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
    // A mount holds links as links.
    let disk = (location.top.as_path(), cwd.as_path(), true);
    let written = write_disk(
        &env,
        &client,
        &location,
        disk,
        &changes,
        &asked,
        parts,
        &mut warnings,
    )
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
    // Both texts are parsed before either is looked for.
    let from_text = args.from.as_deref();
    let to_text = args.to.as_deref();
    let from_revision = from_text.map(revision::revision).transpose()?;
    let to_revision = to_text.map(revision::revision).transpose()?;
    let mut resolver = Resolver::new(api, location);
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
            let (changes, more) = tree_page(api, location, from, to, asked.after, limit).await?;
            Ok(Diff {
                from: from.map(|id| id.to_string()),
                to: Some(to.to_string()),
                changes,
                more,
                problems: Vec::new(),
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
                &status.changes,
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
/// `top`, links as links if the system makes them (`links`); for a call in `cwd`.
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
    changes: &[WcChange],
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
        // A file the base holds in a region the user doesn't read.
        if matches!(was, Some(None)) {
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
        let now = match change.now() {
            Some(now) => Some(
                read_verified(env, top, path, now, links)
                    .await
                    .map_err(|error| read_failure(error, path, location, cwd, "diff"))?,
            ),
            None => None,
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
) -> Result<(Vec<ChangeEntry>, bool), Failure> {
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
    Ok((entries, page.more))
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
