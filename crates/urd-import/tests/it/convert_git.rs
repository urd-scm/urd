//! The law of the conversion, against git itself, on a real disk.
//!
//! Histories are drawn from seeds and made by git (see the support's `maker`): merges,
//! several roots, executable files, links, files that become directories and the reverse,
//! directories removed whole, submodules added, moved and removed, empty files, names with
//! spaces and letters beyond ASCII, commits with an `encoding`, signed commits and merged
//! tags, and now and then a commit of many files, whose changes are sharded.
//!
//! Every commit is read through the reader over git and converted, parents first. For each:
//!
//! - **the way back gives its id**: the commit written from the changeset is the commit;
//! - **the model gives its tree's id**: Urd's files, the entries kept outside and the modes
//!   written otherwise, applied changeset after changeset to the first parent's state, are
//!   git's tree.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::Path;

use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_import::changes::Trees;
use urd_import::config::Config;
use urd_import::convert::{self, HEADERS, MODES, OUTSIDE, Parent, RAW};
use urd_import::git::GitRepository;
use urd_import::source::{ObjectReader as _, Repository as _};
use urd_types::changeset::{Changeset, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;

use support::Scratch;
use support::maker::{Seen, make};
use support::model::{Model, Store};

/// How many histories are drawn.
const SEEDS: u64 = 6;

/// What was converted of a commit.
struct Done {
    changeset: ChangesetId,
    tree: Oid,
    model: Model,
}

/// Converts every commit of `repo`, parents first, and checks the law on each.
fn check(repo: &Path, commits: &[Oid], seen: &mut Seen) {
    let repository = GitRepository::open(repo).unwrap();
    let mut reader = repository.reader().unwrap();
    let mut sizes = repository.reader().unwrap();
    // Small, so that trees are let go of and read again.
    let mut trees = Trees::new(64 << 10);
    let store = Store::default();
    let mut done: BTreeMap<Oid, Done> = BTreeMap::new();
    let mut commit_of: BTreeMap<ChangesetId, Oid> = BTreeMap::new();
    let walk: Vec<_> = repository
        .commits(commits, &[])
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(walk.len(), commits.len(), "every commit is walked");
    for step in walk {
        let bytes = reader.read(step.id, u64::MAX).unwrap().unwrap();
        assert_eq!(bytes.kind, Kind::Commit);
        let bytes = bytes.bytes.unwrap();
        let commit = Commit::parse(&bytes).unwrap();
        let tree = commit.tree().unwrap();
        let first = step.parents.first().map(|p| &done[p]);
        let parents: Vec<Parent> = step
            .parents
            .iter()
            .map(|p| Parent {
                changeset: done[p].changeset,
                tree: done[p].tree,
            })
            .collect();
        let converted = convert::convert(
            &mut reader,
            &mut trees,
            &commit,
            step.id,
            &parents,
            |blob| {
                let size = sizes.read(blob, 0)?.map_or(0, |object| object.size);
                Ok::<_, urd_import::error::Error>(store.content(blob, size))
            },
            |node| store.sink(node),
            Config::default(),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(converted.broken, []);
        let changeset = converted.changeset;
        // The changeset is one the rules of changesets accept.
        let decoded = Changeset::from_bytes(&changeset.to_bytes()).unwrap();
        assert_eq!(decoded, changeset);

        // The way back gives the commit, its parents found from the parents' changesets.
        let parents: Vec<Oid> = changeset.parents.iter().map(|p| commit_of[p]).collect();
        let back = convert::git_commit(&changeset, tree, &parents).unwrap();
        assert_eq!(
            back,
            bytes,
            "the way back of {}: {}",
            step.id,
            back.escape_ascii()
        );
        assert_eq!(oid(Kind::Commit, &back).unwrap(), step.id);
        assert_eq!(convert::git_id(&changeset).unwrap(), Some(step.id));
        // A commit git made needs no copy of itself.
        assert!(!changeset.extra.contains_key(RAW), "{}: raw kept", step.id);
        seen.encodings += usize::from(
            changeset
                .extra
                .get(HEADERS)
                .is_some_and(|h| h.windows(8).any(|w| w == b"encoding")),
        );

        // The model gives the tree.
        let model = first
            .map_or_else(Model::default, |first| first.model.clone())
            .apply(&changeset, &store);
        let (id, _) = model.git_tree();
        assert_eq!(id, tree, "the tree of {} from the model", step.id);
        seen.sharded += usize::from(matches!(changeset.file_changes, FileChanges::Sharded(_)));
        seen.outside += usize::from(changeset.extra.contains_key(OUTSIDE));
        assert!(
            !changeset.extra.contains_key(MODES),
            "git writes canonical modes"
        );

        commit_of.insert(changeset.id(), step.id);
        done.insert(
            step.id,
            Done {
                changeset: changeset.id(),
                tree,
                model,
            },
        );
    }
}

#[test]
fn every_commit_comes_back_with_its_id_and_its_tree() {
    let mut seen = Seen::default();
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, seed, &mut seen);
        check(&repo, &commits, &mut seen);
    }
    // Every case happened at least once.
    let counts = [
        seen.merges,
        seen.roots,
        seen.executables,
        seen.links,
        seen.empty_files,
        seen.file_to_dir,
        seen.dir_to_file,
        seen.dirs_removed,
        seen.gitlinks_added,
        seen.gitlinks_moved,
        seen.gitlinks_removed,
        seen.encodings,
        seen.signed,
        seen.sharded,
        seen.outside,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}
