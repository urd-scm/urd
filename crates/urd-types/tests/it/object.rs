//! Specification of `urd_types::object`: object types and how each one is identified.

use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::{ChangesetId, ChunkId, ContentId, TreeId};
use urd_types::object::{FORMAT_VERSION, Object, ObjectType};
use urd_types::tree::{Tree, TreeRoot};
use urd_types::{Domain, Hash};

const ALL_TYPES: [ObjectType; 4] = [
    ObjectType::Content,
    ObjectType::Chunk,
    ObjectType::Changeset,
    ObjectType::Tree,
];

#[test]
fn tags_are_frozen() {
    let tags = ALL_TYPES.map(ObjectType::tag);
    assert_eq!(tags, [0x01, 0x03, 0x10, 0x20]);
    for ty in ALL_TYPES {
        assert_eq!(ObjectType::from_tag(ty.tag()), Some(ty));
    }
    for unknown in [0x00, 0x02, 0x30, 0xff] {
        assert_eq!(ObjectType::from_tag(unknown), None, "{unknown:#04x}");
    }
}

#[test]
fn each_type_hashes_in_its_domain() {
    let pairs = [
        (ObjectType::Content, Domain::Content),
        (ObjectType::Chunk, Domain::Chunk),
        (ObjectType::Changeset, Domain::Changeset),
        (ObjectType::Tree, Domain::Tree),
    ];
    for (ty, domain) in pairs {
        assert_eq!(ty.domain(), domain);
        assert_eq!(ty.hash(b"bytes"), Hash::of(domain, b"bytes"));
    }
}

#[test]
fn raw_objects_are_their_bytes() {
    // File contents and chunks are stored as they are: no envelope, and the id is the hash
    // of exactly those bytes.
    assert!(!ObjectType::Content.has_envelope());
    assert!(!ObjectType::Chunk.has_envelope());
    assert_eq!(
        ObjectType::Content.hash(b"abc"),
        ContentId::of(b"abc").hash()
    );
    assert_eq!(ObjectType::Chunk.hash(b"abc"), ChunkId::of(b"abc").hash());
}

#[test]
fn structured_objects_start_with_their_tag_and_format_version() {
    assert!(ObjectType::Changeset.has_envelope());
    assert!(ObjectType::Tree.has_envelope());
    assert_eq!(FORMAT_VERSION, 1);

    let cs = Changeset::new(
        Person {
            name: "A".to_owned(),
            email: String::new(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    let bytes = cs.to_bytes();
    assert_eq!(bytes[..2], [0x10, FORMAT_VERSION]);
    assert_eq!(cs.id(), ChangesetId::of(&bytes));
    assert_eq!(cs.id().hash(), ObjectType::Changeset.hash(&bytes));

    let tree = Tree::default();
    let bytes = TreeRoot::Flat(tree.clone()).to_bytes();
    assert_eq!(bytes[..2], [0x20, FORMAT_VERSION]);
    assert_eq!(tree.id(), TreeId::of(&bytes));
}
