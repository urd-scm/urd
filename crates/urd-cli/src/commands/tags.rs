//! `urd tags [--after NAME] [--limit N]`: the tags, each with the changeset it names, and
//! for an annotated one who made it, when, and why.
//!
//! The tags come in the order of names, a page of the engine at a time: what a listing costs
//! follows what it gives, never the number of tags.
//!
//! **For a program**, a page of at most `--limit` tags (100 if absent, 1,000 at most), after
//! `--after` if given; `more` says whether tags follow, and the next page is asked with the
//! last tag's `name` as `--after`. Each tag has its name and its changeset; an annotated one
//! its annotation: the tagger and the time, `null` for a tag that does not say (as git's
//! oldest), and the whole message. What an import kept besides, to write the tag back as it
//! was, is not given.
//!
//! **For a person**, every tag, or `--limit` tags when given: a line each, the first digits of
//! its changeset's id, its name, and for an annotated one the time and the tagger, then the
//! first line of its message. When `--limit` stops it before the end, a warning says how to
//! go on.

use std::fmt::Write as _;
use std::io;

use serde::Serialize;
use urd_engine::{RefName, RepoApi, Tag};
use urd_env::Env;

use crate::changeset::{PersonEntry, TimeEntry, time_text};
use crate::cli::TagsArgs;
use crate::commands::commit::short;
use crate::commands::refs::more_follow;
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::Failure;
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, engine_failure};
use crate::repository::Location;

/// The document of `urd tags`: a page of the tags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tags {
    /// The tags, in the order of names.
    pub tags: Vec<TagEntry>,
    /// Whether more tags follow the last one.
    pub more: bool,
}

/// A tag, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TagEntry {
    /// Its name.
    pub name: String,
    /// The changeset it names.
    pub changeset: String,
    /// What an annotated tag says besides: `None` for a tag that is only a name.
    pub annotation: Option<AnnotationEntry>,
}

/// The annotation of a tag, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AnnotationEntry {
    /// Who made the tag, if it says.
    pub tagger: Option<PersonEntry>,
    /// When, if it says: with the tagger, or neither.
    pub tagger_time: Option<TimeEntry>,
    /// The message.
    pub message: String,
}

impl Document for Tags {
    const SCHEMA: &'static str = "urd.tags.v1";
}

/// Runs `urd tags` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, and of the engine.
pub async fn document<E: Env>(args: &TagsArgs, context: &mut Context<E>) -> Result<Tags, Failure> {
    let location = context.repository().await?;
    let env = context.env().clone();
    let repo = repo::open_reading(&env, &location).await?;
    let page = page(&repo.engine, &location, args).await;
    repo.close(context).await;
    page
}

/// Runs `urd tags` for a person: the tags, written a page at a time to `parts`.
///
/// # Errors
///
/// The failures of [`document`]; the stops of the output.
pub async fn text<E: Env>(
    args: &TagsArgs,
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

/// The page of the tags that `args` asks for, read through `api`.
///
/// # Errors
///
/// As [`document`].
pub async fn page<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &TagsArgs,
) -> Result<Tags, Failure> {
    let page = api
        .tags(args.after.as_ref(), document_limit(args.limit))
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(Tags {
        tags: page
            .tags
            .iter()
            .map(|(name, tag)| entry(name, tag))
            .collect(),
        more: page.more,
    })
}

/// The entry of the tag `name`, `tag`, in a document.
fn entry(name: &RefName, tag: &Tag) -> TagEntry {
    TagEntry {
        name: name.to_string(),
        changeset: tag.changeset.to_string(),
        annotation: tag.annotation.as_ref().map(|annotation| AnnotationEntry {
            tagger: annotation.tagger.as_ref().map(|tagger| PersonEntry {
                name: tagger.person.name.clone(),
                email: tagger.person.email.clone(),
            }),
            tagger_time: annotation.tagger.as_ref().map(|tagger| TimeEntry {
                millis: tagger.time.millis,
                offset_minutes: tagger.time.offset_minutes,
            }),
            message: annotation.message.clone(),
        }),
    }
}

/// Writes the tags that `args` asks for, read through `api`, to `parts`, a page at a time;
/// warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
pub async fn write<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &TagsArgs,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let mut after = args.after.clone();
    let mut left = args.limit;
    loop {
        let page = api
            .tags(after.as_ref(), person_page(left))
            .await
            .map_err(|error| engine_failure(&error, location))?;
        parts.write(|out| write_lines(&page.tags, out))?;
        left = left.map(|left| left.saturating_sub(page.tags.len()));
        let Some((last, _)) = page.tags.last() else {
            return Ok(());
        };
        if !page.more {
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(more_follow("tags", last));
            return Ok(());
        }
        after = Some(last.clone());
    }
}

/// Writes `tags` for a person: a line each, the short id of its changeset and its name; for
/// an annotated tag, its time and tagger if it says, and the first line of its message.
fn write_lines(tags: &[(RefName, Tag)], out: &mut dyn io::Write) -> io::Result<()> {
    let mut text = String::new();
    for (name, tag) in tags {
        let _ = write!(text, "{}  {name}", short(&tag.changeset));
        if let Some(annotation) = &tag.annotation {
            if let Some(tagger) = &annotation.tagger {
                let person = &tagger.person;
                let _ = write!(
                    text,
                    "  {}  {} <{}>",
                    time_text(tagger.time),
                    person.name,
                    person.email
                );
            }
            if let Some(line) = annotation.message.lines().next()
                && !line.is_empty()
            {
                let _ = write!(text, "  {line}");
            }
        }
        text.push('\n');
    }
    out.write_all(text.as_bytes())
}
