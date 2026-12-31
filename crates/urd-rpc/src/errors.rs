//! The errors of a repository on the wire: every [`Error`] a repository gives, as the
//! message `urd.repo.v1.RepoError` that a failed call carries as the detail of its Connect
//! error, and back.
//!
//! An error comes back as itself, variant for variant and field for field, so that a caller
//! can't tell a remote repository from one in its process. Three kinds of values can't
//! cross a network as they are, and come back as close as can be:
//! - an error a store gave as an opaque cause ([`StoreError::Failed`], and the cause of
//!   [`DeriveError::Damaged`]) comes back as a [`RemoteCause`] that holds its text;
//! - an [`io::Error`] comes back with its kind and its text;
//! - the static names some errors hold (of a field, of a derived value) come back as the
//!   same text, kept once for the life of the process, up to a bound (see [`intern`]).
//!
//! The Connect code of a failed call says its class, so that a client that reads only codes
//! still acts right: `invalid_argument` for a call that can never succeed as it is,
//! `failed_precondition` for one the state refuses, `not_found` for an unknown changeset or
//! region, `aborted` for a lost race, `unavailable` for a store that failed, `data_loss` for
//! a damaged repository. A client checks that the code is the one its detail has.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use connectrpc::{ConnectError, ErrorCode, ErrorDetail};
use urd_derive::{
    ContentError, DeriveError, RecordError, RecordProblem, Refusal as TreeRefusal, What,
};
use urd_engine::state::{StateError, StateProblem};
use urd_engine::{
    ChangesetRefusal, Damage, Error, Failure, RefName, RefRulesRefusal, Refusal, RegionRefusal,
    Transport, TransportKind,
};
use urd_engine::{MergeConflict, MergeConflictKind};
use urd_meta::{InvalidTxn, MetaError, Part};
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;
use urd_store::StoreError;
use urd_types::agent::{AgentError, AgentPart, AgentProblem};
use urd_types::cbor::DecodeError;
use urd_types::changeset::ChangesetError;
use urd_types::object::{ObjectError, ObjectType};
use urd_types::path::PathError;
use urd_types::shard::{BuildError, DiffError, LayoutError, ReadError, ShardError, Side};

use crate::wire::{self, Bad, Read, count, hash, hash_bytes, id, id_bytes, size};

/// The cause of an error that a server's store gave, which came over the network as its
/// text: the error itself stayed on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCause(pub String);

impl fmt::Display for RemoteCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for RemoteCause {}

// ---------------------------------------------------------------------------------------
// The calls' failures, as Connect errors.

/// The Connect code of a repository's error.
fn code(error: &pe::RepoError) -> Option<ErrorCode> {
    use pe::refusal::Refusal as R;
    use pe::repo_error::Error as E;
    Some(match error.error.as_ref()? {
        E::Refused(refusal) => match refusal.refusal.as_ref()? {
            R::Changeset(refused) if is_not_writer(refused) => ErrorCode::PermissionDenied,
            // Sent again, it may land: the ref moved under the files it merged.
            R::Land(refused) if matches!(refused.why, Some(pe::land_refused::Why::Busy(_))) => {
                ErrorCode::Aborted
            }
            R::Region(refused) if is_wrong_argument(refused) => ErrorCode::InvalidArgument,
            R::TooManyItems(_)
            | R::TooManyBytes(_)
            | R::NotAChangeList(_)
            | R::EmptyBatch(_)
            | R::Changeset(_)
            | R::ZeroLimit(_)
            | R::TooWide(_)
            | R::TagTooLarge(_)
            | R::OwnerTooLong(_)
            | R::NoSuchParent(_)
            | R::MergeNeedsParent(_) => ErrorCode::InvalidArgument,
            R::UnknownTree(_)
            | R::UnknownChangeset(_)
            | R::RefClash(_)
            | R::TagClash(_)
            | R::NotForward(_)
            | R::TagExists(_)
            | R::SourceDeclared(_)
            | R::Undeclared(_)
            | R::MapUnknown(_)
            | R::MapConflict(_)
            | R::WorkspaceExists(_)
            | R::WorkspaceDropped(_)
            | R::NoSuchVersion(_)
            | R::Region(_)
            | R::Land(_)
            | R::CopyFromMissing(_)
            | R::Conflicts(_)
            | R::Conflicted(_) => ErrorCode::FailedPrecondition,
            R::NotOwner(_) | R::NotReader(_) | R::NotWriter(_) => ErrorCode::PermissionDenied,
            R::UnknownRegion(_) => ErrorCode::NotFound,
            R::ChangedDuringCall(_) => ErrorCode::Aborted,
            R::Attestation(refused) => attestation_code(refused)?,
            R::Attachment(refused) => attachment_code(refused)?,
            R::RefRules(refused) => ref_rules_code(refused)?,
            R::Amend(refused) => crate::amending::code(refused)?,
            R::Sync(refused) => crate::syncing::code(refused)?,
        },
        E::Unknown(_) => ErrorCode::NotFound,
        E::Moved(_) | E::RefMoved(_) => ErrorCode::Aborted,
        E::Failed(_) => ErrorCode::Unavailable,
        E::Damaged(_) => ErrorCode::DataLoss,
    })
}

/// Whether a changeset is refused as its maker does not write a region it changes: a
/// question of who calls, not of what the call holds.
fn is_not_writer(refused: &pe::ChangesetRefused) -> bool {
    matches!(
        refused.why.as_option().and_then(|why| why.why.as_ref()),
        Some(pe::changeset_refusal::Why::NotWriter(_))
    )
}

/// Whether a change of a region is refused for what the call holds, whatever the
/// repository: a user's name, or a record too large.
fn is_wrong_argument(refused: &pe::RegionRefused) -> bool {
    use pe::region_refused::Why as W;
    matches!(refused.why, Some(W::BadUser(_) | W::TooLarge(_)))
}

/// The Connect code of a refused call on attestations: one the repository does not serve,
/// one for what the call holds, one for who calls, one for what is not there.
fn attestation_code(refused: &pe::AttestationRefused) -> Option<ErrorCode> {
    use pe::attestation_refused::Why as W;
    Some(match refused.why.as_ref()? {
        W::NotKept(_) => ErrorCode::Unimplemented,
        W::NoUser(_) | W::BadUser(_) => ErrorCode::FailedPrecondition,
        W::NoteTooLong(_) => ErrorCode::InvalidArgument,
        W::Missing(_) => ErrorCode::NotFound,
        W::NotAuthor(_) => ErrorCode::PermissionDenied,
    })
}

/// The Connect code of refused rules of a ref: rules the repository does not keep, rules
/// that break a bound or name no user or a bad one, a move of a ref that moves only by a
/// land.
fn ref_rules_code(refused: &pe::RefRulesRefused) -> Option<ErrorCode> {
    use pe::ref_rules_refused::Why as W;
    Some(match refused.why.as_ref()? {
        W::NotKept(_) => ErrorCode::Unimplemented,
        W::Approvals(_)
        | W::TooManyPaths(_)
        | W::NoTesters(_)
        | W::TooManyUsers(_)
        | W::BadUser(_)
        | W::TwiceInApproveBy(_)
        | W::TooManyModels(_)
        | W::ModelsForPerson(_) => ErrorCode::InvalidArgument,
        W::LandsOnly(_) => ErrorCode::FailedPrecondition,
    })
}

/// The rules of a ref refused, for the wire; `None` for a refusal of a later version.
fn ref_rules_refused_message(why: &RefRulesRefusal) -> Option<pe::RefRulesRefused> {
    use pe::ref_rules_refused::Why as W;
    let items = |count: u64, max: u64| {
        Box::new(pe::TooManyItems {
            count,
            max,
            ..Default::default()
        })
    };
    let entry = |user: &Option<String>| {
        Box::new(pe::ApproveByEntry {
            user: user.clone(),
            ..Default::default()
        })
    };
    let why = match why {
        RefRulesRefusal::NotKept => W::NotKept(empty()),
        RefRulesRefusal::Approvals { count, max } => {
            W::Approvals(items(u64::from(*count), u64::from(*max)))
        }
        RefRulesRefusal::TooManyPaths { count, max } => {
            W::TooManyPaths(items(self::count(*count), self::count(*max)))
        }
        RefRulesRefusal::LandsOnly { name } => W::LandsOnly(name.as_str().to_owned()),
        RefRulesRefusal::NoTesters => W::NoTesters(empty()),
        RefRulesRefusal::TooManyUsers { count, max } => {
            W::TooManyUsers(items(self::count(*count), self::count(*max)))
        }
        RefRulesRefusal::BadUser { user } => W::BadUser(user.clone()),
        RefRulesRefusal::TwiceInApproveBy { user } => W::TwiceInApproveBy(entry(user)),
        RefRulesRefusal::TooManyModels { count, max } => {
            W::TooManyModels(items(self::count(*count), self::count(*max)))
        }
        RefRulesRefusal::ModelsForPerson { user } => W::ModelsForPerson(entry(user)),
        _ => return None,
    };
    Some(pe::RefRulesRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// The rules of a ref refused, from the wire.
fn ref_rules_refused(message: &pe::RefRulesRefused) -> Read<RefRulesRefusal> {
    use pe::ref_rules_refused::Why as W;
    let narrow = |value: u64, what| {
        u32::try_from(value).map_err(|_| Bad::new(what, format!("{value} is too large")))
    };
    Ok(
        match message.why.as_ref().ok_or_else(|| Bad::missing("why"))? {
            W::NotKept(_) => RefRulesRefusal::NotKept,
            W::Approvals(too) => RefRulesRefusal::Approvals {
                count: narrow(too.count, "count")?,
                max: narrow(too.max, "max")?,
            },
            W::TooManyPaths(too) => RefRulesRefusal::TooManyPaths {
                count: size(too.count),
                max: size(too.max),
            },
            W::LandsOnly(name) => RefRulesRefusal::LandsOnly {
                name: RefName::new(name.as_str())
                    .map_err(|error| Bad::new("lands_only", error.to_string()))?,
            },
            W::NoTesters(_) => RefRulesRefusal::NoTesters,
            W::TooManyUsers(too) => RefRulesRefusal::TooManyUsers {
                count: size(too.count),
                max: size(too.max),
            },
            W::BadUser(user) => RefRulesRefusal::BadUser { user: user.clone() },
            W::TwiceInApproveBy(entry) => RefRulesRefusal::TwiceInApproveBy {
                user: entry.user.clone(),
            },
            W::TooManyModels(too) => RefRulesRefusal::TooManyModels {
                count: size(too.count),
                max: size(too.max),
            },
            W::ModelsForPerson(entry) => RefRulesRefusal::ModelsForPerson {
                user: entry.user.clone(),
            },
        },
    )
}

/// The Connect code of a refused call on attachments: one the repository does not serve,
/// one for what the call holds, one for what the repository holds, one for who calls, one
/// for what is not there, one for a lost race.
fn attachment_code(refused: &pe::AttachmentRefused) -> Option<ErrorCode> {
    use pe::attachment_refused::Why as W;
    Some(match refused.why.as_ref()? {
        W::NotKept(_) => ErrorCode::Unimplemented,
        W::NoUser(_) | W::BadUser(_) | W::MissingContent(_) | W::TooMany(_) => {
            ErrorCode::FailedPrecondition
        }
        W::TooLarge(_) | W::NoReason(_) | W::ReasonTooLong(_) => ErrorCode::InvalidArgument,
        W::NoWorkspace(_) | W::Missing(_) | W::NoSuchVersion(_) | W::Redacted(_) => {
            ErrorCode::NotFound
        }
        W::Conflict(_) => ErrorCode::Aborted,
        W::NotAdmin(_) => ErrorCode::PermissionDenied,
    })
}

/// What a server answers for a call that failed with `error`.
pub(crate) fn to_connect(error: &Error) -> ConnectError {
    let message = error.to_string();
    match repo_error_message(error) {
        Some(detail) => {
            let code = code(&detail).unwrap_or(ErrorCode::Internal);
            let mut answer = ConnectError::new(code, message);
            answer
                .details
                .push(ErrorDetail::from_message(urd_proto::ERROR_DETAIL, &detail));
            answer
        }
        // The repository behind this server is itself across a network, and it failed
        // there; or the error is of a kind this server can't say. Neither is the
        // repository's own answer, so no detail claims it is. A refusal of the caller's
        // token there, or a repository missing there, keeps its code: the caller's next
        // step is the same as if it had called that server itself.
        None => ConnectError::new(behind(error), message),
    }
}

/// The code of a failure of the network behind a server: the code the server behind gave,
/// where the caller can act on it, else `unavailable`.
fn behind(error: &Error) -> ErrorCode {
    match error {
        Error::Transport(Transport { kind, .. }) => match kind {
            TransportKind::Unauthenticated => ErrorCode::Unauthenticated,
            TransportKind::Denied => ErrorCode::PermissionDenied,
            TransportKind::NoRepository => ErrorCode::NotFound,
            TransportKind::TimedOut => ErrorCode::DeadlineExceeded,
            _ => ErrorCode::Unavailable,
        },
        _ => ErrorCode::Unavailable,
    }
}

/// What a server answers for a call that failed with `error`: for a server of its own
/// whose repositories are not those of [`router`](crate::router), as a cache in front of
/// another server. A repository's error carries itself as its detail, with the code of its
/// class, as [`router`](crate::router)'s answers do; a failure of the network behind keeps
/// the code of a refused token, a missing repository or a time limit, and is `unavailable`
/// otherwise.
pub fn connect_error(error: &Error) -> ConnectError {
    to_connect(error)
}

/// The error a client gives for a call whose answer is the Connect error `error`.
pub(crate) fn from_connect(error: &ConnectError) -> Error {
    let detail = error
        .details
        .iter()
        .find(|detail| detail.type_url.rsplit('/').next() == Some(urd_proto::ERROR_DETAIL));
    match detail {
        Some(detail) => match repo_error_from_detail(detail) {
            Ok(repo_error) if code(&repo_error) == Some(error.code) => {
                repo_error_from(&repo_error).unwrap_or_else(|bad| malformed(&bad))
            }
            Ok(_) => transport(
                TransportKind::Malformed,
                format!(
                    "the code {} does not go with the error it carries",
                    error.code.as_str()
                ),
            ),
            Err(bad) => malformed(&bad),
        },
        None => without_detail(error),
    }
}

/// What a Connect error that carries no repository's error says: the call failed before a
/// repository answered it.
fn without_detail(error: &ConnectError) -> Error {
    let text = match &error.message {
        Some(message) => format!("{}: {message}", error.code.as_str()),
        None => error.code.as_str().to_owned(),
    };
    let kind = match error.code {
        ErrorCode::NotFound => TransportKind::NoRepository,
        ErrorCode::DeadlineExceeded => TransportKind::TimedOut,
        ErrorCode::Unauthenticated => TransportKind::Unauthenticated,
        ErrorCode::PermissionDenied => TransportKind::Denied,
        // The client's own transport failed, and kept why.
        ErrorCode::Unavailable | ErrorCode::Internal if StdError::source(error).is_some() => {
            failed_io(error)
        }
        ErrorCode::Internal
            if error
                .message
                .as_deref()
                .is_some_and(|message| message.starts_with("failed to decode")) =>
        {
            TransportKind::Malformed
        }
        _ => TransportKind::Rejected,
    };
    transport(kind, text)
}

/// What failed on the way, by the errors of the system under `error`.
fn failed_io(error: &ConnectError) -> TransportKind {
    let mut next: Option<&(dyn StdError + 'static)> = StdError::source(error);
    while let Some(cause) = next {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            return match io.kind() {
                io::ErrorKind::ConnectionRefused
                | io::ErrorKind::NotFound
                | io::ErrorKind::AddrNotAvailable
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown => TransportKind::Unreachable,
                io::ErrorKind::TimedOut => TransportKind::TimedOut,
                _ => TransportKind::Broken,
            };
        }
        next = cause.source();
    }
    TransportKind::Broken
}

/// A failure of the network, of kind `kind`.
pub(crate) fn transport(kind: TransportKind, detail: impl Into<String>) -> Error {
    Error::Transport(Transport {
        kind,
        detail: detail.into(),
    })
}

/// An answer that does not read, for the reason `bad`.
pub(crate) fn malformed(bad: &Bad) -> Error {
    transport(TransportKind::Malformed, bad.to_string())
}

/// The repository's error a detail holds.
fn repo_error_from_detail(detail: &ErrorDetail) -> Read<pe::RepoError> {
    use buffa::Message as _;
    let value = detail
        .value
        .as_deref()
        .ok_or_else(|| Bad::missing("detail"))?;
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(value.trim_end_matches('='))
        .map_err(|error| Bad::new("detail", error))?;
    pe::RepoError::decode_from_slice(&bytes).map_err(|error| Bad::new("detail", error))
}

// ---------------------------------------------------------------------------------------
// Static names.

/// The text of a static name that came over the network: the same text, as long as the
/// process lives.
///
/// The names an error holds are the static names of fields and values in the code of the
/// server, a few dozen. Each distinct text is kept once, so a long-lived client keeps a
/// bounded set; past [`MAX_NAMES`] names, or for a text longer than [`MAX_NAME_LEN`], a
/// server can't make a client keep more, and the name reads as [`UNKNOWN_NAME`].
pub(crate) fn intern(text: &str) -> &'static str {
    static NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    if text.len() > MAX_NAME_LEN {
        return UNKNOWN_NAME;
    }
    let Ok(mut names) = NAMES.lock() else {
        return UNKNOWN_NAME;
    };
    if let Some(&name) = names.get(text) {
        return name;
    }
    if names.len() >= MAX_NAMES {
        return UNKNOWN_NAME;
    }
    let name: &'static str = Box::leak(text.to_owned().into_boxed_str());
    names.insert(name);
    name
}

/// The most distinct static names a process keeps.
const MAX_NAMES: usize = 512;

/// The longest static name a process keeps.
const MAX_NAME_LEN: usize = 128;

/// A static name past the bounds.
const UNKNOWN_NAME: &str = "(a name the server gave)";

// ---------------------------------------------------------------------------------------
// Small values.

/// A message field that holds `value`.
fn some<T: Default, P: buffa::ProtoBox<T>>(value: T) -> buffa::MessageField<T, P> {
    buffa::MessageField::some(value)
}

/// The value of a message field that must be there.
fn field<'a, T: Default, P: buffa::ProtoBox<T>>(
    value: &'a buffa::MessageField<T, P>,
    what: &'static str,
) -> Read<&'a T> {
    value.as_option().ok_or_else(|| Bad::missing(what))
}

/// The case of a oneof that must be set.
fn case<'a, T>(value: Option<&'a T>, what: &'static str) -> Read<&'a T> {
    value.ok_or_else(|| Bad::missing(what))
}

/// A byte-sized number, from the wire.
fn byte(n: u32, what: &'static str) -> Read<u8> {
    u8::try_from(n).map_err(|_| Bad::new(what, format!("{n} is past 255")))
}

/// The type of an object, for the wire.
fn ty_message(ty: ObjectType) -> u32 {
    u32::from(ty.tag())
}

/// The type of an object, from the wire.
fn ty(n: u32) -> Read<ObjectType> {
    ObjectType::from_tag(byte(n, "type")?)
        .ok_or_else(|| Bad::new("type", format!("unknown type {n}")))
}

/// An empty message, for a case without fields.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the generated variants that carry it hold it boxed"
)]
fn empty() -> Box<pb::Empty> {
    Box::default()
}

/// A text that must be a path.
fn path(text: &str) -> Read<urd_types::path::RepoPath> {
    wire::path(text, "path")
}

// ---------------------------------------------------------------------------------------
// The error.

/// A repository's error, for the wire; none for a failure of the network on the way to
/// another repository, which is no repository's answer.
fn repo_error_message(error: &Error) -> Option<pe::RepoError> {
    use pe::repo_error::Error as E;
    let error = match error {
        Error::Refused(refusal) => E::Refused(Box::new(refusal_message(refusal)?)),
        Error::Unknown(changeset) => E::Unknown(id_bytes(*changeset)),
        Error::Moved { now } => E::Moved(Box::new(pe::Moved {
            now: now.as_ref().map_or_else(buffa::MessageField::none, |now| {
                some(wire::workspace_message(now))
            }),
            ..Default::default()
        })),
        Error::RefMoved { now } => E::RefMoved(Box::new(pe::RefMoved {
            now: now.as_ref().map_or_else(buffa::MessageField::none, |now| {
                some(wire::ref_message(now))
            }),
            ..Default::default()
        })),
        Error::Failed(failure) => {
            use pe::failure::Store;
            E::Failed(Box::new(pe::Failure {
                store: Some(match failure {
                    Failure::Objects(error) => {
                        Store::Objects(Box::new(store_error_message(error)?))
                    }
                    Failure::Meta(error) => Store::Meta(Box::new(meta_error_message(error))),
                }),
                ..Default::default()
            }))
        }
        Error::Damaged(damage) => E::Damaged(Box::new(damage_message(damage)?)),
        _ => return None,
    };
    Some(pe::RepoError {
        error: Some(error),
        ..Default::default()
    })
}

/// A repository's error, from the wire.
fn repo_error_from(message: &pe::RepoError) -> Read<Error> {
    use pe::repo_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Refused(refusal) => Error::Refused(refusal_from(refusal)?),
        E::Unknown(changeset) => Error::Unknown(id(changeset, "unknown")?),
        E::Moved(moved) => Error::Moved {
            now: moved.now.as_option().map(wire::workspace).transpose()?,
        },
        E::RefMoved(moved) => Error::RefMoved {
            now: wire::maybe_reference(moved.now.as_option())?,
        },
        E::Failed(failure) => {
            use pe::failure::Store;
            Error::Failed(match case(failure.store.as_ref(), "store")? {
                Store::Objects(error) => Failure::Objects(store_error(error)?),
                Store::Meta(error) => Failure::Meta(meta_error(error)?),
            })
        }
        E::Damaged(damage) => Error::Damaged(Box::new(damage_from(damage)?)),
    })
}

// ---------------------------------------------------------------------------------------
// Refusals.

/// A pair of names, for the wire.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the generated variants that carry it hold it boxed"
)]
fn name_clash(name: &RefName, other: &RefName) -> Box<pe::NameClash> {
    Box::new(pe::NameClash {
        name: name.as_str().to_owned(),
        other: other.as_str().to_owned(),
        ..Default::default()
    })
}

/// A pair of names, from the wire.
fn name_pair(clash: &pe::NameClash) -> Read<(RefName, RefName)> {
    Ok((
        wire::ref_name(&clash.name, "name")?,
        wire::ref_name(&clash.other, "other")?,
    ))
}

/// A refusal, for the wire.
#[allow(clippy::too_many_lines, reason = "one refusal after another")]
fn refusal_message(refusal: &Refusal) -> Option<pe::Refusal> {
    use pe::refusal::Refusal as R;
    let refusal = match refusal {
        Refusal::TooManyItems { count: n, max } => R::TooManyItems(Box::new(pe::TooManyItems {
            count: count(*n),
            max: count(*max),
            ..Default::default()
        })),
        Refusal::TooManyBytes { bytes, max } => R::TooManyBytes(Box::new(pe::TooManyBytes {
            bytes: *bytes,
            max: *max,
            ..Default::default()
        })),
        Refusal::NotAChangeList { index, error } => {
            R::NotAChangeList(Box::new(pe::NotAChangeList {
                index: count(*index),
                error: some(object_error_message(error)),
                ..Default::default()
            }))
        }
        Refusal::EmptyBatch => R::EmptyBatch(empty()),
        Refusal::Changeset { index, id, why } => R::Changeset(Box::new(pe::ChangesetRefused {
            index: count(*index),
            id: id_bytes(*id),
            why: some(changeset_refusal_message(why)?),
            ..Default::default()
        })),
        Refusal::ZeroLimit => R::ZeroLimit(empty()),
        Refusal::UnknownTree { tree } => R::UnknownTree(id_bytes(*tree)),
        Refusal::UnknownRegion { region } => R::UnknownRegion(region.as_str().to_owned()),
        Refusal::TooWide {
            include,
            exclude,
            max,
        } => R::TooWide(Box::new(pe::TooWide {
            include: count(*include),
            exclude: count(*exclude),
            max: count(*max),
            ..Default::default()
        })),
        Refusal::UnknownChangeset(changeset) => R::UnknownChangeset(id_bytes(*changeset)),
        Refusal::RefClash { name, other } => R::RefClash(name_clash(name, other)),
        Refusal::TagClash { name, other } => R::TagClash(name_clash(name, other)),
        Refusal::NotForward { name, head, to } => R::NotForward(Box::new(pe::NotForward {
            name: name.as_str().to_owned(),
            head: id_bytes(*head),
            to: id_bytes(*to),
            ..Default::default()
        })),
        Refusal::Conflicted { changeset, paths } => {
            R::Conflicted(Box::new(conflicted_message(*changeset, paths)))
        }
        Refusal::TagExists { name, there } => R::TagExists(Box::new(pe::TagExists {
            name: name.as_str().to_owned(),
            there: wire::tag_bytes(there),
            ..Default::default()
        })),
        Refusal::TagTooLarge { len, max } => R::TagTooLarge(Box::new(pe::TagTooLarge {
            len: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        Refusal::SourceDeclared { source, recorded } => {
            R::SourceDeclared(Box::new(pe::SourceDeclared {
                source: source.as_str().to_owned(),
                recorded: hash_bytes(*recorded),
                ..Default::default()
            }))
        }
        Refusal::Undeclared { source } => R::Undeclared(source.as_str().to_owned()),
        Refusal::MapUnknown {
            index,
            id,
            changeset,
        } => R::MapUnknown(Box::new(pe::MapUnknown {
            index: count(*index),
            id: id.as_bytes().to_vec(),
            changeset: id_bytes(*changeset),
            ..Default::default()
        })),
        Refusal::MapConflict {
            index,
            id,
            mapped,
            given,
        } => R::MapConflict(Box::new(pe::MapConflict {
            index: count(*index),
            id: id.as_bytes().to_vec(),
            mapped: id_bytes(*mapped),
            given: id_bytes(*given),
            ..Default::default()
        })),
        Refusal::WorkspaceExists { .. }
        | Refusal::NoSuchVersion { .. }
        | Refusal::NotOwner { .. }
        | Refusal::WorkspaceDropped { .. }
        | Refusal::OwnerTooLong { .. } => workspace_refusal_message(refusal)?,
        Refusal::NotReader { .. }
        | Refusal::NotWriter { .. }
        | Refusal::Region { .. }
        | Refusal::ChangedDuringCall => region_refusal_message(refusal)?,
        Refusal::Attestation(why) => R::Attestation(Box::new(attestation_refused_message(why)?)),
        Refusal::Land(why) => R::Land(Box::new(crate::landing::refused_message(why)?)),
        Refusal::NoSuchParent { .. }
        | Refusal::MergeNeedsParent { .. }
        | Refusal::CopyFromMissing { .. }
        | Refusal::Conflicts { .. } => made_refusal_message(refusal)?,
        Refusal::Attachment(why) => R::Attachment(Box::new(attachment_refused_message(why)?)),
        Refusal::RefRules(why) => R::RefRules(Box::new(ref_rules_refused_message(why)?)),
        Refusal::Amend(why) => R::Amend(Box::new(crate::amending::refused_message(why)?)),
        Refusal::Sync(why) => R::Sync(Box::new(crate::syncing::refused_message(why)?)),
        _ => return None,
    };
    Some(pe::Refusal {
        refusal: Some(refusal),
        ..Default::default()
    })
}

/// A refusal of a changeset the repository makes, for the wire.
fn made_refusal_message(refusal: &Refusal) -> Option<pe::refusal::Refusal> {
    use pe::refusal::Refusal as R;
    Some(match refusal {
        Refusal::NoSuchParent {
            changeset,
            parent,
            parents,
        } => R::NoSuchParent(Box::new(pe::NoSuchParent {
            changeset: id_bytes(*changeset),
            parent: *parent,
            parents: *parents,
            ..Default::default()
        })),
        Refusal::MergeNeedsParent { changeset, parents } => {
            R::MergeNeedsParent(Box::new(pe::MergeNeedsParent {
                changeset: id_bytes(*changeset),
                parents: *parents,
                ..Default::default()
            }))
        }
        Refusal::CopyFromMissing { path, from } => {
            R::CopyFromMissing(Box::new(pe::CopyFromMissing {
                path: path.as_str().to_owned(),
                from: from.as_str().to_owned(),
                ..Default::default()
            }))
        }
        Refusal::Conflicts { conflicts, more } => R::Conflicts(Box::new(pe::MergeConflicts {
            conflicts: conflicts
                .iter()
                .map(|conflict| {
                    Some(pe::MergeConflict {
                        path: conflict.path.as_str().to_owned(),
                        kind: buffa::EnumValue::Known(conflict_kind_message(conflict.kind)?),
                        ..Default::default()
                    })
                })
                .collect::<Option<_>>()?,
            more: *more,
            ..Default::default()
        })),
        _ => return None,
    })
}

/// How the sides of a file disagree, for the wire.
fn conflict_kind_message(kind: MergeConflictKind) -> Option<pe::MergeConflictKind> {
    use pe::MergeConflictKind as K;
    Some(match kind {
        MergeConflictKind::Content => K::MERGE_CONFLICT_KIND_CONTENT,
        MergeConflictKind::Binary => K::MERGE_CONFLICT_KIND_BINARY,
        MergeConflictKind::TooLarge => K::MERGE_CONFLICT_KIND_TOO_LARGE,
        MergeConflictKind::Removed => K::MERGE_CONFLICT_KIND_REMOVED,
        MergeConflictKind::Kind => K::MERGE_CONFLICT_KIND_KIND,
        MergeConflictKind::Directory => K::MERGE_CONFLICT_KIND_DIRECTORY,
        _ => return None,
    })
}

/// How the sides of a file disagree, from the wire.
fn conflict_kind(value: buffa::EnumValue<pe::MergeConflictKind>) -> Read<MergeConflictKind> {
    use pe::MergeConflictKind as K;
    match value {
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_CONTENT) => Ok(MergeConflictKind::Content),
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_BINARY) => Ok(MergeConflictKind::Binary),
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_TOO_LARGE) => {
            Ok(MergeConflictKind::TooLarge)
        }
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_REMOVED) => Ok(MergeConflictKind::Removed),
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_KIND) => Ok(MergeConflictKind::Kind),
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_DIRECTORY) => {
            Ok(MergeConflictKind::Directory)
        }
        buffa::EnumValue::Known(K::MERGE_CONFLICT_KIND_UNSPECIFIED) => {
            Err(Bad::new("kind", "not given"))
        }
        buffa::EnumValue::Unknown(value) => Err(Bad::new("kind", format!("unknown value {value}"))),
    }
}

/// A refusal of a call on a region, or in one, for the wire.
fn region_refusal_message(refusal: &Refusal) -> Option<pe::refusal::Refusal> {
    use pe::refusal::Refusal as R;
    Some(match refusal {
        Refusal::NotReader { region } => R::NotReader(region.as_str().to_owned()),
        Refusal::NotWriter { region } => R::NotWriter(region.as_str().to_owned()),
        Refusal::Region { region, why } => {
            R::Region(Box::new(region_refused_message(region, why)?))
        }
        Refusal::ChangedDuringCall => R::ChangedDuringCall(empty()),
        _ => return None,
    })
}

/// A refused change of a region, for the wire.
fn region_refused_message(
    region: &urd_store::RegionId,
    why: &RegionRefusal,
) -> Option<pe::RegionRefused> {
    use pe::region_refused::Why as W;
    let why = match why {
        RegionRefusal::FolderTaken { other } => W::FolderTaken(other.as_str().to_owned()),
        RegionRefusal::FolderInHistory { changeset } => W::FolderInHistory(id_bytes(*changeset)),
        RegionRefusal::FolderFixed { folder } => W::FolderFixed(folder.as_str().to_owned()),
        RegionRefusal::BadUser { user } => W::BadUser(user.clone()),
        RegionRefusal::TooLarge { len, max } => W::TooLarge(Box::new(pe::TooManyItems {
            count: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        _ => return None,
    };
    Some(pe::RegionRefused {
        region: region.as_str().to_owned(),
        why: Some(why),
        ..Default::default()
    })
}

/// A refused change of a region, from the wire.
fn region_refused(message: &pe::RegionRefused) -> Read<Refusal> {
    use pe::region_refused::Why as W;
    let why = match case(message.why.as_ref(), "why")? {
        W::FolderTaken(other) => RegionRefusal::FolderTaken {
            other: wire::region(other)?,
        },
        W::FolderInHistory(changeset) => RegionRefusal::FolderInHistory {
            changeset: id(changeset, "folder_in_history")?,
        },
        W::FolderFixed(folder) => RegionRefusal::FolderFixed {
            folder: path(folder)?,
        },
        W::BadUser(user) => RegionRefusal::BadUser { user: user.clone() },
        W::TooLarge(too) => RegionRefusal::TooLarge {
            len: size(too.count),
            max: size(too.max),
        },
    };
    Ok(Refusal::Region {
        region: wire::region(&message.region)?,
        why,
    })
}

/// A refused call on attestations, for the wire.
fn attestation_refused_message(
    why: &urd_engine::AttestationRefusal,
) -> Option<pe::AttestationRefused> {
    use pe::attestation_refused::Why as W;
    use urd_engine::{AttestationRefusal, Subject};
    let why = match why {
        AttestationRefusal::NotKept => W::NotKept(empty()),
        AttestationRefusal::NoUser => W::NoUser(empty()),
        AttestationRefusal::BadUser { user } => W::BadUser(user.clone()),
        AttestationRefusal::NoteTooLong { len, max } => {
            W::NoteTooLong(Box::new(pe::TooManyItems {
                count: count(*len),
                max: count(*max),
                ..Default::default()
            }))
        }
        AttestationRefusal::Missing { subject, kind, by } => {
            let (tree, hash) = match subject {
                Subject::Change(patch) => (false, patch.hash()),
                Subject::Tree(tree) => (true, tree.hash()),
            };
            W::Missing(Box::new(pe::MissingAttestation {
                tree,
                subject: hash_bytes(hash),
                kind: kind.as_str().to_owned(),
                by: by.clone(),
                ..Default::default()
            }))
        }
        AttestationRefusal::NotAuthor { by } => W::NotAuthor(by.clone()),
        _ => return None,
    };
    Some(pe::AttestationRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// A refused call on attestations, from the wire.
fn attestation_refused(message: &pe::AttestationRefused) -> Read<urd_engine::AttestationRefusal> {
    use pe::attestation_refused::Why as W;
    use urd_engine::{AttestationKind, AttestationRefusal, Subject};
    use urd_types::id::{PatchId, TreeId};
    Ok(match case(message.why.as_ref(), "why")? {
        W::NotKept(_) => AttestationRefusal::NotKept,
        W::NoUser(_) => AttestationRefusal::NoUser,
        W::BadUser(user) => AttestationRefusal::BadUser { user: user.clone() },
        W::NoteTooLong(too) => AttestationRefusal::NoteTooLong {
            len: size(too.count),
            max: size(too.max),
        },
        W::Missing(missing) => {
            let hash = hash(&missing.subject, "subject")?;
            AttestationRefusal::Missing {
                subject: if missing.tree {
                    Subject::Tree(TreeId::from_hash(hash))
                } else {
                    Subject::Change(PatchId::from_hash(hash))
                },
                kind: AttestationKind::new(missing.kind.as_str())
                    .map_err(|error| Bad::new("kind", error))?,
                by: missing.by.clone(),
            }
        }
        W::NotAuthor(by) => AttestationRefusal::NotAuthor { by: by.clone() },
    })
}

/// A refused call on attachments, for the wire.
fn attachment_refused_message(
    why: &urd_engine::AttachmentRefusal,
) -> Option<pe::AttachmentRefused> {
    use pe::attachment_refused::Why as W;
    use urd_engine::{AttachSubject, AttachmentRefusal};
    let why = match why {
        AttachmentRefusal::NotKept => W::NotKept(empty()),
        AttachmentRefusal::NoUser => W::NoUser(empty()),
        AttachmentRefusal::BadUser { user } => W::BadUser(user.clone()),
        AttachmentRefusal::MissingContent { content } => W::MissingContent(id_bytes(*content)),
        AttachmentRefusal::TooLarge { size, max } => W::TooLarge(Box::new(pe::TooManyItems {
            count: *size,
            max: *max,
            ..Default::default()
        })),
        AttachmentRefusal::TooMany { max } => W::TooMany(count(*max)),
        AttachmentRefusal::NoWorkspace { name } => W::NoWorkspace(name.as_str().to_owned()),
        AttachmentRefusal::Missing {
            subject,
            kind,
            name,
        } => {
            use pe::missing_attachment::Subject as S;
            let subject = match subject {
                AttachSubject::Repo => S::Repo(empty()),
                AttachSubject::Workspace(name) => S::Workspace(name.as_str().to_owned()),
                AttachSubject::Change(change) => S::Change(change.as_bytes().to_vec()),
            };
            W::Missing(Box::new(pe::MissingAttachment {
                subject: Some(subject),
                kind: kind.as_str().to_owned(),
                name: name.as_str().to_owned(),
                ..Default::default()
            }))
        }
        AttachmentRefusal::Conflict { expected, found } => {
            W::Conflict(Box::new(pe::AttachmentConflict {
                expected: *expected,
                found: *found,
                ..Default::default()
            }))
        }
        AttachmentRefusal::NoReason => W::NoReason(empty()),
        AttachmentRefusal::ReasonTooLong { len, max } => {
            W::ReasonTooLong(Box::new(pe::TooManyItems {
                count: count(*len),
                max: count(*max),
                ..Default::default()
            }))
        }
        AttachmentRefusal::NotAdmin => W::NotAdmin(empty()),
        AttachmentRefusal::NoSuchVersion { version } => W::NoSuchVersion(*version),
        AttachmentRefusal::Redacted(redaction) => W::Redacted(Box::new(pe::AttachmentRedacted {
            by: redaction.by.clone(),
            millis: redaction.millis,
            reason: redaction.reason.clone(),
            ..Default::default()
        })),
        _ => return None,
    };
    Some(pe::AttachmentRefused {
        why: Some(why),
        ..Default::default()
    })
}

/// A refused call on attachments, from the wire.
fn attachment_refused(message: &pe::AttachmentRefused) -> Read<urd_engine::AttachmentRefusal> {
    use pe::attachment_refused::Why as W;
    use urd_engine::{AttachSubject, AttachmentKind, AttachmentName, AttachmentRefusal};
    use urd_types::id::ChangeId;
    Ok(match case(message.why.as_ref(), "why")? {
        W::NotKept(_) => AttachmentRefusal::NotKept,
        W::NoUser(_) => AttachmentRefusal::NoUser,
        W::BadUser(user) => AttachmentRefusal::BadUser { user: user.clone() },
        W::MissingContent(content) => AttachmentRefusal::MissingContent {
            content: id(content, "missing_content")?,
        },
        W::TooLarge(too) => AttachmentRefusal::TooLarge {
            size: too.count,
            max: too.max,
        },
        W::TooMany(max) => AttachmentRefusal::TooMany { max: size(*max) },
        W::NoWorkspace(name) => AttachmentRefusal::NoWorkspace {
            name: wire::workspace_name(name)?,
        },
        W::Missing(missing) => {
            use pe::missing_attachment::Subject as S;
            let subject = match case(missing.subject.as_ref(), "subject")? {
                S::Repo(_) => AttachSubject::Repo,
                S::Workspace(name) => AttachSubject::Workspace(wire::workspace_name(name)?),
                S::Change(bytes) => AttachSubject::Change(ChangeId::from_bytes(
                    bytes
                        .as_slice()
                        .try_into()
                        .map_err(|_| Bad::new("change", "a change id of 16 bytes"))?,
                )),
            };
            AttachmentRefusal::Missing {
                subject,
                kind: AttachmentKind::new(missing.kind.as_str())
                    .map_err(|error| Bad::new("kind", error))?,
                name: AttachmentName::new(missing.name.as_str())
                    .map_err(|error| Bad::new("name", error))?,
            }
        }
        W::Conflict(conflict) => AttachmentRefusal::Conflict {
            expected: conflict.expected,
            found: conflict.found,
        },
        W::NoReason(_) => AttachmentRefusal::NoReason,
        W::ReasonTooLong(too) => AttachmentRefusal::ReasonTooLong {
            len: size(too.count),
            max: size(too.max),
        },
        W::NotAdmin(_) => AttachmentRefusal::NotAdmin,
        W::NoSuchVersion(version) => AttachmentRefusal::NoSuchVersion { version: *version },
        W::Redacted(redacted) => {
            if !urd_engine::is_user_name(&redacted.by) {
                return Err(Bad::new("redacted", "a redaction by a user"));
            }
            AttachmentRefusal::Redacted(urd_engine::Redaction {
                by: redacted.by.clone(),
                millis: redacted.millis,
                reason: redacted.reason.clone(),
            })
        }
    })
}

/// A refusal of a call on a workspace, for the wire.
fn workspace_refusal_message(refusal: &Refusal) -> Option<pe::refusal::Refusal> {
    use pe::refusal::Refusal as R;
    Some(match refusal {
        Refusal::WorkspaceExists { name, owner } => {
            R::WorkspaceExists(Box::new(pe::WorkspaceExists {
                name: name.as_str().to_owned(),
                owner: owner.clone(),
                ..Default::default()
            }))
        }
        Refusal::NoSuchVersion { name, version } => R::NoSuchVersion(Box::new(pe::NoSuchVersion {
            name: name.as_str().to_owned(),
            version: *version,
            ..Default::default()
        })),
        Refusal::NotOwner { name, owner } => R::NotOwner(Box::new(pe::NotOwner {
            name: name.as_str().to_owned(),
            owner: owner.clone(),
            ..Default::default()
        })),
        Refusal::OwnerTooLong { len, max } => R::OwnerTooLong(Box::new(pe::TooManyItems {
            count: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        Refusal::WorkspaceDropped { name, removed } => {
            R::WorkspaceDropped(Box::new(pe::WorkspaceDropped {
                name: name.as_ref().map(|name| name.as_str().to_owned()),
                removed: *removed,
                ..Default::default()
            }))
        }
        _ => return None,
    })
}

/// A refusal, from the wire.
#[allow(clippy::too_many_lines, reason = "one refusal after another")]
fn refusal_from(message: &pe::Refusal) -> Read<Refusal> {
    use pe::refusal::Refusal as R;
    Ok(match case(message.refusal.as_ref(), "refusal")? {
        R::TooManyItems(too) => Refusal::TooManyItems {
            count: size(too.count),
            max: size(too.max),
        },
        R::TooManyBytes(too) => Refusal::TooManyBytes {
            bytes: too.bytes,
            max: too.max,
        },
        R::NotAChangeList(not) => Refusal::NotAChangeList {
            index: size(not.index),
            error: object_error(field(&not.error, "error")?)?,
        },
        R::EmptyBatch(_) => Refusal::EmptyBatch,
        R::Changeset(refused) => Refusal::Changeset {
            index: size(refused.index),
            id: id(&refused.id, "id")?,
            why: Box::new(changeset_refusal(field(&refused.why, "why")?)?),
        },
        R::ZeroLimit(_) => Refusal::ZeroLimit,
        R::UnknownTree(tree) => Refusal::UnknownTree {
            tree: id(tree, "tree")?,
        },
        R::UnknownRegion(region) => Refusal::UnknownRegion {
            region: wire::region(region)?,
        },
        R::TooWide(too) => Refusal::TooWide {
            include: size(too.include),
            exclude: size(too.exclude),
            max: size(too.max),
        },
        R::UnknownChangeset(changeset) => Refusal::UnknownChangeset(id(changeset, "changeset")?),
        R::RefClash(clash) => {
            let (name, other) = name_pair(clash)?;
            Refusal::RefClash { name, other }
        }
        R::TagClash(clash) => {
            let (name, other) = name_pair(clash)?;
            Refusal::TagClash { name, other }
        }
        R::NotForward(not) => Refusal::NotForward {
            name: wire::ref_name(&not.name, "name")?,
            head: id(&not.head, "head")?,
            to: id(&not.to, "to")?,
        },
        R::Conflicted(conflicted) => {
            let (changeset, paths) = self::conflicted(conflicted)?;
            Refusal::Conflicted { changeset, paths }
        }
        R::TagExists(exists) => Refusal::TagExists {
            name: wire::ref_name(&exists.name, "name")?,
            there: Box::new(wire::tag(&exists.name, &exists.there)?),
        },
        R::TagTooLarge(too) => Refusal::TagTooLarge {
            len: size(too.len),
            max: size(too.max),
        },
        R::SourceDeclared(declared) => Refusal::SourceDeclared {
            source: wire::source_name(&declared.source)?,
            recorded: hash(&declared.recorded, "recorded")?,
        },
        R::Undeclared(source) => Refusal::Undeclared {
            source: wire::source_name(source)?,
        },
        R::MapUnknown(unknown) => Refusal::MapUnknown {
            index: size(unknown.index),
            id: wire::source_id(&unknown.id, "id")?,
            changeset: id(&unknown.changeset, "changeset")?,
        },
        R::MapConflict(conflict) => Refusal::MapConflict {
            index: size(conflict.index),
            id: wire::source_id(&conflict.id, "id")?,
            mapped: id(&conflict.mapped, "mapped")?,
            given: id(&conflict.given, "given")?,
        },
        R::WorkspaceExists(exists) => Refusal::WorkspaceExists {
            name: wire::workspace_name(&exists.name)?,
            owner: exists.owner.clone(),
        },
        R::NoSuchVersion(no) => Refusal::NoSuchVersion {
            name: wire::workspace_name(&no.name)?,
            version: no.version,
        },
        R::NotOwner(not) => Refusal::NotOwner {
            name: wire::workspace_name(&not.name)?,
            owner: not.owner.clone(),
        },
        R::OwnerTooLong(too) => Refusal::OwnerTooLong {
            len: size(too.count),
            max: size(too.max),
        },
        R::WorkspaceDropped(dropped) => Refusal::WorkspaceDropped {
            name: dropped
                .name
                .as_deref()
                .map(wire::workspace_name)
                .transpose()?,
            removed: dropped.removed,
        },
        R::NotReader(region) => Refusal::NotReader {
            region: wire::region(region)?,
        },
        R::NotWriter(region) => Refusal::NotWriter {
            region: wire::region(region)?,
        },
        R::Region(refused) => region_refused(refused)?,
        R::ChangedDuringCall(_) => Refusal::ChangedDuringCall,
        R::Attestation(refused) => Refusal::Attestation(attestation_refused(refused)?),
        R::Land(refused) => Refusal::Land(Box::new(crate::landing::refused(refused)?)),
        R::Attachment(refused) => Refusal::Attachment(attachment_refused(refused)?),
        R::RefRules(refused) => Refusal::RefRules(ref_rules_refused(refused)?),
        R::Amend(refused) => Refusal::Amend(Box::new(crate::amending::refused(refused)?)),
        R::Sync(refused) => Refusal::Sync(Box::new(crate::syncing::refused(refused)?)),
        refusal @ (R::NoSuchParent(_)
        | R::MergeNeedsParent(_)
        | R::CopyFromMissing(_)
        | R::Conflicts(_)) => made_refusal(refusal)?,
    })
}

/// A refusal of a changeset the repository makes, from the wire.
fn made_refusal(refusal: &pe::refusal::Refusal) -> Read<Refusal> {
    use pe::refusal::Refusal as R;
    Ok(match refusal {
        R::NoSuchParent(no) => Refusal::NoSuchParent {
            changeset: id(&no.changeset, "changeset")?,
            parent: no.parent,
            parents: no.parents,
        },
        R::MergeNeedsParent(needs) => Refusal::MergeNeedsParent {
            changeset: id(&needs.changeset, "changeset")?,
            parents: needs.parents,
        },
        R::CopyFromMissing(missing) => Refusal::CopyFromMissing {
            path: path(&missing.path)?,
            from: path(&missing.from)?,
        },
        R::Conflicts(conflicts) => Refusal::Conflicts {
            conflicts: conflicts
                .conflicts
                .iter()
                .map(|conflict| {
                    Ok(MergeConflict {
                        path: path(&conflict.path)?,
                        kind: conflict_kind(conflict.kind)?,
                    })
                })
                .collect::<Read<_>>()?,
            more: conflicts.more,
        },
        _ => return Err(Bad::new("refusal", "not a refusal of a changeset made")),
    })
}

/// Why a changeset is refused, for the wire.
fn changeset_refusal_message(why: &ChangesetRefusal) -> Option<pe::ChangesetRefusal> {
    use pe::changeset_refusal::Why as W;
    let why = match why {
        ChangesetRefusal::TooLong { len } => W::TooLong(count(*len)),
        ChangesetRefusal::Undecodable(error) => {
            W::Undecodable(Box::new(object_error_message(error)))
        }
        ChangesetRefusal::UnknownParent(parent) => W::UnknownParent(id_bytes(*parent)),
        ChangesetRefusal::Snapshot => W::Snapshot(empty()),
        ChangesetRefusal::MissingNode(node) => W::MissingNode(id_bytes(*node)),
        ChangesetRefusal::ChangeList(error) => W::ChangeList(Box::new(read_error_message(error))),
        ChangesetRefusal::MissingContent { path, content } => {
            W::MissingContent(Box::new(pe::MissingContent {
                path: path.as_str().to_owned(),
                content: id_bytes(*content),
                ..Default::default()
            }))
        }
        ChangesetRefusal::WrongSize {
            path,
            content,
            stated,
            actual,
        } => W::WrongSize(Box::new(pe::WrongSize {
            path: path.as_str().to_owned(),
            content: id_bytes(*content),
            stated: *stated,
            actual: *actual,
            ..Default::default()
        })),
        ChangesetRefusal::CopySource { path, from, parent } => {
            W::CopySource(Box::new(pe::CopySource {
                path: path.as_str().to_owned(),
                from: from.as_str().to_owned(),
                parent: id_bytes(*parent),
                ..Default::default()
            }))
        }
        ChangesetRefusal::Tree(refusal) => W::Tree(Box::new(tree_refusal_message(refusal))),
        ChangesetRefusal::NotWriter { path, region } => W::NotWriter(Box::new(pe::NotWriter {
            path: path.as_str().to_owned(),
            region: region.as_str().to_owned(),
            ..Default::default()
        })),
        ChangesetRefusal::Conflicted { path } => W::Conflicted(path.as_str().to_owned()),
        ChangesetRefusal::MissingConflict { path, conflict } => {
            W::MissingConflict(Box::new(pe::MissingConflict {
                path: path.as_str().to_owned(),
                conflict: id_bytes(*conflict),
                ..Default::default()
            }))
        }
        ChangesetRefusal::BadProvenance(error) => {
            W::BadProvenance(Box::new(bad_provenance_message(*error)))
        }
        _ => return None,
    };
    Some(pe::ChangesetRefusal {
        why: Some(why),
        ..Default::default()
    })
}

/// A changeset whose tree holds conflicts at `paths`, for the wire.
pub(crate) fn conflicted_message(
    changeset: urd_types::id::ChangesetId,
    paths: &[urd_types::path::RepoPath],
) -> pe::Conflicted {
    pe::Conflicted {
        changeset: id_bytes(changeset),
        paths: paths.iter().map(|path| path.as_str().to_owned()).collect(),
        ..Default::default()
    }
}

/// A changeset whose tree holds conflicts, and their paths, from the wire.
pub(crate) fn conflicted(
    message: &pe::Conflicted,
) -> Read<(urd_types::id::ChangesetId, Vec<urd_types::path::RepoPath>)> {
    let paths = message
        .paths
        .iter()
        .map(|text| wire::path(text, "paths"))
        .collect::<Read<Vec<_>>>()?;
    Ok((id(&message.changeset, "changeset")?, paths))
}

/// Why a changeset is refused, from the wire.
fn changeset_refusal(message: &pe::ChangesetRefusal) -> Read<ChangesetRefusal> {
    use pe::changeset_refusal::Why as W;
    Ok(match case(message.why.as_ref(), "why")? {
        W::TooLong(len) => ChangesetRefusal::TooLong { len: size(*len) },
        W::Undecodable(error) => ChangesetRefusal::Undecodable(object_error(error)?),
        W::UnknownParent(parent) => ChangesetRefusal::UnknownParent(id(parent, "parent")?),
        W::Snapshot(_) => ChangesetRefusal::Snapshot,
        W::MissingNode(node) => ChangesetRefusal::MissingNode(id(node, "node")?),
        W::ChangeList(error) => ChangesetRefusal::ChangeList(read_error(error)?),
        W::MissingContent(missing) => ChangesetRefusal::MissingContent {
            path: path(&missing.path)?,
            content: id(&missing.content, "content")?,
        },
        W::WrongSize(wrong) => ChangesetRefusal::WrongSize {
            path: path(&wrong.path)?,
            content: id(&wrong.content, "content")?,
            stated: wrong.stated,
            actual: wrong.actual,
        },
        W::CopySource(copy) => ChangesetRefusal::CopySource {
            path: path(&copy.path)?,
            from: wire::path(&copy.from, "from")?,
            parent: id(&copy.parent, "parent")?,
        },
        W::Tree(refusal) => ChangesetRefusal::Tree(tree_refusal(refusal)?),
        W::NotWriter(not) => ChangesetRefusal::NotWriter {
            path: path(&not.path)?,
            region: wire::region(&not.region)?,
        },
        W::Conflicted(conflicted) => ChangesetRefusal::Conflicted {
            path: path(conflicted)?,
        },
        W::MissingConflict(missing) => ChangesetRefusal::MissingConflict {
            path: path(&missing.path)?,
            conflict: id(&missing.conflict, "conflict")?,
        },
        W::BadProvenance(bad) => ChangesetRefusal::BadProvenance(bad_provenance(bad)?),
    })
}

/// What is wrong with a provenance, for the wire.
fn bad_provenance_message(error: AgentError) -> pe::BadProvenance {
    let part = match error.part {
        AgentPart::Model => pe::AgentPart::AGENT_PART_MODEL,
        AgentPart::Provider => pe::AgentPart::AGENT_PART_PROVIDER,
        AgentPart::Family => pe::AgentPart::AGENT_PART_FAMILY,
        AgentPart::Version => pe::AgentPart::AGENT_PART_VERSION,
        AgentPart::Id => pe::AgentPart::AGENT_PART_ID,
        AgentPart::Program => pe::AgentPart::AGENT_PART_PROGRAM,
    };
    let (problem, character) = match error.problem {
        AgentProblem::Missing => (pe::AgentProblem::AGENT_PROBLEM_MISSING, 0),
        AgentProblem::Empty => (pe::AgentProblem::AGENT_PROBLEM_EMPTY, 0),
        AgentProblem::TooLong => (pe::AgentProblem::AGENT_PROBLEM_TOO_LONG, 0),
        AgentProblem::Char(c) => (pe::AgentProblem::AGENT_PROBLEM_CHAR, u32::from(c)),
        AgentProblem::TooManyParts => (pe::AgentProblem::AGENT_PROBLEM_TOO_MANY_PARTS, 0),
        AgentProblem::Version => (pe::AgentProblem::AGENT_PROBLEM_VERSION, 0),
    };
    pe::BadProvenance {
        part: buffa::EnumValue::Known(part),
        problem: buffa::EnumValue::Known(problem),
        character,
        ..Default::default()
    }
}

/// What is wrong with a provenance, from the wire: a part and a problem this version knows,
/// a character with the problem of one alone.
fn bad_provenance(message: &pe::BadProvenance) -> Read<AgentError> {
    let part = match message.part {
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_MODEL) => AgentPart::Model,
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_PROVIDER) => AgentPart::Provider,
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_FAMILY) => AgentPart::Family,
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_VERSION) => AgentPart::Version,
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_ID) => AgentPart::Id,
        buffa::EnumValue::Known(pe::AgentPart::AGENT_PART_PROGRAM) => AgentPart::Program,
        _ => return Err(Bad::new("part", "a part this version does not know")),
    };
    let problem = match message.problem {
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_MISSING) => AgentProblem::Missing,
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_EMPTY) => AgentProblem::Empty,
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_TOO_LONG) => AgentProblem::TooLong,
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_CHAR) => AgentProblem::Char(
            char::from_u32(message.character)
                .ok_or_else(|| Bad::new("character", "not a character"))?,
        ),
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_TOO_MANY_PARTS) => {
            AgentProblem::TooManyParts
        }
        buffa::EnumValue::Known(pe::AgentProblem::AGENT_PROBLEM_VERSION) => AgentProblem::Version,
        _ => return Err(Bad::new("problem", "a problem this version does not know")),
    };
    if message.character != 0 && !matches!(problem, AgentProblem::Char(_)) {
        return Err(Bad::new(
            "character",
            "a character with a problem of one alone",
        ));
    }
    Ok(AgentError { part, problem })
}

/// Two paths, for the wire.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the generated variants that carry it hold it boxed"
)]
fn path_pair(
    path: &urd_types::path::RepoPath,
    other: &urd_types::path::RepoPath,
) -> Box<pe::PathPair> {
    Box::new(pe::PathPair {
        path: path.as_str().to_owned(),
        other: other.as_str().to_owned(),
        ..Default::default()
    })
}

/// Why a tree refuses a change, for the wire.
fn tree_refusal_message(refusal: &TreeRefusal) -> pe::TreeRefusal {
    use pe::tree_refusal::Refusal as R;
    let refusal = match refusal {
        TreeRefusal::DeleteMissing { path } => R::DeleteMissing(path.as_str().to_owned()),
        TreeRefusal::DeleteDirectory { path } => R::DeleteDirectory(path.as_str().to_owned()),
        TreeRefusal::BelowFile { path, file } => R::BelowFile(path_pair(path, file)),
        TreeRefusal::Nested { path, descendant } => R::Nested(path_pair(path, descendant)),
    };
    pe::TreeRefusal {
        refusal: Some(refusal),
        ..Default::default()
    }
}

/// Why a tree refuses a change, from the wire.
fn tree_refusal(message: &pe::TreeRefusal) -> Read<TreeRefusal> {
    use pe::tree_refusal::Refusal as R;
    Ok(match case(message.refusal.as_ref(), "refusal")? {
        R::DeleteMissing(at) => TreeRefusal::DeleteMissing { path: path(at)? },
        R::DeleteDirectory(at) => TreeRefusal::DeleteDirectory { path: path(at)? },
        R::BelowFile(pair) => TreeRefusal::BelowFile {
            path: path(&pair.path)?,
            file: wire::path(&pair.other, "file")?,
        },
        R::Nested(pair) => TreeRefusal::Nested {
            path: path(&pair.path)?,
            descendant: wire::path(&pair.other, "descendant")?,
        },
    })
}

// ---------------------------------------------------------------------------------------
// Stores.

/// An error of the store of objects, for the wire.
fn store_error_message(error: &StoreError) -> Option<pe::StoreError> {
    use pe::store_error::Error as E;
    let error = match error {
        StoreError::WrongId { ty, given, actual } => E::WrongId(Box::new(pe::WrongId {
            ty: ty_message(*ty),
            given: hash_bytes(*given),
            actual: hash_bytes(*actual),
            ..Default::default()
        })),
        StoreError::ObjectTooLong { ty, id, len } => {
            E::ObjectTooLong(Box::new(pe::ObjectTooLong {
                ty: ty_message(*ty),
                id: hash_bytes(*id),
                len: count(*len),
                ..Default::default()
            }))
        }
        StoreError::InvalidKey { len } => E::InvalidKey(count(*len)),
        StoreError::ValueTooLong { key, len } => E::ValueTooLong(Box::new(pe::ValueTooLong {
            key: key.clone(),
            len: count(*len),
            ..Default::default()
        })),
        StoreError::RecordConflict { key, existing } => {
            E::RecordConflict(Box::new(pe::RecordConflict {
                key: key.clone(),
                existing: existing.clone(),
                ..Default::default()
            }))
        }
        StoreError::TooManyKeys { count: n, max } => E::TooManyKeys(Box::new(pe::TooManyItems {
            count: count(*n),
            max: count(*max),
            ..Default::default()
        })),
        StoreError::WrongType {
            id,
            expected,
            found,
        } => E::WrongType(Box::new(pe::WrongObjectType {
            id: hash_bytes(*id),
            expected: ty_message(*expected),
            found: ty_message(*found),
            ..Default::default()
        })),
        StoreError::Undecodable { id, ty, error } => {
            E::Undecodable(Box::new(pe::UndecodableObject {
                id: hash_bytes(*id),
                ty: ty_message(*ty),
                error: some(object_error_message(error)),
                ..Default::default()
            }))
        }
        StoreError::Failed(cause) => E::Failed(cause.to_string()),
        _ => return None,
    };
    Some(pe::StoreError {
        error: Some(error),
        ..Default::default()
    })
}

/// An error of the store of objects, from the wire.
fn store_error(message: &pe::StoreError) -> Read<StoreError> {
    use pe::store_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::WrongId(wrong) => StoreError::WrongId {
            ty: ty(wrong.ty)?,
            given: hash(&wrong.given, "given")?,
            actual: hash(&wrong.actual, "actual")?,
        },
        E::ObjectTooLong(too) => StoreError::ObjectTooLong {
            ty: ty(too.ty)?,
            id: hash(&too.id, "id")?,
            len: size(too.len),
        },
        E::InvalidKey(len) => StoreError::InvalidKey { len: size(*len) },
        E::ValueTooLong(too) => StoreError::ValueTooLong {
            key: too.key.clone(),
            len: size(too.len),
        },
        E::RecordConflict(conflict) => StoreError::RecordConflict {
            key: conflict.key.clone(),
            existing: conflict.existing.clone(),
        },
        E::TooManyKeys(too) => StoreError::TooManyKeys {
            count: size(too.count),
            max: size(too.max),
        },
        E::WrongType(wrong) => StoreError::WrongType {
            id: hash(&wrong.id, "id")?,
            expected: ty(wrong.expected)?,
            found: ty(wrong.found)?,
        },
        E::Undecodable(undecodable) => StoreError::Undecodable {
            id: hash(&undecodable.id, "id")?,
            ty: ty(undecodable.ty)?,
            error: object_error(field(&undecodable.error, "error")?)?,
        },
        E::Failed(cause) => StoreError::Failed(Arc::new(RemoteCause(cause.clone()))),
    })
}

/// An error of the store of the state, for the wire.
fn meta_error_message(error: &MetaError) -> pe::MetaError {
    use pe::meta_error::Error as E;
    let error = match error {
        MetaError::Invalid(invalid) => E::Invalid(Box::new(invalid_txn_message(invalid))),
        MetaError::ReadOnly => E::ReadOnly(empty()),
        MetaError::Io(io) => E::Io(Box::new(pe::IoError {
            kind: buffa::EnumValue::Known(io_kind_message(io.kind())),
            message: io.to_string(),
            ..Default::default()
        })),
        MetaError::Corrupt(text) => E::Corrupt(text.clone()),
        MetaError::Poisoned => E::Poisoned(empty()),
        MetaError::Closed => E::Closed(empty()),
        MetaError::RevisionExhausted => E::RevisionExhausted(empty()),
        MetaError::Internal(text) => E::Internal(text.clone()),
    };
    pe::MetaError {
        error: Some(error),
        ..Default::default()
    }
}

/// An error of the store of the state, from the wire.
fn meta_error(message: &pe::MetaError) -> Read<MetaError> {
    use pe::meta_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Invalid(invalid) => MetaError::Invalid(invalid_txn(invalid)?),
        E::ReadOnly(_) => MetaError::ReadOnly,
        E::Io(error) => {
            let kind = match error.kind {
                buffa::EnumValue::Known(kind) => io_kind(kind),
                buffa::EnumValue::Unknown(_) => io::ErrorKind::Other,
            };
            MetaError::Io(Arc::new(io::Error::new(kind, error.message.clone())))
        }
        E::Corrupt(text) => MetaError::Corrupt(text.clone()),
        E::Poisoned(_) => MetaError::Poisoned,
        E::Closed(_) => MetaError::Closed,
        E::RevisionExhausted(_) => MetaError::RevisionExhausted,
        E::Internal(text) => MetaError::Internal(text.clone()),
    })
}

/// A length past its bound in a transaction, for the wire.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the generated variants that carry it hold it boxed"
)]
fn txn_length(at: usize, len: usize, max: usize) -> Box<pe::TxnLength> {
    Box::new(pe::TxnLength {
        at: count(at),
        len: count(len),
        max: count(max),
        ..Default::default()
    })
}

/// A transaction the store of the state refuses, for the wire.
fn invalid_txn_message(invalid: &InvalidTxn) -> pe::InvalidTxn {
    use pe::invalid_txn::Rule as R;
    let rule = match invalid {
        InvalidTxn::TooManyOps { count: n, max } => R::TooManyOps(Box::new(pe::TooManyItems {
            count: count(*n),
            max: count(*max),
            ..Default::default()
        })),
        InvalidTxn::KeyLength { at, len, max } => R::KeyLength(Box::new(pe::KeyLength {
            at: Some(match at {
                Part::Condition(index) => pe::key_length::At::Condition(count(*index)),
                Part::Write(index) => pe::key_length::At::Write(count(*index)),
            }),
            len: count(*len),
            max: count(*max),
            ..Default::default()
        })),
        InvalidTxn::ValueTooLong { at, len, max } => R::ValueTooLong(txn_length(*at, *len, *max)),
        InvalidTxn::PrefixTooLong { at, len, max } => R::PrefixTooLong(txn_length(*at, *len, *max)),
        InvalidTxn::TooLarge { bytes, max } => R::TooLarge(Box::new(pe::TooManyBytes {
            bytes: count(*bytes),
            max: count(*max),
            ..Default::default()
        })),
        InvalidTxn::KeyWrittenTwice { first, second } => {
            R::KeyWrittenTwice(Box::new(pe::KeyWrittenTwice {
                first: count(*first),
                second: count(*second),
                ..Default::default()
            }))
        }
    };
    pe::InvalidTxn {
        rule: Some(rule),
        ..Default::default()
    }
}

/// A transaction the store of the state refuses, from the wire.
fn invalid_txn(message: &pe::InvalidTxn) -> Read<InvalidTxn> {
    use pe::invalid_txn::Rule as R;
    Ok(match case(message.rule.as_ref(), "rule")? {
        R::TooManyOps(too) => InvalidTxn::TooManyOps {
            count: size(too.count),
            max: size(too.max),
        },
        R::KeyLength(key) => InvalidTxn::KeyLength {
            at: match case(key.at.as_ref(), "at")? {
                pe::key_length::At::Condition(index) => Part::Condition(size(*index)),
                pe::key_length::At::Write(index) => Part::Write(size(*index)),
            },
            len: size(key.len),
            max: size(key.max),
        },
        R::ValueTooLong(too) => InvalidTxn::ValueTooLong {
            at: size(too.at),
            len: size(too.len),
            max: size(too.max),
        },
        R::PrefixTooLong(too) => InvalidTxn::PrefixTooLong {
            at: size(too.at),
            len: size(too.len),
            max: size(too.max),
        },
        R::TooLarge(too) => InvalidTxn::TooLarge {
            bytes: size(too.bytes),
            max: size(too.max),
        },
        R::KeyWrittenTwice(twice) => InvalidTxn::KeyWrittenTwice {
            first: size(twice.first),
            second: size(twice.second),
        },
    })
}

/// The kinds of the errors of the system, both ways, in one table.
macro_rules! io_kinds {
    ($($kind:ident = $wire:ident,)*) => {
        /// The kind of an error of the system, for the wire.
        fn io_kind_message(kind: io::ErrorKind) -> pe::IoKind {
            match kind {
                $(io::ErrorKind::$kind => pe::IoKind::$wire,)*
                _ => pe::IoKind::IO_KIND_OTHER,
            }
        }

        /// The kind of an error of the system, from the wire.
        fn io_kind(kind: pe::IoKind) -> io::ErrorKind {
            match kind {
                $(pe::IoKind::$wire => io::ErrorKind::$kind,)*
                pe::IoKind::IO_KIND_OTHER => io::ErrorKind::Other,
            }
        }
    };
}

io_kinds! {
    NotFound = IO_KIND_NOT_FOUND,
    PermissionDenied = IO_KIND_PERMISSION_DENIED,
    ConnectionRefused = IO_KIND_CONNECTION_REFUSED,
    ConnectionReset = IO_KIND_CONNECTION_RESET,
    ConnectionAborted = IO_KIND_CONNECTION_ABORTED,
    NotConnected = IO_KIND_NOT_CONNECTED,
    AddrInUse = IO_KIND_ADDR_IN_USE,
    AddrNotAvailable = IO_KIND_ADDR_NOT_AVAILABLE,
    BrokenPipe = IO_KIND_BROKEN_PIPE,
    AlreadyExists = IO_KIND_ALREADY_EXISTS,
    WouldBlock = IO_KIND_WOULD_BLOCK,
    InvalidInput = IO_KIND_INVALID_INPUT,
    InvalidData = IO_KIND_INVALID_DATA,
    TimedOut = IO_KIND_TIMED_OUT,
    WriteZero = IO_KIND_WRITE_ZERO,
    Interrupted = IO_KIND_INTERRUPTED,
    Unsupported = IO_KIND_UNSUPPORTED,
    UnexpectedEof = IO_KIND_UNEXPECTED_EOF,
    OutOfMemory = IO_KIND_OUT_OF_MEMORY,
    StorageFull = IO_KIND_STORAGE_FULL,
    ReadOnlyFilesystem = IO_KIND_READ_ONLY_FILESYSTEM,
    QuotaExceeded = IO_KIND_QUOTA_EXCEEDED,
    FileTooLarge = IO_KIND_FILE_TOO_LARGE,
    ResourceBusy = IO_KIND_RESOURCE_BUSY,
    Deadlock = IO_KIND_DEADLOCK,
    HostUnreachable = IO_KIND_HOST_UNREACHABLE,
    NetworkUnreachable = IO_KIND_NETWORK_UNREACHABLE,
    NetworkDown = IO_KIND_NETWORK_DOWN,
    NotADirectory = IO_KIND_NOT_A_DIRECTORY,
    IsADirectory = IO_KIND_IS_A_DIRECTORY,
    DirectoryNotEmpty = IO_KIND_DIRECTORY_NOT_EMPTY,
    StaleNetworkFileHandle = IO_KIND_STALE_NETWORK_FILE_HANDLE,
    TooManyLinks = IO_KIND_TOO_MANY_LINKS,
    ArgumentListTooLong = IO_KIND_ARGUMENT_LIST_TOO_LONG,
    CrossesDevices = IO_KIND_CROSSES_DEVICES,
    ExecutableFileBusy = IO_KIND_EXECUTABLE_FILE_BUSY,
    InvalidFilename = IO_KIND_INVALID_FILENAME,
    NotSeekable = IO_KIND_NOT_SEEKABLE,
}

// ---------------------------------------------------------------------------------------
// Damage.

/// Damage to a repository, for the wire.
fn damage_message(damage: &Damage) -> Option<pe::Damage> {
    use pe::damage::Damage as D;
    let damage = match damage {
        Damage::State(error) => D::State(Box::new(state_error_message(error))),
        Damage::Derived(error) => D::Derived(Box::new(derive_error_message(error)?)),
        Damage::Tree { root, error } => D::Tree(Box::new(pe::TreeDamage {
            root: id_bytes(*root),
            error: some(read_error_message(error)),
            ..Default::default()
        })),
        Damage::ChangeList { top, error } => D::ChangeList(Box::new(pe::ChangeListDamage {
            top: id_bytes(*top),
            error: some(read_error_message(error)),
            ..Default::default()
        })),
        Damage::Content(error) => D::Content(Box::new(content_error_message(error)?)),
        Damage::Objects(error) => D::Objects(Box::new(store_error_message(error)?)),
        Damage::Meta(error) => D::Meta(Box::new(meta_error_message(error))),
        Damage::IndexKey { key } => D::IndexKey(key.clone()),
        Damage::NameKey { key } => D::NameKey(key.clone()),
        Damage::Directory { key } => D::Directory(key.clone()),
        Damage::MapKey { key } => D::MapKey(key.clone()),
        Damage::LogEntry { key } => D::LogEntry(key.clone()),
        Damage::Diff {
            before,
            after,
            error,
        } => D::Diff(Box::new(pe::DiffDamage {
            before: before.map(id_bytes),
            after: after.map(id_bytes),
            error: some(diff_error_message(error)),
            ..Default::default()
        })),
        _ => return None,
    };
    Some(pe::Damage {
        damage: Some(damage),
        ..Default::default()
    })
}

/// Damage to a repository, from the wire.
fn damage_from(message: &pe::Damage) -> Read<Damage> {
    use pe::damage::Damage as D;
    Ok(match case(message.damage.as_ref(), "damage")? {
        D::State(error) => Damage::State(state_error(error)?),
        D::Derived(error) => Damage::Derived(derive_error(error)?),
        D::Tree(tree) => Damage::Tree {
            root: id(&tree.root, "root")?,
            error: read_error(field(&tree.error, "error")?)?,
        },
        D::ChangeList(list) => Damage::ChangeList {
            top: id(&list.top, "top")?,
            error: read_error(field(&list.error, "error")?)?,
        },
        D::Content(error) => Damage::Content(content_error(error)?),
        D::Objects(error) => Damage::Objects(store_error(error)?),
        D::Meta(error) => Damage::Meta(meta_error(error)?),
        D::IndexKey(key) => Damage::IndexKey { key: key.clone() },
        D::NameKey(key) => Damage::NameKey { key: key.clone() },
        D::Directory(key) => Damage::Directory { key: key.clone() },
        D::MapKey(key) => Damage::MapKey { key: key.clone() },
        D::LogEntry(key) => Damage::LogEntry { key: key.clone() },
        D::Diff(diff) => Damage::Diff {
            before: wire::maybe_id(diff.before.as_deref(), "before")?,
            after: wire::maybe_id(diff.after.as_deref(), "after")?,
            error: diff_error(field(&diff.error, "error")?)?,
        },
    })
}

/// A value of the state that does not read, for the wire.
fn state_error_message(error: &StateError) -> pe::StateError {
    use pe::state_problem::Problem as P;
    let problem = match error.problem {
        StateProblem::Cbor(error) => P::Cbor(buffa::EnumValue::Known(cbor_message(error))),
        StateProblem::NotAMap => P::NotAMap(empty()),
        StateProblem::UnknownField(key) => P::UnknownField(key),
        StateProblem::MissingField(key) => P::MissingField(key),
        StateProblem::Malformed(key) => P::Malformed(key),
        StateProblem::UnknownCause(value) => P::UnknownCause(value),
        StateProblem::Inconsistent => P::Inconsistent(empty()),
        StateProblem::MissingRule(value) => P::MissingRule(value),
        StateProblem::UnknownRule(value) => P::UnknownRule(value),
        StateProblem::NotCanonical => P::NotCanonical(empty()),
    };
    pe::StateError {
        key: error.key.clone(),
        problem: some(pe::StateProblem {
            problem: Some(problem),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A value of the state that does not read, from the wire.
fn state_error(message: &pe::StateError) -> Read<StateError> {
    use pe::state_problem::Problem as P;
    let problem = field(&message.problem, "problem")?;
    let problem = match case(problem.problem.as_ref(), "problem")? {
        P::Cbor(error) => StateProblem::Cbor(cbor(*error)?),
        P::NotAMap(_) => StateProblem::NotAMap,
        P::UnknownField(key) => StateProblem::UnknownField(*key),
        P::MissingField(key) => StateProblem::MissingField(*key),
        P::Malformed(key) => StateProblem::Malformed(*key),
        P::UnknownCause(value) => StateProblem::UnknownCause(*value),
        P::Inconsistent(_) => StateProblem::Inconsistent,
        P::MissingRule(value) => StateProblem::MissingRule(*value),
        P::UnknownRule(value) => StateProblem::UnknownRule(*value),
        P::NotCanonical(_) => StateProblem::NotCanonical,
    };
    Ok(StateError {
        key: message.key.clone(),
        problem,
    })
}

/// The errors of decoding CBOR, both ways, in one table.
macro_rules! cbor_errors {
    ($($error:ident = $wire:ident,)*) => {
        /// An error of decoding CBOR, for the wire.
        fn cbor_message(error: DecodeError) -> pe::CborError {
            match error {
                $(DecodeError::$error => pe::CborError::$wire,)*
            }
        }

        /// An error of decoding CBOR, from the wire.
        fn cbor(error: buffa::EnumValue<pe::CborError>) -> Read<DecodeError> {
            match error {
                $(buffa::EnumValue::Known(pe::CborError::$wire) => Ok(DecodeError::$error),)*
                buffa::EnumValue::Known(pe::CborError::CBOR_ERROR_UNSPECIFIED) => {
                    Err(Bad::missing("cbor"))
                }
                buffa::EnumValue::Unknown(value) => {
                    Err(Bad::new("cbor", format!("unknown value {value}")))
                }
            }
        }
    };
}

cbor_errors! {
    UnexpectedEnd = CBOR_ERROR_UNEXPECTED_END,
    TrailingBytes = CBOR_ERROR_TRAILING_BYTES,
    NonShortest = CBOR_ERROR_NON_SHORTEST,
    IndefiniteLength = CBOR_ERROR_INDEFINITE_LENGTH,
    Reserved = CBOR_ERROR_RESERVED,
    Unsupported = CBOR_ERROR_UNSUPPORTED,
    InvalidUtf8 = CBOR_ERROR_INVALID_UTF8,
    MapKeyNotUnsigned = CBOR_ERROR_MAP_KEY_NOT_UNSIGNED,
    MapKeyOrder = CBOR_ERROR_MAP_KEY_ORDER,
    TooDeep = CBOR_ERROR_TOO_DEEP,
}

/// What a derived value is of, for the wire.
fn what_message(what: What) -> buffa::EnumValue<pe::What> {
    buffa::EnumValue::Known(match what {
        What::Changeset => pe::What::WHAT_CHANGESET,
        What::Tree => pe::What::WHAT_TREE,
        What::FileChanges => pe::What::WHAT_FILE_CHANGES,
        What::Mapping => pe::What::WHAT_MAPPING,
        What::Content => pe::What::WHAT_CONTENT,
        What::GitTreeRecord => pe::What::WHAT_GIT_TREE_RECORD,
    })
}

/// What a derived value is of, from the wire.
fn what(what: buffa::EnumValue<pe::What>) -> Read<What> {
    match what {
        buffa::EnumValue::Known(pe::What::WHAT_CHANGESET) => Ok(What::Changeset),
        buffa::EnumValue::Known(pe::What::WHAT_TREE) => Ok(What::Tree),
        buffa::EnumValue::Known(pe::What::WHAT_FILE_CHANGES) => Ok(What::FileChanges),
        buffa::EnumValue::Known(pe::What::WHAT_MAPPING) => Ok(What::Mapping),
        buffa::EnumValue::Known(pe::What::WHAT_CONTENT) => Ok(What::Content),
        buffa::EnumValue::Known(pe::What::WHAT_GIT_TREE_RECORD) => Ok(What::GitTreeRecord),
        buffa::EnumValue::Known(pe::What::WHAT_UNSPECIFIED) => Err(Bad::missing("what")),
        buffa::EnumValue::Unknown(value) => Err(Bad::new("what", format!("unknown value {value}"))),
    }
}

/// A failure to derive a value, for the wire.
fn derive_error_message(error: &DeriveError) -> Option<pe::DeriveError> {
    use pe::derive_error::Error as E;
    let error = match error {
        DeriveError::Store(error) => E::Store(Box::new(store_error_message(error)?)),
        DeriveError::Missing { what, id } => E::Missing(Box::new(pe::Missing {
            what: what_message(*what),
            id: hash_bytes(*id),
            ..Default::default()
        })),
        DeriveError::MissingNamed { id, needed_by } => {
            E::MissingNamed(Box::new(pe::MissingNamed {
                id: id_bytes(*id),
                needed_by: id_bytes(*needed_by),
                ..Default::default()
            }))
        }
        DeriveError::Damaged { what, id, cause } => E::Damaged(Box::new(pe::DerivedDamaged {
            what: what_message(*what),
            id: hash_bytes(*id),
            cause: cause.to_string(),
            ..Default::default()
        })),
        DeriveError::Refused(refusal) => E::Refused(Box::new(tree_refusal_message(refusal))),
        DeriveError::Conflict {
            name,
            version,
            changeset,
            stored,
            derived,
        } => E::Conflict(Box::new(pe::DeriveConflict {
            name: (*name).to_owned(),
            version: *version,
            changeset: id_bytes(*changeset),
            stored: stored.clone(),
            derived: derived.clone(),
            ..Default::default()
        })),
        _ => return None,
    };
    Some(pe::DeriveError {
        error: Some(error),
        ..Default::default()
    })
}

/// A failure to derive a value, from the wire.
fn derive_error(message: &pe::DeriveError) -> Read<DeriveError> {
    use pe::derive_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Store(error) => DeriveError::Store(store_error(error)?),
        E::Missing(missing) => DeriveError::Missing {
            what: what(missing.what)?,
            id: hash(&missing.id, "id")?,
        },
        E::MissingNamed(missing) => DeriveError::MissingNamed {
            id: id(&missing.id, "id")?,
            needed_by: id(&missing.needed_by, "needed_by")?,
        },
        E::Damaged(damaged) => DeriveError::Damaged {
            what: what(damaged.what)?,
            id: hash(&damaged.id, "id")?,
            cause: Arc::new(RemoteCause(damaged.cause.clone())),
        },
        E::Refused(refusal) => DeriveError::Refused(tree_refusal(refusal)?),
        E::Conflict(conflict) => DeriveError::Conflict {
            name: intern(&conflict.name),
            version: conflict.version,
            changeset: id(&conflict.changeset, "changeset")?,
            stored: conflict.stored.clone(),
            derived: conflict.derived.clone(),
        },
    })
}

/// An error of the records of a content, for the wire.
fn content_error_message(error: &ContentError) -> Option<pe::ContentError> {
    use pe::content_error::Error as E;
    let error = match error {
        ContentError::Store(error) => E::Store(Box::new(store_error_message(error)?)),
        ContentError::Record(error) => E::Record(Box::new(record_error_message(error))),
        ContentError::WrongInfo {
            content,
            stored,
            actual,
        } => E::WrongInfo(Box::new(pe::WrongInfo {
            content: id_bytes(*content),
            stored: some(wire::content_info_message(stored)),
            actual: some(wire::content_info_message(actual)),
            ..Default::default()
        })),
        ContentError::WrongBytes { content, found } => E::WrongBytes(Box::new(pe::WrongBytes {
            content: id_bytes(*content),
            found: id_bytes(*found),
            ..Default::default()
        })),
        ContentError::GitCollision {
            blob,
            holder,
            content,
        } => E::GitCollision(Box::new(pe::GitCollision {
            blob: blob.as_bytes().to_vec(),
            holder: id_bytes(*holder),
            content: id_bytes(*content),
            ..Default::default()
        })),
        _ => return None,
    };
    Some(pe::ContentError {
        error: Some(error),
        ..Default::default()
    })
}

/// An error of the records of a content, from the wire.
fn content_error(message: &pe::ContentError) -> Read<ContentError> {
    use pe::content_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Store(error) => ContentError::Store(store_error(error)?),
        E::Record(error) => ContentError::Record(record_error(error)?),
        E::WrongInfo(wrong) => ContentError::WrongInfo {
            content: id(&wrong.content, "content")?,
            stored: wire::content_info(field(&wrong.stored, "stored")?)?,
            actual: wire::content_info(field(&wrong.actual, "actual")?)?,
        },
        E::WrongBytes(wrong) => ContentError::WrongBytes {
            content: id(&wrong.content, "content")?,
            found: id(&wrong.found, "found")?,
        },
        E::GitCollision(collision) => ContentError::GitCollision {
            blob: wire::oid(&collision.blob, "blob")?,
            holder: id(&collision.holder, "holder")?,
            content: id(&collision.content, "content")?,
        },
    })
}

/// A record of a content that does not read, for the wire.
fn record_error_message(error: &RecordError) -> pe::RecordError {
    use pe::record_problem::Problem as P;
    let problem = match error.problem {
        RecordProblem::Cbor(error) => P::Cbor(buffa::EnumValue::Known(cbor_message(error))),
        RecordProblem::NotAMap => P::NotAMap(empty()),
        RecordProblem::UnknownField(key) => P::UnknownField(key),
        RecordProblem::MissingField(key) => P::MissingField(key),
        RecordProblem::Malformed(key) => P::Malformed(key),
        RecordProblem::WrongLength(len) => P::WrongLength(count(len)),
    };
    pe::RecordError {
        key: error.key.clone(),
        problem: some(pe::RecordProblem {
            problem: Some(problem),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A record of a content that does not read, from the wire.
fn record_error(message: &pe::RecordError) -> Read<RecordError> {
    use pe::record_problem::Problem as P;
    let problem = field(&message.problem, "problem")?;
    let problem = match case(problem.problem.as_ref(), "problem")? {
        P::Cbor(error) => RecordProblem::Cbor(cbor(*error)?),
        P::NotAMap(_) => RecordProblem::NotAMap,
        P::UnknownField(key) => RecordProblem::UnknownField(*key),
        P::MissingField(key) => RecordProblem::MissingField(*key),
        P::Malformed(key) => RecordProblem::Malformed(*key),
        P::WrongLength(len) => RecordProblem::WrongLength(size(*len)),
    };
    Ok(RecordError {
        key: message.key.clone(),
        problem,
    })
}

/// A failure to compare two trees, for the wire.
fn diff_error_message(error: &DiffError<Infallible>) -> pe::DiffError {
    use pe::diff_error::Error as E;
    let error = match error {
        DiffError::Fetch(never) => match *never {},
        DiffError::Read { side, error } => E::Read(Box::new(pe::SideRead {
            side: buffa::EnumValue::Known(match side {
                Side::Before => pe::Side::SIDE_BEFORE,
                Side::After => pe::Side::SIDE_AFTER,
            }),
            error: some(read_error_message(error)),
            ..Default::default()
        })),
        DiffError::Path(error) => E::Path(Box::new(path_error_message(error))),
    };
    pe::DiffError {
        error: Some(error),
        ..Default::default()
    }
}

/// A failure to compare two trees, from the wire.
fn diff_error(message: &pe::DiffError) -> Read<DiffError<Infallible>> {
    use pe::diff_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Read(read) => DiffError::Read {
            side: match read.side {
                buffa::EnumValue::Known(pe::Side::SIDE_BEFORE) => Side::Before,
                buffa::EnumValue::Known(pe::Side::SIDE_AFTER) => Side::After,
                buffa::EnumValue::Known(pe::Side::SIDE_UNSPECIFIED) => {
                    return Err(Bad::missing("side"));
                }
                buffa::EnumValue::Unknown(value) => {
                    return Err(Bad::new("side", format!("unknown value {value}")));
                }
            },
            error: read_error(field(&read.error, "error")?)?,
        },
        E::Path(error) => DiffError::Path(path_error(error)?),
    })
}

// ---------------------------------------------------------------------------------------
// Objects and their sharded maps.

/// A failure to read a sharded map, for the wire.
fn read_error_message(error: &ReadError) -> pe::ReadError {
    use pe::read_error::Error as E;
    let error = match error {
        ReadError::Missing(hash) => E::Missing(hash_bytes(*hash)),
        ReadError::WrongHash(hash) => E::WrongHash(hash_bytes(*hash)),
        ReadError::Object { hash, error } => E::Object(Box::new(pe::ObjectDamage {
            hash: hash_bytes(*hash),
            error: some(object_error_message(error)),
            ..Default::default()
        })),
        ReadError::Layout { hash, error } => E::Layout(Box::new(pe::LayoutDamage {
            hash: hash_bytes(*hash),
            error: some(layout_error_message(*error)),
            ..Default::default()
        })),
        ReadError::Rebuild(error) => E::Rebuild(Box::new(build_error_message(error))),
    };
    pe::ReadError {
        error: Some(error),
        ..Default::default()
    }
}

/// A failure to read a sharded map, from the wire.
fn read_error(message: &pe::ReadError) -> Read<ReadError> {
    use pe::read_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Missing(at) => ReadError::Missing(hash(at, "missing")?),
        E::WrongHash(at) => ReadError::WrongHash(hash(at, "wrong_hash")?),
        E::Object(damage) => ReadError::Object {
            hash: hash(&damage.hash, "hash")?,
            error: object_error(field(&damage.error, "error")?)?,
        },
        E::Layout(damage) => ReadError::Layout {
            hash: hash(&damage.hash, "hash")?,
            error: layout_error(field(&damage.error, "error")?)?,
        },
        E::Rebuild(error) => ReadError::Rebuild(build_error(error)?),
    })
}

/// A shard out of the layout of its map, for the wire.
fn layout_error_message(error: LayoutError) -> pe::LayoutError {
    use pe::layout_error::Problem as P;
    let problem = match error {
        LayoutError::Level { expected, found } => P::Level(Box::new(pe::LevelMismatch {
            expected: u32::from(expected),
            found: u32::from(found),
            ..Default::default()
        })),
        LayoutError::FirstKey => P::FirstKey(empty()),
        LayoutError::Totals => P::Totals(empty()),
        LayoutError::NotClosed => P::NotClosed(empty()),
        LayoutError::OutOfOrder => P::OutOfOrder(empty()),
        LayoutError::Flat => P::Flat(empty()),
        LayoutError::TooFewPointers => P::TooFewPointers(empty()),
        LayoutError::Rebuilt => P::Rebuilt(empty()),
    };
    pe::LayoutError {
        problem: Some(problem),
        ..Default::default()
    }
}

/// A shard out of the layout of its map, from the wire.
fn layout_error(message: &pe::LayoutError) -> Read<LayoutError> {
    use pe::layout_error::Problem as P;
    Ok(match case(message.problem.as_ref(), "problem")? {
        P::Level(level) => LayoutError::Level {
            expected: byte(level.expected, "expected")?,
            found: byte(level.found, "found")?,
        },
        P::FirstKey(_) => LayoutError::FirstKey,
        P::Totals(_) => LayoutError::Totals,
        P::NotClosed(_) => LayoutError::NotClosed,
        P::OutOfOrder(_) => LayoutError::OutOfOrder,
        P::Flat(_) => LayoutError::Flat,
        P::TooFewPointers(_) => LayoutError::TooFewPointers,
        P::Rebuilt(_) => LayoutError::Rebuilt,
    })
}

/// A failure to build a sharded map, for the wire.
fn build_error_message(error: &BuildError) -> pe::BuildError {
    use pe::build_error::Error as E;
    let error = match error {
        BuildError::OutOfOrder { previous, key } => E::OutOfOrder(Box::new(pe::OutOfOrder {
            previous: previous.clone(),
            key: key.clone(),
            ..Default::default()
        })),
        BuildError::Item(error) => E::Item(Box::new(shard_error_message(error))),
        BuildError::TooDeep => E::TooDeep(empty()),
        BuildError::Changeset(error) => E::Changeset(Box::new(changeset_error_message(error))),
    };
    pe::BuildError {
        error: Some(error),
        ..Default::default()
    }
}

/// A failure to build a sharded map, from the wire.
fn build_error(message: &pe::BuildError) -> Read<BuildError> {
    use pe::build_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::OutOfOrder(out) => BuildError::OutOfOrder {
            previous: out.previous.clone(),
            key: out.key.clone(),
        },
        E::Item(error) => BuildError::Item(shard_error(error)?),
        E::TooDeep(_) => BuildError::TooDeep,
        E::Changeset(error) => BuildError::Changeset(changeset_error(error)?),
    })
}

/// A field of an object at fault, for the wire.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the generated variants that carry it hold it boxed"
)]
fn field_error(what: &str, key: u64) -> Box<pe::FieldError> {
    Box::new(pe::FieldError {
        what: what.to_owned(),
        key,
        ..Default::default()
    })
}

/// An object that does not decode, for the wire.
fn object_error_message(error: &ObjectError) -> pe::ObjectError {
    use pe::object_error::Error as E;
    let error = match error {
        ObjectError::Truncated => E::Truncated(empty()),
        ObjectError::WrongType { expected, found } => E::WrongType(Box::new(pe::WrongTag {
            expected: ty_message(*expected),
            found: u32::from(*found),
            ..Default::default()
        })),
        ObjectError::UnknownVersion(version) => E::UnknownVersion(u32::from(*version)),
        ObjectError::Cbor(error) => E::Cbor(buffa::EnumValue::Known(cbor_message(*error))),
        ObjectError::MissingField { what, key } => E::MissingField(field_error(what, *key)),
        ObjectError::UnknownField { what, key } => E::UnknownField(field_error(what, *key)),
        ObjectError::Malformed(what) => E::Malformed((*what).to_owned()),
        ObjectError::Path(error) => E::Path(Box::new(path_error_message(error))),
        ObjectError::NotCanonical => E::NotCanonical(empty()),
        ObjectError::Changeset(error) => E::Changeset(Box::new(changeset_error_message(error))),
        ObjectError::Shard(error) => E::Shard(Box::new(shard_error_message(error))),
    };
    pe::ObjectError {
        error: Some(error),
        ..Default::default()
    }
}

/// An object that does not decode, from the wire.
fn object_error(message: &pe::ObjectError) -> Read<ObjectError> {
    use pe::object_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Truncated(_) => ObjectError::Truncated,
        E::WrongType(wrong) => ObjectError::WrongType {
            expected: ty(wrong.expected)?,
            found: byte(wrong.found, "found")?,
        },
        E::UnknownVersion(version) => ObjectError::UnknownVersion(byte(*version, "version")?),
        E::Cbor(error) => ObjectError::Cbor(cbor(*error)?),
        E::MissingField(at) => ObjectError::MissingField {
            what: intern(&at.what),
            key: at.key,
        },
        E::UnknownField(at) => ObjectError::UnknownField {
            what: intern(&at.what),
            key: at.key,
        },
        E::Malformed(what) => ObjectError::Malformed(intern(what)),
        E::Path(error) => ObjectError::Path(path_error(error)?),
        E::NotCanonical(_) => ObjectError::NotCanonical,
        E::Changeset(error) => ObjectError::Changeset(changeset_error(error)?),
        E::Shard(error) => ObjectError::Shard(shard_error(error)?),
    })
}

/// A path that is not one, for the wire.
fn path_error_message(error: &PathError) -> pe::PathError {
    use pe::path_error::Error as E;
    let error = match *error {
        PathError::Empty => E::Empty(empty()),
        PathError::TooLong { len } => E::TooLong(count(len)),
        PathError::EmptyName { position } => E::EmptyName(count(position)),
        PathError::DotName { position } => E::DotName(count(position)),
        PathError::Nul { position } => E::Nul(count(position)),
        PathError::Slash { position } => E::Slash(count(position)),
        PathError::NameTooLong { position, len } => E::NameTooLong(Box::new(pe::NameTooLong {
            position: count(position),
            len: count(len),
            ..Default::default()
        })),
    };
    pe::PathError {
        error: Some(error),
        ..Default::default()
    }
}

/// A path that is not one, from the wire.
fn path_error(message: &pe::PathError) -> Read<PathError> {
    use pe::path_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Empty(_) => PathError::Empty,
        E::TooLong(len) => PathError::TooLong { len: size(*len) },
        E::EmptyName(position) => PathError::EmptyName {
            position: size(*position),
        },
        E::DotName(position) => PathError::DotName {
            position: size(*position),
        },
        E::Nul(position) => PathError::Nul {
            position: size(*position),
        },
        E::Slash(position) => PathError::Slash {
            position: size(*position),
        },
        E::NameTooLong(too) => PathError::NameTooLong {
            position: size(too.position),
            len: size(too.len),
        },
    })
}

/// A changeset that breaks a rule of changesets, for the wire.
fn changeset_error_message(error: &ChangesetError) -> pe::ChangesetError {
    use pe::changeset_error::Error as E;
    let error = match error {
        ChangesetError::DuplicateParent(parent) => E::DuplicateParent(id_bytes(*parent)),
        ChangesetError::PathConflict { path, descendant } => {
            E::PathConflict(path_pair(path, descendant))
        }
        ChangesetError::CopyFromNotParent { path } => {
            E::CopyFromNotParent(path.as_str().to_owned())
        }
        ChangesetError::InlineAndSharded => E::InlineAndSharded(empty()),
        ChangesetError::InlineTooLarge { size: n } => E::InlineTooLarge(count(*n)),
    };
    pe::ChangesetError {
        error: Some(error),
        ..Default::default()
    }
}

/// A changeset that breaks a rule of changesets, from the wire.
fn changeset_error(message: &pe::ChangesetError) -> Read<ChangesetError> {
    use pe::changeset_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::DuplicateParent(parent) => ChangesetError::DuplicateParent(id(parent, "parent")?),
        E::PathConflict(pair) => ChangesetError::PathConflict {
            path: path(&pair.path)?,
            descendant: wire::path(&pair.other, "descendant")?,
        },
        E::CopyFromNotParent(at) => ChangesetError::CopyFromNotParent { path: path(at)? },
        E::InlineAndSharded(_) => ChangesetError::InlineAndSharded,
        E::InlineTooLarge(n) => ChangesetError::InlineTooLarge { size: size(*n) },
    })
}

/// A shard that breaks a rule of shards, for the wire.
fn shard_error_message(error: &ShardError) -> pe::ShardError {
    use pe::shard_error::Error as E;
    let error = match *error {
        ShardError::Level(level) => E::Level(level),
        ShardError::PointerAtLevelZero => E::PointerAtLevelZero(empty()),
        ShardError::EntryAboveLevelZero => E::EntryAboveLevelZero(empty()),
        ShardError::ZeroCount => E::ZeroCount(empty()),
        ShardError::Empty => E::Empty(empty()),
        ShardError::TooFewPointers => E::TooFewPointers(empty()),
        ShardError::TooLarge { size: n } => E::TooLarge(count(n)),
        ShardError::TooSmall { size: n } => E::TooSmall(n),
        ShardError::EarlyCut { index } => E::EarlyCut(count(index)),
        ShardError::ItemTooLarge { size: n } => E::ItemTooLarge(count(n)),
        ShardError::KeyTooLong { len } => E::KeyTooLong(count(len)),
    };
    pe::ShardError {
        error: Some(error),
        ..Default::default()
    }
}

/// A shard that breaks a rule of shards, from the wire.
fn shard_error(message: &pe::ShardError) -> Read<ShardError> {
    use pe::shard_error::Error as E;
    Ok(match case(message.error.as_ref(), "error")? {
        E::Level(level) => ShardError::Level(*level),
        E::PointerAtLevelZero(_) => ShardError::PointerAtLevelZero,
        E::EntryAboveLevelZero(_) => ShardError::EntryAboveLevelZero,
        E::ZeroCount(_) => ShardError::ZeroCount,
        E::Empty(_) => ShardError::Empty,
        E::TooFewPointers(_) => ShardError::TooFewPointers,
        E::TooLarge(n) => ShardError::TooLarge { size: size(*n) },
        E::TooSmall(n) => ShardError::TooSmall { size: *n },
        E::EarlyCut(index) => ShardError::EarlyCut {
            index: size(*index),
        },
        E::ItemTooLarge(n) => ShardError::ItemTooLarge { size: size(*n) },
        E::KeyTooLong(len) => ShardError::KeyTooLong { len: size(*len) },
    })
}
