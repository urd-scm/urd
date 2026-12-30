//! A sync on the wire: its request, its answer and its refusals, each way. Every value read
//! is checked as the engine's own: ids of 32 bytes, names and paths by their rules.

use urd_engine::{SyncConflict, SyncOnto, SyncRefusal, SyncRequest, Synced};
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;

use crate::amending::{merged, merged_message, rebased, rebased_message};
use crate::landing::{conflict, conflict_message};
use crate::wire::{self, Bad, Read, count, id, id_bytes, size};

/// The request of a sync, for the wire.
pub(crate) fn request_message(call: SyncRequest) -> pb::SyncRequest {
    use pb::sync_request::Onto;
    pb::SyncRequest {
        workspace: call.workspace.as_str().to_owned(),
        expected: call.expected,
        onto: Some(match call.onto {
            SyncOnto::Ref(name) => Onto::Ref(name.as_str().to_owned()),
            SyncOnto::Changeset(changeset) => Onto::Changeset(id_bytes(changeset)),
        }),
        committer: wire::maybe_person_message(call.committer.as_ref()),
        ..Default::default()
    }
}

/// The request of a sync, from the wire.
pub(crate) fn request(message: &pb::SyncRequest) -> Read<SyncRequest> {
    use pb::sync_request::Onto;
    Ok(SyncRequest {
        workspace: wire::workspace_name(&message.workspace)?,
        expected: message.expected,
        onto: match message.onto.as_ref().ok_or_else(|| Bad::missing("onto"))? {
            Onto::Ref(name) => SyncOnto::Ref(wire::ref_name(name, "ref")?),
            Onto::Changeset(bytes) => SyncOnto::Changeset(id(bytes, "changeset")?),
        },
        committer: wire::maybe_person(&message.committer),
    })
}

/// The answer of a sync, for the wire.
pub(crate) fn synced_message(synced: &Synced) -> pb::SyncResponse {
    pb::SyncResponse {
        before: synced.before.map(id_bytes),
        base: synced.base.map(id_bytes),
        onto: id_bytes(synced.onto),
        rebased: rebased_message(&synced.rebased),
        merged: merged_message(&synced.merged),
        conflicts: synced
            .conflicts
            .iter()
            .map(|kept| pb::SyncConflict {
                changeset: id_bytes(kept.changeset),
                conflict: id_bytes(kept.conflict),
                about: buffa::MessageField::some(conflict_message(&kept.about)),
                ..Default::default()
            })
            .collect(),
        workspace: buffa::MessageField::some(wire::workspace_message(&synced.workspace)),
        ..Default::default()
    }
}

/// The answer of a sync, from the wire.
pub(crate) fn synced(message: &pb::SyncResponse) -> Read<Synced> {
    let maybe = |bytes: &Option<Vec<u8>>, what| bytes.as_deref().map(|b| id(b, what)).transpose();
    Ok(Synced {
        before: maybe(&message.before, "before")?,
        base: maybe(&message.base, "base")?,
        onto: id(&message.onto, "onto")?,
        rebased: rebased(&message.rebased)?,
        merged: merged(&message.merged)?,
        conflicts: message
            .conflicts
            .iter()
            .map(|kept| {
                Ok(SyncConflict {
                    changeset: id(&kept.changeset, "changeset")?,
                    conflict: id(&kept.conflict, "conflict")?,
                    about: conflict(
                        kept.about
                            .as_option()
                            .ok_or_else(|| Bad::missing("about"))?,
                    )?,
                })
            })
            .collect::<Read<_>>()?,
        workspace: wire::workspace(
            message
                .workspace
                .as_option()
                .ok_or_else(|| Bad::missing("workspace"))?,
        )?,
    })
}

/// Why a sync is refused, for the wire; `None` for a refusal of a later version.
pub(crate) fn refused_message(why: &SyncRefusal) -> Option<pe::SyncRefused> {
    use pe::sync_refused::Why as W;
    let why = match why {
        SyncRefusal::StackHasMerge { id } => W::StackHasMerge(id_bytes(*id)),
        SyncRefusal::Snapshot { id } => W::Snapshot(id_bytes(*id)),
        SyncRefusal::StackTooLong { len, max } => W::StackTooLong(Box::new(pe::TooManyItems {
            count: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        SyncRefusal::Clashes { conflicts } => W::Clashes(Box::new(pe::Conflicts {
            conflicts: conflicts.iter().map(conflict_message).collect(),
            ..Default::default()
        })),
        SyncRefusal::Unsupported => W::Unsupported(Box::default()),
        _ => return None,
    };
    Some(pe::SyncRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// Why a sync is refused, from the wire.
pub(crate) fn refused(message: &pe::SyncRefused) -> Read<SyncRefusal> {
    use pe::sync_refused::Why as W;
    Ok(
        match message.why.as_ref().ok_or_else(|| Bad::missing("why"))? {
            W::StackHasMerge(bytes) => SyncRefusal::StackHasMerge {
                id: id(bytes, "stack_has_merge")?,
            },
            W::Snapshot(bytes) => SyncRefusal::Snapshot {
                id: id(bytes, "snapshot")?,
            },
            W::StackTooLong(long) => SyncRefusal::StackTooLong {
                len: size(long.count),
                max: size(long.max),
            },
            W::Clashes(clashes) => SyncRefusal::Clashes {
                conflicts: clashes
                    .conflicts
                    .iter()
                    .map(conflict)
                    .collect::<Read<_>>()?,
            },
            W::Unsupported(_) => SyncRefusal::Unsupported,
        },
    )
}

/// The Connect code of a refused sync: one the repository does not serve, or one for the
/// state of the stack.
pub(crate) fn code(refused: &pe::SyncRefused) -> Option<connectrpc::ErrorCode> {
    use connectrpc::ErrorCode;
    use pe::sync_refused::Why as W;
    Some(match refused.why.as_ref()? {
        W::Unsupported(_) => ErrorCode::Unimplemented,
        W::StackHasMerge(_) | W::Snapshot(_) | W::StackTooLong(_) | W::Clashes(_) => {
            ErrorCode::FailedPrecondition
        }
    })
}
