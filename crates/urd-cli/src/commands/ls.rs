//! `urd ls [REVISION[:PATH]] [--recursive] [--after PATH] [--limit N]`: what a directory of
//! a changeset holds.
//!
//! The directory is `PATH` (the top if absent) in the tree of `REVISION` (`@` if absent,
//! which names nothing in a repository without history: `unknown-revision`). Its entries
//! come in the order of names. A `PATH` that is a file lists that one entry; one that the
//! tree lacks is `no-such-path`.
//!
//! With `--recursive`, every **file** at or below `PATH`, in the order of paths;
//! directories are never entries then. The files are read from the place of `PATH` on, and
//! the listing stops at the first path outside it: what it costs follows what it gives,
//! never the size of the tree. (A directory `d` ends before a sibling `d.x`, as paths
//! sort name by name.)
//!
//! **For a program**, a page of at most `--limit` entries (100 if absent, 1,000 at most),
//! after `--after` if given; `more` says whether entries follow, and the next page is asked
//! with the last entry's `path` as `--after`. An `--after` that is not inside the
//! directory listed is a usage failure. Each entry has its name, its path from the top and
//! its kind; a file its content's id and size, a directory its tree's id.
//!
//! **For a person**, every entry, or `--limit` entries when given: one path per line,
//! from the working directory, with a `/` after a directory's.

use std::io;
use std::path::Path;

use serde::Serialize;
use urd_engine::{MAX_PAGE, RepoApi};
use urd_env::Env;
use urd_types::id::ChangesetId;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change;
use urd_types::tree::Entry;

use crate::cli::LsArgs;
use crate::commands::cat::no_such_path;
use crate::commands::diff::more_files;
use crate::commands::status::{kind_word, system_path};
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, engine_failure, for_person};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::revision::{self, AtPath};

/// The document of `urd ls`: a page of the entries of a directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ls {
    /// The changeset whose tree is listed.
    pub changeset: String,
    /// The path listed, from the top: `None` for the top.
    pub path: Option<String>,
    /// Whether the listing gives every file below the path.
    pub recursive: bool,
    /// The entries, in the order of their paths.
    pub entries: Vec<LsEntry>,
    /// Whether more entries follow the last one.
    pub more: bool,
}

/// An entry of a listing, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LsEntry {
    /// Its name.
    pub name: String,
    /// Its path, from the top.
    pub path: String,
    /// `regular`, `executable`, `symlink` or `directory`.
    pub kind: &'static str,
    /// Of a file: the id of its content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Of a file: the size of its content, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Of a directory: the id of its tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
}

impl Document for Ls {
    const SCHEMA: &'static str = "urd.ls.v1";
}

/// What a listing lists: a directory or a file of the tree of a changeset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The changeset.
    pub changeset: ChangesetId,
    /// The path: `None` for the top.
    pub path: Option<RepoPath>,
    /// The entry at the path, if it is a file; `None` for a directory.
    pub file: Option<Entry>,
    /// Of a directory below the top: how many files it holds, at any depth, as its entry
    /// totals them.
    pub files: Option<u64>,
}

/// Runs `urd ls` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, of the revision and of the
/// engine; `no-such-path`; `usage` for an `--after` outside the directory.
pub async fn document<E: Env>(args: &LsArgs, context: &mut Context<E>) -> Result<Ls, Failure> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let page = page(&repo.engine, &location, args).await;
    repo.close(context).await;
    page
}

/// Runs `urd ls` for a person: the entries, written a page at a time to `parts`.
///
/// # Errors
///
/// The failures of [`document`]; the stops of the output.
pub async fn text<E: Env>(
    args: &LsArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let cwd = context.cwd().to_path_buf();
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let written = write(&repo.engine, &location, &cwd, args, parts, &mut warnings).await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The page of the listing that `args` asks for, read through `api`.
///
/// # Errors
///
/// As [`document`].
pub async fn page<A: RepoApi>(api: &A, location: &Location, args: &LsArgs) -> Result<Ls, Failure> {
    let listed = listed(api, location, args).await?;
    let (entries, more) = entries(
        api,
        location,
        &listed,
        args.recursive,
        args.after.as_ref(),
        document_limit(args.limit),
    )
    .await?;
    Ok(Ls {
        changeset: listed.changeset.to_string(),
        path: listed.path.map(|path| path.as_str().to_owned()),
        recursive: args.recursive,
        entries: entries
            .iter()
            .map(|(path, entry)| ls_entry(path, entry))
            .collect(),
        more,
    })
}

/// Writes the listing that `args` asks for, read through `api`, to `parts`, for a call in
/// `cwd`; warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
pub async fn write<A: RepoApi>(
    api: &A,
    location: &Location,
    cwd: &Path,
    args: &LsArgs,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let listed = listed(api, location, args).await?;
    let mut after = args.after.clone();
    let mut left = args.limit;
    loop {
        let (entries, more) = entries(
            api,
            location,
            &listed,
            args.recursive,
            after.as_ref(),
            person_page(left),
        )
        .await?;
        parts.write(|out| write_lines(&entries, location, cwd, out))?;
        left = left.map(|left| left.saturating_sub(entries.len()));
        let Some((last, _)) = entries.last() else {
            return Ok(());
        };
        if !more {
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(more_files(last));
            return Ok(());
        }
        after = Some(last.clone());
    }
}

/// Writes `entries` for a person in `cwd`: a path a line, a `/` after a directory's.
fn write_lines(
    entries: &[(RepoPath, Entry)],
    location: &Location,
    cwd: &Path,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    let mut text = String::new();
    for (path, entry) in entries {
        let shown = for_person(cwd, &system_path(&location.top, path));
        text.push_str(&shown.to_string_lossy());
        if matches!(entry, Entry::Dir { .. }) {
            text.push('/');
        }
        text.push('\n');
    }
    out.write_all(text.as_bytes())
}

/// What `args` lists, through `api`, with its `--after` checked.
///
/// # Errors
///
/// The failures of the revision and of the engine; `no-such-path`; `usage` for an
/// `--after` outside the directory.
pub async fn listed<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &LsArgs,
) -> Result<Listed, Failure> {
    let text = args.dir.as_deref().unwrap_or("@");
    let (revision_text, at_path) = if text.contains(':') {
        let at_path = revision::at_path(text)?;
        // A revision holds no `:`: the first one ends it.
        let revision_text = text.split_once(':').map_or(text, |(revision, _)| revision);
        (revision_text, at_path)
    } else {
        let at_path = AtPath {
            revision: revision::revision(text)?,
            path: None,
        };
        (text, at_path)
    };
    let changeset = Resolver::new(api, location)
        .resolve(revision_text, &at_path.revision)
        .await?;
    let (file, files) = match &at_path.path {
        None => (None, None),
        Some(path) => match api
            .entry(changeset, path)
            .await
            .map_err(|error| engine_failure(&error, location))?
        {
            None => return Err(no_such_path(changeset, path)),
            Some(Entry::Dir { rollup, .. }) => (None, Some(rollup.files)),
            Some(file @ (Entry::File { .. } | Entry::Conflict { .. })) => (Some(file), None),
        },
    };
    let listed = Listed {
        changeset,
        path: at_path.path,
        file,
        files,
    };
    if let Some(after) = &args.after {
        let inside = listed.file.is_none()
            && listed
                .path
                .as_ref()
                .is_none_or(|path| path.is_ancestor_of(after));
        if !inside {
            return Err(outside(after, listed.path.as_ref()));
        }
    }
    Ok(listed)
}

/// The usage failure of an `--after` that is not inside `path`, the path listed.
fn outside(after: &RepoPath, path: Option<&RepoPath>) -> Failure {
    let path = path.map_or("the top", RepoPath::as_str);
    Failure::new(
        format!("--after `{after}` is not inside `{path}`, the directory listed"),
        Some("the next page goes on after the last path of the page before".to_owned()),
        Details::Usage {
            problem: "invalid-value",
            argument: Some("--after <PATH>".to_owned()),
            value: Some(after.as_str().to_owned()),
            suggestions: Vec::new(),
        },
    )
}

/// A page of the entries of `listed`: at most `limit` after `after` (inside the directory
/// listed), and whether more follow.
///
/// # Errors
///
/// The failures of the engine.
pub async fn entries<A: RepoApi>(
    api: &A,
    location: &Location,
    listed: &Listed,
    recursive: bool,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<(Vec<(RepoPath, Entry)>, bool), Failure> {
    let dir = listed.path.as_ref();
    if let (Some(file), Some(path)) = (listed.file, dir) {
        return Ok((vec![(path.clone(), file)], false));
    }
    if recursive {
        return files_below(api, location, listed, after, limit).await;
    }
    // The entries after the name, in the directory, of the place that `after` names.
    let skip = dir.map_or(0, |dir| dir.components().count());
    let name = after
        .and_then(|after| after.components().nth(skip))
        .and_then(|name| Name::new(name).ok());
    let listing = api
        .list_dir(listed.changeset, dir, name.as_ref(), limit)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    let mut entries = Vec::with_capacity(listing.entries.len());
    for (name, entry) in listing.entries {
        let path = match dir {
            Some(dir) => dir
                .join(&name)
                .map_err(|error| too_long(location, &error))?,
            None => RepoPath::from(name),
        };
        entries.push((path, entry));
    }
    Ok((entries, listing.more))
}

/// At most `limit` files at or below the directory `listed` (the top if it has no path),
/// after `after`, and whether more follow: read from the place of `after` (or of the
/// directory) on, to the first path outside the directory.
///
/// Each page is asked for one more file than is left to give, to know whether more follow;
/// and, below the top, for no more files than the directory holds, plus one: so a page
/// reads at most one file past the end of the directory, whatever the limit.
async fn files_below<A: RepoApi>(
    api: &A,
    location: &Location,
    listed: &Listed,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<(Vec<(RepoPath, Entry)>, bool), Failure> {
    let dir = listed.path.as_ref();
    // The files below a directory come right after its path, in the order of paths.
    let mut start = after.or(dir).cloned();
    let mut found = Vec::new();
    loop {
        let left = (limit + 1 - found.len()).min(MAX_PAGE);
        let held = listed.files.map_or(usize::MAX, |files| {
            usize::try_from(files)
                .unwrap_or(usize::MAX)
                .saturating_add(1)
                .saturating_sub(found.len())
        });
        let wanted = left.min(held).max(1);
        let page = api
            .changed_files(None, Some(listed.changeset), start.as_ref(), wanted)
            .await
            .map_err(|error| engine_failure(&error, location))?;
        for (path, change) in &page.files {
            if dir.is_some_and(|dir| !dir.is_ancestor_of(path)) {
                return Ok((found, false));
            }
            if found.len() == limit {
                return Ok((found, true));
            }
            if let Change::Added(file) = change {
                let entry = Entry::File {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                };
                found.push((path.clone(), entry));
            }
        }
        match page.files.last() {
            Some((last, _)) if page.more => start = Some(last.clone()),
            _ => return Ok((found, false)),
        }
    }
}

/// The failure of a path of a tree that is longer than a path can be: no tree built from
/// changesets has one.
fn too_long(location: &Location, error: &dyn std::error::Error) -> Failure {
    repo::damaged(error, repo::store_dir(location))
}

/// The entry of `entry`, at `path`, in a document.
fn ls_entry(path: &RepoPath, entry: &Entry) -> LsEntry {
    let (kind, content, size, tree) = match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => (kind_word(kind), Some(content.to_string()), Some(size), None),
        Entry::Dir { tree, .. } => ("directory", None, None, Some(tree.to_string())),
        Entry::Conflict { .. } => ("conflict", None, None, None),
    };
    LsEntry {
        name: path.name().to_owned(),
        path: path.as_str().to_owned(),
        kind,
        content,
        size,
        tree,
    }
}
