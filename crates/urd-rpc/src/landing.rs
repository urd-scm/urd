//! A land on the wire: its request, its answer and its refusals, each way. Every value read
//! is checked as the engine's own: ids of 32 bytes, names and paths by their rules.

use urd_engine::{
    AttestationKind, Conflict, ConflictContext, ConflictHunk, ConflictKind, LandMergedFile,
    LandRefusal, LandRequest, Landed, MAX_UNCOUNTED, NotCounted, OtherChange, Step, Unapproved,
    Uncounted,
};
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;
use urd_types::id::PatchId;

use crate::wire::{self, Bad, Read, count, id, id_bytes, size};

/// An approval that did not count, for the wire.
fn uncounted_message(one: &Uncounted) -> pe::Uncounted {
    use pe::NotCounted as N;
    pe::Uncounted {
        by: one.by.clone(),
        agent: one
            .agent
            .as_ref()
            .map_or_else(buffa::MessageField::none, |agent| {
                buffa::MessageField::some(wire::agent_message(agent))
            }),
        why: buffa::EnumValue::Known(match one.why {
            NotCounted::Revoked => N::NOT_COUNTED_REVOKED,
            NotCounted::Expired => N::NOT_COUNTED_EXPIRED,
            NotCounted::NotWriter => N::NOT_COUNTED_NOT_WRITER,
            NotCounted::NotApprover => N::NOT_COUNTED_NOT_APPROVER,
            NotCounted::Own => N::NOT_COUNTED_OWN,
            NotCounted::PersonRefused => N::NOT_COUNTED_PERSON_REFUSED,
            NotCounted::AgentRefused => N::NOT_COUNTED_AGENT_REFUSED,
            NotCounted::ModelRefused => N::NOT_COUNTED_MODEL_REFUSED,
            NotCounted::SamePerson => N::NOT_COUNTED_SAME_PERSON,
        }),
        ..Default::default()
    }
}

/// The approvals that did not count, from the wire: at most as many as a refusal names,
/// each by a user, for a reason this version knows.
fn uncounted(messages: &[pe::Uncounted]) -> Read<Vec<Uncounted>> {
    use pe::NotCounted as N;
    if messages.len() > MAX_UNCOUNTED {
        return Err(Bad::new("uncounted", format!("more than {MAX_UNCOUNTED}")));
    }
    messages
        .iter()
        .map(|one| {
            if !urd_engine::is_user_name(&one.by) {
                return Err(Bad::new("uncounted.by", "a user's name"));
            }
            let why = match one.why {
                buffa::EnumValue::Known(N::NOT_COUNTED_REVOKED) => NotCounted::Revoked,
                buffa::EnumValue::Known(N::NOT_COUNTED_EXPIRED) => NotCounted::Expired,
                buffa::EnumValue::Known(N::NOT_COUNTED_NOT_WRITER) => NotCounted::NotWriter,
                buffa::EnumValue::Known(N::NOT_COUNTED_NOT_APPROVER) => NotCounted::NotApprover,
                buffa::EnumValue::Known(N::NOT_COUNTED_OWN) => NotCounted::Own,
                buffa::EnumValue::Known(N::NOT_COUNTED_PERSON_REFUSED) => NotCounted::PersonRefused,
                buffa::EnumValue::Known(N::NOT_COUNTED_AGENT_REFUSED) => NotCounted::AgentRefused,
                buffa::EnumValue::Known(N::NOT_COUNTED_MODEL_REFUSED) => NotCounted::ModelRefused,
                buffa::EnumValue::Known(N::NOT_COUNTED_SAME_PERSON) => NotCounted::SamePerson,
                _ => {
                    return Err(Bad::new(
                        "uncounted.why",
                        "a reason this version does not know",
                    ));
                }
            };
            Ok(Uncounted {
                by: one.by.clone(),
                agent: wire::agent(one.agent.as_option(), "uncounted.agent")?,
                why,
            })
        })
        .collect()
}

/// A request to land, for the wire.
pub(crate) fn request_message(request: &LandRequest) -> pb::LandRequest {
    pb::LandRequest {
        workspace: request.workspace.as_str().to_owned(),
        expected: request.expected,
        onto: request.onto.as_str().to_owned(),
        squash: request.squash,
        message: request.message.clone(),
        agent: request
            .agent
            .as_ref()
            .map_or_else(buffa::MessageField::none, |agent| {
                buffa::MessageField::some(wire::agent_message(agent))
            }),
        ..Default::default()
    }
}

/// A request to land, from the wire.
pub(crate) fn request(message: &pb::LandRequest) -> Read<LandRequest> {
    Ok(LandRequest {
        workspace: wire::workspace_name(&message.workspace)?,
        expected: message.expected,
        onto: wire::ref_name(&message.onto, "onto")?,
        squash: message.squash,
        message: message.message.clone(),
        agent: wire::agent(message.agent.as_option(), "agent")?.map(Box::new),
    })
}

/// What a land did, for the wire.
pub(crate) fn landed_message(landed: &Landed) -> pb::LandResponse {
    pb::LandResponse {
        before: buffa::MessageField::some(wire::ref_message(&landed.before)),
        after: buffa::MessageField::some(wire::ref_message(&landed.after)),
        landed: landed
            .landed
            .iter()
            .map(|&(original, made)| pb::LandedPair {
                original: id_bytes(original),
                landed: id_bytes(made),
                ..Default::default()
            })
            .collect(),
        squashed: landed.squashed,
        workspace: buffa::MessageField::some(wire::workspace_message(&landed.workspace)),
        up_to_date: landed.up_to_date(),
        merged: landed
            .merged
            .iter()
            .map(|file| pb::LandMergedFile {
                path: file.path.as_str().to_owned(),
                step: file.step.map_or("", Step::word).to_owned(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A step of the merge, by its word, from the wire.
pub(crate) fn step(word: &str, what: &'static str) -> Read<Step> {
    Step::from_word(word).ok_or_else(|| Bad::new(what, "not a step of the resolver"))
}

/// What a land did, from the wire.
pub(crate) fn landed(message: &pb::LandResponse) -> Read<Landed> {
    let required =
        |field: Option<&pb::Ref>, what| wire::reference(field.ok_or_else(|| Bad::missing(what))?);
    let landed = message
        .landed
        .iter()
        .map(|pair| Ok((id(&pair.original, "original")?, id(&pair.landed, "landed")?)))
        .collect::<Read<Vec<_>>>()?;
    if message.up_to_date != landed.is_empty() {
        return Err(Bad::new(
            "up_to_date",
            "says otherwise than the changesets landed",
        ));
    }
    Ok(Landed {
        before: required(message.before.as_option(), "before")?,
        after: required(message.after.as_option(), "after")?,
        landed,
        squashed: message.squashed,
        workspace: wire::workspace(
            message
                .workspace
                .as_option()
                .ok_or_else(|| Bad::missing("workspace"))?,
        )?,
        merged: message
            .merged
            .iter()
            .map(|file| {
                Ok(LandMergedFile {
                    path: urd_types::path::RepoPath::new(&*file.path)
                        .map_err(|error| Bad::new("path", error))?,
                    step: match file.step.as_str() {
                        "" => None,
                        word => Some(step(word, "step")?),
                    },
                })
            })
            .collect::<Read<_>>()?,
    })
}

/// The kind of a conflict, for the wire.
fn kind_message(kind: &ConflictKind) -> (pb::ConflictKind, Option<String>) {
    match kind {
        ConflictKind::BothChanged => (pb::ConflictKind::CONFLICT_KIND_BOTH_CHANGED, None),
        ConflictKind::DeleteChange => (pb::ConflictKind::CONFLICT_KIND_DELETE_CHANGE, None),
        ConflictKind::Nested => (pb::ConflictKind::CONFLICT_KIND_NESTED, None),
        ConflictKind::Case { other } => (
            pb::ConflictKind::CONFLICT_KIND_CASE,
            Some(other.as_str().to_owned()),
        ),
        ConflictKind::Binary => (pb::ConflictKind::CONFLICT_KIND_BINARY, None),
        ConflictKind::Kind => (pb::ConflictKind::CONFLICT_KIND_KIND, None),
        ConflictKind::TooLarge => (pb::ConflictKind::CONFLICT_KIND_TOO_LARGE, None),
        ConflictKind::TimeLimit => (pb::ConflictKind::CONFLICT_KIND_TIME_LIMIT, None),
        ConflictKind::NeedsCommand => (pb::ConflictKind::CONFLICT_KIND_NEEDS_COMMAND, None),
        // A reserved name; and a kind of a later version, sent as the clash of names it is
        // nearest.
        _ => (pb::ConflictKind::CONFLICT_KIND_RESERVED, None),
    }
}

/// The kind of a conflict, from the wire.
fn kind(message: &pb::Conflict) -> Read<ConflictKind> {
    let path =
        |text: &str| urd_types::path::RepoPath::new(text).map_err(|error| Bad::new("other", error));
    Ok(match (message.kind, message.other.as_deref()) {
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_BOTH_CHANGED), None) => {
            ConflictKind::BothChanged
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_DELETE_CHANGE), None) => {
            ConflictKind::DeleteChange
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_NESTED), None) => {
            ConflictKind::Nested
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_CASE), Some(other)) => {
            ConflictKind::Case {
                other: path(other)?,
            }
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_RESERVED), None) => {
            ConflictKind::Reserved
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_BINARY), None) => {
            ConflictKind::Binary
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_KIND), None) => ConflictKind::Kind,
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_TOO_LARGE), None) => {
            ConflictKind::TooLarge
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_TIME_LIMIT), None) => {
            ConflictKind::TimeLimit
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_NEEDS_COMMAND), None) => {
            ConflictKind::NeedsCommand
        }
        (buffa::EnumValue::Known(pb::ConflictKind::CONFLICT_KIND_UNSPECIFIED), _) => {
            return Err(Bad::missing("kind"));
        }
        (buffa::EnumValue::Unknown(value), _) => {
            return Err(Bad::new("kind", format!("unknown value {value}")));
        }
        (buffa::EnumValue::Known(_), _) => {
            return Err(Bad::new(
                "other",
                "given for a kind that has none, or missing",
            ));
        }
    })
}

/// A path of a stack that clashes, for the wire.
pub(crate) fn conflict_message(conflict: &Conflict) -> pb::Conflict {
    let (kind, other) = kind_message(&conflict.kind);
    pb::Conflict {
        path: conflict.path.as_str().to_owned(),
        kind: buffa::EnumValue::Known(kind),
        other,
        landed: conflict.landed.iter().map(|&id| id_bytes(id)).collect(),
        tried: conflict
            .tried
            .iter()
            .map(|step| step.word().to_owned())
            .collect(),
        context: conflict.context.as_deref().map(context_message).into(),
        ..Default::default()
    }
}

/// The context of a conflict, for the wire.
fn context_message(context: &ConflictContext) -> pb::ConflictContext {
    let file = |file: Option<urd_types::tree::File>| file.as_ref().map(wire::file_message).into();
    let lines = |range: &std::ops::Range<u64>| pb::LineRange {
        start: range.start,
        end: range.end,
        ..Default::default()
    };
    pb::ConflictContext {
        base: file(context.base),
        ours: file(context.ours),
        theirs: file(context.theirs),
        hunks: context
            .hunks
            .iter()
            .map(|hunk| pb::ConflictHunk {
                base: buffa::MessageField::some(lines(&hunk.base)),
                ours: buffa::MessageField::some(lines(&hunk.ours)),
                theirs: buffa::MessageField::some(lines(&hunk.theirs)),
                ours_text: hunk.ours_text.clone(),
                theirs_text: hunk.theirs_text.clone(),
                cut: hunk.cut,
                ..Default::default()
            })
            .collect(),
        more_hunks: context.more_hunks,
        why: context
            .why
            .iter()
            .map(|other| pb::OtherChange {
                id: id_bytes(other.id),
                change: other.change.map(|change| change.as_bytes().to_vec()),
                message: other.message.clone(),
                author: buffa::MessageField::some(wire::person_message(&other.author)),
                plans: other
                    .plans
                    .iter()
                    .map(|name| name.as_str().to_owned())
                    .collect(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// The context of a conflict, from the wire.
fn context(message: &pb::ConflictContext) -> Read<ConflictContext> {
    let file = |field: Option<&pb::File>| field.map(wire::file).transpose();
    let lines = |field: Option<&pb::LineRange>, what| {
        let range = field.ok_or_else(|| Bad::missing(what))?;
        if range.start > range.end {
            return Err(Bad::new(what, "a range that ends before it starts"));
        }
        Ok(range.start..range.end)
    };
    let hunks = message
        .hunks
        .iter()
        .map(|hunk| {
            Ok(ConflictHunk {
                base: lines(hunk.base.as_option(), "base")?,
                ours: lines(hunk.ours.as_option(), "ours")?,
                theirs: lines(hunk.theirs.as_option(), "theirs")?,
                ours_text: hunk.ours_text.clone(),
                theirs_text: hunk.theirs_text.clone(),
                cut: hunk.cut,
            })
        })
        .collect::<Read<_>>()?;
    let why = message
        .why
        .iter()
        .map(|other| {
            Ok(OtherChange {
                id: id(&other.id, "id")?,
                change: other
                    .change
                    .as_deref()
                    .map(|bytes| crate::amending::change_id(bytes, "change"))
                    .transpose()?,
                message: other.message.clone(),
                author: wire::person(
                    other
                        .author
                        .as_option()
                        .ok_or_else(|| Bad::missing("author"))?,
                ),
                plans: other
                    .plans
                    .iter()
                    .map(|name| {
                        urd_engine::AttachmentName::new(name)
                            .map_err(|error| Bad::new("plans", error))
                    })
                    .collect::<Read<_>>()?,
            })
        })
        .collect::<Read<_>>()?;
    Ok(ConflictContext {
        base: file(message.base.as_option())?,
        ours: file(message.ours.as_option())?,
        theirs: file(message.theirs.as_option())?,
        hunks,
        more_hunks: message.more_hunks,
        why,
    })
}

/// A path of a stack that clashes, from the wire.
pub(crate) fn conflict(message: &pb::Conflict) -> Read<Conflict> {
    let path =
        urd_types::path::RepoPath::new(&message.path).map_err(|error| Bad::new("path", error))?;
    Ok(Conflict {
        path,
        kind: kind(message)?,
        landed: message
            .landed
            .iter()
            .map(|bytes| id(bytes, "landed"))
            .collect::<Read<_>>()?,
        tried: message
            .tried
            .iter()
            .map(|word| step(word, "tried"))
            .collect::<Read<_>>()?,
        context: message
            .context
            .as_option()
            .map(context)
            .transpose()?
            .map(Box::new),
    })
}

/// Why a land is refused, for the wire; `None` for a refusal of a later version.
pub(crate) fn refused_message(why: &LandRefusal) -> Option<pe::LandRefused> {
    use pe::land_refused::Why as W;
    let why = match why {
        LandRefusal::Conflicts(conflicts) => W::Conflicts(Box::new(pe::Conflicts {
            conflicts: conflicts.iter().map(conflict_message).collect(),
            ..Default::default()
        })),
        LandRefusal::StackHasMerge { id } => W::StackHasMerge(id_bytes(*id)),
        LandRefusal::Snapshot { id } => W::Snapshot(id_bytes(*id)),
        LandRefusal::AlreadyLanded { id, landed } => {
            W::AlreadyLanded(Box::new(pe::AlreadyLanded {
                id: id_bytes(*id),
                landed: id_bytes(*landed),
                ..Default::default()
            }))
        }
        LandRefusal::FileTooLarge {
            id,
            path,
            size,
            max,
        } => W::FileTooLarge(Box::new(pe::FileTooLarge {
            id: id_bytes(*id),
            path: path.as_str().to_owned(),
            size: *size,
            max: *max,
            ..Default::default()
        })),
        LandRefusal::TooManyFiles { count, max } => W::TooManyFiles(Box::new(pe::TooManyFiles {
            count: *count,
            max: *max,
            ..Default::default()
        })),
        LandRefusal::StackTooLong { len, max } => W::StackTooLong(Box::new(pe::TooManyItems {
            count: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        LandRefusal::Unsupported => W::Unsupported(Box::default()),
        LandRefusal::Busy => W::Busy(Box::default()),
        LandRefusal::SquashRequired => W::SquashRequired(Box::default()),
        LandRefusal::Unapproved { kind, changesets } => W::Unapproved(Box::new(pe::Unapproved {
            kind: kind.as_str().to_owned(),
            changesets: changesets
                .iter()
                .map(|one| pe::UnapprovedChangeset {
                    id: id_bytes(one.id),
                    patch: one.patch.hash().as_bytes().to_vec(),
                    approvals: one.approvals,
                    needed: one.needed,
                    uncounted: one.uncounted.iter().map(uncounted_message).collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })),
        LandRefusal::Untested { tree, kind } => W::Untested(Box::new(pe::Untested {
            tree: id_bytes(*tree),
            kind: kind.as_str().to_owned(),
            ..Default::default()
        })),
        LandRefusal::Conflicted { changeset, paths } => W::Conflicted(Box::new(
            crate::errors::conflicted_message(*changeset, paths),
        )),
        _ => return None,
    };
    Some(pe::LandRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// Why a land is refused, from the wire.
pub(crate) fn refused(message: &pe::LandRefused) -> Read<LandRefusal> {
    use pe::land_refused::Why as W;
    let path = |text: &str, what| {
        urd_types::path::RepoPath::new(text).map_err(|error| Bad::new(what, error))
    };
    Ok(
        match message.why.as_ref().ok_or_else(|| Bad::missing("why"))? {
            W::Conflicts(conflicts) => LandRefusal::Conflicts(
                conflicts
                    .conflicts
                    .iter()
                    .map(conflict)
                    .collect::<Read<_>>()?,
            ),
            W::StackHasMerge(bytes) => LandRefusal::StackHasMerge {
                id: id(bytes, "stack_has_merge")?,
            },
            W::Snapshot(bytes) => LandRefusal::Snapshot {
                id: id(bytes, "snapshot")?,
            },
            W::AlreadyLanded(already) => LandRefusal::AlreadyLanded {
                id: id(&already.id, "id")?,
                landed: id(&already.landed, "landed")?,
            },
            W::FileTooLarge(large) => LandRefusal::FileTooLarge {
                id: id(&large.id, "id")?,
                path: path(&large.path, "path")?,
                size: large.size,
                max: large.max,
            },
            W::TooManyFiles(many) => LandRefusal::TooManyFiles {
                count: many.count,
                max: many.max,
            },
            W::StackTooLong(long) => LandRefusal::StackTooLong {
                len: size(long.count),
                max: size(long.max),
            },
            W::Unsupported(_) => LandRefusal::Unsupported,
            W::Busy(_) => LandRefusal::Busy,
            W::SquashRequired(_) => LandRefusal::SquashRequired,
            W::Unapproved(unapproved) => LandRefusal::Unapproved {
                kind: attestation_kind(&unapproved.kind, "kind")?,
                changesets: unapproved
                    .changesets
                    .iter()
                    .map(|one| {
                        Ok(Unapproved {
                            id: id(&one.id, "id")?,
                            patch: PatchId::from_hash(wire::hash(&one.patch, "patch")?),
                            approvals: one.approvals,
                            needed: one.needed,
                            uncounted: uncounted(&one.uncounted)?,
                        })
                    })
                    .collect::<Read<_>>()?,
            },
            W::Untested(untested) => LandRefusal::Untested {
                tree: id(&untested.tree, "tree")?,
                kind: attestation_kind(&untested.kind, "kind")?,
            },
            W::Conflicted(conflicted) => {
                let (changeset, paths) = crate::errors::conflicted(conflicted)?;
                LandRefusal::Conflicted { changeset, paths }
            }
        },
    )
}

/// A kind of attestation, from the wire.
fn attestation_kind(text: &str, what: &'static str) -> Read<AttestationKind> {
    AttestationKind::new(text).map_err(|error| Bad::new(what, error))
}
