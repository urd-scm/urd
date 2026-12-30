//! Every error a repository gives comes back through a client as itself: each variant of
//! [`Error`], of its refusals, its failures and its damage, down to each leaf, sent by a
//! repository that fails every call with it, compares equal, field for field and in its
//! text, on the client.
//!
//! The causes a store gives as opaque errors are made here as the client makes them back
//! ([`RemoteCause`], and [`io::Error::new`] with a text), so that the errors compare by
//! their debug form.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::convert::Infallible;
use std::io;
use std::sync::Arc;

use common::fake::Fails;
use common::{Server, run};
use urd_derive::{
    ContentError, ContentInfo, DeriveError, RecordError, RecordProblem, Refusal as TreeRefusal,
    What,
};
use urd_engine::state::{StateError, StateProblem};
use urd_engine::{AmendRefusal, MergeConflict, MergeConflictKind, Step};
use urd_engine::{
    AttestationKind, AttestationRefusal, ChangesetRefusal, Conflict, ConflictKind, Damage, Error,
    Failure, LandRefusal, Moves, NotCounted, Oid, Ref, RefName, RefRules, RefRulesRefusal, Refusal,
    RegionRefusal, RepoApi, SourceId, SourceName, Subject, Tag, Transport, TransportKind,
    Unapproved, Uncounted, Workspace, WorkspaceName,
};
use urd_env::RealEnv;
use urd_meta::{InvalidTxn, MetaError, Part};
use urd_rpc::RemoteCause;
use urd_store::StoreError;
use urd_types::Hash;
use urd_types::agent::{Agent, AgentError, AgentId, AgentPart, AgentProblem, Model};
use urd_types::cbor::DecodeError;
use urd_types::changeset::ChangesetError;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, PatchId, TreeId};
use urd_types::object::{ObjectError, ObjectType};
use urd_types::path::{PathError, RepoPath};
use urd_types::shard::{BuildError, DiffError, LayoutError, ReadError, ShardError, Side};

fn hash(n: u8) -> Hash {
    Hash::from_bytes([n; 32])
}

fn changeset(n: u8) -> ChangesetId {
    ChangesetId::from_hash(hash(n))
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn cause(text: &str) -> Arc<RemoteCause> {
    Arc::new(RemoteCause(text.to_owned()))
}

/// Every error of decoding CBOR.
fn cbor() -> Vec<DecodeError> {
    vec![
        DecodeError::UnexpectedEnd,
        DecodeError::TrailingBytes,
        DecodeError::NonShortest,
        DecodeError::IndefiniteLength,
        DecodeError::Reserved,
        DecodeError::Unsupported,
        DecodeError::InvalidUtf8,
        DecodeError::MapKeyNotUnsigned,
        DecodeError::MapKeyOrder,
        DecodeError::TooDeep,
    ]
}

fn paths() -> Vec<PathError> {
    vec![
        PathError::Empty,
        PathError::TooLong { len: 5000 },
        PathError::EmptyName { position: 3 },
        PathError::DotName { position: 4 },
        PathError::Nul { position: 5 },
        PathError::Slash { position: 6 },
        PathError::NameTooLong {
            position: 7,
            len: 300,
        },
    ]
}

fn shards() -> Vec<ShardError> {
    vec![
        ShardError::Level(9),
        ShardError::PointerAtLevelZero,
        ShardError::EntryAboveLevelZero,
        ShardError::ZeroCount,
        ShardError::Empty,
        ShardError::TooFewPointers,
        ShardError::TooLarge { size: 1 << 20 },
        ShardError::TooSmall { size: 3 },
        ShardError::EarlyCut { index: 4 },
        ShardError::ItemTooLarge { size: 70_000 },
        ShardError::KeyTooLong { len: 5000 },
    ]
}

fn changeset_errors() -> Vec<ChangesetError> {
    vec![
        ChangesetError::DuplicateParent(changeset(1)),
        ChangesetError::PathConflict {
            path: path("a"),
            descendant: path("a/b"),
        },
        ChangesetError::CopyFromNotParent { path: path("c") },
        ChangesetError::InlineAndSharded,
        ChangesetError::InlineTooLarge { size: 99_999 },
    ]
}

/// Every object error, each leaf below it included.
fn objects() -> Vec<ObjectError> {
    let mut errors = vec![
        ObjectError::Truncated,
        ObjectError::WrongType {
            expected: ObjectType::Tree,
            found: 0x7f,
        },
        ObjectError::UnknownVersion(3),
        ObjectError::MissingField {
            what: "tree entry",
            key: 3,
        },
        ObjectError::UnknownField {
            what: "file change",
            key: 9,
        },
        ObjectError::Malformed("file kind"),
        ObjectError::NotCanonical,
    ];
    errors.extend(cbor().into_iter().map(ObjectError::Cbor));
    errors.extend(paths().into_iter().map(ObjectError::Path));
    errors.extend(changeset_errors().into_iter().map(ObjectError::Changeset));
    errors.extend(shards().into_iter().map(ObjectError::Shard));
    errors
}

fn layouts() -> Vec<LayoutError> {
    vec![
        LayoutError::Level {
            expected: 2,
            found: 1,
        },
        LayoutError::FirstKey,
        LayoutError::Totals,
        LayoutError::NotClosed,
        LayoutError::OutOfOrder,
        LayoutError::Flat,
        LayoutError::TooFewPointers,
        LayoutError::Rebuilt,
    ]
}

/// Every error of reading a sharded map, each leaf below it included.
fn reads() -> Vec<ReadError> {
    let mut errors = vec![
        ReadError::Missing(hash(2)),
        ReadError::WrongHash(hash(3)),
        ReadError::Rebuild(BuildError::OutOfOrder {
            previous: "b".into(),
            key: "a".into(),
        }),
        ReadError::Rebuild(BuildError::TooDeep),
    ];
    errors.extend(objects().into_iter().map(|error| ReadError::Object {
        hash: hash(4),
        error,
    }));
    errors.extend(layouts().into_iter().map(|error| ReadError::Layout {
        hash: hash(5),
        error,
    }));
    errors.extend(
        shards()
            .into_iter()
            .map(|error| ReadError::Rebuild(BuildError::Item(error))),
    );
    errors.extend(
        changeset_errors()
            .into_iter()
            .map(|error| ReadError::Rebuild(BuildError::Changeset(error))),
    );
    errors
}

fn trees() -> Vec<TreeRefusal> {
    vec![
        TreeRefusal::DeleteMissing { path: path("gone") },
        TreeRefusal::DeleteDirectory { path: path("d") },
        TreeRefusal::BelowFile {
            path: path("f/g"),
            file: path("f"),
        },
        TreeRefusal::Nested {
            path: path("d"),
            descendant: path("d/e"),
        },
    ]
}

fn changeset_refusals() -> Vec<ChangesetRefusal> {
    let mut whys = vec![
        ChangesetRefusal::TooLong { len: 70_000_000 },
        ChangesetRefusal::UnknownParent(changeset(6)),
        ChangesetRefusal::Snapshot,
        ChangesetRefusal::MissingNode(FileChangeListId::from_hash(hash(7))),
        ChangesetRefusal::MissingContent {
            path: path("a"),
            content: ContentId::from_hash(hash(8)),
        },
        ChangesetRefusal::WrongSize {
            path: path("b"),
            content: ContentId::from_hash(hash(9)),
            stated: 10,
            actual: 11,
        },
        ChangesetRefusal::CopySource {
            path: path("c"),
            from: path("d"),
            parent: changeset(10),
        },
    ];
    whys.extend(objects().into_iter().map(ChangesetRefusal::Undecodable));
    whys.extend(reads().into_iter().map(ChangesetRefusal::ChangeList));
    whys.extend(trees().into_iter().map(ChangesetRefusal::Tree));
    whys.push(ChangesetRefusal::NotWriter {
        path: path("people/ada.txt"),
        region: region("hr"),
    });
    whys.push(ChangesetRefusal::Conflicted {
        path: path("src/lib.rs"),
    });
    whys.push(ChangesetRefusal::MissingConflict {
        path: path("src/lib.rs"),
        conflict: urd_types::id::ConflictId::from_hash(hash(46)),
    });
    whys.extend(
        agent_errors()
            .into_iter()
            .map(ChangesetRefusal::BadProvenance),
    );
    whys
}

/// Each part of an agent's identity with each problem it may have.
fn agent_errors() -> Vec<AgentError> {
    let parts = [
        AgentPart::Model,
        AgentPart::Provider,
        AgentPart::Family,
        AgentPart::Version,
        AgentPart::Id,
        AgentPart::Program,
    ];
    let problems = [
        AgentProblem::Missing,
        AgentProblem::Empty,
        AgentProblem::TooLong,
        AgentProblem::Char('A'),
        AgentProblem::Char('\u{e9}'),
        AgentProblem::TooManyParts,
        AgentProblem::Version,
    ];
    parts
        .into_iter()
        .flat_map(|part| problems.map(|problem| AgentError { part, problem }))
        .collect()
}

/// An agent of the model `model`, with the id `id` if given.
fn agent(model: &str, id: Option<&str>) -> Agent {
    Agent {
        model: Model::new(model).unwrap(),
        id: id.map(|id| AgentId::new(id).unwrap()),
        program: None,
    }
}

#[allow(clippy::too_many_lines, reason = "a list of every refusal of a land")]
fn land_refusals() -> Vec<LandRefusal> {
    let mut refusals = vec![
        LandRefusal::Conflicts(vec![with_context()]),
        LandRefusal::Conflicts(vec![
            Conflict {
                path: path("a"),
                kind: ConflictKind::BothChanged,
                landed: vec![changeset(30), changeset(31)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("b"),
                kind: ConflictKind::DeleteChange,
                landed: vec![changeset(32)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("c/d"),
                kind: ConflictKind::Nested,
                landed: Vec::new(),
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("README.md"),
                kind: ConflictKind::Case {
                    other: path("Readme.md"),
                },
                landed: vec![changeset(33)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("con.txt"),
                kind: ConflictKind::Reserved,
                landed: Vec::new(),
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("src/lib.rs"),
                kind: ConflictKind::BothChanged,
                landed: vec![changeset(39)],
                tried: vec![Step::Realign, Step::Union, Step::Syntax],
                context: None,
            },
            Conflict {
                path: path("logo.png"),
                kind: ConflictKind::Binary,
                landed: vec![changeset(39)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("run.sh"),
                kind: ConflictKind::Kind,
                landed: vec![changeset(39)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("data.csv"),
                kind: ConflictKind::TooLarge,
                landed: vec![changeset(39)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("late.rs"),
                kind: ConflictKind::TimeLimit,
                landed: vec![changeset(39)],
                tried: Vec::new(),
                context: None,
            },
            Conflict {
                path: path("Cargo.lock"),
                kind: ConflictKind::NeedsCommand,
                landed: vec![changeset(39)],
                tried: vec![Step::Realign, Step::Ours],
                context: None,
            },
        ]),
        LandRefusal::Busy,
        LandRefusal::Conflicts(Vec::new()),
        LandRefusal::StackHasMerge { id: changeset(34) },
        LandRefusal::Snapshot { id: changeset(35) },
        LandRefusal::AlreadyLanded {
            id: changeset(36),
            landed: changeset(37),
        },
        LandRefusal::FileTooLarge {
            id: changeset(38),
            path: path("big.bin"),
            size: 3 << 30,
            max: 2 << 30,
        },
        LandRefusal::TooManyFiles {
            count: 1_000_001,
            max: 1_000_000,
        },
        LandRefusal::StackTooLong { len: 401, max: 400 },
        LandRefusal::Unsupported,
    ];
    refusals.extend(rule_refusals());
    refusals
}

/// The refusals of lands by the rules of a ref.
fn rule_refusals() -> Vec<LandRefusal> {
    vec![
        LandRefusal::SquashRequired,
        LandRefusal::Unapproved {
            kind: AttestationKind::approval(),
            changesets: vec![
                Unapproved {
                    id: changeset(40),
                    patch: PatchId::from_hash(hash(41)),
                    approvals: 0,
                    needed: 2,
                    uncounted: [
                        NotCounted::Revoked,
                        NotCounted::Expired,
                        NotCounted::NotWriter,
                        NotCounted::NotApprover,
                        NotCounted::Own,
                        NotCounted::PersonRefused,
                        NotCounted::AgentRefused,
                        NotCounted::ModelRefused,
                        NotCounted::SamePerson,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(n, why)| Uncounted {
                        by: format!("user-{n}"),
                        agent: match n % 3 {
                            0 => None,
                            1 => Some(agent("acme,large,2.1", None)),
                            _ => Some(agent("example,base,1.0-rc", Some("run-7"))),
                        },
                        why,
                    })
                    .collect(),
                },
                Unapproved {
                    id: changeset(42),
                    patch: PatchId::from_hash(hash(43)),
                    approvals: 1,
                    needed: 2,
                    uncounted: Vec::new(),
                },
            ],
        },
        LandRefusal::Untested {
            tree: TreeId::from_hash(hash(44)),
            kind: AttestationKind::new("ci/linux").unwrap(),
        },
        LandRefusal::Conflicted {
            changeset: changeset(45),
            paths: vec![path("src/lib.rs")],
        },
    ]
}

fn ref_rules_refusals() -> Vec<RefRulesRefusal> {
    vec![
        RefRulesRefusal::NotKept,
        RefRulesRefusal::Approvals { count: 0, max: 64 },
        RefRulesRefusal::TooManyPaths { count: 65, max: 64 },
        RefRulesRefusal::LandsOnly { name: name("main") },
        RefRulesRefusal::NoTesters,
        RefRulesRefusal::TooManyUsers { count: 65, max: 64 },
        RefRulesRefusal::BadUser {
            user: "a,b".to_owned(),
        },
        RefRulesRefusal::TwiceInApproveBy { user: None },
        RefRulesRefusal::TwiceInApproveBy {
            user: Some("bob".to_owned()),
        },
        RefRulesRefusal::TooManyModels { count: 17, max: 16 },
        RefRulesRefusal::ModelsForPerson { user: None },
        RefRulesRefusal::ModelsForPerson {
            user: Some("cleo".to_owned()),
        },
    ]
}

fn region(text: &str) -> urd_store::RegionId {
    urd_store::RegionId::new(text).unwrap()
}

fn region_refusals() -> Vec<RegionRefusal> {
    vec![
        RegionRefusal::FolderTaken {
            other: region("deploy"),
        },
        RegionRefusal::FolderInHistory {
            changeset: changeset(30),
        },
        RegionRefusal::FolderFixed {
            folder: path("deploy/keys"),
        },
        RegionRefusal::BadUser {
            user: "a,b".to_owned(),
        },
        RegionRefusal::TooLarge {
            len: 1 << 21,
            max: 1 << 20,
        },
    ]
}

fn attestation_refusals() -> Vec<AttestationRefusal> {
    vec![
        AttestationRefusal::NotKept,
        AttestationRefusal::NoUser,
        AttestationRefusal::BadUser {
            user: "a,b".to_owned(),
        },
        AttestationRefusal::NoteTooLong {
            len: 5000,
            max: 4096,
        },
        AttestationRefusal::Missing {
            subject: Subject::Change(PatchId::from_hash(hash(26))),
            kind: AttestationKind::approval(),
            by: "ada".to_owned(),
        },
        AttestationRefusal::Missing {
            subject: Subject::Tree(TreeId::from_hash(hash(27))),
            kind: AttestationKind::new("ci/linux").unwrap(),
            by: "ci".to_owned(),
        },
        AttestationRefusal::NotAuthor {
            by: "grace".to_owned(),
        },
    ]
}

#[allow(clippy::too_many_lines, reason = "one refusal after another")]
fn refusals() -> Vec<Refusal> {
    let mut refusals = vec![
        Refusal::TooManyItems {
            count: 1025,
            max: 1024,
        },
        Refusal::TooManyBytes {
            bytes: 1 << 27,
            max: 1 << 26,
        },
        Refusal::EmptyBatch,
        Refusal::ZeroLimit,
        Refusal::UnknownTree {
            tree: TreeId::from_hash(hash(11)),
        },
        Refusal::TooWide {
            include: 20_000,
            exclude: 1,
            max: 16_384,
        },
        Refusal::UnknownChangeset(changeset(12)),
        Refusal::RefClash {
            name: name("main/x"),
            other: name("main"),
        },
        Refusal::TagClash {
            name: name("v1"),
            other: name("v1/rc"),
        },
        Refusal::NotForward {
            name: name("main"),
            head: changeset(13),
            to: changeset(14),
        },
        Refusal::Conflicted {
            changeset: changeset(15),
            paths: vec![path("a"), path("d/e")],
        },
        Refusal::TagExists {
            name: name("v2"),
            there: Box::new(Tag {
                changeset: changeset(15),
                annotation: None,
            }),
        },
        Refusal::TagTooLarge {
            len: 70_000,
            max: 65_536,
        },
        Refusal::SourceDeclared {
            source: SourceName::new("git").unwrap(),
            recorded: hash(16),
        },
        Refusal::Undeclared {
            source: SourceName::new("hg").unwrap(),
        },
        Refusal::MapUnknown {
            index: 1,
            id: SourceId::new(vec![1, 2, 3]).unwrap(),
            changeset: changeset(17),
        },
        Refusal::MapConflict {
            index: 2,
            id: SourceId::new(vec![4, 5]).unwrap(),
            mapped: changeset(18),
            given: changeset(19),
        },
        Refusal::WorkspaceExists {
            name: WorkspaceName::new("work").unwrap(),
            owner: Some("ada".to_owned()),
        },
        Refusal::WorkspaceExists {
            name: WorkspaceName::default_workspace(),
            owner: None,
        },
        Refusal::NoSuchVersion {
            name: WorkspaceName::new("work").unwrap(),
            version: 41,
        },
        Refusal::NotOwner {
            name: WorkspaceName::new("work").unwrap(),
            owner: Some("ada".to_owned()),
        },
        Refusal::NotOwner {
            name: WorkspaceName::default_workspace(),
            owner: None,
        },
        Refusal::OwnerTooLong { len: 300, max: 255 },
        Refusal::UnknownRegion {
            region: urd_store::RegionId::new("hr.pay").unwrap(),
        },
        Refusal::NotReader {
            region: region("hr"),
        },
        Refusal::NotWriter {
            region: region("pay"),
        },
        Refusal::ChangedDuringCall,
        Refusal::NoSuchParent {
            changeset: changeset(13),
            parent: 3,
            parents: 2,
        },
        Refusal::MergeNeedsParent {
            changeset: changeset(14),
            parents: 3,
        },
        Refusal::CopyFromMissing {
            path: RepoPath::new("src/b.txt").unwrap(),
            from: RepoPath::new("src/a.txt").unwrap(),
        },
        Refusal::Conflicts {
            conflicts: [
                MergeConflictKind::Content,
                MergeConflictKind::Binary,
                MergeConflictKind::TooLarge,
                MergeConflictKind::Removed,
                MergeConflictKind::Kind,
                MergeConflictKind::Directory,
            ]
            .into_iter()
            .enumerate()
            .map(|(n, kind)| MergeConflict {
                path: RepoPath::new(format!("f{n}")).unwrap(),
                kind,
            })
            .collect(),
            more: true,
        },
    ];
    refusals.extend(region_refusals().into_iter().map(|why| Refusal::Region {
        region: region("ops"),
        why,
    }));
    refusals.extend(attestation_refusals().into_iter().map(Refusal::Attestation));
    refusals.extend(ref_rules_refusals().into_iter().map(Refusal::RefRules));
    refusals.extend(
        objects()
            .into_iter()
            .enumerate()
            .map(|(index, error)| Refusal::NotAChangeList { index, error }),
    );
    refusals.extend(
        changeset_refusals()
            .into_iter()
            .enumerate()
            .map(|(index, why)| Refusal::Changeset {
                index,
                id: changeset(20),
                why: Box::new(why),
            }),
    );
    refusals.extend(
        land_refusals()
            .into_iter()
            .map(|why| Refusal::Land(Box::new(why))),
    );
    refusals.extend(
        amend_refusals()
            .into_iter()
            .map(|why| Refusal::Amend(Box::new(why))),
    );
    refusals.extend(
        sync_refusals()
            .into_iter()
            .map(|why| Refusal::Sync(Box::new(why))),
    );
    refusals
}

/// A conflict with all of its context.
fn with_context() -> Conflict {
    let file = |n: u8, kind| urd_types::tree::File {
        content: ContentId::from_hash(hash(n)),
        size: u64::from(n) * 10,
        kind,
    };
    Conflict {
        path: path("src/lib.rs"),
        kind: ConflictKind::BothChanged,
        landed: vec![changeset(50)],
        tried: vec![Step::Realign],
        context: Some(Box::new(urd_engine::ConflictContext {
            base: Some(file(51, urd_types::changeset::FileKind::Regular)),
            ours: None,
            theirs: Some(file(52, urd_types::changeset::FileKind::Executable)),
            hunks: vec![urd_engine::ConflictHunk {
                base: 4..5,
                ours: 4..6,
                theirs: 3..3,
                ours_text: b"ours\n\xff".to_vec(),
                theirs_text: Vec::new(),
                cut: true,
            }],
            more_hunks: true,
            why: vec![urd_engine::OtherChange {
                id: changeset(50),
                change: Some(urd_types::id::ChangeId::from_bytes([7; 16])),
                message: "why it changed".to_owned(),
                author: urd_types::changeset::Person {
                    name: "ada".to_owned(),
                    email: "ada@example.org".to_owned(),
                },
                plans: vec![urd_engine::AttachmentName::new("design.md").unwrap()],
            }],
        })),
    }
}

fn sync_refusals() -> Vec<urd_engine::SyncRefusal> {
    use urd_engine::SyncRefusal;
    let mut empty = with_context();
    empty.context = Some(Box::default());
    vec![
        SyncRefusal::StackHasMerge { id: changeset(53) },
        SyncRefusal::Snapshot { id: changeset(54) },
        SyncRefusal::StackTooLong { len: 251, max: 250 },
        SyncRefusal::Clashes {
            conflicts: vec![with_context(), empty],
        },
        SyncRefusal::Unsupported,
    ]
}

fn amend_refusals() -> Vec<AmendRefusal> {
    let conflicts = match land_refusals().into_iter().next() {
        Some(LandRefusal::Conflicts(conflicts)) => conflicts,
        _ => Vec::new(),
    };
    vec![
        AmendRefusal::NotInStack {
            changeset: changeset(40),
        },
        AmendRefusal::Conflicts {
            above: changeset(41),
            conflicts,
        },
        AmendRefusal::Conflicts {
            above: changeset(42),
            conflicts: Vec::new(),
        },
        AmendRefusal::StackHasMerge { id: changeset(43) },
        AmendRefusal::Snapshot { id: changeset(44) },
        AmendRefusal::StackTooLong { len: 251, max: 250 },
        AmendRefusal::Unsupported,
    ]
}

fn stores() -> Vec<StoreError> {
    let mut errors = vec![
        StoreError::WrongId {
            ty: ObjectType::Content,
            given: hash(21),
            actual: hash(22),
        },
        StoreError::ObjectTooLong {
            ty: ObjectType::Changeset,
            id: hash(23),
            len: 1 << 27,
        },
        StoreError::InvalidKey { len: 0 },
        StoreError::ValueTooLong {
            key: b"k".to_vec(),
            len: 1 << 21,
        },
        StoreError::RecordConflict {
            key: b"r".to_vec(),
            existing: b"old".to_vec(),
        },
        StoreError::TooManyKeys {
            count: 2000,
            max: 1024,
        },
        StoreError::WrongType {
            id: hash(24),
            expected: ObjectType::Tree,
            found: ObjectType::TreeShard,
        },
        StoreError::Failed(cause("the disk is full")),
    ];
    errors.extend(objects().into_iter().map(|error| StoreError::Undecodable {
        id: hash(25),
        ty: ObjectType::Changeset,
        error,
    }));
    errors
}

/// Every kind of error of the system that a store of the state may give.
fn io_kinds() -> Vec<io::ErrorKind> {
    use io::ErrorKind as K;
    vec![
        K::NotFound,
        K::PermissionDenied,
        K::ConnectionRefused,
        K::ConnectionReset,
        K::ConnectionAborted,
        K::NotConnected,
        K::AddrInUse,
        K::AddrNotAvailable,
        K::BrokenPipe,
        K::AlreadyExists,
        K::WouldBlock,
        K::InvalidInput,
        K::InvalidData,
        K::TimedOut,
        K::WriteZero,
        K::Interrupted,
        K::Unsupported,
        K::UnexpectedEof,
        K::OutOfMemory,
        K::StorageFull,
        K::ReadOnlyFilesystem,
        K::QuotaExceeded,
        K::FileTooLarge,
        K::ResourceBusy,
        K::Deadlock,
        K::HostUnreachable,
        K::NetworkUnreachable,
        K::NetworkDown,
        K::NotADirectory,
        K::IsADirectory,
        K::DirectoryNotEmpty,
        K::StaleNetworkFileHandle,
        K::TooManyLinks,
        K::ArgumentListTooLong,
        K::CrossesDevices,
        K::ExecutableFileBusy,
        K::InvalidFilename,
        K::NotSeekable,
        K::Other,
    ]
}

fn metas() -> Vec<MetaError> {
    let mut errors = vec![
        MetaError::Invalid(InvalidTxn::TooManyOps {
            count: 300,
            max: 256,
        }),
        MetaError::Invalid(InvalidTxn::KeyLength {
            at: Part::Condition(1),
            len: 2000,
            max: 1024,
        }),
        MetaError::Invalid(InvalidTxn::KeyLength {
            at: Part::Write(2),
            len: 0,
            max: 1024,
        }),
        MetaError::Invalid(InvalidTxn::ValueTooLong {
            at: 3,
            len: 1 << 21,
            max: 1 << 20,
        }),
        MetaError::Invalid(InvalidTxn::PrefixTooLong {
            at: 4,
            len: 2000,
            max: 1024,
        }),
        MetaError::Invalid(InvalidTxn::TooLarge {
            bytes: 1 << 25,
            max: 1 << 24,
        }),
        MetaError::Invalid(InvalidTxn::KeyWrittenTwice {
            first: 2,
            second: 5,
        }),
        MetaError::ReadOnly,
        MetaError::Corrupt("a page does not read".into()),
        MetaError::Poisoned,
        MetaError::Closed,
        MetaError::RevisionExhausted,
        MetaError::Internal("a lock was lost".into()),
    ];
    errors.extend(
        io_kinds()
            .into_iter()
            .map(|kind| MetaError::Io(Arc::new(io::Error::new(kind, format!("{kind:?} here"))))),
    );
    errors
}

fn state_problems() -> Vec<StateProblem> {
    let mut problems = vec![
        StateProblem::NotAMap,
        StateProblem::UnknownField(1),
        StateProblem::MissingField(2),
        StateProblem::Malformed(3),
        StateProblem::UnknownCause(4),
        StateProblem::Inconsistent,
        StateProblem::MissingRule(5),
        StateProblem::UnknownRule(6),
        StateProblem::NotCanonical,
    ];
    problems.extend(cbor().into_iter().map(StateProblem::Cbor));
    problems
}

fn record_problems() -> Vec<RecordProblem> {
    let mut problems = vec![
        RecordProblem::NotAMap,
        RecordProblem::UnknownField(1),
        RecordProblem::MissingField(2),
        RecordProblem::Malformed(3),
        RecordProblem::WrongLength(31),
    ];
    problems.extend(cbor().into_iter().map(RecordProblem::Cbor));
    problems
}

fn derives() -> Vec<DeriveError> {
    let whats = [
        What::Changeset,
        What::Tree,
        What::FileChanges,
        What::Mapping,
        What::Content,
        What::GitTreeRecord,
    ];
    let mut errors = vec![
        DeriveError::MissingNamed {
            id: changeset(26),
            needed_by: changeset(27),
        },
        DeriveError::Conflict {
            name: "git-tree",
            version: 1,
            changeset: changeset(28),
            stored: b"one".to_vec(),
            derived: b"two".to_vec(),
        },
    ];
    errors.extend(
        whats
            .iter()
            .map(|&what| DeriveError::Missing { what, id: hash(29) }),
    );
    errors.extend(whats.iter().map(|&what| DeriveError::Damaged {
        what,
        id: hash(30),
        cause: cause("the tree does not read"),
    }));
    errors.extend(trees().into_iter().map(DeriveError::Refused));
    errors.extend(stores().into_iter().map(DeriveError::Store));
    errors
}

fn contents() -> Vec<ContentError> {
    let info = |size, git: Option<u8>| ContentInfo {
        size,
        git: git.map(|n| Oid::from_sha1([n; 20])),
    };
    let mut errors = vec![
        ContentError::WrongInfo {
            content: ContentId::from_hash(hash(31)),
            stored: info(3, None),
            actual: info(4, Some(1)),
        },
        ContentError::WrongBytes {
            content: ContentId::from_hash(hash(32)),
            found: ContentId::from_hash(hash(33)),
        },
        ContentError::GitCollision {
            blob: Oid::from_sha1([2; 20]),
            holder: ContentId::from_hash(hash(34)),
            content: ContentId::from_hash(hash(35)),
        },
    ];
    errors.extend(record_problems().into_iter().map(|problem| {
        ContentError::Record(RecordError {
            key: b"info".to_vec(),
            problem,
        })
    }));
    errors.extend(stores().into_iter().map(ContentError::Store));
    errors
}

fn damages() -> Vec<Damage> {
    let mut damages = vec![
        Damage::IndexKey { key: b"i".to_vec() },
        Damage::NameKey { key: b"n".to_vec() },
        Damage::Directory { key: b"d".to_vec() },
        Damage::MapKey { key: b"m".to_vec() },
        Damage::LogEntry { key: b"l".to_vec() },
    ];
    damages.extend(state_problems().into_iter().map(|problem| {
        Damage::State(StateError {
            key: b"ws/default".to_vec(),
            problem,
        })
    }));
    damages.extend(derives().into_iter().map(Damage::Derived));
    damages.extend(reads().into_iter().map(|error| Damage::Tree {
        root: TreeId::from_hash(hash(36)),
        error,
    }));
    damages.extend(reads().into_iter().map(|error| Damage::ChangeList {
        top: FileChangeListId::from_hash(hash(37)),
        error,
    }));
    damages.extend(contents().into_iter().map(Damage::Content));
    damages.extend(stores().into_iter().map(Damage::Objects));
    damages.extend(metas().into_iter().map(Damage::Meta));
    for (before, after) in [
        (None, None),
        (Some(TreeId::from_hash(hash(38))), None),
        (None, Some(TreeId::from_hash(hash(39)))),
    ] {
        for side in [Side::Before, Side::After] {
            damages.push(Damage::Diff {
                before,
                after,
                error: DiffError::<Infallible>::Read {
                    side,
                    error: ReadError::Missing(hash(40)),
                },
            });
        }
        damages.extend(paths().into_iter().map(|error| Damage::Diff {
            before,
            after,
            error: DiffError::Path(error),
        }));
    }
    damages
}

/// Every error a repository gives.
fn catalogue() -> Vec<Error> {
    let mut errors = vec![
        Error::Unknown(changeset(41)),
        Error::Moved { now: None },
        Error::Moved {
            now: Some(Workspace {
                head: Some(changeset(42)),
                version: 7,
            }),
        },
        Error::Moved {
            now: Some(Workspace {
                head: None,
                version: 1,
            }),
        },
        Error::RefMoved { now: None },
        Error::RefMoved {
            now: Some(Ref {
                head: changeset(43),
                rules: RefRules {
                    moves: Moves::Anywhere,
                    ..RefRules::default()
                },
                version: 3,
            }),
        },
    ];
    errors.extend(refusals().into_iter().map(Error::Refused));
    errors.extend(
        stores()
            .into_iter()
            .map(|error| Error::Failed(Failure::Objects(error))),
    );
    errors.extend(
        metas()
            .into_iter()
            .map(|error| Error::Failed(Failure::Meta(error))),
    );
    errors.extend(
        damages()
            .into_iter()
            .map(|damage| Error::Damaged(Box::new(damage))),
    );
    errors
}

#[test]
fn every_error_of_a_repository_comes_back_as_itself() {
    let errors = catalogue();
    assert!(errors.len() > 500, "{} errors", errors.len());
    run(async {
        let env = RealEnv::new();
        let repos: Vec<(String, Arc<Fails>)> = errors
            .iter()
            .enumerate()
            .map(|(i, error)| (format!("r{i}"), Arc::new(Fails::new(error.clone()))))
            .collect();
        let server = Server::start(
            &env,
            repos
                .iter()
                .map(|(name, repo)| (name.as_str(), Arc::clone(repo)))
                .collect(),
        )
        .await;
        for (i, error) in errors.iter().enumerate() {
            let client = server.client(&env, &format!("r{i}"));
            let answer = client.reference(&name("main")).await.unwrap_err();
            assert_eq!(format!("{answer:?}"), format!("{error:?}"));
            assert_eq!(answer.to_string(), error.to_string());
            assert_eq!(answer.is_retry(), error.is_retry(), "{error:?}");
        }
        server.stop().await;
    });
}

#[test]
fn a_repository_the_server_does_not_have_is_a_failure_of_transport() {
    run(async {
        let env = RealEnv::new();
        let server = Server::start(
            &env,
            vec![("mono", Arc::new(Fails::new(Error::Unknown(changeset(1)))))],
        )
        .await;
        for missing in ["other", "mono/deeper", "mon"] {
            let answer = server.client(&env, missing).reference(&name("main")).await;
            match answer {
                Err(Error::Transport(Transport {
                    kind: TransportKind::NoRepository,
                    ..
                })) => {}
                other => panic!("{missing}: {other:?}"),
            }
        }
        server.stop().await;
    });
}

#[test]
fn a_failure_of_the_network_behind_a_server_is_not_its_repository_s_answer() {
    run(async {
        let env = RealEnv::new();
        let behind = Error::Transport(Transport {
            kind: TransportKind::Broken,
            detail: "reset".into(),
        });
        let server = Server::start(&env, vec![("mono", Arc::new(Fails::new(behind)))]).await;
        let answer = server.client(&env, "mono").reference(&name("main")).await;
        match answer {
            Err(Error::Transport(Transport {
                kind: TransportKind::Rejected,
                detail,
            })) => assert!(detail.contains("reset"), "{detail}"),
            other => panic!("{other:?}"),
        }
        server.stop().await;
    });
}

#[test]
fn a_name_an_error_holds_comes_back_up_to_its_bound() {
    let at_bound: &'static str = Box::leak("n".repeat(128).into_boxed_str());
    let past: &'static str = Box::leak("p".repeat(129).into_boxed_str());
    let refusal = |name: &'static str| {
        Error::Refused(Refusal::NotAChangeList {
            index: 0,
            error: ObjectError::Malformed(name),
        })
    };
    run(async {
        let env = RealEnv::new();
        let server = Server::start(
            &env,
            vec![
                ("at", Arc::new(Fails::new(refusal(at_bound)))),
                ("past", Arc::new(Fails::new(refusal(past)))),
            ],
        )
        .await;
        for (repo, expected) in [("at", at_bound), ("past", "(a name the server gave)")] {
            let answer = server
                .client(&env, repo)
                .reference(&name("main"))
                .await
                .unwrap_err();
            assert_eq!(format!("{answer:?}"), format!("{:?}", refusal(expected)));
        }
        server.stop().await;
    });
}

#[test]
fn the_code_of_a_refusal_says_whether_the_caller_or_the_call_is_wrong() {
    use connectrpc::ErrorCode;
    let code = |refusal: Refusal| urd_rpc::connect_error(&Error::Refused(refusal)).code;
    // A changeset that changes a region its maker does not write: a question of who calls.
    // Any other refusal of a changeset: of what the call holds.
    for why in changeset_refusals() {
        let expected = if matches!(why, ChangesetRefusal::NotWriter { .. }) {
            ErrorCode::PermissionDenied
        } else {
            ErrorCode::InvalidArgument
        };
        let refusal = Refusal::Changeset {
            index: 0,
            id: changeset(20),
            why: Box::new(why.clone()),
        };
        assert_eq!(code(refusal), expected, "{why:?}");
    }
    // A change of a region refused for a user's name or its size: of what the call holds;
    // for what the repository holds: a precondition.
    for why in region_refusals() {
        let expected = if matches!(
            why,
            RegionRefusal::BadUser { .. } | RegionRefusal::TooLarge { .. }
        ) {
            ErrorCode::InvalidArgument
        } else {
            ErrorCode::FailedPrecondition
        };
        let refusal = Refusal::Region {
            region: region("ops"),
            why: why.clone(),
        };
        assert_eq!(code(refusal), expected, "{why:?}");
    }
    // A land that breaks a rule of lands: what the repository holds says no, a
    // precondition, whatever the rule.
    // A land the ref moved under while it merged, each time: sent again, it may land.
    for why in land_refusals() {
        let expected = if why == LandRefusal::Busy {
            ErrorCode::Aborted
        } else {
            ErrorCode::FailedPrecondition
        };
        let refusal = Refusal::Land(Box::new(why.clone()));
        assert_eq!(code(refusal), expected, "{why:?}");
    }
    // An amend: what the repository holds says no, but for a stack too long, which no
    // repository takes, and a repository that does not amend.
    for why in amend_refusals() {
        let expected = match why {
            AmendRefusal::StackTooLong { .. } => ErrorCode::InvalidArgument,
            AmendRefusal::Unsupported => ErrorCode::Unimplemented,
            _ => ErrorCode::FailedPrecondition,
        };
        let refusal = Refusal::Amend(Box::new(why.clone()));
        assert_eq!(code(refusal), expected, "{why:?}");
    }
    // A sync: what the repository holds says no, but a repository that does not sync.
    for why in sync_refusals() {
        let expected = match why {
            urd_engine::SyncRefusal::Unsupported => ErrorCode::Unimplemented,
            _ => ErrorCode::FailedPrecondition,
        };
        let refusal = Refusal::Sync(Box::new(why.clone()));
        assert_eq!(code(refusal), expected, "{why:?}");
    }
    // A ref onto a conflicted changeset: the state of the repository.
    let conflicted = Refusal::Conflicted {
        changeset: changeset(55),
        paths: vec![path("a")],
    };
    assert_eq!(code(conflicted), ErrorCode::FailedPrecondition);
}

#[test]
fn the_code_of_a_refused_attestation_says_what_is_wrong() {
    use connectrpc::ErrorCode;
    let code = |why: AttestationRefusal| {
        urd_rpc::connect_error(&Error::Refused(Refusal::Attestation(why))).code
    };
    let expected = [
        ErrorCode::Unimplemented,
        ErrorCode::FailedPrecondition,
        ErrorCode::FailedPrecondition,
        ErrorCode::InvalidArgument,
        ErrorCode::NotFound,
        ErrorCode::NotFound,
        ErrorCode::PermissionDenied,
    ];
    let whys = attestation_refusals();
    assert_eq!(whys.len(), expected.len());
    for (why, expected) in whys.into_iter().zip(expected) {
        assert_eq!(code(why.clone()), expected, "{why:?}");
    }
}

#[test]
fn the_code_of_refused_rules_of_a_ref_says_what_is_wrong() {
    use connectrpc::ErrorCode;
    let code =
        |why: RefRulesRefusal| urd_rpc::connect_error(&Error::Refused(Refusal::RefRules(why))).code;
    // Not kept: a server of an earlier version; a bound broken, no user or a bad one, who
    // approves said twice for one user or with models for a person: of what the call
    // holds; a move of a ref kept for lands: what the repository holds says no.
    let expected = [
        ErrorCode::Unimplemented,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::FailedPrecondition,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidArgument,
    ];
    let whys = ref_rules_refusals();
    assert_eq!(whys.len(), expected.len());
    for (why, expected) in whys.into_iter().zip(expected) {
        assert_eq!(code(why.clone()), expected, "{why:?}");
    }
}
