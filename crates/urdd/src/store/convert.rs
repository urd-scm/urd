//! The messages of `urd.store.v1` to and from the store nodes' own, both ways: each
//! request as the client sends it and the service reads it, each answer as the service
//! writes it and the client reads it.

use std::time::Duration;

use connectrpc::ConnectError;
use urd_replica::message::{Listing, Pulled, Set, SetRoot, Wanted};
use urd_replica::{Held, Metrics, NodeId, OtherProvisional, RepoKey, digest, other_provisional};
use urd_store::{BubbleId, Namespace, Put, RegionId, SetOnce, StoreError};
use urd_types::Hash;
use urd_types::object::ObjectType;

use super::pb;
use super::pb::__buffa::oneof::{frame, put_answer};

/// `invalid_argument`, for a request that does not read.
fn invalid(why: impl std::fmt::Display) -> ConnectError {
    ConnectError::invalid_argument(why.to_string())
}

/// The repository of `bytes`.
pub(crate) fn repo_of(bytes: &[u8]) -> Result<RepoKey, ConnectError> {
    let bytes: [u8; RepoKey::LEN] = bytes
        .try_into()
        .map_err(|_| invalid("a repository is 16 bytes"))?;
    Ok(RepoKey::from_bytes(bytes))
}

/// The id of `bytes`.
pub(crate) fn hash_of(bytes: &[u8]) -> Result<Hash, ConnectError> {
    let bytes: [u8; Hash::LEN] = bytes
        .try_into()
        .map_err(|_| invalid("an object's id is 32 bytes"))?;
    Ok(Hash::from_bytes(bytes))
}

/// The ids of `ids`.
pub(crate) fn hashes_of(ids: &[Vec<u8>]) -> Result<Vec<Hash>, ConnectError> {
    ids.iter().map(|id| hash_of(id)).collect()
}

/// The bytes of each of `ids`.
pub(crate) fn hashes(ids: &[Hash]) -> Vec<Vec<u8>> {
    ids.iter().map(|id| id.as_bytes().to_vec()).collect()
}

/// The bubble of `bytes`.
fn bubble_of(bytes: &[u8]) -> Result<BubbleId, ConnectError> {
    let bytes: [u8; BubbleId::LEN] = bytes
        .try_into()
        .map_err(|_| invalid("a bubble is 16 bytes"))?;
    Ok(BubbleId::from_bytes(bytes))
}

/// The bubbles of `bubbles`.
pub(crate) fn bubbles_of(bubbles: &[Vec<u8>]) -> Result<Vec<BubbleId>, ConnectError> {
    bubbles.iter().map(|b| bubble_of(b)).collect()
}

/// The bytes of each of `bubbles`.
pub(crate) fn bubbles(bubbles: &[BubbleId]) -> Vec<Vec<u8>> {
    bubbles.iter().map(|b| b.as_bytes().to_vec()).collect()
}

/// The region named `name`.
pub(crate) fn region_of(name: &str) -> Result<RegionId, ConnectError> {
    RegionId::new(name).map_err(|_| invalid(format!("{name:?} is not a region")))
}

/// The node numbered by `text`, 16 hexadecimal digits.
pub(crate) fn node_of(text: &str) -> Result<NodeId, ConnectError> {
    text.parse()
        .map_err(|_| invalid(format!("{text:?} is not a node")))
}

/// A node, as the messages write it.
pub(crate) fn node(node: NodeId) -> String {
    node.to_string()
}

/// A namespace, as the messages write it.
pub(crate) fn namespace(ns: &Namespace) -> pb::Namespace {
    let (bubble, region) = match ns {
        Namespace::Public => (None, None),
        Namespace::Region(region) => (None, Some(region)),
        Namespace::Bubble(bubble) => (Some(bubble), None),
        Namespace::BubbleRegion(bubble, region) => (Some(bubble), Some(region)),
    };
    pb::Namespace {
        bubble: bubble.map(|b| b.as_bytes().to_vec()),
        region: region.map(|r| r.as_str().to_owned()),
        ..Default::default()
    }
}

/// The namespace of `ns`: the public one if none.
pub(crate) fn namespace_of(ns: Option<&pb::Namespace>) -> Result<Namespace, ConnectError> {
    let Some(ns) = ns else {
        return Ok(Namespace::Public);
    };
    let bubble = ns.bubble.as_deref().map(bubble_of).transpose()?;
    let region = ns.region.as_deref().map(region_of).transpose()?;
    Ok(match (bubble, region) {
        (None, None) => Namespace::Public,
        (None, Some(region)) => Namespace::Region(region),
        (Some(bubble), None) => Namespace::Bubble(bubble),
        (Some(bubble), Some(region)) => Namespace::BubbleRegion(bubble, region),
    })
}

/// A set, as the messages write it.
pub(crate) fn set(set: &Set) -> pb::Set {
    let kind = match set {
        Set::Objects(_) => pb::SetKind::SET_KIND_OBJECTS,
        Set::Records(_) => pb::SetKind::SET_KIND_RECORDS,
    };
    pb::Set {
        kind: kind.into(),
        namespace: buffa::MessageField::some(namespace(set.namespace())),
        ..Default::default()
    }
}

/// The set of `set`.
pub(crate) fn set_of(set: Option<&pb::Set>) -> Result<Set, ConnectError> {
    let set = set.ok_or_else(|| invalid("a call about a set names it"))?;
    let ns = namespace_of(set.namespace.as_option())?;
    match set.kind.as_known() {
        Some(pb::SetKind::SET_KIND_OBJECTS) => Ok(Set::Objects(ns)),
        Some(pb::SetKind::SET_KIND_RECORDS) => Ok(Set::Records(ns)),
        None => Err(invalid("a set of a kind this version does not know")),
    }
}

/// An error of a store, as the messages write it.
pub(crate) fn error(error: &StoreError) -> pb::Error {
    use pb::ErrorKind as K;
    let wide = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    let mut out = pb::Error {
        message: error.to_string(),
        ..Default::default()
    };
    let kind = match error {
        StoreError::WrongId { ty, given, actual } => {
            (out.id, out.actual, out.tag) = (
                given.as_bytes().to_vec(),
                actual.as_bytes().to_vec(),
                ty.tag().into(),
            );
            K::ERROR_KIND_WRONG_ID
        }
        StoreError::ObjectTooLong { ty, id, len } => {
            (out.id, out.tag, out.len) = (id.as_bytes().to_vec(), ty.tag().into(), wide(*len));
            K::ERROR_KIND_OBJECT_TOO_LONG
        }
        StoreError::InvalidKey { len } => {
            out.len = wide(*len);
            K::ERROR_KIND_INVALID_KEY
        }
        StoreError::ValueTooLong { key, len } => {
            (out.key, out.len) = (key.clone(), wide(*len));
            K::ERROR_KIND_VALUE_TOO_LONG
        }
        StoreError::RecordConflict { key, existing } => {
            (out.key, out.existing) = (key.clone(), existing.clone());
            K::ERROR_KIND_RECORD_CONFLICT
        }
        StoreError::TooManyKeys { count, max } => {
            (out.len, out.max) = (wide(*count), wide(*max));
            K::ERROR_KIND_TOO_MANY_KEYS
        }
        StoreError::NotInRegion { ty, id, region } => {
            (out.id, out.tag, out.region) = (
                id.as_bytes().to_vec(),
                ty.tag().into(),
                region.as_str().to_owned(),
            );
            K::ERROR_KIND_NOT_IN_REGION
        }
        StoreError::NoRegions { region } => {
            region.as_str().clone_into(&mut out.region);
            K::ERROR_KIND_NO_REGIONS
        }
        StoreError::NoBubbles { bubble } => {
            out.bubble = bubble.as_bytes().to_vec();
            K::ERROR_KIND_NO_BUBBLES
        }
        StoreError::InTrash { bubble } => {
            out.bubble = bubble.as_bytes().to_vec();
            K::ERROR_KIND_IN_TRASH
        }
        StoreError::BeingRemoved { bubble } => {
            out.bubble = bubble.as_bytes().to_vec();
            K::ERROR_KIND_BEING_REMOVED
        }
        other => match other_provisional(other) {
            Some(key) => {
                out.key = key.to_vec();
                K::ERROR_KIND_OTHER_PROVISIONAL
            }
            None => K::ERROR_KIND_FAILED,
        },
    };
    out.kind = kind.into();
    out
}

/// The error of `error`: a failure, if its fields do not read, as the node's words.
pub(crate) fn store_error(error: &pb::Error) -> StoreError {
    let failed = || StoreError::failed(error.message.clone());
    refusal(error).unwrap_or_else(failed)
}

/// The refusal `error` names, if it reads as one.
fn refusal(error: &pb::Error) -> Option<StoreError> {
    use pb::ErrorKind as K;
    let narrow = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let ty = || ObjectType::from_tag(u8::try_from(error.tag).ok()?);
    let id = || hash_of(&error.id).ok();
    let region = || RegionId::new(&error.region).ok();
    let bubble = || bubble_of(&error.bubble).ok();
    Some(match error.kind.as_known()? {
        K::ERROR_KIND_FAILED => return None,
        K::ERROR_KIND_WRONG_ID => StoreError::WrongId {
            ty: ty()?,
            given: id()?,
            actual: hash_of(&error.actual).ok()?,
        },
        K::ERROR_KIND_OBJECT_TOO_LONG => StoreError::ObjectTooLong {
            ty: ty()?,
            id: id()?,
            len: narrow(error.len),
        },
        K::ERROR_KIND_INVALID_KEY => StoreError::InvalidKey {
            len: narrow(error.len),
        },
        K::ERROR_KIND_VALUE_TOO_LONG => StoreError::ValueTooLong {
            key: error.key.clone(),
            len: narrow(error.len),
        },
        K::ERROR_KIND_RECORD_CONFLICT => StoreError::RecordConflict {
            key: error.key.clone(),
            existing: error.existing.clone(),
        },
        K::ERROR_KIND_TOO_MANY_KEYS => StoreError::TooManyKeys {
            count: narrow(error.len),
            max: narrow(error.max),
        },
        K::ERROR_KIND_NOT_IN_REGION => StoreError::NotInRegion {
            ty: ty()?,
            id: id()?,
            region: region()?,
        },
        K::ERROR_KIND_NO_REGIONS => StoreError::NoRegions { region: region()? },
        K::ERROR_KIND_NO_BUBBLES => StoreError::NoBubbles { bubble: bubble()? },
        K::ERROR_KIND_IN_TRASH => StoreError::InTrash { bubble: bubble()? },
        K::ERROR_KIND_BEING_REMOVED => StoreError::BeingRemoved { bubble: bubble()? },
        K::ERROR_KIND_OTHER_PROVISIONAL => StoreError::failed(OtherProvisional {
            key: error.key.clone(),
        }),
    })
}

/// `failed`, a response's field, as an error; `None` if it is not set.
pub(crate) fn failed_of(
    failed: &buffa::MessageField<pb::Error, buffa::Inline<pb::Error>>,
) -> Option<StoreError> {
    failed.as_option().map(store_error)
}

/// The field `failed` of a response, from the store's answer.
pub(crate) fn failed(
    error: &StoreError,
) -> buffa::MessageField<pb::Error, buffa::Inline<pb::Error>> {
    buffa::MessageField::some(self::error(error))
}

/// What a put did of one object, as answered.
pub(crate) fn put_answer(answer: &Result<Put, StoreError>) -> pb::PutAnswer {
    let answer = match answer {
        Ok(Put::AlreadyThere) => put_answer::Answer::AlreadyThere(true),
        Ok(_) => put_answer::Answer::Stored(true),
        Err(e) => error(e).into(),
    };
    pb::PutAnswer {
        answer: Some(answer),
        ..Default::default()
    }
}

/// What a put did of one object, from its answer.
pub(crate) fn put_of(answer: &pb::PutAnswer) -> Result<Put, StoreError> {
    match &answer.answer {
        Some(put_answer::Answer::Stored(_)) => Ok(Put::Stored),
        Some(put_answer::Answer::AlreadyThere(_)) => Ok(Put::AlreadyThere),
        Some(put_answer::Answer::Error(e)) => Err(store_error(e)),
        None => Err(StoreError::failed("a put answered with nothing")),
    }
}

/// The frame of one object, as answered.
pub(crate) fn frame(read: &Result<Option<Vec<u8>>, StoreError>) -> pb::Frame {
    let read = match read {
        Ok(Some(bytes)) => frame::Read::Frame(bytes.clone()),
        Ok(None) => frame::Read::Absent(true),
        Err(e) => error(e).into(),
    };
    pb::Frame {
        read: Some(read),
        ..Default::default()
    }
}

/// The frame of one object, from its answer.
pub(crate) fn frame_of(frame: pb::Frame) -> Result<Option<Vec<u8>>, StoreError> {
    match frame.read {
        Some(frame::Read::Frame(bytes)) => Ok(Some(bytes)),
        Some(frame::Read::Absent(_)) => Ok(None),
        Some(frame::Read::Error(e)) => Err(store_error(&e)),
        None => Err(StoreError::failed("a read answered with nothing")),
    }
}

/// What was done of a record, as answered.
pub(crate) fn set_once(done: SetOnce) -> pb::SetOnce {
    match done {
        SetOnce::Same => pb::SetOnce::SET_ONCE_SAME,
        SetOnce::Stored => pb::SetOnce::SET_ONCE_STORED,
    }
}

/// What was done of a record, from its answer.
pub(crate) fn set_once_of(done: buffa::EnumValue<pb::SetOnce>) -> Result<SetOnce, StoreError> {
    match done.as_known() {
        Some(pb::SetOnce::SET_ONCE_STORED) => Ok(SetOnce::Stored),
        Some(pb::SetOnce::SET_ONCE_SAME) => Ok(SetOnce::Same),
        None => Err(StoreError::failed(
            "a record set in a way this version does not know",
        )),
    }
}

/// What a node holds of a record, as answered.
pub(crate) fn held(held: Option<&Held>) -> pb::Held {
    match held {
        Some(held) => pb::Held {
            found: true,
            value: held.value.clone(),
            provisional: held.provisional,
            ..Default::default()
        },
        None => pb::Held::default(),
    }
}

/// What a node holds of a record, from its answer.
pub(crate) fn held_of(held: pb::Held) -> Option<Held> {
    held.found.then_some(Held {
        value: held.value,
        provisional: held.provisional,
    })
}

/// The root of a set, as answered.
pub(crate) fn set_root(root: &SetRoot) -> pb::SetRoot {
    pb::SetRoot {
        repo: root.repo.as_bytes().to_vec(),
        set: buffa::MessageField::some(set(&root.set)),
        root: root.root.to_vec(),
        ..Default::default()
    }
}

/// The root of a set, from its answer.
pub(crate) fn set_root_of(root: &pb::SetRoot) -> Result<SetRoot, ConnectError> {
    Ok(SetRoot {
        repo: repo_of(&root.repo)?,
        set: set_of(root.set.as_option())?,
        root: short_of(&root.root)?,
    })
}

/// A digest as it travels: its first bytes.
pub(crate) fn short_of(bytes: &[u8]) -> Result<digest::Short, ConnectError> {
    bytes
        .try_into()
        .map_err(|_| invalid("a digest of the wrong length"))
}

/// A node of a tree, as the messages write it.
pub(crate) fn tree_node(node: digest::Node) -> pb::TreeNode {
    pb::TreeNode {
        level: node.level.into(),
        index: node.index,
        ..Default::default()
    }
}

/// A node of a tree, from the messages.
pub(crate) fn tree_node_of(node: &pb::TreeNode) -> Result<digest::Node, ConnectError> {
    let level = u8::try_from(node.level).map_err(|_| invalid("a level out of range"))?;
    Ok(digest::Node {
        level,
        index: node.index,
    })
}

/// Records listed with the hashes of their values, as the messages write them.
pub(crate) fn listed(records: &[(Vec<u8>, Hash)]) -> Vec<pb::Listed> {
    records
        .iter()
        .map(|(key, hash)| pb::Listed {
            key: key.clone(),
            hash: hash.as_bytes().to_vec(),
            ..Default::default()
        })
        .collect()
}

/// Records listed with the hashes of their values, from the messages.
pub(crate) fn listed_of(records: &[pb::Listed]) -> Result<Vec<(Vec<u8>, Hash)>, ConnectError> {
    records
        .iter()
        .map(|listed| Ok((listed.key.clone(), hash_of(&listed.hash)?)))
        .collect()
}

/// What a node holds in leaves, as answered.
pub(crate) fn leaves(listing: &Listing) -> Vec<pb::Leaf> {
    match listing {
        Listing::Objects(leaves) => leaves
            .iter()
            .map(|ids| pb::Leaf {
                ids: hashes(ids),
                ..Default::default()
            })
            .collect(),
        Listing::Records(leaves) => leaves
            .iter()
            .map(|records| pb::Leaf {
                records: listed(records),
                ..Default::default()
            })
            .collect(),
    }
}

/// What a node holds in leaves of `set`, from its answer.
pub(crate) fn listing_of(set: &Set, leaves: &[pb::Leaf]) -> Result<Listing, ConnectError> {
    Ok(match set {
        Set::Objects(_) => Listing::Objects(
            leaves
                .iter()
                .map(|leaf| hashes_of(&leaf.ids))
                .collect::<Result<_, _>>()?,
        ),
        Set::Records(_) => Listing::Records(
            leaves
                .iter()
                .map(|leaf| listed_of(&leaf.records))
                .collect::<Result<_, _>>()?,
        ),
    })
}

/// What a pull asks, from the messages.
pub(crate) fn wanted_of(set: &Set, request: &pb::PullRequest) -> Result<Wanted, ConnectError> {
    Ok(match set {
        Set::Objects(_) => Wanted::Objects(hashes_of(&request.ids)?),
        Set::Records(_) => Wanted::Records(listed_of(&request.records)?),
    })
}

/// What a pull did, as answered.
pub(crate) fn pulled(pulled: &Pulled) -> pb::Pulled {
    pb::Pulled {
        kept: pulled.kept,
        bytes: pulled.bytes,
        refused: pulled.refused,
        missed: pulled.missed,
        disagreements: pulled.disagreements,
        exchanged: pulled.exchanged,
        foreign: pulled.foreign,
        ..Default::default()
    }
}

/// What a pull did, from its answer.
pub(crate) fn pulled_of(pulled: &pb::Pulled) -> Pulled {
    Pulled {
        kept: pulled.kept,
        bytes: pulled.bytes,
        refused: pulled.refused,
        foreign: pulled.foreign,
        missed: pulled.missed,
        disagreements: pulled.disagreements,
        exchanged: pulled.exchanged,
    }
}

/// What a node's anti-entropy did, as answered.
pub(crate) fn metrics(m: &Metrics) -> pb::Metrics {
    let since_clean = m
        .since_clean
        .iter()
        .map(|(peer, since)| pb::SinceClean {
            peer: node(*peer),
            millis: u64::try_from(since.as_millis()).unwrap_or(u64::MAX),
            ..Default::default()
        })
        .collect();
    pb::Metrics {
        rounds: m.rounds,
        clean_rounds: m.clean_rounds,
        failed_rounds: m.failed_rounds,
        leaves_differing: m.leaves_differing,
        objects_pulled: m.objects_pulled,
        bytes_pulled: m.bytes_pulled,
        pulls_refused: m.pulls_refused,
        pulls_foreign: m.pulls_foreign,
        store_refused: m.store_refused,
        records_copied: m.records_copied,
        record_disagreements: m.record_disagreements,
        disagreements: m.disagreements.clone(),
        damaged_found: m.damaged_found,
        damaged_healed: m.damaged_healed,
        objects_scrubbed: m.objects_scrubbed,
        scrub_passes: m.scrub_passes,
        rebuilds: m.rebuilds,
        records_reread: m.records_reread,
        exchanged: m.exchanged,
        since_clean,
        tree_bytes: m.tree_bytes,
        tree_leaves: m.tree_leaves,
        ..Default::default()
    }
}

/// What a node's anti-entropy did, from its answer.
pub(crate) fn metrics_of(m: &pb::Metrics) -> Result<Metrics, ConnectError> {
    let since_clean = m
        .since_clean
        .iter()
        .map(|since| Ok((node_of(&since.peer)?, Duration::from_millis(since.millis))))
        .collect::<Result<_, ConnectError>>()?;
    Ok(Metrics {
        rounds: m.rounds,
        clean_rounds: m.clean_rounds,
        failed_rounds: m.failed_rounds,
        leaves_differing: m.leaves_differing,
        objects_pulled: m.objects_pulled,
        bytes_pulled: m.bytes_pulled,
        pulls_refused: m.pulls_refused,
        pulls_foreign: m.pulls_foreign,
        store_refused: m.store_refused,
        records_copied: m.records_copied,
        record_disagreements: m.record_disagreements,
        disagreements: m.disagreements.clone(),
        damaged_found: m.damaged_found,
        damaged_healed: m.damaged_healed,
        objects_scrubbed: m.objects_scrubbed,
        scrub_passes: m.scrub_passes,
        rebuilds: m.rebuilds,
        records_reread: m.records_reread,
        exchanged: m.exchanged,
        since_clean,
        tree_bytes: m.tree_bytes,
        tree_leaves: m.tree_leaves,
    })
}
