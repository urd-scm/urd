//! What a conversion reads: a commit that changes one file deep in a tree of 10,000 opens
//! one tree per level on each side, and no blob; with the trees of the commit before it
//! kept, only its own.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
use crate::support;

use urd_git::oid::{Kind, Oid};
use urd_import::changes::Trees;
use urd_import::config::Config;
use urd_import::convert::{self, Parent};
use urd_import::memory::MemoryRepository;
use urd_import::source::Repository as _;
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use support::model::{Counting, Model, Store, put_model};

const A: Oid = Oid::from_sha1([0xaa; 20]);
const B: Oid = Oid::from_sha1([0xbb; 20]);

/// 10,000 files: ten directories of ten directories of a hundred files.
fn wide() -> Model {
    let mut model = Model::default();
    for d in 0..10 {
        for e in 0..10 {
            for f in 0..100 {
                let path = RepoPath::new(format!("dir{d}/sub{e}/f{f:02}")).unwrap();
                model.files.insert(path, (FileKind::Regular, A));
            }
        }
    }
    model
}

#[test]
fn one_file_changed_deep_in_ten_thousand_opens_one_tree_per_level_on_each_side() {
    let mut memory = MemoryRepository::new();
    let old = wide();
    let mut new = old.clone();
    let changed = RepoPath::new("dir3/sub7/f42").unwrap();
    new.files.insert(changed.clone(), (FileKind::Regular, B));
    let old_root = put_model(&mut memory, &old);
    let new_root = put_model(&mut memory, &new);

    let parent = Oid::from_sha1([2; 20]);
    let bytes = format!(
        "tree {new_root}\nparent {parent}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nm\n"
    );
    let commit = urd_git::commit::Commit::parse(bytes.as_bytes()).unwrap();
    let mut reader = Counting::new(memory.reader().unwrap());
    let store = Store::default();
    let mut asked = Vec::new();
    let converted = convert::convert(
        &mut reader,
        &mut Trees::none(),
        &commit,
        Oid::from_sha1([1; 20]),
        &[Parent {
            changeset: ChangesetId::of(b"parent"),
            tree: old_root,
        }],
        |blob| {
            asked.push(blob);
            Ok::<_, std::convert::Infallible>(store.content(blob, 3))
        },
        |node| store.sink(node),
        Config::default(),
    )
    .unwrap();

    // The root, `dir3` and `dir3/sub7`, on each side, and nothing else.
    let tree_at = |model: &Model, path: &str| {
        let (root, trees) = model.git_tree();
        if path.is_empty() {
            return root;
        }
        let mut at = root;
        for name in path.split('/') {
            let bytes = &trees
                .iter()
                .find(|(_, bytes)| urd_git::oid::oid(Kind::Tree, bytes).unwrap() == at)
                .unwrap()
                .1;
            at = urd_git::tree::entries(bytes)
                .map(Result::unwrap)
                .find(|entry| entry.name() == name.as_bytes())
                .unwrap()
                .oid();
        }
        at
    };
    let mut expected: Vec<Oid> = Vec::new();
    for path in ["", "dir3", "dir3/sub7"] {
        expected.push(tree_at(&old, path));
        expected.push(tree_at(&new, path));
    }
    let mut read: Vec<Oid> = reader.reads.iter().map(|(id, _)| *id).collect();
    read.sort();
    expected.sort();
    assert_eq!(read, expected);
    assert_eq!(reader.of(Kind::Tree), 6);
    assert_eq!(reader.of(Kind::Blob), 0);
    // The one content asked for is the new blob's.
    assert_eq!(asked, [B]);
    assert_eq!(store.file_changes(&converted.changeset).len(), 1);
}

/// The changes from `old` to `new` with `trees`, drained; what was read.
fn read_for(
    memory: &MemoryRepository,
    trees: &mut Trees,
    old: Option<Oid>,
    new: Oid,
) -> Vec<(Oid, Option<Kind>)> {
    let mut reader = Counting::new(memory.reader().unwrap());
    for change in urd_import::changes::changes(&mut reader, trees, old, new, Config::default()) {
        change.unwrap();
    }
    reader.reads
}

#[test]
fn the_trees_kept_from_a_commit_are_not_read_again_for_its_child() {
    let mut memory = MemoryRepository::new();
    let first = wide();
    let mut second = first.clone();
    second.files.insert(
        RepoPath::new("dir3/sub7/f42").unwrap(),
        (FileKind::Regular, B),
    );
    let mut third = second.clone();
    third.files.insert(
        RepoPath::new("dir3/sub7/f43").unwrap(),
        (FileKind::Regular, B),
    );
    let roots = [&first, &second, &third].map(|model| put_model(&mut memory, model));

    // Kept: the second commit reads three trees on each side; the third reads only its
    // own three, its first parent's being the second's.
    let mut kept = Trees::new(1 << 20);
    assert_eq!(
        read_for(&memory, &mut kept, Some(roots[0]), roots[1]).len(),
        6
    );
    let third_reads = read_for(&memory, &mut kept, Some(roots[1]), roots[2]);
    assert_eq!(third_reads.len(), 3, "{third_reads:?}");
    assert!(
        third_reads
            .iter()
            .all(|(_, kind)| *kind == Some(Kind::Tree))
    );
    // Nothing kept: six again.
    let mut none = Trees::none();
    assert_eq!(
        read_for(&memory, &mut none, Some(roots[0]), roots[1]).len(),
        6
    );
    assert_eq!(
        read_for(&memory, &mut none, Some(roots[1]), roots[2]).len(),
        6
    );
    // Too little kept for a tree of a hundred entries: the larger trees are read again.
    let mut little = Trees::new(1024);
    assert_eq!(
        read_for(&memory, &mut little, Some(roots[0]), roots[1]).len(),
        6
    );
    assert!(read_for(&memory, &mut little, Some(roots[1]), roots[2]).len() > 3);
}
