//! What a conversion reads: a commit that changes one file deep in a tree of 10,000 opens
//! one tree per level on each side, and no blob.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
mod support;

use urd_git::oid::{Kind, Oid};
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
