//! The names an import proposes for git's references: a branch becomes the ref of its name,
//! a tag the tag of its name, the branch `HEAD` names becomes `main`, and what can't be
//! named so is listed with why.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeSet;

use proptest::prelude::*;
use urd_engine::{InvalidRefName, RefName};
use urd_git::oid::{Kind, Oid};
use urd_import::memory::MemoryRepository;
use urd_import::names::{MAIN, Named, Proposal, Unnamed, propose};
use urd_import::source::{Head, Reference, Repository as _};

/// An id, made from `n`.
fn id(n: u8) -> Oid {
    Oid::from_sha1([n; 20])
}

/// A reference `name` that holds an id.
fn plain(name: &str, n: u8) -> Reference {
    Reference {
        name: name.as_bytes().to_vec(),
        target: id(n),
        peeled: None,
        symbolic: None,
    }
}

fn symbolic(name: &str, to: &str, n: u8) -> Reference {
    Reference {
        symbolic: Some(to.as_bytes().to_vec()),
        ..plain(name, n)
    }
}

fn head(name: &str) -> Head {
    Head::Symbolic(name.as_bytes().to_vec())
}

/// The names of `named`, as text, with the whole git name each came from.
fn names(named: &[Named]) -> Vec<(String, String)> {
    named
        .iter()
        .map(|named| {
            (
                named.name.as_str().to_owned(),
                String::from_utf8(named.reference.name.clone()).unwrap(),
            )
        })
        .collect()
}

/// Why each skipped reference was skipped, by its git name.
fn skipped(proposal: &Proposal) -> Vec<(String, Unnamed)> {
    proposal
        .skipped
        .iter()
        .map(|skipped| {
            (
                String::from_utf8_lossy(&skipped.reference.name).into_owned(),
                skipped.why.clone(),
            )
        })
        .collect()
}

fn pair(name: &str, git: &str) -> (String, String) {
    (name.to_owned(), git.to_owned())
}

#[test]
fn a_branch_is_the_ref_of_its_name_and_a_tag_the_tag_of_its_name() {
    let references = [
        plain("refs/heads/feature/x", 1),
        plain("refs/heads/fix-42", 2),
        plain("refs/tags/v1.0", 3),
        plain("refs/tags/release/2", 4),
    ];
    let proposal = propose(&references, &head("refs/heads/fix-42"));
    assert_eq!(
        names(&proposal.refs),
        [
            pair("feature/x", "refs/heads/feature/x"),
            pair(MAIN, "refs/heads/fix-42"),
        ]
    );
    assert_eq!(
        names(&proposal.tags),
        [
            pair("release/2", "refs/tags/release/2"),
            pair("v1.0", "refs/tags/v1.0"),
        ]
    );
    assert_eq!(skipped(&proposal), []);
    // Each keeps its reference whole: the target and what it peels to.
    assert_eq!(proposal.tags[1].reference, references[2]);
}

#[test]
fn the_branch_head_names_becomes_main_and_takes_the_name_from_a_branch_main() {
    let references = [
        plain("refs/heads/main", 1),
        plain("refs/heads/master", 2),
        plain("refs/heads/main2", 3),
    ];
    let proposal = propose(&references, &head("refs/heads/master"));
    assert_eq!(
        names(&proposal.refs),
        [pair(MAIN, "refs/heads/master"), pair("main2", "refs/heads/main2")]
    );
    assert_eq!(
        skipped(&proposal),
        [(
            "refs/heads/main".to_owned(),
            Unnamed::Taken {
                by: b"refs/heads/master".to_vec()
            }
        )]
    );
    // Its own name need not be one: it is renamed.
    let proposal = propose(&[plain("refs/heads/Master", 2)], &head("refs/heads/Master"));
    assert_eq!(names(&proposal.refs), [pair(MAIN, "refs/heads/Master")]);
    // `HEAD` on `main` already, detached, or on a branch not made yet: nothing is renamed.
    let references = [plain("refs/heads/main", 1), plain("refs/heads/master", 2)];
    for head in [
        head("refs/heads/main"),
        Head::Detached(id(2)),
        head("refs/heads/unborn"),
        head("refs/remotes/origin/x"),
    ] {
        let proposal = propose(&references, &head);
        assert_eq!(
            names(&proposal.refs),
            [
                pair(MAIN, "refs/heads/main"),
                pair("master", "refs/heads/master")
            ],
            "{head:?}"
        );
    }
}

#[test]
fn a_name_that_is_no_name_of_urd_is_skipped_with_why() {
    let references = [
        plain("refs/heads/Feature", 1),
        plain("refs/heads/a..b", 2),
        plain("refs/heads/x.lock", 3),
        plain("refs/heads/_x", 4),
        plain("refs/tags/v1.0.", 5),
        plain("refs/tags/caf\u{e9}", 6),
        Reference {
            name: b"refs/heads/not-\xffutf-8".to_vec(),
            ..plain("", 7)
        },
        plain("refs/heads/ok", 8),
    ];
    let proposal = propose(&references, &head("refs/heads/ok"));
    assert_eq!(names(&proposal.refs), [pair(MAIN, "refs/heads/ok")]);
    assert_eq!(names(&proposal.tags), []);
    let why: Vec<(String, Unnamed)> = skipped(&proposal);
    assert_eq!(
        why,
        [
            (
                "refs/heads/Feature".to_owned(),
                Unnamed::Invalid(InvalidRefName::Byte { position: 0 })
            ),
            (
                "refs/heads/_x".to_owned(),
                Unnamed::Invalid(InvalidRefName::Start { position: 0 })
            ),
            (
                "refs/heads/a..b".to_owned(),
                Unnamed::Invalid(InvalidRefName::DoubleDot { position: 1 })
            ),
            (
                "refs/heads/not-\u{fffd}utf-8".to_owned(),
                Unnamed::NotUtf8
            ),
            (
                "refs/heads/x.lock".to_owned(),
                Unnamed::Invalid(InvalidRefName::Lock { position: 0 })
            ),
            (
                "refs/tags/caf\u{e9}".to_owned(),
                Unnamed::Invalid(InvalidRefName::Byte { position: 3 })
            ),
            (
                "refs/tags/v1.0.".to_owned(),
                Unnamed::Invalid(InvalidRefName::TrailingDot)
            ),
        ]
    );
}

#[test]
fn other_references_and_symbolic_ones_are_not_imported() {
    let references = [
        plain("refs/heads/main", 1),
        symbolic("refs/heads/alias", "refs/heads/main", 1),
        plain("refs/notes/commits", 2),
        plain("refs/pull/1/head", 3),
        plain("refs/remotes/origin/main", 4),
        symbolic("refs/remotes/origin/HEAD", "refs/remotes/origin/main", 4),
        plain("refs/stash", 5),
        plain("refs/tagsx/v1", 6),
    ];
    let proposal = propose(&references, &head("refs/heads/main"));
    assert_eq!(names(&proposal.refs), [pair(MAIN, "refs/heads/main")]);
    let why = skipped(&proposal);
    assert_eq!(why[0], ("refs/heads/alias".to_owned(), Unnamed::Symbolic));
    for (name, why) in &why[1..] {
        assert_eq!(*why, Unnamed::NotBranchOrTag, "{name}");
    }
    assert_eq!(why.len(), references.len() - 1);
}

#[test]
fn a_name_that_would_be_a_directory_of_another_is_skipped_main_kept() {
    // Git can't hold both `main` and `main/x`, but `HEAD`'s branch becomes `main`.
    let references = [
        plain("refs/heads/main/x", 1),
        plain("refs/heads/master", 2),
        plain("refs/heads/z", 3),
    ];
    let proposal = propose(&references, &head("refs/heads/master"));
    assert_eq!(
        names(&proposal.refs),
        [pair(MAIN, "refs/heads/master"), pair("z", "refs/heads/z")]
    );
    assert_eq!(
        skipped(&proposal),
        [(
            "refs/heads/main/x".to_owned(),
            Unnamed::Clash {
                with: RefName::new(MAIN).unwrap()
            }
        )]
    );
    // Refs and tags are separate sets of names.
    let references = [plain("refs/heads/a", 1), plain("refs/tags/a/b", 2)];
    let proposal = propose(&references, &head("refs/heads/a"));
    assert_eq!(proposal.skipped, []);
}

#[test]
fn the_references_of_a_repository_are_proposed_as_it_lists_them() {
    let mut memory = MemoryRepository::new();
    let tree = memory.insert(Kind::Tree, Vec::new()).unwrap();
    let commit = memory
        .insert(
            Kind::Commit,
            format!(
                "tree {tree}\nauthor A <a@example.com> 1 +0000\ncommitter A <a@example.com> 1 +0000\n\nm\n"
            ),
        )
        .unwrap();
    let tag = memory
        .insert(
            Kind::Tag,
            format!(
                "object {commit}\ntype commit\ntag v1\ntagger A <a@example.com> 1 +0000\n\nt\n"
            ),
        )
        .unwrap();
    memory.set_reference("refs/heads/trunk", commit);
    memory.set_reference("refs/tags/v1", tag);
    memory.set_head(head("refs/heads/trunk"));
    let references = memory.references().unwrap();
    let proposal = propose(&references, &memory.head().unwrap());
    assert_eq!(names(&proposal.refs), [pair(MAIN, "refs/heads/trunk")]);
    assert_eq!(names(&proposal.tags), [pair("v1", "refs/tags/v1")]);
    assert_eq!(proposal.tags[0].reference.target, tag);
    assert_eq!(proposal.tags[0].reference.peeled, Some(commit));
}

/// Names of references, drawn from parts that are names, that are not, and that clash.
fn reference_names() -> impl Strategy<Value = Vec<String>> {
    let part = prop::sample::select(vec![
        "a", "b", "main", "Main", "x.lock", "v1.0", "a..b", "-x", "dir", "été", "z",
    ]);
    let name = (
        prop::sample::select(vec![
            "refs/heads/",
            "refs/tags/",
            "refs/remotes/o/",
            "refs/notes/",
        ]),
        prop::collection::vec(part, 1..4),
    )
        .prop_map(|(prefix, parts)| format!("{prefix}{}", parts.join("/")));
    prop::collection::btree_set(name, 0..12).prop_map(|names| names.into_iter().collect())
}

proptest! {
    #[test]
    fn every_reference_is_named_or_skipped_once_and_the_names_are_valid_and_apart(
        names in reference_names(),
        head_at in any::<prop::sample::Index>(),
    ) {
        let references: Vec<Reference> = names
            .iter()
            .enumerate()
            .map(|(n, name)| plain(name, u8::try_from(n).unwrap()))
            .collect();
        let head = if names.is_empty() {
            Head::Detached(id(0))
        } else {
            head(&names[head_at.index(names.len())])
        };
        let proposal = propose(&references, &head);
        let mut seen: Vec<&[u8]> = proposal
            .refs
            .iter()
            .chain(&proposal.tags)
            .map(|named| named.reference.name.as_slice())
            .chain(proposal.skipped.iter().map(|s| s.reference.name.as_slice()))
            .collect();
        seen.sort_unstable();
        let all: Vec<&[u8]> = names.iter().map(String::as_bytes).collect();
        prop_assert_eq!(seen, all);
        for set in [&proposal.refs, &proposal.tags] {
            let set: BTreeSet<&str> = set.iter().map(|named| named.name.as_str()).collect();
            for name in &set {
                prop_assert!(RefName::new(*name).is_ok());
                for other in &set {
                    prop_assert!(!other.starts_with(&format!("{name}/")), "{} {}", name, other);
                }
            }
        }
        // Named once each, in each set.
        let refs: BTreeSet<&str> = proposal.refs.iter().map(|n| n.name.as_str()).collect();
        prop_assert_eq!(refs.len(), proposal.refs.len());
        let tags: BTreeSet<&str> = proposal.tags.iter().map(|n| n.name.as_str()).collect();
        prop_assert_eq!(tags.len(), proposal.tags.len());
        // A branch is a ref, a tag a tag.
        for named in &proposal.refs {
            prop_assert!(named.reference.name.starts_with(b"refs/heads/"));
        }
        for named in &proposal.tags {
            prop_assert!(named.reference.name.starts_with(b"refs/tags/"));
        }
    }
}
