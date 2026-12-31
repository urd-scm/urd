//! The service of the readable views, `urd.view.v1.View`: what `urd-view` computes over a
//! repository's interface, written as the plain messages of `urd-proto`.
//!
//! It is served beside the repository's service, by the same router and handlers, at the
//! same paths: `/mono/urd.view.v1.View/Diff` is the diff of the repository `mono`. It reads
//! a request as the repository's service does (an id has the length of an id, a path is a
//! path), refuses what does not read with `invalid_argument`, and answers a failure of the
//! repository with its error as the detail, as the repository's service does. A view never
//! writes.

use std::future::Future;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use urd_engine::{HistoryRange, MAX_PAGE, RepoApi};
use urd_proto::view::v1 as pv;
use urd_types::agent::Agent;
use urd_types::changeset::{FileKind, Person, Provenance, Timestamp};
use urd_types::id::{ChangesetId, Id, Kind as IdKind};
use urd_types::tree::File;
use urd_view::changeset::Decoded;
use urd_view::diff::{self, DiffError, FileDiff, Hunk, Kind, Line, LineKind, Old, Omitted};
use urd_view::resolve::{Ambiguity, Resolver, Unresolved};
use urd_view::revision::{Revision, RevisionError};

use crate::errors::to_connect;
use crate::server::{Handlers, Resolve};
use crate::wire::{count, id, id_bytes, ids, maybe_id, maybe_path, size};

/// How many items a page of history or of a diff holds when the request's limit is 0.
pub const DEFAULT_PAGE: usize = 100;

/// The trait of the service, one method per call, each handed to the function of the same
/// name in [`calls`].
macro_rules! handlers {
    ($($method:ident: $request:ident => $response:ident,)*) => {
        #[allow(refining_impl_trait, reason = "each answer is of the call's own message")]
        impl<R: Resolve> pv::View for Handlers<R> {
            $(
                fn $method(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pv::$request>,
                ) -> impl Future<Output = ServiceResult<pv::$response>> + Send {
                    let request = request.to_owned_message();
                    async move {
                        let repo = self.repo(&ctx)?;
                        Response::ok(calls::$method(&*repo, request).await?)
                    }
                }
            )*
        }
    };
}

handlers! {
    changesets: ChangesetsRequest => ChangesetsResponse,
    history: HistoryRequest => HistoryResponse,
    diff: DiffRequest => DiffResponse,
    resolve: ResolveRequest => ResolveResponse,
}

/// The limit of a page that a request gives as `limit`: [`DEFAULT_PAGE`] for 0, and at
/// most [`MAX_PAGE`].
fn page_limit(limit: u64) -> usize {
    match limit {
        0 => DEFAULT_PAGE,
        limit => size(limit).min(MAX_PAGE),
    }
}

/// Each call: its request read, the view computed, its answer written.
mod calls {
    use super::{
        ConnectError, DiffError, Old, RepoApi, Resolver, Revision, Unresolved, ambiguous_message,
        changeset_message, diff, diff_message, id, id_message, ids, invalid_message, maybe_id,
        maybe_path, page_limit, pv, range_message, to_connect, unknown_message,
    };

    /// What a call gives.
    type Answer<T> = Result<T, ConnectError>;

    pub(super) async fn changesets<A: RepoApi>(
        repo: &A,
        request: pv::ChangesetsRequest,
    ) -> Answer<pv::ChangesetsResponse> {
        let ids = ids(&request.ids, "ids")?;
        let decoded = urd_view::changeset::changesets(repo, &ids)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pv::ChangesetsResponse {
            changesets: decoded
                .iter()
                .map(|decoded| pv::MaybeChangeset {
                    changeset: decoded
                        .as_ref()
                        .map_or_else(buffa::MessageField::none, |decoded| {
                            buffa::MessageField::some(changeset_message(decoded))
                        }),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    pub(super) async fn history<A: RepoApi>(
        repo: &A,
        request: pv::HistoryRequest,
    ) -> Answer<pv::HistoryResponse> {
        let include = ids(&request.include, "include")?;
        let exclude = ids(&request.exclude, "exclude")?;
        let path = maybe_path(request.path.as_deref(), "path")?;
        let page = urd_view::history::page(
            repo,
            &include,
            &exclude,
            page_limit(request.limit),
            path.as_ref(),
        )
        .await
        .map_err(|error| to_connect(&error))?;
        Ok(pv::HistoryResponse {
            changesets: page.changesets.iter().map(changeset_message).collect(),
            rest: page
                .rest
                .as_ref()
                .map_or_else(buffa::MessageField::none, |rest| {
                    buffa::MessageField::some(range_message(rest))
                }),
            ..Default::default()
        })
    }

    pub(super) async fn diff<A: RepoApi>(
        repo: &A,
        request: pv::DiffRequest,
    ) -> Answer<pv::DiffResponse> {
        let old = match maybe_id(request.from.as_deref(), "from")? {
            Some(from) => Old::Changeset(from),
            None => Old::FirstParent,
        };
        let new = id(&request.to, "to")?;
        let after = maybe_path(request.after.as_deref(), "after")?;
        let asked = diff::Asked {
            old,
            new,
            after: after.as_ref(),
            limit: page_limit(request.limit),
            context: request.context.unwrap_or(diff::CONTEXT),
            limits: diff::LIMITS,
        };
        let page = diff::page(repo, &asked)
            .await
            .map_err(|error| match error {
                DiffError::Failed(error) => to_connect(&error),
                // A tree names contents the repository lacks: no error of the repository's
                // says it, so the code alone does.
                missing @ DiffError::Missing { .. } => ConnectError::data_loss(missing.to_string()),
            })?;
        Ok(diff_message(&page, &asked.limits))
    }

    pub(super) async fn resolve<A: RepoApi>(
        repo: &A,
        request: pv::ResolveRequest,
    ) -> Answer<pv::ResolveResponse> {
        use pv::resolve_response::Outcome;
        let outcome = match request.revision.parse::<Revision>() {
            Err(invalid) => Outcome::Invalid(Box::new(invalid_message(&invalid))),
            Ok(revision) => match Resolver::new(repo).resolve(&revision).await {
                Ok(id) => Outcome::Changeset(Box::new(id_message(id))),
                Err(Unresolved::Failed(error)) => return Err(to_connect(&error)),
                Err(Unresolved::Ambiguous(ambiguity)) => {
                    Outcome::Ambiguous(Box::new(ambiguous_message(&ambiguity)))
                }
                Err(unresolved) => Outcome::Unknown(Box::new(unknown_message(&unresolved))),
            },
        };
        Ok(pv::ResolveResponse {
            outcome: Some(outcome),
            ..Default::default()
        })
    }
}

/// An id, for the wire: its bytes and its hex digits.
fn id_message<K: IdKind>(id: Id<K>) -> pv::Id {
    pv::Id {
        value: id_bytes(id),
        hex: id.to_string(),
        ..Default::default()
    }
}

/// A time, for the wire: whole seconds, the milliseconds past them, the offset.
fn time_message(time: Timestamp) -> pv::Time {
    pv::Time {
        seconds: time.millis.div_euclid(1000),
        // From 0 to 999.
        millis: u32::try_from(time.millis.rem_euclid(1000)).unwrap_or_default(),
        offset_minutes: i32::from(time.offset_minutes),
        ..Default::default()
    }
}

/// A person and a time, for the wire.
fn person_message(person: &Person, time: Timestamp) -> pv::Person {
    pv::Person {
        name: person.name.clone(),
        email: person.email.clone(),
        time: buffa::MessageField::some(time_message(time)),
        ..Default::default()
    }
}

/// A changeset decoded, for the wire.
fn changeset_message(decoded: &Decoded) -> pv::Changeset {
    let changeset = &decoded.changeset;
    let committer = changeset.committer.as_ref().unwrap_or(&changeset.author);
    let commit_time = changeset.commit_time.unwrap_or(changeset.author_time);
    pv::Changeset {
        id: buffa::MessageField::some(id_message(decoded.id)),
        parents: changeset.parents.iter().map(|&id| id_message(id)).collect(),
        author: buffa::MessageField::some(person_message(&changeset.author, changeset.author_time)),
        committer: buffa::MessageField::some(person_message(committer, commit_time)),
        message: changeset.message.clone(),
        files: buffa::MessageField::some(pv::FileCounts {
            modified: decoded.files.modified,
            added: decoded.files.added,
            removed: decoded.files.removed,
            ..Default::default()
        }),
        change: changeset
            .change_id
            .map_or_else(buffa::MessageField::none, |change| {
                buffa::MessageField::some(pv::ChangeId {
                    value: change.as_bytes().to_vec(),
                    text: change.to_string(),
                    ..Default::default()
                })
            }),
        agent: changeset
            .provenance
            .as_ref()
            .and_then(agent_message)
            .map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        ..Default::default()
    }
}

/// The agent a changeset's provenance names, for the wire: none if it names no model, or
/// what it records is not what an agent may give.
fn agent_message(provenance: &Provenance) -> Option<pv::Agent> {
    let agent = Agent::from_provenance(provenance).ok()??;
    Some(pv::Agent {
        model: agent.model.as_str().to_owned(),
        id: agent.id.as_ref().map(|id| id.as_str().to_owned()),
        program: agent
            .program
            .as_ref()
            .map(|program| program.as_str().to_owned()),
        ..Default::default()
    })
}

/// A range of history, for the wire.
fn range_message(range: &HistoryRange) -> pv::HistoryRange {
    let all = |ids: &[ChangesetId]| ids.iter().map(|&id| id_message(id)).collect();
    pv::HistoryRange {
        include: all(&range.include),
        exclude: all(&range.exclude),
        ..Default::default()
    }
}

/// A page of a diff held to `limits`, for the wire.
fn diff_message(page: &diff::Page, limits: &diff::Limits) -> pv::DiffResponse {
    pv::DiffResponse {
        from: page.from.map_or_else(buffa::MessageField::none, |from| {
            buffa::MessageField::some(id_message(from))
        }),
        to: buffa::MessageField::some(id_message(page.to)),
        files: page.files.iter().map(file_diff_message).collect(),
        more: page.more,
        limits: buffa::MessageField::some(pv::DiffLimits {
            files: count(limits.files),
            lines: limits.lines,
            file_lines: limits.file_lines,
            file_bytes: limits.file_bytes,
            bytes: limits.bytes,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A side of a file, for the wire.
fn side_message(file: &File) -> pv::FileSide {
    pv::FileSide {
        content: buffa::MessageField::some(id_message(file.content)),
        size: file.size,
        kind: buffa::EnumValue::Known(match file.kind {
            FileKind::Regular => pv::FileKind::FILE_KIND_REGULAR,
            FileKind::Executable => pv::FileKind::FILE_KIND_EXECUTABLE,
            FileKind::Symlink => pv::FileKind::FILE_KIND_SYMLINK,
        }),
        ..Default::default()
    }
}

/// A file that differs, for the wire.
fn file_diff_message(file: &FileDiff) -> pv::FileDiff {
    pv::FileDiff {
        path: file.path.as_str().to_owned(),
        change: buffa::EnumValue::Known(match file.kind {
            Kind::Added => pv::Change::CHANGE_ADDED,
            Kind::Removed => pv::Change::CHANGE_REMOVED,
            Kind::Modified => pv::Change::CHANGE_MODIFIED,
            Kind::ModeChanged => pv::Change::CHANGE_MODE_CHANGED,
            Kind::Renamed => pv::Change::CHANGE_RENAMED,
            Kind::Copied => pv::Change::CHANGE_COPIED,
        }),
        before: file
            .before
            .as_ref()
            .map_or_else(buffa::MessageField::none, |file| {
                buffa::MessageField::some(side_message(file))
            }),
        after: file
            .after
            .as_ref()
            .map_or_else(buffa::MessageField::none, |file| {
                buffa::MessageField::some(side_message(file))
            }),
        from_path: file.from_path.as_ref().map(|path| path.as_str().to_owned()),
        omitted: buffa::EnumValue::Known(match file.omitted {
            None => pv::Omitted::OMITTED_NONE,
            Some(Omitted::Binary) => pv::Omitted::OMITTED_BINARY,
            Some(Omitted::TooLarge) => pv::Omitted::OMITTED_TOO_LARGE,
            Some(Omitted::TooManyLines) => pv::Omitted::OMITTED_TOO_MANY_LINES,
            Some(Omitted::PageFiles) => pv::Omitted::OMITTED_PAGE_FILES,
            Some(Omitted::PageLines) => pv::Omitted::OMITTED_PAGE_LINES,
            Some(Omitted::PageBytes) => pv::Omitted::OMITTED_PAGE_BYTES,
            Some(Omitted::Restricted) => pv::Omitted::OMITTED_RESTRICTED,
        }),
        hunks: file.hunks.iter().map(hunk_message).collect(),
        added_lines: file.added,
        removed_lines: file.removed,
        ..Default::default()
    }
}

/// A hunk, for the wire: its lines numbered from 1.
fn hunk_message(hunk: &Hunk) -> pv::Hunk {
    let len = |range: &std::ops::Range<u32>| range.end - range.start;
    pv::Hunk {
        before_start: hunk.before.start + 1,
        before_lines: len(&hunk.before),
        after_start: hunk.after.start + 1,
        after_lines: len(&hunk.after),
        lines: hunk.lines.iter().map(line_message).collect(),
        ..Default::default()
    }
}

/// A line of a hunk, for the wire: its text, and its bytes if they are not UTF-8.
fn line_message(line: &Line) -> pv::Line {
    let (text, raw) = match std::str::from_utf8(&line.bytes) {
        Ok(text) => (text.to_owned(), None),
        Err(_) => (
            String::from_utf8_lossy(&line.bytes).into_owned(),
            Some(line.bytes.clone()),
        ),
    };
    pv::Line {
        kind: buffa::EnumValue::Known(match line.kind {
            LineKind::Unchanged => pv::LineKind::LINE_KIND_UNCHANGED,
            LineKind::Added => pv::LineKind::LINE_KIND_ADDED,
            LineKind::Removed => pv::LineKind::LINE_KIND_REMOVED,
        }),
        text,
        raw,
        no_newline: !line.newline,
        ..Default::default()
    }
}

/// Why a text is not a revision, for the wire.
fn invalid_message(invalid: &RevisionError) -> pv::Invalid {
    pv::Invalid {
        position: u32::try_from(invalid.position).unwrap_or(u32::MAX),
        expected: invalid.expected.to_string(),
        ..Default::default()
    }
}

/// Why a revision names no changeset, for the wire.
fn unknown_message(unresolved: &Unresolved) -> pv::Unknown {
    use pv::UnknownReason as R;
    let (reason, from) = match unresolved {
        Unresolved::NoHistory => (R::UNKNOWN_REASON_NO_HISTORY, None),
        Unresolved::NoMatch { .. } => (R::UNKNOWN_REASON_NO_MATCH, None),
        Unresolved::NoName { .. } => (R::UNKNOWN_REASON_NO_NAME, None),
        Unresolved::NoRef { .. } => (R::UNKNOWN_REASON_NO_REF, None),
        Unresolved::NoTag { .. } => (R::UNKNOWN_REASON_NO_TAG, None),
        Unresolved::UnknownSource { .. } => (R::UNKNOWN_REASON_UNKNOWN_SOURCE, None),
        Unresolved::NotMapped { .. } => (R::UNKNOWN_REASON_NOT_MAPPED, None),
        Unresolved::PastRoot { from, .. } => (R::UNKNOWN_REASON_PAST_ROOT, Some(*from)),
        Unresolved::Ambiguous(_) | Unresolved::Failed(_) => (R::UNKNOWN_REASON_UNSPECIFIED, None),
    };
    pv::Unknown {
        reason: buffa::EnumValue::Known(reason),
        from: from.map_or_else(buffa::MessageField::none, |from| {
            buffa::MessageField::some(id_message(from))
        }),
        ..Default::default()
    }
}

/// What an ambiguous revision names, for the wire.
fn ambiguous_message(ambiguity: &Ambiguity) -> pv::Ambiguous {
    let of = |id: ChangesetId, source: Option<String>| pv::Match {
        changeset: buffa::MessageField::some(id_message(id)),
        source_id: source,
        ..Default::default()
    };
    let (matches, more) = match ambiguity {
        Ambiguity::Ids { first, more, .. } | Ambiguity::NameAndIds { first, more, .. } => {
            (first.iter().map(|&id| of(id, None)).collect(), *more)
        }
        Ambiguity::RefAndTag { .. } => (Vec::new(), false),
        Ambiguity::Mapped { first, more, .. } => (
            first
                .iter()
                .map(|(source, id)| of(*id, Some(source.to_string())))
                .collect(),
            *more,
        ),
    };
    pv::Ambiguous {
        forms: ambiguity.forms(),
        matches,
        more,
        ..Default::default()
    }
}
