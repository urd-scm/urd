//! The values of a repository's interface as the messages of `urd-proto`, and back.
//!
//! Writing a value is total. Reading one checks it as the interface's own types check it:
//! an id has the length of an id, a name is a name, a path is a path, an enumeration has a
//! value this version knows, an object decodes from its canonical bytes and has the id it
//! is given with. What fails a check is a [`Bad`]: on a server, a request it refuses; on a
//! client, an answer that does not read.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use urd_derive::{KeptDamage, KeptKey, KeptProblem};
use urd_engine::state::{Cause, Move, decode_tag, encode_tag};
use urd_engine::{
    Approvals, ApproveBy, Approver, AttestationKind, ChangesPage, ContentInfo, Counting, FilesPage,
    Found, FoundMapped, HistoryPage, HistoryRange, Listing, LogEntry, LogPage, Moves, NoGitTree,
    Oid, Ref, RefName, RefRules, RefsPage, SourceId, SourceIdPrefix, SourceName, Tag,
    TagChangesetsPage, TagsPage, Tested, Workspace, WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_engine::{Base, CommitFiles, Contents, Edit, Graft, MergedFile, Revert, Settled, Step};
use urd_proto::v1 as pb;
use urd_proto::v1::__buffa::view;
use urd_types::Hash;
use urd_types::agent::{Agent, AgentError, AgentId, AgentProgram, Model, ModelPattern};
use urd_types::changeset::{Changeset, FileChange, FileKind, Person};
use urd_types::id::{ChangesetId, Id, IdPrefix, Kind};
use urd_types::object::{Object, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change;
use urd_types::tree::{Entry, File, Leaf, Rollup};

/// A value read from the wire that is not one: which, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bad {
    /// The field, or the value, at fault.
    pub(crate) what: &'static str,
    /// What is wrong with it.
    pub(crate) why: String,
}

impl Bad {
    /// The value `what` is wrong, for the reason `why`.
    pub(crate) fn new(what: &'static str, why: impl fmt::Display) -> Self {
        Self {
            what,
            why: why.to_string(),
        }
    }

    /// The value `what` is missing.
    pub(crate) fn missing(what: &'static str) -> Self {
        Self::new(what, "missing")
    }
}

impl fmt::Display for Bad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.what, self.why)
    }
}

/// What reading a value from the wire gives.
pub(crate) type Read<T> = Result<T, Bad>;

// ---------------------------------------------------------------------------------------
// Numbers.

/// A count or a limit of the interface, from the wire. A larger one than a `usize` holds is
/// the largest: every limit is cut to a bound far below it.
pub(crate) fn size(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// A count or a limit of the interface, for the wire.
pub(crate) fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------------------
// Ids.

/// The hash whose bytes are `bytes`.
pub(crate) fn hash(bytes: &[u8], what: &'static str) -> Read<Hash> {
    let array: [u8; Hash::LEN] = bytes.try_into().map_err(|_| {
        Bad::new(
            what,
            format!("{} bytes, where an id has {}", bytes.len(), Hash::LEN),
        )
    })?;
    Ok(Hash::from_bytes(array))
}

/// The id whose bytes are `bytes`.
pub(crate) fn id<K: Kind>(bytes: &[u8], what: &'static str) -> Read<Id<K>> {
    hash(bytes, what).map(Id::from_hash)
}

/// The ids whose bytes are `list`, in their order.
pub(crate) fn ids<K: Kind>(list: &[Vec<u8>], what: &'static str) -> Read<Vec<Id<K>>> {
    list.iter().map(|bytes| id(bytes, what)).collect()
}

/// The id whose bytes are `bytes`, if any.
pub(crate) fn maybe_id<K: Kind>(bytes: Option<&[u8]>, what: &'static str) -> Read<Option<Id<K>>> {
    bytes.map(|bytes| id(bytes, what)).transpose()
}

/// The bytes of `hash`.
pub(crate) fn hash_bytes(hash: Hash) -> Vec<u8> {
    hash.as_bytes().to_vec()
}

/// The bytes of `id`.
pub(crate) fn id_bytes<K: Kind>(id: Id<K>) -> Vec<u8> {
    hash_bytes(id.hash())
}

/// The bytes of each of `ids`, in their order.
pub(crate) fn ids_bytes<K: Kind>(ids: &[Id<K>]) -> Vec<Vec<u8>> {
    ids.iter().map(|&id| id_bytes(id)).collect()
}

/// The git id whose bytes are `bytes`.
pub(crate) fn oid(bytes: &[u8], what: &'static str) -> Read<Oid> {
    let array = bytes.try_into().map_err(|_| {
        Bad::new(
            what,
            format!("{} bytes, where a git id has 20", bytes.len()),
        )
    })?;
    Ok(Oid::from_sha1(array))
}

/// An id or none, for the wire.
pub(crate) fn maybe_id_message<K: Kind>(id: Option<Id<K>>) -> pb::MaybeId {
    pb::MaybeId {
        id: id.map(id_bytes),
        ..Default::default()
    }
}

/// An id or none, from the wire.
pub(crate) fn maybe_id_from<K: Kind>(
    message: &pb::MaybeId,
    what: &'static str,
) -> Read<Option<Id<K>>> {
    maybe_id(message.id.as_deref(), what)
}

// ---------------------------------------------------------------------------------------
// Names, paths and prefixes.

/// The name of a workspace.
pub(crate) fn workspace_name(text: &str) -> Read<WorkspaceName> {
    WorkspaceName::new(text).map_err(|error| Bad::new("workspace", error))
}

/// The name of a ref or a tag.
pub(crate) fn ref_name(text: &str, what: &'static str) -> Read<RefName> {
    RefName::new(text).map_err(|error| Bad::new(what, error))
}

/// The name of a ref or a tag, if any.
pub(crate) fn maybe_ref_name(text: Option<&str>, what: &'static str) -> Read<Option<RefName>> {
    text.map(|text| ref_name(text, what)).transpose()
}

/// The id of a region.
pub(crate) fn region(text: &str) -> Read<urd_store::RegionId> {
    urd_store::RegionId::new(text).map_err(|error| Bad::new("region", error))
}

/// The namespace a call names with `region`: the public one for `None`.
pub(crate) fn namespace(text: Option<&str>) -> Read<urd_store::Namespace> {
    text.map(region).transpose().map(urd_store::Namespace::of)
}

/// What a call sends as the region of the namespace `ns`: nothing for the public one.
pub(crate) fn region_of(ns: &urd_store::Namespace) -> Option<String> {
    ns.region().map(|region| region.as_str().to_owned())
}

/// The name of a source.
pub(crate) fn source_name(text: &str) -> Read<SourceName> {
    SourceName::new(text).map_err(|error| Bad::new("source", error))
}

/// An id a source gave.
pub(crate) fn source_id(bytes: &[u8], what: &'static str) -> Read<SourceId> {
    SourceId::new(bytes).map_err(|error| Bad::new(what, error))
}

/// A path of a tree.
pub(crate) fn path(text: &str, what: &'static str) -> Read<RepoPath> {
    RepoPath::new(text).map_err(|error| Bad::new(what, error))
}

/// A path of a tree, if any.
pub(crate) fn maybe_path(text: Option<&str>, what: &'static str) -> Read<Option<RepoPath>> {
    text.map(|text| path(text, what)).transpose()
}

/// A name of a directory's entry.
pub(crate) fn name(text: &str, what: &'static str) -> Read<Name> {
    Name::new(text).map_err(|error| Bad::new(what, error))
}

/// A name of a directory's entry, if any.
pub(crate) fn maybe_name(text: Option<&str>, what: &'static str) -> Read<Option<Name>> {
    text.map(|text| name(text, what)).transpose()
}

/// The first digits of a changeset's id.
pub(crate) fn id_prefix(text: &str) -> Read<IdPrefix> {
    IdPrefix::from_str(text).map_err(|error| Bad::new("prefix", error))
}

/// The first digits of an id a source gave.
pub(crate) fn source_id_prefix(text: &str) -> Read<SourceIdPrefix> {
    SourceIdPrefix::from_str(text).map_err(|error| Bad::new("prefix", error))
}

// ---------------------------------------------------------------------------------------
// Objects: their canonical bytes.

/// The changeset whose bytes are `bytes`, which must be its canonical encoding, and whose
/// id must be `id`, if one is given: so a changeset can't change in transit.
pub(crate) fn changeset(bytes: &[u8], id: Option<ChangesetId>) -> Read<Changeset> {
    if let Some(id) = id
        && changeset_id(bytes) != id
    {
        return Err(Bad::new(
            "changeset",
            format!("its bytes are not those of {id}"),
        ));
    }
    Changeset::from_bytes(bytes).map_err(|error| Bad::new("changeset", error))
}

/// The id of the changeset whose bytes are `bytes`, as a repository names it.
pub(crate) fn changeset_id(bytes: &[u8]) -> ChangesetId {
    ChangesetId::from_hash(ObjectType::Changeset.hash(bytes))
}

/// The bytes of a tag, as a repository keeps it.
pub(crate) fn tag_bytes(tag: &Tag) -> Vec<u8> {
    encode_tag(tag)
}

/// The tag `name` whose bytes are `bytes`, as a repository keeps it: decoded as strictly as
/// the repository decodes it.
pub(crate) fn tag(name: &str, bytes: &[u8]) -> Read<Tag> {
    decode_tag(name.as_bytes(), bytes).map_err(|error| Bad::new("tag", error))
}

// ---------------------------------------------------------------------------------------
// Workspaces and refs.

/// A workspace, for the wire.
pub(crate) fn workspace_message(workspace: &Workspace) -> pb::Workspace {
    pb::Workspace {
        head: workspace.head.map(id_bytes),
        version: workspace.version,
        ..Default::default()
    }
}

/// A workspace, from the wire.
pub(crate) fn workspace(message: &pb::Workspace) -> Read<Workspace> {
    Ok(Workspace {
        head: maybe_id(message.head.as_deref(), "head")?,
        version: message.version,
    })
}

/// A workspace with its owner, its base, its times and its ref, for the wire.
pub(crate) fn workspace_info_message(info: &WorkspaceInfo) -> pb::WorkspaceInfo {
    pb::WorkspaceInfo {
        head: info.head.map(id_bytes),
        version: info.version,
        owner: info.owner.clone(),
        base: info.base.map(id_bytes),
        made: info.made,
        moved: info.moved,
        onto: info.onto.as_ref().map(|onto| onto.as_str().to_owned()),
        bubble: info.bubble.map(|bubble| bubble.as_bytes().to_vec()),
        expires: info.expires,
        bytes: info.bytes,
        ..Default::default()
    }
}

/// The bubble whose bytes are `bytes`, if any.
fn maybe_bubble(bytes: Option<&[u8]>) -> Read<Option<urd_store::BubbleId>> {
    bytes
        .map(|bytes| {
            let array: [u8; urd_store::BubbleId::LEN] = bytes.try_into().map_err(|_| {
                Bad::new(
                    "bubble",
                    format!(
                        "{} bytes, where a bubble has {}",
                        bytes.len(),
                        urd_store::BubbleId::LEN
                    ),
                )
            })?;
            Ok(urd_store::BubbleId::from_bytes(array))
        })
        .transpose()
}

/// A workspace with its owner, its base, its times and its ref, from the wire.
pub(crate) fn workspace_info(message: &pb::WorkspaceInfo) -> Read<WorkspaceInfo> {
    Ok(WorkspaceInfo {
        head: maybe_id(message.head.as_deref(), "head")?,
        version: message.version,
        owner: message.owner.clone(),
        base: maybe_id(message.base.as_deref(), "base")?,
        made: message.made,
        moved: message.moved,
        onto: maybe_ref_name(message.onto.as_deref(), "onto")?,
        bubble: maybe_bubble(message.bubble.as_deref())?,
        expires: message.expires,
        bytes: message.bytes,
    })
}

/// A page of workspaces, for the wire.
pub(crate) fn workspaces_message(page: &WorkspacesPage) -> pb::WorkspacesResponse {
    pb::WorkspacesResponse {
        workspaces: page
            .workspaces
            .iter()
            .map(|(name, info)| pb::NamedWorkspace {
                name: name.as_str().to_owned(),
                workspace: buffa::MessageField::some(workspace_info_message(info)),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of workspaces, from the wire.
pub(crate) fn workspaces(message: &pb::WorkspacesResponse) -> Read<WorkspacesPage> {
    let workspaces = message
        .workspaces
        .iter()
        .map(|named| {
            let info = named
                .workspace
                .as_option()
                .ok_or_else(|| Bad::missing("workspace"))?;
            Ok((workspace_name(&named.name)?, workspace_info(info)?))
        })
        .collect::<Read<_>>()?;
    Ok(WorkspacesPage {
        workspaces,
        more: message.more,
    })
}

/// One entry of the log of a workspace, for the wire.
pub(crate) fn log_entry_message(entry: &LogEntry) -> pb::WorkspaceMove {
    let moved = &entry.moved;
    let (cause, restored) = match moved.cause {
        Cause::Made => (pb::Cause::CAUSE_MADE, None),
        Cause::Created => (pb::Cause::CAUSE_CREATED, None),
        Cause::Restored { version } => (pb::Cause::CAUSE_RESTORED, Some(version)),
        Cause::Deleted => (pb::Cause::CAUSE_DELETED, None),
        Cause::Landed => (pb::Cause::CAUSE_LANDED, None),
        Cause::Amended => (pb::Cause::CAUSE_AMENDED, None),
        Cause::Undone { version } => (pb::Cause::CAUSE_UNDONE, Some(version)),
        Cause::Synced => (pb::Cause::CAUSE_SYNCED, None),
        Cause::Retargeted => (pb::Cause::CAUSE_RETARGETED, None),
    };
    pb::WorkspaceMove {
        version: entry.version,
        before: moved.before.map(id_bytes),
        after: moved.after.map(id_bytes),
        millis: moved.millis,
        cause: buffa::EnumValue::Known(cause),
        by: moved.by.clone(),
        previous: moved.previous,
        restored,
        ..Default::default()
    }
}

/// One entry of the log of a workspace, from the wire.
pub(crate) fn log_entry(message: &pb::WorkspaceMove) -> Read<LogEntry> {
    let cause = match (message.cause, message.restored) {
        (buffa::EnumValue::Known(pb::Cause::CAUSE_MADE), None) => Cause::Made,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_CREATED), None) => Cause::Created,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_RESTORED), Some(version)) => {
            Cause::Restored { version }
        }
        (buffa::EnumValue::Known(pb::Cause::CAUSE_DELETED), None) => Cause::Deleted,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_LANDED), None) => Cause::Landed,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_AMENDED), None) => Cause::Amended,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_SYNCED), None) => Cause::Synced,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_RETARGETED), None) => Cause::Retargeted,
        (buffa::EnumValue::Known(pb::Cause::CAUSE_UNDONE), Some(version)) => {
            Cause::Undone { version }
        }
        (buffa::EnumValue::Known(pb::Cause::CAUSE_UNSPECIFIED), _) => {
            return Err(Bad::missing("cause"));
        }
        (buffa::EnumValue::Unknown(value), _) => {
            return Err(Bad::new("cause", format!("unknown value {value}")));
        }
        (buffa::EnumValue::Known(_), _) => {
            return Err(Bad::new(
                "restored",
                "given with a cause other than a restore or an undo, or missing",
            ));
        }
    };
    Ok(LogEntry {
        version: message.version,
        moved: Move {
            before: maybe_id(message.before.as_deref(), "before")?,
            after: maybe_id(message.after.as_deref(), "after")?,
            millis: message.millis,
            cause,
            by: message.by.clone(),
            previous: message.previous,
        },
    })
}

/// A page of the log of a workspace, for the wire.
pub(crate) fn log_message(page: &LogPage) -> pb::WorkspaceLogResponse {
    pb::WorkspaceLogResponse {
        entries: page.entries.iter().map(log_entry_message).collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of the log of a workspace, from the wire.
pub(crate) fn log(message: &pb::WorkspaceLogResponse) -> Read<LogPage> {
    Ok(LogPage {
        entries: message.entries.iter().map(log_entry).collect::<Read<_>>()?,
        more: message.more,
    })
}

/// The rules of a ref, for the wire.
pub(crate) fn rules_message(rules: &RefRules) -> pb::RefRules {
    let approvals = rules.approvals.as_ref().map(|approvals| pb::ApprovalRule {
        count: approvals.count,
        kind: approvals.kind.as_str().to_owned(),
        paths: approvals
            .paths
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect(),
        approvers: approvals.approvers.clone(),
        refuse_self: approvals.refuse_self,
        by: approvals.by.iter().map(approve_by_message).collect(),
        counting: buffa::EnumValue::Known(match approvals.counting {
            Counting::PerIdentity => pb::Counting::COUNTING_PER_IDENTITY,
            Counting::PerPerson => pb::Counting::COUNTING_PER_PERSON,
        }),
        ..Default::default()
    });
    pb::RefRules {
        moves: buffa::EnumValue::Known(match rules.moves {
            Moves::Forward => pb::Moves::MOVES_FORWARD,
            Moves::Anywhere => pb::Moves::MOVES_ANYWHERE,
        }),
        tested: rules
            .tested
            .as_ref()
            .map(|tested| tested.kind.as_str().to_owned()),
        approvals: approvals.map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        strict: rules.strict,
        squash: rules.squash,
        tested_by: rules
            .tested
            .as_ref()
            .map_or_else(Vec::new, |tested| tested.by.clone()),
        ..Default::default()
    }
}

/// An entry of a rule of who approves, for the wire.
fn approve_by_message(entry: &ApproveBy) -> pb::ApproveBy {
    pb::ApproveBy {
        user: entry.user.clone(),
        approver: buffa::EnumValue::Known(match entry.approver {
            Approver::Either => pb::Approver::APPROVER_EITHER,
            Approver::Person => pb::Approver::APPROVER_PERSON,
            Approver::Agent => pb::Approver::APPROVER_AGENT,
        }),
        models: entry.models.iter().map(ToString::to_string).collect(),
        ..Default::default()
    }
}

/// An entry of a rule of who approves, from the wire: its models each a pattern; whether
/// the user is good, the repository checks.
fn approve_by(message: &pb::ApproveBy) -> Read<ApproveBy> {
    let approver = match message.approver {
        buffa::EnumValue::Known(pb::Approver::APPROVER_EITHER) => Approver::Either,
        buffa::EnumValue::Known(pb::Approver::APPROVER_PERSON) => Approver::Person,
        buffa::EnumValue::Known(pb::Approver::APPROVER_AGENT) => Approver::Agent,
        buffa::EnumValue::Unknown(value) => {
            return Err(Bad::new(
                "approvals.by.approver",
                format!("unknown value {value}"),
            ));
        }
    };
    Ok(ApproveBy {
        user: message.user.clone(),
        approver,
        models: message
            .models
            .iter()
            .map(|text| {
                ModelPattern::new(text).map_err(|error| Bad::new("approvals.by.models", error))
            })
            .collect::<Read<_>>()?,
    })
}

/// An agent, for the wire of the repository.
pub(crate) fn agent_message(agent: &Agent) -> pb::Agent {
    pb::Agent {
        model: agent.model.as_str().to_owned(),
        id: agent.id.as_ref().map(|id| id.as_str().to_owned()),
        program: agent
            .program
            .as_ref()
            .map(|program| program.as_str().to_owned()),
        ..Default::default()
    }
}

/// An agent, from its fields on the wire, the field `what`: its model exactly, its id and
/// its program each checked if given.
pub(crate) fn agent_of(
    model: &str,
    id: Option<&str>,
    program: Option<&str>,
    what: &'static str,
) -> Read<Agent> {
    let bad = |error: AgentError| Bad::new(what, error);
    Ok(Agent {
        model: Model::new(model).map_err(bad)?,
        id: id.map(AgentId::new).transpose().map_err(bad)?,
        program: program.map(AgentProgram::new).transpose().map_err(bad)?,
    })
}

/// The agent of the field `what`, from the wire of the repository: none if absent.
pub(crate) fn agent(message: Option<&pb::Agent>, what: &'static str) -> Read<Option<Agent>> {
    message
        .map(|agent| {
            agent_of(
                &agent.model,
                agent.id.as_deref(),
                agent.program.as_deref(),
                what,
            )
        })
        .transpose()
}

/// The rule of a tested tree of a ref, from the wire: the kind `kind`, if there is one, and
/// the users `by` whose attestations count. Users without a kind are refused; whether the
/// users are good, the repository checks.
pub(crate) fn tested_rule<S: AsRef<str>>(
    kind: Option<&str>,
    by: &[S],
) -> Read<Option<Box<Tested>>> {
    match kind {
        None if by.is_empty() => Ok(None),
        None => Err(Bad::new(
            "tested_by",
            "users without a rule of a tested tree",
        )),
        Some(text) => Ok(Some(Box::new(Tested {
            kind: AttestationKind::new(text)
                .map_err(|error| Bad::new("tested", error.to_string()))?,
            by: by.iter().map(|user| user.as_ref().to_owned()).collect(),
        }))),
    }
}

/// The rules of a ref, from the wire: absent, they are the default rules, as in the
/// encoding of protobuf; a rule of lands absent is off.
pub(crate) fn rules(message: Option<&pb::RefRules>) -> Read<RefRules> {
    let Some(message) = message else {
        return Ok(RefRules::default());
    };
    let moves = match message.moves {
        buffa::EnumValue::Known(pb::Moves::MOVES_FORWARD) => Moves::Forward,
        buffa::EnumValue::Known(pb::Moves::MOVES_ANYWHERE) => Moves::Anywhere,
        buffa::EnumValue::Unknown(value) => {
            return Err(Bad::new("moves", format!("unknown value {value}")));
        }
    };
    let kind = |text: &str, what| {
        AttestationKind::new(text).map_err(|error| Bad::new(what, error.to_string()))
    };
    let tested = tested_rule(message.tested.as_deref(), &message.tested_by)?;
    let approvals = match message.approvals.as_option() {
        None => None,
        Some(approvals) => Some(Box::new(Approvals {
            count: approvals.count,
            kind: kind(&approvals.kind, "approvals.kind")?,
            paths: approvals
                .paths
                .iter()
                .map(|text| path(text, "approvals.paths"))
                .collect::<Read<_>>()?,
            approvers: approvals.approvers.clone(),
            refuse_self: approvals.refuse_self,
            by: approvals.by.iter().map(approve_by).collect::<Read<_>>()?,
            counting: match approvals.counting {
                buffa::EnumValue::Known(pb::Counting::COUNTING_PER_IDENTITY) => {
                    Counting::PerIdentity
                }
                buffa::EnumValue::Known(pb::Counting::COUNTING_PER_PERSON) => Counting::PerPerson,
                buffa::EnumValue::Unknown(value) => {
                    return Err(Bad::new(
                        "approvals.counting",
                        format!("unknown value {value}"),
                    ));
                }
            },
        })),
    };
    Ok(RefRules {
        moves,
        tested,
        approvals,
        strict: message.strict,
        squash: message.squash,
    })
}

/// A ref, for the wire.
pub(crate) fn ref_message(reference: &Ref) -> pb::Ref {
    pb::Ref {
        head: id_bytes(reference.head),
        rules: buffa::MessageField::some(rules_message(&reference.rules)),
        version: reference.version,
        ..Default::default()
    }
}

/// A ref, from the wire.
pub(crate) fn reference(message: &pb::Ref) -> Read<Ref> {
    Ok(Ref {
        head: id(&message.head, "head")?,
        rules: rules(message.rules.as_option())?,
        version: message.version,
    })
}

/// A ref, if any, from the wire.
pub(crate) fn maybe_reference(message: Option<&pb::Ref>) -> Read<Option<Ref>> {
    message.map(reference).transpose()
}

/// A page of refs, for the wire.
pub(crate) fn refs_message(page: &RefsPage) -> pb::RefsResponse {
    pb::RefsResponse {
        refs: page
            .refs
            .iter()
            .map(|(name, reference)| pb::NamedRef {
                name: name.as_str().to_owned(),
                r#ref: buffa::MessageField::some(ref_message(reference)),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of refs, from the wire.
pub(crate) fn refs(message: &pb::RefsResponse) -> Read<RefsPage> {
    let refs = message
        .refs
        .iter()
        .map(|named| {
            Ok((
                ref_name(&named.name, "name")?,
                reference(named.r#ref.as_option().ok_or_else(|| Bad::missing("ref"))?)?,
            ))
        })
        .collect::<Read<_>>()?;
    Ok(RefsPage {
        refs,
        more: message.more,
    })
}

/// A page of tags, for the wire.
pub(crate) fn tags_message(page: &TagsPage) -> pb::TagsResponse {
    pb::TagsResponse {
        tags: page
            .tags
            .iter()
            .map(|(name, tag)| pb::NamedTag {
                name: name.as_str().to_owned(),
                tag: tag_bytes(tag),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of tags, from the wire.
pub(crate) fn tags(message: &pb::TagsResponse) -> Read<TagsPage> {
    let tags = message
        .tags
        .iter()
        .map(|named| {
            Ok((
                ref_name(&named.name, "name")?,
                tag(&named.name, &named.tag)?,
            ))
        })
        .collect::<Read<_>>()?;
    Ok(TagsPage {
        tags,
        more: message.more,
    })
}

/// A page of tags with their changesets, for the wire.
pub(crate) fn tag_changesets_message(page: &TagChangesetsPage) -> pb::TagChangesetsResponse {
    pb::TagChangesetsResponse {
        tags: page
            .tags
            .iter()
            .map(|(name, changeset)| pb::NamedChangeset {
                name: name.as_str().to_owned(),
                changeset: id_bytes(*changeset),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of tags with their changesets, from the wire.
pub(crate) fn tag_changesets(message: &pb::TagChangesetsResponse) -> Read<TagChangesetsPage> {
    let tags = message
        .tags
        .iter()
        .map(|named| {
            Ok((
                ref_name(&named.name, "name")?,
                id(&named.changeset, "changeset")?,
            ))
        })
        .collect::<Read<_>>()?;
    Ok(TagChangesetsPage {
        tags,
        more: message.more,
    })
}

// ---------------------------------------------------------------------------------------
// Contents.

/// The info of a content, for the wire.
pub(crate) fn content_info_message(info: &ContentInfo) -> pb::ContentInfo {
    pb::ContentInfo {
        size: info.size,
        git: info.git.map(|oid| oid.as_bytes().to_vec()),
        ..Default::default()
    }
}

/// The info of a content, from the wire.
pub(crate) fn content_info(message: &pb::ContentInfo) -> Read<ContentInfo> {
    Ok(ContentInfo {
        size: message.size,
        git: message
            .git
            .as_deref()
            .map(|bytes| oid(bytes, "git"))
            .transpose()?,
    })
}

// ---------------------------------------------------------------------------------------
// Trees.

/// The kind of a file, for the wire.
pub(crate) fn kind_message(kind: FileKind) -> buffa::EnumValue<pb::FileKind> {
    buffa::EnumValue::Known(match kind {
        FileKind::Regular => pb::FileKind::FILE_KIND_REGULAR,
        FileKind::Executable => pb::FileKind::FILE_KIND_EXECUTABLE,
        FileKind::Symlink => pb::FileKind::FILE_KIND_SYMLINK,
    })
}

/// The kind of a file, from the wire.
pub(crate) fn kind(value: buffa::EnumValue<pb::FileKind>) -> Read<FileKind> {
    match value {
        buffa::EnumValue::Known(pb::FileKind::FILE_KIND_REGULAR) => Ok(FileKind::Regular),
        buffa::EnumValue::Known(pb::FileKind::FILE_KIND_EXECUTABLE) => Ok(FileKind::Executable),
        buffa::EnumValue::Known(pb::FileKind::FILE_KIND_SYMLINK) => Ok(FileKind::Symlink),
        buffa::EnumValue::Unknown(value) => Err(Bad::new("kind", format!("unknown value {value}"))),
    }
}

/// A file of a tree, for the wire.
pub(crate) fn file_message(file: &File) -> pb::File {
    pb::File {
        content: id_bytes(file.content),
        size: file.size,
        kind: kind_message(file.kind),
        ..Default::default()
    }
}

/// A file of a tree, from the wire.
pub(crate) fn file(message: &pb::File) -> Read<File> {
    Ok(File {
        content: id(&message.content, "content")?,
        size: message.size,
        kind: kind(message.kind)?,
    })
}

/// A file of a tree, from a field of the wire that must be there.
fn required_file<P: buffa::ProtoBox<pb::File>>(
    field: &buffa::MessageField<pb::File, P>,
    what: &'static str,
) -> Read<File> {
    file(field.as_option().ok_or_else(|| Bad::missing(what))?)
}

/// An entry of a tree named `name`, for the wire.
pub(crate) fn entry_message(name: &str, entry: &Entry) -> pb::Entry {
    let (kind, id, size, rollup) = match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => {
            let kind = match kind {
                FileKind::Regular => pb::EntryKind::ENTRY_KIND_REGULAR,
                FileKind::Executable => pb::EntryKind::ENTRY_KIND_EXECUTABLE,
                FileKind::Symlink => pb::EntryKind::ENTRY_KIND_SYMLINK,
            };
            (kind, content.hash(), size, Rollup::default())
        }
        Entry::Dir { tree, rollup } => (
            pb::EntryKind::ENTRY_KIND_DIR,
            tree.hash(),
            rollup.bytes,
            rollup,
        ),
        Entry::Conflict { conflict } => (
            pb::EntryKind::ENTRY_KIND_CONFLICT,
            conflict.hash(),
            0,
            Rollup::default(),
        ),
    };
    pb::Entry {
        name: name.to_owned(),
        kind: buffa::EnumValue::Known(kind),
        id: id.as_bytes().to_vec(),
        size,
        files: rollup.files,
        dirs: rollup.dirs,
        ..Default::default()
    }
}

/// An entry of a tree, from the fields of the wire: its kind, its id, its size, and the
/// files and the directories inside it. A file has nothing inside it.
fn entry_fields(
    kind: buffa::EnumValue<pb::EntryKind>,
    id: &[u8],
    size: u64,
    files: u64,
    dirs: u64,
) -> Read<Entry> {
    let file = |kind| {
        if files != 0 || dirs != 0 {
            return Err(Bad::new(
                "entry",
                "a file with files or directories inside it",
            ));
        }
        Ok(Entry::File {
            content: self::id(id, "id")?,
            size,
            kind,
        })
    };
    match kind {
        buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_REGULAR) => file(FileKind::Regular),
        buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_EXECUTABLE) => file(FileKind::Executable),
        buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_SYMLINK) => file(FileKind::Symlink),
        buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_DIR) => Ok(Entry::Dir {
            tree: self::id(id, "id")?,
            rollup: Rollup {
                files,
                dirs,
                bytes: size,
            },
        }),
        buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_CONFLICT) => {
            if size != 0 || files != 0 || dirs != 0 {
                return Err(Bad::new(
                    "entry",
                    "a conflict with a size, or files or directories inside it",
                ));
            }
            Ok(Entry::Conflict {
                conflict: self::id(id, "id")?,
            })
        }
        buffa::EnumValue::Unknown(value) => Err(Bad::new("kind", format!("unknown value {value}"))),
    }
}

/// The entry at `path` of a tree, from the wire: its name must be the path's last.
pub(crate) fn entry(message: &pb::Entry, path: &RepoPath) -> Read<Entry> {
    if message.name != path.name() {
        return Err(Bad::new(
            "name",
            format!("{:?} for the path {path}", message.name),
        ));
    }
    entry_fields(
        message.kind,
        &message.id,
        message.size,
        message.files,
        message.dirs,
    )
}

/// A listing, for the wire.
pub(crate) fn listing_message(listing: &Listing) -> pb::Listing {
    pb::Listing {
        entries: listing
            .entries
            .iter()
            .map(|(name, entry)| entry_message(name.as_str(), entry))
            .collect(),
        more: listing.more,
        ..Default::default()
    }
}

/// A listing, from the wire as it arrived: a page of a directory may hold a thousand
/// entries, read here once, where a copy into owned messages first would read them twice.
pub(crate) fn listing(message: Option<&view::ListingView<'_>>) -> Read<Listing> {
    let message = message.ok_or_else(|| Bad::missing("listing"))?;
    let entries = message
        .entries
        .iter()
        .map(|entry| {
            Ok((
                name(entry.name, "name")?,
                entry_fields(entry.kind, entry.id, entry.size, entry.files, entry.dirs)?,
            ))
        })
        .collect::<Read<_>>()?;
    Ok(Listing {
        entries,
        more: message.more,
    })
}

/// Why a tree has no git id, for the wire.
pub(crate) fn no_git_tree_message(why: &NoGitTree) -> pb::NoGitTree {
    use pb::no_git_tree::Why;
    let why = match why {
        NoGitTree::NoBlobId { path, content } => Why::NoBlobId(Box::new(pb::NoBlobId {
            path: path.as_str().to_owned(),
            content: id_bytes(*content),
            ..Default::default()
        })),
        NoGitTree::Collision { path } => Why::Collision(path.clone()),
        NoGitTree::Conflict { path } => Why::Conflict(path.as_str().to_owned()),
        NoGitTree::Clash { outside, path } => Why::Clash(Box::new(pb::GitClash {
            outside: outside.clone(),
            path: path.as_str().to_owned(),
            ..Default::default()
        })),
        NoGitTree::Damaged { changeset, damage } => {
            use pb::kept_problem::Problem;
            let problem = match damage.problem {
                KeptProblem::Layout => Problem::Layout(Box::default()),
                KeptProblem::Item(at) => Problem::Item(at),
                KeptProblem::Order(at) => Problem::Order(at),
                KeptProblem::NotKept(at) => Problem::NotKept(at),
                KeptProblem::Nested(at) => Problem::Nested(at),
            };
            Why::Damaged(Box::new(pb::KeptDamaged {
                changeset: id_bytes(*changeset),
                key: buffa::EnumValue::Known(match damage.key {
                    KeptKey::Outside => pb::KeptKey::KEPT_KEY_OUTSIDE,
                    KeptKey::Modes => pb::KeptKey::KEPT_KEY_MODES,
                }),
                problem: buffa::MessageField::some(pb::KeptProblem {
                    problem: Some(problem),
                    ..Default::default()
                }),
                ..Default::default()
            }))
        }
    };
    pb::NoGitTree {
        why: Some(why),
        ..Default::default()
    }
}

/// Why a tree has no git id, from the wire.
pub(crate) fn no_git_tree(message: &pb::NoGitTree) -> Read<NoGitTree> {
    use pb::no_git_tree::Why;
    Ok(
        match message.why.as_ref().ok_or_else(|| Bad::missing("why"))? {
            Why::NoBlobId(why) => NoGitTree::NoBlobId {
                path: path(&why.path, "path")?,
                content: id(&why.content, "content")?,
            },
            Why::Collision(path) => NoGitTree::Collision { path: path.clone() },
            Why::Conflict(conflict) => NoGitTree::Conflict {
                path: path(conflict, "conflict")?,
            },
            Why::Clash(why) => NoGitTree::Clash {
                outside: why.outside.clone(),
                path: path(&why.path, "path")?,
            },
            Why::Damaged(why) => {
                use pb::kept_problem::Problem;
                let key = match why.key {
                    buffa::EnumValue::Known(pb::KeptKey::KEPT_KEY_OUTSIDE) => KeptKey::Outside,
                    buffa::EnumValue::Known(pb::KeptKey::KEPT_KEY_MODES) => KeptKey::Modes,
                    buffa::EnumValue::Unknown(value) => {
                        return Err(Bad::new("key", format!("unknown value {value}")));
                    }
                };
                let problem = match why
                    .problem
                    .as_option()
                    .and_then(|problem| problem.problem.as_ref())
                    .ok_or_else(|| Bad::missing("problem"))?
                {
                    Problem::Layout(_) => KeptProblem::Layout,
                    Problem::Item(at) => KeptProblem::Item(*at),
                    Problem::Order(at) => KeptProblem::Order(*at),
                    Problem::NotKept(at) => KeptProblem::NotKept(*at),
                    Problem::Nested(at) => KeptProblem::Nested(*at),
                };
                NoGitTree::Damaged {
                    changeset: id(&why.changeset, "changeset")?,
                    damage: KeptDamage { key, problem },
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------------------
// History and changes.

/// The first digits found among the known changesets, for the wire.
pub(crate) fn found_message(found: &Found) -> pb::FindChangesetsResponse {
    use pb::find_changesets_response::Found as Wire;
    let found = match found {
        Found::None => Wire::None(Box::default()),
        Found::One(id) => Wire::One(id_bytes(*id)),
        Found::Several { first, more } => Wire::Several(Box::new(pb::SeveralChangesets {
            first: ids_bytes(first),
            more: *more,
            ..Default::default()
        })),
    };
    pb::FindChangesetsResponse {
        found: Some(found),
        ..Default::default()
    }
}

/// The changesets found, from the wire.
pub(crate) fn found(message: &pb::FindChangesetsResponse) -> Read<Found> {
    use pb::find_changesets_response::Found as Wire;
    Ok(
        match message
            .found
            .as_ref()
            .ok_or_else(|| Bad::missing("found"))?
        {
            Wire::None(_) => Found::None,
            Wire::One(bytes) => Found::One(id(bytes, "one")?),
            Wire::Several(several) => Found::Several {
                first: ids(&several.first, "first")?,
                more: several.more,
            },
        },
    )
}

/// An entry of a map, for the wire.
fn map_entry_message(id: &SourceId, changeset: ChangesetId) -> pb::MapEntry {
    pb::MapEntry {
        id: id.as_bytes().to_vec(),
        changeset: id_bytes(changeset),
        ..Default::default()
    }
}

/// An entry of a map, from the wire.
pub(crate) fn map_entry(message: &pb::MapEntry) -> Read<(SourceId, ChangesetId)> {
    Ok((
        source_id(&message.id, "id")?,
        id(&message.changeset, "changeset")?,
    ))
}

/// The entries of a map, for the wire.
pub(crate) fn map_entries_message(entries: &[(SourceId, ChangesetId)]) -> Vec<pb::MapEntry> {
    entries
        .iter()
        .map(|(id, changeset)| map_entry_message(id, *changeset))
        .collect()
}

/// The entries of a map found by a prefix, for the wire.
pub(crate) fn found_mapped_message(found: &FoundMapped) -> pb::FindMappedIdsResponse {
    use pb::find_mapped_ids_response::Found as Wire;
    let found = match found {
        FoundMapped::None => Wire::None(Box::default()),
        FoundMapped::One(id, changeset) => Wire::One(Box::new(map_entry_message(id, *changeset))),
        FoundMapped::Several { first, more } => Wire::Several(Box::new(pb::SeveralMapped {
            first: map_entries_message(first),
            more: *more,
            ..Default::default()
        })),
    };
    pb::FindMappedIdsResponse {
        found: Some(found),
        ..Default::default()
    }
}

/// The entries of a map found by a prefix, from the wire.
pub(crate) fn found_mapped(message: &pb::FindMappedIdsResponse) -> Read<FoundMapped> {
    use pb::find_mapped_ids_response::Found as Wire;
    Ok(
        match message
            .found
            .as_ref()
            .ok_or_else(|| Bad::missing("found"))?
        {
            Wire::None(_) => FoundMapped::None,
            Wire::One(entry) => {
                let (id, changeset) = map_entry(entry)?;
                FoundMapped::One(id, changeset)
            }
            Wire::Several(several) => FoundMapped::Several {
                first: several.first.iter().map(map_entry).collect::<Read<_>>()?,
                more: several.more,
            },
        },
    )
}

/// A range of history, for the wire.
pub(crate) fn range_message(range: &HistoryRange) -> pb::HistoryRange {
    pb::HistoryRange {
        include: ids_bytes(&range.include),
        exclude: ids_bytes(&range.exclude),
        ..Default::default()
    }
}

/// A page of history, for the wire.
pub(crate) fn history_message(page: &HistoryPage) -> pb::HistoryResponse {
    pb::HistoryResponse {
        changesets: page
            .changesets
            .iter()
            .map(|(id, changeset)| pb::IdentifiedChangeset {
                id: id_bytes(*id),
                changeset: changeset.to_bytes(),
                ..Default::default()
            })
            .collect(),
        rest: page
            .rest
            .as_ref()
            .map_or_else(buffa::MessageField::none, |rest| {
                buffa::MessageField::some(range_message(rest))
            }),
        ..Default::default()
    }
}

/// A page of history, from the wire: each changeset decoded, with the id it is given with.
pub(crate) fn history(message: &pb::HistoryResponse) -> Read<HistoryPage> {
    let changesets = message
        .changesets
        .iter()
        .map(|item| {
            let id = id(&item.id, "id")?;
            Ok((id, changeset(&item.changeset, Some(id))?))
        })
        .collect::<Read<_>>()?;
    let rest = message
        .rest
        .as_option()
        .map(|rest| {
            Ok::<_, Bad>(HistoryRange {
                include: ids(&rest.include, "include")?,
                exclude: ids(&rest.exclude, "exclude")?,
            })
        })
        .transpose()?;
    Ok(HistoryPage { changesets, rest })
}

/// A file change, for the wire.
pub(crate) fn file_change_message(change: &FileChange) -> pb::FileChange {
    use pb::file_change::Change as Wire;
    let change = match change {
        FileChange::Change {
            content,
            size,
            kind,
            copy_from,
        } => Wire::Write(Box::new(pb::FileWrite {
            content: id_bytes(*content),
            size: *size,
            kind: kind_message(*kind),
            copy_from: copy_from.as_ref().map_or_else(
                buffa::MessageField::none,
                |(path, changeset)| {
                    buffa::MessageField::some(pb::CopyFrom {
                        path: path.as_str().to_owned(),
                        changeset: id_bytes(*changeset),
                        ..Default::default()
                    })
                },
            ),
            ..Default::default()
        })),
        FileChange::Delete => Wire::Delete(Box::default()),
        FileChange::Conflict { conflict } => Wire::Conflict(id_bytes(*conflict)),
    };
    pb::FileChange {
        change: Some(change),
        ..Default::default()
    }
}

/// A file change, from the wire.
pub(crate) fn file_change(message: &pb::FileChange) -> Read<FileChange> {
    use pb::file_change::Change as Wire;
    Ok(
        match message
            .change
            .as_ref()
            .ok_or_else(|| Bad::missing("change"))?
        {
            Wire::Write(write) => FileChange::Change {
                content: id(&write.content, "content")?,
                size: write.size,
                kind: kind(write.kind)?,
                copy_from: write
                    .copy_from
                    .as_option()
                    .map(|from| {
                        Ok::<_, Bad>((path(&from.path, "path")?, id(&from.changeset, "changeset")?))
                    })
                    .transpose()?,
            },
            Wire::Delete(_) => FileChange::Delete,
            Wire::Conflict(conflict) => FileChange::Conflict {
                conflict: id(conflict, "conflict")?,
            },
        },
    )
}

/// A page of file changes, for the wire.
pub(crate) fn changes_message(page: &ChangesPage) -> pb::FileChangesResponse {
    pb::FileChangesResponse {
        changes: page
            .changes
            .iter()
            .map(|(path, change)| pb::PathChange {
                path: path.as_str().to_owned(),
                change: buffa::MessageField::some(file_change_message(change)),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        ..Default::default()
    }
}

/// A page of file changes, from the wire.
pub(crate) fn changes(message: &pb::FileChangesResponse) -> Read<ChangesPage> {
    let changes = message
        .changes
        .iter()
        .map(|item| {
            Ok((
                path(&item.path, "path")?,
                file_change(
                    item.change
                        .as_option()
                        .ok_or_else(|| Bad::missing("change"))?,
                )?,
            ))
        })
        .collect::<Read<_>>()?;
    Ok(ChangesPage {
        changes,
        more: message.more,
    })
}

/// A page of files that differ, for the wire.
pub(crate) fn files_message(page: &FilesPage) -> pb::ChangedFilesResponse {
    use pb::file_diff::Diff;
    pb::ChangedFilesResponse {
        files: page
            .files
            .iter()
            .map(|(path, change)| pb::FileDiff {
                path: path.as_str().to_owned(),
                diff: Some(match change {
                    Change::Added(file) => Diff::Added(Box::new(file_message(file))),
                    Change::Removed(file) => Diff::Removed(Box::new(file_message(file))),
                    Change::Changed { before, after } => Diff::Changed(Box::new(pb::ChangedFile {
                        before: buffa::MessageField::some(file_message(before)),
                        after: buffa::MessageField::some(file_message(after)),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            })
            .collect(),
        more: page.more,
        conflicted: page
            .conflicted
            .iter()
            .map(|(path, change)| pb::ConflictedPath {
                path: path.as_str().to_owned(),
                before: change
                    .before()
                    .map_or_else(buffa::MessageField::none, |leaf| {
                        buffa::MessageField::some(leaf_message(leaf))
                    }),
                after: change
                    .after()
                    .map_or_else(buffa::MessageField::none, |leaf| {
                        buffa::MessageField::some(leaf_message(leaf))
                    }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A leaf of a tree, for the wire.
fn leaf_message(leaf: &Leaf) -> pb::Leaf {
    pb::Leaf {
        leaf: Some(match leaf {
            Leaf::File(file) => pb::leaf::Leaf::File(Box::new(file_message(file))),
            Leaf::Conflict(conflict) => pb::leaf::Leaf::Conflict(id_bytes(*conflict)),
        }),
        ..Default::default()
    }
}

/// A leaf of a tree, from the wire.
fn leaf(message: &pb::Leaf) -> Read<Leaf> {
    match message.leaf.as_ref().ok_or_else(|| Bad::missing("leaf"))? {
        pb::leaf::Leaf::File(file) => Ok(Leaf::File(self::file(file)?)),
        pb::leaf::Leaf::Conflict(conflict) => Ok(Leaf::Conflict(id(conflict, "conflict")?)),
    }
}

/// A path where a tree holds a conflict, from the wire: what both trees hold there.
fn conflicted_path(message: &pb::ConflictedPath) -> Read<(RepoPath, Change<Leaf>)> {
    let before = message.before.as_option().map(leaf).transpose()?;
    let after = message.after.as_option().map(leaf).transpose()?;
    let change = match (before, after) {
        (Some(before), Some(after)) => Change::Changed { before, after },
        (Some(before), None) => Change::Removed(before),
        (None, Some(after)) => Change::Added(after),
        (None, None) => return Err(Bad::missing("before")),
    };
    Ok((path(&message.path, "path")?, change))
}

/// A page of files that differ, from the wire.
pub(crate) fn files(message: &pb::ChangedFilesResponse) -> Read<FilesPage> {
    use pb::file_diff::Diff;
    let files = message
        .files
        .iter()
        .map(|item| {
            let change = match item.diff.as_ref().ok_or_else(|| Bad::missing("diff"))? {
                Diff::Added(added) => Change::Added(file(added)?),
                Diff::Removed(removed) => Change::Removed(file(removed)?),
                Diff::Changed(changed) => Change::Changed {
                    before: required_file(&changed.before, "before")?,
                    after: required_file(&changed.after, "after")?,
                },
            };
            Ok((path(&item.path, "path")?, change))
        })
        .collect::<Read<_>>()?;
    let conflicted = message
        .conflicted
        .iter()
        .map(conflicted_path)
        .collect::<Read<_>>()?;
    Ok(FilesPage {
        files,
        conflicted,
        more: message.more,
    })
}

// ---------------------------------------------------------------------------------------
// Changesets the repository makes.

/// A person, for the wire.
pub(crate) fn person_message(person: &Person) -> pb::Person {
    pb::Person {
        name: person.name.clone(),
        email: person.email.clone(),
        ..Default::default()
    }
}

/// A person, from the wire.
pub(crate) fn person(message: &pb::Person) -> Person {
    Person {
        name: message.name.clone(),
        email: message.email.clone(),
    }
}

/// The author a call names, from the wire: none if the field is absent.
pub(crate) fn maybe_person<P: buffa::ProtoBox<pb::Person>>(
    field: &buffa::MessageField<pb::Person, P>,
) -> Option<Person> {
    field.as_option().map(person)
}

/// The author a call names, for the wire.
pub(crate) fn maybe_person_message<P: buffa::ProtoBox<pb::Person>>(
    person: Option<&Person>,
) -> buffa::MessageField<pb::Person, P> {
    person.map_or_else(buffa::MessageField::none, |person| {
        buffa::MessageField::some(person_message(person))
    })
}

/// Edits of files, for the wire, in the order of their paths: their bytes moved, not copied.
pub(crate) fn edits_message(edits: BTreeMap<RepoPath, Edit>) -> Vec<pb::FileEdit> {
    use pb::file_edit::Edit as WireEdit;
    use pb::put_file::Contents as WireContents;
    edits
        .into_iter()
        .map(|(path, edit)| pb::FileEdit {
            path: path.as_str().to_owned(),
            edit: Some(match edit {
                Edit::Put { contents, kind } => WireEdit::Put(Box::new(pb::PutFile {
                    contents: Some(match contents {
                        Contents::Bytes(bytes) => WireContents::Bytes(bytes),
                        Contents::Id(id) => WireContents::Id(id_bytes(id)),
                    }),
                    kind: kind_message(kind),
                    ..Default::default()
                })),
                Edit::Delete => WireEdit::Delete(Box::default()),
                Edit::Copy { from } => WireEdit::Copy(from.as_str().to_owned()),
            }),
            ..Default::default()
        })
        .collect()
}

/// Edits of files, from the wire: their bytes moved, not copied. They must come in the order
/// of their paths, each path once.
pub(crate) fn edits(items: Vec<pb::FileEdit>) -> Read<BTreeMap<RepoPath, Edit>> {
    use pb::file_edit::Edit as WireEdit;
    use pb::put_file::Contents as WireContents;
    let mut edits = BTreeMap::new();
    let mut last: Option<RepoPath> = None;
    for item in items {
        let at = path(&item.path, "path")?;
        if last.as_ref().is_some_and(|last| *last >= at) {
            return Err(Bad::new("edits", "paths out of order, or repeated"));
        }
        let edit = match item.edit.ok_or_else(|| Bad::missing("edit"))? {
            WireEdit::Put(put) => {
                let put = *put;
                Edit::Put {
                    kind: kind(put.kind)?,
                    contents: match put.contents.ok_or_else(|| Bad::missing("contents"))? {
                        WireContents::Bytes(bytes) => Contents::Bytes(bytes),
                        WireContents::Id(id_of) => Contents::Id(id(&id_of, "id")?),
                    },
                }
            }
            WireEdit::Delete(_) => Edit::Delete,
            WireEdit::Copy(from) => Edit::Copy {
                from: path(&from, "copy")?,
            },
        };
        last = Some(at.clone());
        edits.insert(at, edit);
    }
    Ok(edits)
}

/// The request of `call`, for the wire: its bytes moved, not copied.
pub(crate) fn commit_files_message(call: CommitFiles) -> pb::CommitFilesRequest {
    let edits = edits_message(call.edits);
    pb::CommitFilesRequest {
        workspace: call.workspace.as_str().to_owned(),
        expected: call.expected,
        base: call.base.map_or_else(buffa::MessageField::none, |base| {
            use pb::base::Base as WireBase;
            buffa::MessageField::some(pb::Base {
                base: Some(match base {
                    Base::Changeset(id) => WireBase::Changeset(id_bytes(id)),
                    Base::Ref(name) => WireBase::Ref(name.as_str().to_owned()),
                }),
                ..Default::default()
            })
        }),
        edits,
        message: call.message,
        author: maybe_person_message(call.author.as_ref()),
        land: call.land.map(|name| name.as_str().to_owned()),
        agent: call
            .agent
            .as_deref()
            .map_or_else(buffa::MessageField::none, |agent| {
                buffa::MessageField::some(agent_message(agent))
            }),
        ..Default::default()
    }
}

/// The call of a request of `CommitFiles`, from the wire: its bytes moved, not copied. Its
/// edits must come in the order of their paths, each path once.
pub(crate) fn commit_files(message: pb::CommitFilesRequest) -> Read<CommitFiles> {
    let base = match message.base.as_option() {
        None => None,
        Some(base) => Some(
            match base.base.as_ref().ok_or_else(|| Bad::missing("base"))? {
                pb::base::Base::Changeset(id_of) => Base::Changeset(id(id_of, "base")?),
                pb::base::Base::Ref(name) => Base::Ref(ref_name(name, "base")?),
            },
        ),
    };
    let author = maybe_person(&message.author);
    let workspace = workspace_name(&message.workspace)?;
    let land = maybe_land(message.land.as_deref())?;
    let agent = agent(message.agent.as_option(), "agent")?.map(Box::new);
    let edits = edits(message.edits)?;
    Ok(CommitFiles {
        workspace,
        expected: message.expected,
        base,
        edits,
        message: message.message,
        author,
        land,
        agent,
    })
}

/// The ref a call lands onto, from the wire, if it names one.
fn maybe_land(name: Option<&str>) -> Read<Option<RefName>> {
    name.map(|name| ref_name(name, "land")).transpose()
}

/// The request of `call`, for the wire.
pub(crate) fn revert_message(call: &Revert) -> pb::RevertRequest {
    pb::RevertRequest {
        workspace: call.workspace.as_str().to_owned(),
        expected: call.expected,
        changeset: id_bytes(call.changeset),
        parent: call.parent,
        author: maybe_person_message(call.author.as_ref()),
        land: call.land.as_ref().map(|name| name.as_str().to_owned()),
        ..Default::default()
    }
}

/// The call of a request of `Revert`, from the wire.
pub(crate) fn revert(message: &pb::RevertRequest) -> Read<Revert> {
    Ok(Revert {
        workspace: workspace_name(&message.workspace)?,
        expected: message.expected,
        changeset: id(&message.changeset, "changeset")?,
        parent: message.parent,
        author: maybe_person(&message.author),
        land: maybe_land(message.land.as_deref())?,
    })
}

/// The request of `call`, for the wire.
pub(crate) fn graft_message(call: &Graft) -> pb::GraftRequest {
    pb::GraftRequest {
        workspace: call.workspace.as_str().to_owned(),
        expected: call.expected,
        changeset: id_bytes(call.changeset),
        parent: call.parent,
        land: call.land.as_ref().map(|name| name.as_str().to_owned()),
        ..Default::default()
    }
}

/// The call of a request of `Graft`, from the wire.
pub(crate) fn graft(message: &pb::GraftRequest) -> Read<Graft> {
    Ok(Graft {
        workspace: workspace_name(&message.workspace)?,
        expected: message.expected,
        changeset: id(&message.changeset, "changeset")?,
        parent: message.parent,
        land: maybe_land(message.land.as_deref())?,
    })
}

/// The files a revert or a graft merged, for the wire.
pub(crate) fn merged_message(merged: &[MergedFile]) -> Vec<pb::MergedFile> {
    merged
        .iter()
        .map(|file| pb::MergedFile {
            path: file.path.as_str().to_owned(),
            settled: file
                .settled
                .iter()
                .map(|settled| pb::SettledStep {
                    step: settled.step.word().to_owned(),
                    hunks: count(settled.hunks),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
        .collect()
}

/// The files a revert or a graft merged, from the wire.
pub(crate) fn merged(list: &[pb::MergedFile]) -> Read<Vec<MergedFile>> {
    list.iter()
        .map(|file| {
            Ok(MergedFile {
                path: path(&file.path, "path")?,
                settled: file
                    .settled
                    .iter()
                    .map(|settled| {
                        Ok(Settled {
                            step: Step::from_word(&settled.step)
                                .ok_or_else(|| Bad::new("step", "not a step of the resolver"))?,
                            hunks: size(settled.hunks),
                        })
                    })
                    .collect::<Read<_>>()?,
            })
        })
        .collect()
}

/// What the land a call asked for did, for the wire; none if it asked for none.
pub(crate) fn maybe_landed_message<P: buffa::ProtoBox<pb::LandResponse>>(
    landed: Option<&urd_engine::Landed>,
) -> buffa::MessageField<pb::LandResponse, P> {
    landed.map_or_else(buffa::MessageField::none, |landed| {
        buffa::MessageField::some(crate::landing::landed_message(landed))
    })
}

/// What the land a call asked for did, from the wire; none if it asked for none.
pub(crate) fn maybe_landed<P: buffa::ProtoBox<pb::LandResponse>>(
    field: &buffa::MessageField<pb::LandResponse, P>,
) -> Read<Option<urd_engine::Landed>> {
    field.as_option().map(crate::landing::landed).transpose()
}
