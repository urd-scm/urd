//! An amend on the wire: its request, its answer and its refusals, each way, and the versions
//! of a change. Every value read is checked as the engine's own: ids of 32 bytes, change ids
//! of 16, names and paths by their rules.

use urd_engine::{
    Amend, AmendMergedFile, AmendRefusal, Amended, ChangeVersion, VersionCause, VersionsPage,
};
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;
use urd_types::id::ChangeId;

use crate::landing::{conflict, conflict_message, step};
use crate::wire::{self, Bad, Read, count, id, id_bytes, size};

/// A request to amend, for the wire: its bytes moved, not copied.
pub(crate) fn request_message(call: Amend) -> pb::AmendRequest {
    pb::AmendRequest {
        workspace: call.workspace.as_str().to_owned(),
        expected: call.expected,
        onto: call.onto.map(|name| name.as_str().to_owned()),
        target: id_bytes(call.target),
        edits: wire::edits_message(call.edits),
        message: call.message,
        committer: wire::maybe_person_message(call.committer.as_ref()),
        agent: call
            .agent
            .as_ref()
            .map_or_else(buffa::MessageField::none, |agent| {
                buffa::MessageField::some(wire::agent_message(agent))
            }),
        ..Default::default()
    }
}

/// A request to amend, from the wire: its bytes moved, not copied.
pub(crate) fn request(message: pb::AmendRequest) -> Read<Amend> {
    Ok(Amend {
        workspace: wire::workspace_name(&message.workspace)?,
        expected: message.expected,
        onto: message
            .onto
            .as_deref()
            .map(|name| wire::ref_name(name, "onto"))
            .transpose()?,
        target: id(&message.target, "target")?,
        committer: wire::maybe_person(&message.committer),
        agent: wire::agent(message.agent.as_option(), "agent")?.map(Box::new),
        message: message.message,
        edits: wire::edits(message.edits)?,
    })
}

/// What an amend did, for the wire.
pub(crate) fn amended_message(amended: &Amended) -> pb::AmendResponse {
    pb::AmendResponse {
        old: id_bytes(amended.old),
        new: id_bytes(amended.new),
        rebased: rebased_message(&amended.rebased),
        merged: merged_message(&amended.merged),
        workspace: buffa::MessageField::some(wire::workspace_message(&amended.workspace)),
        ..Default::default()
    }
}

/// Changesets rebased, each with what it became, for the wire.
pub(crate) fn rebased_message(
    pairs: &[(urd_types::id::ChangesetId, urd_types::id::ChangesetId)],
) -> Vec<pb::RebasedPair> {
    pairs
        .iter()
        .map(|&(original, rebased)| pb::RebasedPair {
            original: id_bytes(original),
            rebased: id_bytes(rebased),
            ..Default::default()
        })
        .collect()
}

/// Files a rebase merged, for the wire.
pub(crate) fn merged_message(merged: &[AmendMergedFile]) -> Vec<pb::AmendMergedFile> {
    merged
        .iter()
        .map(|file| pb::AmendMergedFile {
            changeset: id_bytes(file.changeset),
            path: file.path.as_str().to_owned(),
            step: file.step.map_or("", urd_engine::Step::word).to_owned(),
            ..Default::default()
        })
        .collect()
}

/// Changesets rebased, each with what it became, from the wire.
pub(crate) fn rebased(
    pairs: &[pb::RebasedPair],
) -> Read<Vec<(urd_types::id::ChangesetId, urd_types::id::ChangesetId)>> {
    pairs
        .iter()
        .map(|pair| {
            Ok((
                id(&pair.original, "original")?,
                id(&pair.rebased, "rebased")?,
            ))
        })
        .collect()
}

/// Files a rebase merged, from the wire.
pub(crate) fn merged(files: &[pb::AmendMergedFile]) -> Read<Vec<AmendMergedFile>> {
    files
        .iter()
        .map(|file| {
            Ok(AmendMergedFile {
                changeset: id(&file.changeset, "changeset")?,
                path: wire::path(&file.path, "path")?,
                step: match file.step.as_str() {
                    "" => None,
                    word => Some(step(word, "step")?),
                },
            })
        })
        .collect()
}

/// What an amend did, from the wire.
pub(crate) fn amended(message: &pb::AmendResponse) -> Read<Amended> {
    Ok(Amended {
        old: id(&message.old, "old")?,
        new: id(&message.new, "new")?,
        rebased: rebased(&message.rebased)?,
        merged: merged(&message.merged)?,
        workspace: wire::workspace(
            message
                .workspace
                .as_option()
                .ok_or_else(|| Bad::missing("workspace"))?,
        )?,
    })
}

/// A change id, from the wire: 16 bytes.
pub(crate) fn change_id(bytes: &[u8], what: &'static str) -> Read<ChangeId> {
    let bytes = <[u8; ChangeId::LEN]>::try_from(bytes).map_err(|_| {
        Bad::new(
            what,
            format!("{} bytes, not {}", bytes.len(), ChangeId::LEN),
        )
    })?;
    Ok(ChangeId::from_bytes(bytes))
}

/// A page of the versions of a change, for the wire.
pub(crate) fn versions_message(page: &VersionsPage) -> pb::ChangeVersionsResponse {
    pb::ChangeVersionsResponse {
        versions: page
            .versions
            .iter()
            .map(|version| pb::ChangeVersion {
                changeset: id_bytes(version.changeset),
                cause: buffa::EnumValue::Known(match version.cause {
                    VersionCause::Amend => pb::VersionCause::VERSION_CAUSE_AMEND,
                    VersionCause::Rebase => pb::VersionCause::VERSION_CAUSE_REBASE,
                    VersionCause::Land => pb::VersionCause::VERSION_CAUSE_LAND,
                    // A commit; and a cause of a later version, sent as the first version
                    // it is nearest.
                    _ => pb::VersionCause::VERSION_CAUSE_COMMIT,
                }),
                from: version.from.map(id_bytes),
                millis: version.millis,
                by: version.by.clone(),
                revision: version.revision,
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of the versions of a change, from the wire.
pub(crate) fn versions(message: &pb::ChangeVersionsResponse) -> Read<VersionsPage> {
    Ok(VersionsPage {
        versions: message
            .versions
            .iter()
            .map(|version| {
                Ok(ChangeVersion {
                    changeset: id(&version.changeset, "changeset")?,
                    cause: match version.cause {
                        buffa::EnumValue::Known(pb::VersionCause::VERSION_CAUSE_COMMIT) => {
                            VersionCause::Commit
                        }
                        buffa::EnumValue::Known(pb::VersionCause::VERSION_CAUSE_AMEND) => {
                            VersionCause::Amend
                        }
                        buffa::EnumValue::Known(pb::VersionCause::VERSION_CAUSE_REBASE) => {
                            VersionCause::Rebase
                        }
                        buffa::EnumValue::Known(pb::VersionCause::VERSION_CAUSE_LAND) => {
                            VersionCause::Land
                        }
                        buffa::EnumValue::Known(pb::VersionCause::VERSION_CAUSE_UNSPECIFIED) => {
                            return Err(Bad::missing("cause"));
                        }
                        buffa::EnumValue::Unknown(value) => {
                            return Err(Bad::new("cause", format!("unknown value {value}")));
                        }
                    },
                    from: version
                        .from
                        .as_deref()
                        .map(|bytes| id(bytes, "from"))
                        .transpose()?,
                    millis: version.millis,
                    by: version.by.clone(),
                    revision: version.revision,
                })
            })
            .collect::<Read<_>>()?,
        more: message.more,
    })
}

/// Why an amend is refused, for the wire; `None` for a refusal of a later version.
pub(crate) fn refused_message(why: &AmendRefusal) -> Option<pe::AmendRefused> {
    use pe::amend_refused::Why as W;
    let why = match why {
        AmendRefusal::NotInStack { changeset } => W::NotInStack(id_bytes(*changeset)),
        AmendRefusal::Conflicts { above, conflicts } => {
            W::Conflicts(Box::new(pe::AmendConflicts {
                above: id_bytes(*above),
                conflicts: conflicts.iter().map(conflict_message).collect(),
                ..Default::default()
            }))
        }
        AmendRefusal::StackHasMerge { id } => W::StackHasMerge(id_bytes(*id)),
        AmendRefusal::Snapshot { id } => W::Snapshot(id_bytes(*id)),
        AmendRefusal::StackTooLong { len, max } => W::StackTooLong(Box::new(pe::TooManyItems {
            count: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        AmendRefusal::Unsupported => W::Unsupported(Box::default()),
        _ => return None,
    };
    Some(pe::AmendRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// Why an amend is refused, from the wire.
pub(crate) fn refused(message: &pe::AmendRefused) -> Read<AmendRefusal> {
    use pe::amend_refused::Why as W;
    Ok(
        match message.why.as_ref().ok_or_else(|| Bad::missing("why"))? {
            W::NotInStack(bytes) => AmendRefusal::NotInStack {
                changeset: id(bytes, "not_in_stack")?,
            },
            W::Conflicts(conflicts) => AmendRefusal::Conflicts {
                above: id(&conflicts.above, "above")?,
                conflicts: conflicts
                    .conflicts
                    .iter()
                    .map(conflict)
                    .collect::<Read<_>>()?,
            },
            W::StackHasMerge(bytes) => AmendRefusal::StackHasMerge {
                id: id(bytes, "stack_has_merge")?,
            },
            W::Snapshot(bytes) => AmendRefusal::Snapshot {
                id: id(bytes, "snapshot")?,
            },
            W::StackTooLong(long) => AmendRefusal::StackTooLong {
                len: size(long.count),
                max: size(long.max),
            },
            W::Unsupported(_) => AmendRefusal::Unsupported,
        },
    )
}

/// The Connect code of a refused amend: one the repository does not serve, one for what the
/// call holds, one for the state of the stack.
pub(crate) fn code(refused: &pe::AmendRefused) -> Option<connectrpc::ErrorCode> {
    use connectrpc::ErrorCode;
    use pe::amend_refused::Why as W;
    Some(match refused.why.as_ref()? {
        W::Unsupported(_) => ErrorCode::Unimplemented,
        W::StackTooLong(_) => ErrorCode::InvalidArgument,
        W::NotInStack(_) | W::Conflicts(_) | W::StackHasMerge(_) | W::Snapshot(_) => {
            ErrorCode::FailedPrecondition
        }
    })
}
