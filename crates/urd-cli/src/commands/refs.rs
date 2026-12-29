//! `urd refs [--after NAME] [--limit N]`: the refs, each with the changeset it is at.
//!
//! The refs come in the order of names, a page of the engine at a time: what a listing costs
//! follows what it gives, never the number of refs.
//!
//! **For a program**, a page of at most `--limit` refs (100 if absent, 1,000 at most), after
//! `--after` if given; `more` says whether refs follow, and the next page is asked with the
//! last ref's `name` as `--after`. Each ref has its name, its changeset, how it moves:
//! `forward` (only to a descendant of where it is) or `anywhere`, and the rules a land onto
//! it keeps, if it has any, as `urd ref rules` writes them.
//!
//! **For a person**, every ref, or `--limit` refs when given: a line each, the first digits
//! of its changeset's id, then its name, then a short marker of each rule of lands it has
//! (`tested`, `approvals:N`, `strict`, `squash`). When `--limit` stops it before the end, a
//! warning says how to go on.

use std::fmt::Write as _;
use std::io;

use serde::Serialize;
use urd_engine::{Moves, Ref, RefName, RepoApi};
use urd_env::Env;

use crate::cli::RefsArgs;
use crate::commands::commit::short;
use crate::commands::ref_rules::RulesEntry;
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::Failure;
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, engine_failure};
use crate::repository::Location;

/// The document of `urd refs`: a page of the refs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Refs {
    /// The refs, in the order of names.
    pub refs: Vec<RefEntry>,
    /// Whether more refs follow the last one.
    pub more: bool,
}

/// A ref, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RefEntry {
    /// Its name.
    pub name: String,
    /// The changeset it is at.
    pub changeset: String,
    /// How it moves: `forward` or `anywhere`.
    pub moves: &'static str,
    /// The rules a land onto it keeps; absent if it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<RulesEntry>,
}

impl Document for Refs {
    const SCHEMA: &'static str = "urd.refs.v1";
}

/// Runs `urd refs` for a program: one page.
///
/// # Errors
///
/// The failures of finding and opening the repository, and of the engine.
pub async fn document<E: Env>(args: &RefsArgs, context: &mut Context<E>) -> Result<Refs, Failure> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let page = page(&repo.engine, &location, args).await;
    repo.close(context).await;
    page
}

/// Runs `urd refs` for a person: the refs, written a page at a time to `parts`.
///
/// # Errors
///
/// The failures of [`document`]; the stops of the output.
pub async fn text<E: Env>(
    args: &RefsArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let written = write(&repo.engine, &location, args, parts, &mut warnings).await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The page of the refs that `args` asks for, read through `api`.
///
/// # Errors
///
/// As [`document`].
pub async fn page<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &RefsArgs,
) -> Result<Refs, Failure> {
    let page = api
        .refs(args.after.as_ref(), document_limit(args.limit))
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(Refs {
        refs: page
            .refs
            .iter()
            .map(|(name, found)| RefEntry {
                name: name.to_string(),
                changeset: found.head.to_string(),
                moves: moves_word(found.rules.moves),
                rules: Some(RulesEntry::of(&found.rules)).filter(|rules| !rules.is_empty()),
            })
            .collect(),
        more: page.more,
    })
}

/// Writes the refs that `args` asks for, read through `api`, to `parts`, a page at a time;
/// warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
pub async fn write<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &RefsArgs,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Stop> {
    let mut after = args.after.clone();
    let mut left = args.limit;
    loop {
        let page = api
            .refs(after.as_ref(), person_page(left))
            .await
            .map_err(|error| engine_failure(&error, location))?;
        parts.write(|out| write_lines(&page.refs, out))?;
        left = left.map(|left| left.saturating_sub(page.refs.len()));
        let Some((last, _)) = page.refs.last() else {
            return Ok(());
        };
        if !page.more {
            return Ok(());
        }
        if left == Some(0) {
            warnings.push(more_follow("refs", last));
            return Ok(());
        }
        after = Some(last.clone());
    }
}

/// Writes `refs` for a person: a line each, the short id of its changeset, then its name.
fn write_lines(refs: &[(RefName, Ref)], out: &mut dyn io::Write) -> io::Result<()> {
    let mut text = String::new();
    for (name, found) in refs {
        let markers = RulesEntry::of(&found.rules).markers();
        if markers.is_empty() {
            let _ = writeln!(text, "{}  {name}", short(&found.head));
        } else {
            let _ = writeln!(
                text,
                "{}  {name}  [{}]",
                short(&found.head),
                markers.join(" ")
            );
        }
    }
    out.write_all(text.as_bytes())
}

/// The word of how a ref moves.
pub fn moves_word(moves: Moves) -> &'static str {
    match moves {
        Moves::Forward => "forward",
        Moves::Anywhere => "anywhere",
    }
}

/// The warning that more `what` follow a person's listing cut by `--limit` after `last`.
pub(crate) fn more_follow(what: &str, last: &RefName) -> String {
    format!("more {what} follow: `--after {last}` goes on")
}
