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
//!
//! With `--versions`, the versions of the changeset's change instead, oldest first, as the
//! repository records them: the commit that made the first, then each amend, each rebase
//! under an amend below it, and the land, each with the version it came from, who made it
//! and when. At most `--limit` (100 if absent, 1,000 at most); `more` says whether more
//! follow. A changeset without a change id, or whose change has no version recorded (never
//! amended, rebased or landed as another changeset, or kept by a server of an earlier
//! version), is its only version, made by its commit. The answer is the document
//! `urd.versions.v1`.

use std::io;

use serde::Serialize;
use urd_engine::RepoApi;
use urd_env::Env;
use urd_types::changeset::{Changeset, Timestamp};
use urd_types::id::ChangesetId;

use crate::changeset::{self, ChangesetEntry, Shown, time_text};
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
use crate::output::{Answer, Document, Parts, Stop};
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
    /// The paths of the page where it, or its first parent, holds a conflict, which
    /// `changes` leaves out, in the order of paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicted: Vec<diff::ConflictedEntry>,
}

impl Document for Show {
    const SCHEMA: &'static str = "urd.show.v1";
}

/// A version of a change, as `urd show --versions` writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VersionEntry {
    /// The changeset of the version.
    pub changeset: String,
    /// What made it: `commit`, `amend`, `rebase` or `land`.
    pub cause: &'static str,
    /// The version it came from; `None` for the first.
    pub from: Option<String>,
    /// When it was made, in milliseconds since the Unix epoch: for the first, its
    /// committer's time.
    pub millis: i64,
    /// Who made it, as the repository knew the caller; `None` where it is not known.
    pub by: Option<String>,
}

/// The document of `urd show --versions`: the versions of the change of a changeset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Versions {
    /// The changeset named.
    pub changeset: String,
    /// Its change id, if it has one.
    pub change_id: Option<String>,
    /// The versions, oldest first.
    pub versions: Vec<VersionEntry>,
    /// Whether more follow the last one.
    pub more: bool,
    /// The minutes from UTC the times are shown at, for a person.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for Versions {
    const SCHEMA: &'static str = "urd.versions.v1";
}

impl Answer for Versions {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short = |id: &str| -> String {
            id.chars()
                .take(crate::commands::commit::SHORT_ID_DIGITS)
                .collect()
        };
        let Some(change) = &self.change_id else {
            return writeln!(
                out,
                "{} has no change id: it is the only version of its change",
                short(&self.changeset)
            );
        };
        writeln!(out, "versions of the change {change}:")?;
        for version in &self.versions {
            let from = version
                .from
                .as_deref()
                .map_or_else(String::new, |from| format!("from {}", short(from)));
            let when = time_text(Timestamp {
                millis: version.millis,
                offset_minutes: self.offset,
            });
            let by = version.by.as_deref().unwrap_or("-");
            let mark = if version.changeset == self.changeset {
                "*"
            } else {
                " "
            };
            writeln!(
                out,
                "{mark} {}  {:<6}  {from:<17}  {by}  {when}",
                short(&version.changeset),
                version.cause
            )?;
        }
        if self.more {
            writeln!(out, "  … more follow: --limit shows more")?;
        }
        Ok(())
    }
}

/// Runs `urd show --versions`: the versions of the change of the changeset `args` names.
///
/// # Errors
///
/// The failures of finding and opening the repository, of the revision and of the engine.
pub async fn versions<E: Env>(
    args: &ShowArgs,
    context: &mut Context<E>,
) -> Result<Versions, Failure> {
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let listed = versions_of(&repo.engine, &location, args).await;
    repo.close(context).await;
    let offset = context.utc_offset().unwrap_or(0);
    listed.map(|listed| Versions { offset, ..listed })
}

/// The versions of the change of the changeset `args` names, read through `api`.
///
/// # Errors
///
/// As [`versions`].
pub async fn versions_of<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &ShowArgs,
) -> Result<Versions, Failure> {
    let text = args.revision.as_deref().unwrap_or("@");
    let (id, changeset) = changeset(api, location, text).await?;
    let mut listed = Versions {
        changeset: id.to_string(),
        change_id: changeset.change_id.map(|change| change.to_string()),
        versions: Vec::new(),
        more: false,
        offset: 0,
    };
    if let Some(change) = changeset.change_id {
        let page = api
            .change_versions(change, None, document_limit(args.limit))
            .await
            .map_err(|error| engine_failure(&error, location))?;
        listed.versions = page
            .versions
            .iter()
            .map(|version| VersionEntry {
                changeset: version.changeset.to_string(),
                cause: version.cause.word(),
                from: version.from.map(|from| from.to_string()),
                millis: version.millis,
                by: version.by.clone(),
            })
            .collect();
        listed.more = page.more;
    }
    if listed.versions.is_empty() {
        listed.versions.push(VersionEntry {
            changeset: id.to_string(),
            cause: urd_engine::VersionCause::Commit.word(),
            from: None,
            millis: changeset
                .commit_time
                .map_or(changeset.author_time.millis, |time| time.millis),
            by: None,
        });
    }
    Ok(listed)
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
    let (changes, more, conflicted) = page?;
    Ok(Show {
        changeset: ChangesetEntry::of(id, &changeset, &names),
        changes,
        more,
        attestations: attestations?.filter(|listed| !listed.is_empty()),
        attachments: attachments?,
        conflicted,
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
