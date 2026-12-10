//! The conversion is deterministic: a commit converted twice, alone or after other commits
//! in another order, gives the same changeset, byte for byte. And the configuration's hash
//! changes with the configuration, and only with it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
mod support;

use std::collections::BTreeMap;

use proptest::prelude::*;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_import::changes::Trees;
use urd_import::config::Config;
use urd_import::convert::{self, Parent};
use urd_import::memory::MemoryRepository;
use urd_import::source::Repository as _;
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;
use urd_types::path::RepoPath;
use urd_types::{Domain, Hash};

use support::Rng;
use support::model::{Model, Store, put_model};

/// A commit of a history drawn at random: its bytes, its tree and its parents (indexes).
struct Drawn {
    bytes: Vec<u8>,
    tree: Oid,
    parents: Vec<usize>,
}

/// A history drawn from `seed`, in a repository in memory, parents first.
fn history(seed: u64) -> (MemoryRepository, Vec<Drawn>) {
    let mut rng = Rng::new(seed);
    let mut memory = MemoryRepository::new();
    let names = ["a", "a.b", "a-b", "b", "é", "c d"];
    let mode_texts = ["100644", "100755", "120000", "100664", "160000"];
    let blobs: Vec<Oid> = (0..4u8).map(|b| Oid::from_sha1([b + 1; 20])).collect();
    let lines = [
        "A U Thor <a@example.com> 1600000000 +0100",
        "A U Thor <a@example.com> 1600000000 -0000",
        "A U Thor <a@example.com> 1600000000 -0200",
        "C O Mitter <c@example.com> 1700000000 +0000",
    ];
    let mut states: Vec<BTreeMap<String, (&str, Oid)>> = Vec::new();
    let mut commits: Vec<Drawn> = Vec::new();
    for i in 0..2 + rng.below(10) {
        let mut parents = Vec::new();
        if i > 0 && !rng.percent(10) {
            parents.push(i - 1 - rng.below(i.min(3)));
            if rng.percent(30) {
                let other = rng.below(i);
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let mut leaves = parents
            .first()
            .map(|&p| states[p].clone())
            .unwrap_or_default();
        for _ in 0..=rng.below(5) {
            let depth = 1 + rng.below(3);
            let path: Vec<&str> = (0..depth).map(|_| rng.pick(&names)).collect();
            let path = path.join("/");
            if rng.percent(25) {
                leaves.retain(|p, _| *p != path && !p.starts_with(&format!("{path}/")));
                continue;
            }
            leaves.retain(|p, _| {
                !p.starts_with(&format!("{path}/")) && !path.starts_with(&format!("{p}/"))
            });
            leaves.insert(path, (rng.pick(&mode_texts), rng.pick(&blobs)));
        }
        let mut model = Model::default();
        for (path, (mode, id)) in &leaves {
            let kind = match *mode {
                "160000" => {
                    model
                        .outside
                        .insert(path.clone().into_bytes(), ((*mode).to_owned(), *id));
                    continue;
                }
                "100755" => FileKind::Executable,
                "120000" => FileKind::Symlink,
                "100664" => {
                    model.modes.insert(path.clone(), (*mode).to_owned());
                    FileKind::Regular
                }
                _ => FileKind::Regular,
            };
            model
                .files
                .insert(RepoPath::new(path.clone()).unwrap(), (kind, *id));
        }
        let tree = put_model(&mut memory, &model);
        let mut bytes = format!("tree {tree}\n").into_bytes();
        let ids: Vec<Oid> = parents
            .iter()
            .map(|&p| oid(Kind::Commit, &commits[p].bytes).unwrap())
            .collect();
        for id in &ids {
            bytes.extend_from_slice(format!("parent {id}\n").as_bytes());
        }
        bytes.extend_from_slice(format!("author {}\n", rng.pick(&lines)).as_bytes());
        bytes.extend_from_slice(format!("committer {}\n", rng.pick(&lines)).as_bytes());
        if rng.percent(20) {
            bytes.extend_from_slice(b"encoding ISO-8859-1\ngpgsig a\n b\n");
        }
        bytes.extend_from_slice(format!("\ncommit {i}\n").as_bytes());
        if rng.percent(20) {
            bytes.extend_from_slice(b"caf\xe9\n");
        }
        memory.insert(Kind::Commit, bytes.clone()).unwrap();
        states.push(leaves);
        commits.push(Drawn {
            bytes,
            tree,
            parents,
        });
    }
    (memory, commits)
}

/// Converts the commit `at` of `commits`, whose parents became `changesets`, with
/// `reader`; gives the bytes of its changeset.
fn convert_one(
    reader: &mut impl urd_import::source::ObjectReader,
    trees: &mut Trees,
    commits: &[Drawn],
    changesets: &[ChangesetId],
    at: usize,
) -> Vec<u8> {
    let drawn = &commits[at];
    let commit = Commit::parse(&drawn.bytes).unwrap();
    let parents: Vec<Parent> = drawn
        .parents
        .iter()
        .map(|&p| Parent {
            changeset: changesets[p],
            tree: commits[p].tree,
        })
        .collect();
    let store = Store::default();
    let converted = convert::convert(
        reader,
        trees,
        &commit,
        oid(Kind::Commit, &drawn.bytes).unwrap(),
        &parents,
        |blob| Ok::<_, std::convert::Infallible>(store.content(blob, 7)),
        |node| store.sink(node),
        Config::default(),
    )
    .unwrap();
    converted.changeset.to_bytes()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_commit_gives_the_same_changeset_whatever_was_converted_before(
        seed in any::<u64>(),
        order in any::<u64>(),
    ) {
        let (memory, commits) = history(seed);
        // Parents first, with one reader, and trees kept from one commit to the next.
        let mut reader = memory.reader().unwrap();
        let mut trees = Trees::new(1 << 20);
        let mut changesets: Vec<ChangesetId> = Vec::new();
        let mut first: Vec<Vec<u8>> = Vec::new();
        for at in 0..commits.len() {
            let bytes = convert_one(&mut reader, &mut trees, &commits, &changesets, at);
            changesets.push(urd_types::changeset::Changeset::from_bytes(&bytes).unwrap().id());
            first.push(bytes);
        }
        // Each again, at once, with the same reader.
        for (at, bytes) in first.iter().enumerate() {
            prop_assert_eq!(&convert_one(&mut reader, &mut trees, &commits, &changesets, at), bytes);
        }
        // Each alone, with a reader of its own and no tree kept.
        for (at, bytes) in first.iter().enumerate() {
            let mut alone = memory.reader().unwrap();
            let mut none = Trees::none();
            prop_assert_eq!(&convert_one(&mut alone, &mut none, &commits, &changesets, at), bytes);
        }
        // All in another order, with one reader.
        let mut rng = Rng::new(order);
        let mut shuffled: Vec<usize> = (0..commits.len()).collect();
        for i in (1..shuffled.len()).rev() {
            shuffled.swap(i, rng.below(i + 1));
        }
        let mut reader = memory.reader().unwrap();
        let mut trees = Trees::new(4 << 10);
        for at in shuffled {
            prop_assert_eq!(
                &convert_one(&mut reader, &mut trees, &commits, &changesets, at),
                &first[at]
            );
        }
    }
}

#[test]
fn the_configuration_is_encoded_with_its_options_that_are_not_their_default() {
    assert_eq!(Config::default().to_bytes(), b"\xa1\x00\x63git");
    assert_eq!(Config::keep_going().to_bytes(), b"\xa2\x00\x63git\x01\xf5");
    assert_eq!(Config::keep_going(), Config { keep_going: true });
}

#[test]
fn the_hash_of_the_configuration_changes_with_it_and_only_with_it() {
    let all = [Config::default(), Config::keep_going()];
    for a in all {
        assert_eq!(a.hash(), Hash::of(Domain::Content, &a.to_bytes()));
        for b in all {
            assert_eq!(a.hash() == b.hash(), a == b, "{a:?} and {b:?}");
        }
        // The same configuration made again hashes the same.
        let again = Config {
            keep_going: a.keep_going,
        };
        assert_eq!(again.hash(), a.hash());
    }
}
