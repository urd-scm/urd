//! Properties of changesets and trees, checked on generated values.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use urd_types::Hash;
use urd_types::changeset::{
    Changeset, FileChange, FileKind, Person, Provenance, Signature, SignatureScheme, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{Entry, Rollup, Tree, TreeRoot};

fn hash() -> impl Strategy<Value = Hash> {
    any::<[u8; 32]>().prop_map(Hash::from_bytes)
}

/// Names from a small alphabet, so generated paths often share prefixes and nest, plus
/// arbitrary Unicode names.
fn name() -> impl Strategy<Value = Name> {
    prop_oneof![
        3 => "[ab.\\-]{1,3}",
        1 => "[^/\\x00]{1,8}",
    ]
    .prop_filter_map("not a valid name", |s| Name::new(s).ok())
}

fn path() -> impl Strategy<Value = RepoPath> {
    vec(name(), 1..4).prop_map(|names| {
        let mut names = names.into_iter();
        let first = RepoPath::from(names.next().unwrap());
        names.fold(first, |path, name| path.join(&name).unwrap())
    })
}

fn person() -> impl Strategy<Value = Person> {
    (any::<String>(), any::<String>()).prop_map(|(name, email)| Person { name, email })
}

fn timestamp() -> impl Strategy<Value = Timestamp> {
    (any::<i64>(), any::<i16>()).prop_map(|(millis, offset_minutes)| Timestamp {
        millis,
        offset_minutes,
    })
}

fn kind() -> impl Strategy<Value = FileKind> {
    prop_oneof![
        Just(FileKind::Regular),
        Just(FileKind::Executable),
        Just(FileKind::Symlink),
    ]
}

fn extra() -> impl Strategy<Value = BTreeMap<String, Vec<u8>>> {
    btree_map(any::<String>(), vec(any::<u8>(), 0..8), 0..3)
}

fn provenance() -> impl Strategy<Value = Provenance> {
    (
        any::<String>(),
        any::<Option<String>>(),
        any::<Option<String>>(),
        proptest::option::of(person()),
        proptest::option::of(hash()),
        extra(),
    )
        .prop_map(
            |(agent, model, session, on_behalf_of, transcript, extra)| Provenance {
                agent,
                model,
                session,
                on_behalf_of,
                transcript: transcript.map(ContentId::from_hash),
                extra,
            },
        )
}

/// A file change; a copy's source changeset is picked among `parents`, if any.
fn file_change(parents: Vec<ChangesetId>) -> impl Strategy<Value = FileChange> {
    let copy_from = if parents.is_empty() {
        Just(None).boxed()
    } else {
        proptest::option::of((path(), proptest::sample::select(parents))).boxed()
    };
    prop_oneof![
        1 => Just(FileChange::Delete),
        3 => (hash(), any::<u64>(), kind(), copy_from).prop_map(|(h, size, kind, copy_from)| {
            FileChange::Change { content: ContentId::from_hash(h), size, kind, copy_from }
        }),
    ]
}

/// Valid changesets: generated freely, then nested changes are dropped where the outer
/// change is not a deletion.
fn changeset() -> impl Strategy<Value = Changeset> {
    proptest::collection::btree_set(hash(), 0..3)
        .prop_map(|set| {
            set.into_iter()
                .map(ChangesetId::from_hash)
                .collect::<Vec<_>>()
        })
        .prop_flat_map(|parents| {
            let changes = btree_map(path(), file_change(parents.clone()), 0..6);
            let meta = (
                person(),
                timestamp(),
                proptest::option::of(person()),
                proptest::option::of(timestamp()),
                any::<String>(),
            );
            let rest = (
                proptest::option::of(any::<[u8; 16]>()),
                proptest::option::of(provenance()),
                any::<bool>(),
                extra(),
                proptest::option::of(vec(any::<u8>(), 0..8)),
            );
            (Just(parents), changes, meta, rest)
        })
        .prop_map(|(parents, changes, meta, rest)| {
            let (author, author_time, committer, commit_time, message) = meta;
            let (change_id, provenance, snapshot, extra, signature) = rest;
            let mut cs = Changeset::new(author, author_time);
            cs.parents = parents;
            cs.committer = committer;
            cs.commit_time = commit_time;
            cs.message = message;
            cs.file_changes = drop_nested(changes).into();
            cs.change_id = change_id.map(ChangeId::from_bytes);
            cs.provenance = provenance;
            cs.snapshot = snapshot;
            cs.extra = extra;
            cs.signature = signature.map(|bytes| Signature {
                scheme: SignatureScheme::SshSig,
                bytes,
            });
            cs
        })
}

/// Drops every change nested under a change that is not a deletion.
fn drop_nested(changes: BTreeMap<RepoPath, FileChange>) -> BTreeMap<RepoPath, FileChange> {
    let mut kept: BTreeMap<RepoPath, FileChange> = BTreeMap::new();
    for (path, change) in changes {
        let blocked = kept.iter().any(|(outer, outer_change)| {
            outer.is_ancestor_of(&path) && *outer_change != FileChange::Delete
        });
        if !blocked {
            kept.insert(path, change);
        }
    }
    kept
}

fn tree() -> impl Strategy<Value = Tree> {
    let entry = prop_oneof![
        (hash(), any::<u64>(), kind()).prop_map(|(h, size, kind)| Entry::File {
            content: ContentId::from_hash(h),
            size,
            kind,
        }),
        (hash(), any::<(u64, u64, u64)>()).prop_map(|(h, (files, dirs, bytes))| Entry::Dir {
            tree: TreeId::from_hash(h),
            rollup: Rollup { files, dirs, bytes },
        }),
    ];
    btree_map(name(), entry, 0..8).prop_map(|entries| Tree { entries })
}

/// A valid encoding with one random edit: a byte changed, removed or inserted, or the end
/// cut off.
fn mutate(mut bytes: Vec<u8>, at: prop::sample::Index, byte: u8, edit: u8) -> Vec<u8> {
    let i = at.index(bytes.len());
    match edit % 4 {
        0 => bytes[i] = byte,
        1 => {
            bytes.remove(i);
        }
        2 => bytes.insert(i, byte),
        _ => bytes.truncate(i),
    }
    bytes
}

proptest! {
    #[test]
    fn changesets_round_trip(cs in changeset()) {
        prop_assert_eq!(cs.validate(), Ok(()));
        let bytes = cs.to_bytes();
        prop_assert_eq!(Changeset::from_bytes(&bytes).unwrap(), cs);
    }

    #[test]
    fn accepted_changesets_are_canonical(
        cs in changeset(),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        edit in any::<u8>(),
    ) {
        let bytes = mutate(cs.to_bytes(), at, byte, edit);
        if let Ok(decoded) = Changeset::from_bytes(&bytes) {
            prop_assert_eq!(decoded.to_bytes(), bytes);
        }
    }

    #[test]
    fn trees_round_trip(t in tree()) {
        let root = TreeRoot::Flat(t);
        prop_assert_eq!(TreeRoot::from_bytes(&root.to_bytes()).unwrap(), root);
    }

    #[test]
    fn accepted_trees_are_canonical(
        t in tree(),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        edit in any::<u8>(),
    ) {
        let bytes = mutate(TreeRoot::Flat(t).to_bytes(), at, byte, edit);
        if let Ok(decoded) = TreeRoot::from_bytes(&bytes) {
            prop_assert_eq!(decoded.to_bytes(), bytes);
        }
    }

    #[test]
    fn decoding_random_bytes_never_panics(bytes in vec(any::<u8>(), 0..256)) {
        let _ = Changeset::from_bytes(&bytes);
        let _ = TreeRoot::from_bytes(&bytes);
    }
}
