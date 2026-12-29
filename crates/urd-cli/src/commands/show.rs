//! `urd show [REVISION] [--after PATH] [--limit N] [--context N]`: a changeset, and what it
//! changed.
//!
//! The changeset is `REVISION`, or `@` if none is given (which names nothing in a
//! repository without history: `unknown-revision`). What it changed is what it records:
//! the files that differ between the tree of its first parent (the tree of no file, for a
//! root) and its own. A merge is compared with its first parent alone.
//!
//! **For a program**, the changeset as `urd log` writes one, and a page of the files that
//! differ, as `urd diff` writes them: at most `--limit` (100 if absent, 1,000 at most),
//! after `--after` if given; `more` says whether more follow.
//!
//! **For a person**, the changeset as `urd log` prints it, with the commit it was imported
//! from as a revision names it (`git#1a2b3c4d5e6f`), then the patch (see
//! [`patch`](crate::patch)), written a file at a time. With `--after`, the answer goes on
//! from an earlier one: the patch alone, from that path on.
//!
//! Either way, the changeset comes with the refs and tags at it, read beside it (see
//! [`names`](crate::names)), and with the attestations of its change and of its tree when it
//! has any (see [`attest`]): for a person, after the changeset; for a program, as
//! `attestations`, as `urd attestations` writes them. And with the attachments of its
//! change, by its change id, when it has any (see [`attach`]): for a person, one line each
//! after the attestations; for a program, as `attachments`, as `urd attachments` writes
//! them. A repository that keeps none, as a server of an earlier version, shows none.

use serde::Serialize;
use urd_engine::RepoApi;
use urd_env::Env;
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use crate::changeset::{self, ChangesetEntry, Shown};
use crate::cli::ShowArgs;
use crate::commands::attach::{self, AttachmentEntry};
use crate::commands::attest::{self, AttestationsEntry};
use crate::commands::commit::short;
use crate::commands::diff::{self, Asked};
use crate::commands::document_limit;
use crate::commands::status::ChangeEntry;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::names::Names;
use crate::output::{Document, Parts, Stop};
use crate::repo::{self, engine_failure, store_dir};
use crate::repository::Location;
use crate::resolve::Resolver;

/// The document of `urd show`: a changeset, and a page of what it changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Show {
    /// The changeset.
    pub changeset: ChangesetEntry,
    /// The files it changed against its first parent, in the order of paths.
    pub changes: Vec<ChangeEntry>,
    /// Whether more files follow the last one.
    pub more: bool,
    /// The attestations of its change and of its tree, if it has any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attestations: Option<AttestationsEntry>,
    /// The attachments of its change, if it has any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentEntry>,
}

impl Document for Show {
    const SCHEMA: &'static str = "urd.show.v1";
}

/// Runs `urd show` for a program: the changeset and one page of its changes.
///
/// # Errors
///
/// The failures of finding and opening the repository, of the revision and of the engine.
pub async fn document<E: Env>(args: &ShowArgs, context: &mut Context<E>) -> Result<Show, Failure> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let page = page(&repo.engine, &location, args).await;
    repo.close(context).await;
    page
}

/// Runs `urd show` for a person: the changeset and its patch, written to `parts`.
///
/// # Errors
///
/// The failures of [`document`]; the stops of the output.
pub async fn text<E: Env>(
    args: &ShowArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let mut warnings = Vec::new();
    let offset = || context.utc_offset().unwrap_or(0);
    let written = write(&repo.engine, &location, args, parts, &mut warnings, offset).await;
    repo.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

/// The changeset that `args` names and a page of its changes, read through `api`.
///
/// # Errors
///
/// As [`document`].
pub async fn page<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ShowArgs,
) -> Result<Show, Failure> {
    let ((id, changeset), names) = named(api, location, args).await?;
    let first = changeset.parents.first().copied();
    let (page, attestations, attachments) = tokio::join!(
        diff::tree_page(
            api,
            location,
            first,
            id,
            args.after.as_ref(),
            document_limit(args.limit),
        ),
        attest::of_changeset(api, id, location),
        attach::of_change(api, changeset.change_id, location)
    );
    let (changes, more) = page?;
    Ok(Show {
        changeset: ChangesetEntry::of(id, &changeset, &names),
        changes,
        more,
        attestations: attestations?.filter(|listed| !listed.is_empty()),
        attachments: attachments?,
    })
}

/// Writes the changeset that `args` names, its attestations, the attachments of its change
/// and its patch, read through `api`, to `parts`, the times of the attestations and the
/// attachments at the minutes from UTC that `offset` tells, asked only if there are any;
/// warnings go to `warnings`.
///
/// # Errors
///
/// As [`text`].
pub async fn write<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ShowArgs,
    parts: &mut Parts<'_>,
    warnings: &mut Vec<String>,
    offset: impl FnOnce() -> i16,
) -> Result<(), Stop> {
    let ((id, changeset), names) = named(api, location, args).await?;
    if args.after.is_none() {
        let shown = Shown {
            names: &names,
            imported: true,
        };
        parts.write(|out| changeset::write_text(id, &changeset, shown, out))?;
        let (attestations, attachments) = tokio::join!(
            attest::of_changeset(api, id, location),
            attach::of_change(api, changeset.change_id, location)
        );
        let attestations = attestations?.filter(|listed| !listed.is_empty());
        let attachments = attachments?;
        if attestations.is_some() || !attachments.is_empty() {
            let offset = offset();
            if let Some(listed) = attestations {
                parts.write(|out| writeln!(out, "{}", listed.text(offset)))?;
            }
            if let (Some(change), false) = (changeset.change_id, attachments.is_empty()) {
                let title = format!("attachments of the change {change}");
                let text = attach::lines(&title, &attachments, offset);
                parts.write(|out| writeln!(out, "{text}"))?;
            }
        }
    }
    let asked = Asked {
        after: args.after.as_ref(),
        limit: args.limit,
        context: args.context.unwrap_or(urd_text::CONTEXT),
    };
    let first = changeset.parents.first().copied();
    diff::write_trees(api, location, first, id, &asked, parts, warnings).await
}

/// The changeset that `args` names, and its object; and the names of the repository, read
/// beside it.
async fn named<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ShowArgs,
) -> Result<((ChangesetId, Changeset), Names), Failure> {
    let text = args.revision.as_deref().unwrap_or("@");
    let (changeset, names) =
        tokio::join!(changeset(api, location, text), Names::read(api, location));
    Ok((changeset?, names?))
}

/// The changeset that `text` names, and its object.
async fn changeset<A: RepoApi>(
    api: &A,
    location: &Location,
    text: &str,
) -> Result<(ChangesetId, Changeset), Failure> {
    let id = Resolver::new(api, location).parse(text).await?;
    let found = api
        .changesets(&[id])
        .await
        .map_err(|error| engine_failure(&error, location))?;
    match found.into_iter().next().flatten() {
        Some(changeset) => Ok((id, changeset)),
        // It was found known: its object must be there.
        None => Err(Failure::new(
            format!(
                "the repository is damaged: the changeset {} is known, but can't be read",
                short(&id)
            ),
            None,
            Details::DamagedRepository {
                path: store_dir(location),
            },
        )),
    }
}
