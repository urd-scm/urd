//! `urd log [REVISION]... [--exclude REVISION]... [--limit N]`: the history.
//!
//! The changesets that are one of the revisions or an ancestor of one, and neither one of
//! the revisions after `--exclude` nor an ancestor of one, in the engine's order: highest
//! generation first, then smaller id, so that a changeset comes before its parents. With no
//! revision, `@`; in a repository without history, that is no changeset, and the answer is
//! empty. `@` written out names nothing there: `unknown-revision`.
//!
//! Each changeset comes with the refs and tags at it, and in a document the id in git of the
//! commit it was imported from (see [`names`](crate::names)): the refs and tags are read once
//! for the command, beside its first page.
//!
//! **For a program**, one page of at most `--limit` changesets (100 if absent, 1,000 at
//! most), and `rest`: the range of what follows, as the engine gives it, or `null` when
//! the page ends the history. `urd log` of the ids of its `include`, with each id of its
//! `exclude` after `--exclude`, gives the next page.
//!
//! **For a person**, the whole history, or `--limit` changesets when given, written as the
//! engine gives it, a page at a time. When `--limit` stops it before the end, a warning
//! says so, with the command that goes on when its revisions are few.

use std::fmt::Write as _;
use std::io;

use serde::Serialize;
use urd_engine::{HistoryPage, RepoApi};
use urd_env::Env;
use urd_types::id::ChangesetId;

use crate::changeset::{self, ChangesetEntry, Shown};
use crate::cli::LogArgs;
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::Failure;
use crate::names::Names;
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::revision;

/// The document of `urd log`: a page of the history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Log {
    /// The changesets of the page, each before its parents.
    pub changesets: Vec<ChangesetEntry>,
    /// What follows the page: `None` when it ends the history.
    pub rest: Option<RestEntry>,
}

/// The range of the history that follows a page, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RestEntry {
    /// The changesets to give to `urd log` as revisions.
    pub include: Vec<String>,
    /// The changesets to give to `urd log` after `--exclude`.
    pub exclude: Vec<String>,
}

impl Document for Log {
    const SCHEMA: &'static str = "urd.log.v1";
}

/// The most revisions a warning spells out as the command that goes on.
pub const MAX_SPELLED: usize = 8;

/// Runs `urd log` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, of the revisions, and of the
/// engine.
pub async fn document<E: Env>(args: &LogArgs, context: &mut Context<E>) -> Result<Log, Failure> {
    let location = context.repository().await?;
    let env = context.env().clone();
    let repo = repo::open_reading(&env, &location).await?;
    let page = page(&repo.engine, &location, args).await;
    repo.close(context).await;
    page
}

/// Runs `urd log` for a person: the history written as it is read, to `parts`.
///
/// # Errors
///
/// The failures of [`document`], and the stops of the output.
pub async fn text<E: Env>(
    args: &LogArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let env = context.env().clone();
    let repo = repo::open_reading(&env, &location).await?;
    let mut warnings = Vec::new();
    let written = write(&repo.engine, &location, args, parts, &mut warnings).await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The page of the history that `args` asks for, read through `api`.
///
/// # Errors
///
/// As [`document`].
pub async fn page<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &LogArgs,
) -> Result<Log, Failure> {
    let Some((include, exclude)) = range(api, location, args).await? else {
        return Ok(Log {
            changesets: Vec::new(),
            rest: None,
        });
    };
    let (names, page) = tokio::join!(
        Names::read(api, location),
        api.history(&include, &exclude, document_limit(args.limit))
    );
    let page = page.map_err(|error| engine_failure(&error, location))?;
    let names = names?;
    Ok(Log {
        changesets: page
            .changesets
            .iter()
            .map(|(id, changeset)| ChangesetEntry::of(*id, changeset, &names))
            .collect(),
        rest: page.rest.map(|rest| RestEntry {
            include: rest.include.iter().map(ToString::to_string).collect(),
            exclude: rest.exclude.iter().map(ToString::to_string).collect(),
        }),
    })
}

/// Writes the history that `args` asks for, read through `api`, to `parts`, a page at a
/// time; warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
pub async fn write<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &LogArgs,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let Some((mut include, mut exclude)) = range(api, location, args).await? else {
        return Ok(());
    };
    let mut left = args.limit;
    // The names are read once, beside the first page.
    let (names, first) = tokio::join!(
        Names::read(api, location),
        api.history(&include, &exclude, person_page(left))
    );
    let names = names?;
    let mut next = Some(first);
    loop {
        let page = match next.take() {
            Some(page) => page,
            None => api.history(&include, &exclude, person_page(left)).await,
        };
        let page: HistoryPage = page.map_err(|error| engine_failure(&error, location))?;
        parts.write(|out| write_changesets(&page, &names, out))?;
        left = left.map(|left| left.saturating_sub(page.changesets.len()));
        let Some(rest) = page.rest else {
            return Ok(());
        };
        if page.changesets.is_empty() {
            // A page that gives nothing can't be gone on from.
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(more_follow(&rest.include, &rest.exclude, args.limit));
            return Ok(());
        }
        (include, exclude) = (rest.include, rest.exclude);
    }
}

/// Writes the changesets of `page` for a person, each with its names in `names`.
fn write_changesets(page: &HistoryPage, names: &Names, out: &mut dyn io::Write) -> io::Result<()> {
    let shown = Shown {
        names,
        imported: false,
    };
    for (id, changeset) in &page.changesets {
        changeset::write_text(*id, changeset, shown, out)?;
    }
    Ok(())
}

/// The warning that more changesets follow a person's history cut by `--limit`: with the
/// command that goes on, when it names few revisions.
fn more_follow(include: &[ChangesetId], exclude: &[ChangesetId], limit: Option<usize>) -> String {
    if include.len() + exclude.len() > MAX_SPELLED {
        return "more changesets follow: `urd log --json` with the same revisions and \
                --limit gives the range that goes on, in `rest`"
            .to_owned();
    }
    let mut line = String::from("urd log");
    for id in include {
        line.push(' ');
        line.push_str(&id.to_string());
    }
    for id in exclude {
        line.push_str(" --exclude ");
        line.push_str(&id.to_string());
    }
    if let Some(limit) = limit {
        let _ = write!(line, " --limit {limit}");
    }
    format!("more changesets follow: `{line}` shows the next")
}

/// The changesets that `args` names: those to start from and those to stop at; `None` when
/// it names no revision to start from and the repository has no history.
async fn range<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &LogArgs,
) -> Result<Option<(Vec<ChangesetId>, Vec<ChangesetId>)>, Failure> {
    // Every text is parsed before any is looked for.
    let revisions = parse_all(&args.revisions)?;
    let excluded = parse_all(&args.exclude)?;
    let mut resolver = Resolver::new(api, location);
    let mut include = Vec::with_capacity(revisions.len());
    for (text, revision) in &revisions {
        include.push(resolver.resolve(text, revision).await?);
    }
    let mut exclude = Vec::with_capacity(excluded.len());
    for (text, revision) in &excluded {
        exclude.push(resolver.resolve(text, revision).await?);
    }
    if include.is_empty() {
        match resolver.head().await? {
            Some(head) => include.push(head),
            None => return Ok(None),
        }
    }
    Ok(Some((include, exclude)))
}

/// Parses each of `texts` as a revision.
fn parse_all(texts: &[String]) -> Result<Vec<(&str, revision::Revision)>, Failure> {
    texts
        .iter()
        .map(|text| Ok((text.as_str(), revision::revision(text)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u8) -> Vec<ChangesetId> {
        (0..n)
            .map(|byte| ChangesetId::from_hash(urd_types::Hash::from_bytes([byte; 32])))
            .collect()
    }

    #[test]
    fn the_command_that_goes_on_is_spelled_for_eight_revisions_or_fewer() {
        let (include, exclude) = (ids(5), ids(3));
        let line = more_follow(&include, &exclude, Some(10));
        assert!(line.starts_with(&format!("more changesets follow: `urd log {} ", include[0])));
        assert_eq!(line.matches(" --exclude ").count(), 3, "{line}");
        assert!(line.ends_with(" --limit 10` shows the next"), "{line}");
        assert_eq!(
            more_follow(&ids(6), &ids(3), Some(10)),
            "more changesets follow: `urd log --json` with the same revisions and --limit \
             gives the range that goes on, in `rest`"
        );
    }
}
