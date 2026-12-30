//! What a revision names in a repository: the head, steps back, a name of hex digits, a
//! commit of a source by its whole id or the start of it; and what each refusal says.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::fmt::Write as _;

use common::{Repo, chain, run};
use urd_engine::{Error, RefName, RefRules, RepoApi, SourceId, SourceIdPrefix, SourceName, Tag};
use urd_types::Hash;
use urd_types::id::{ChangesetId, IdPrefix};
use urd_view::resolve::{Ambiguity, Resolver, Unresolved};
use urd_view::revision::Revision;

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn source(text: &str) -> SourceName {
    SourceName::new(text).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}

/// What `text` names in the repository behind `api`.
async fn resolve<A: RepoApi>(api: &A, text: &str) -> Result<ChangesetId, Unresolved> {
    Resolver::new(api)
        .resolve(&text.parse::<Revision>().unwrap())
        .await
}

#[test]
fn revisions_name_the_head_steps_back_names_and_commits_of_a_source() {
    run(async {
        let repo = Repo::new().await;
        let api = &*repo.engine;
        let ids = chain(api, None, 2).await;
        let (first, head) = (ids[0], ids[1]);
        // Four hex digits that start no id of the repository, as the name of a ref, and
        // others as the name of a tag.
        let free: Vec<String> = (0..0x1_0000)
            .map(|n| format!("{n:04x}"))
            .filter(|digits| {
                digits.bytes().any(|byte| byte.is_ascii_alphabetic())
                    && ids
                        .iter()
                        .all(|id| !id.to_string().starts_with(digits.as_str()))
            })
            .take(2)
            .collect();
        api.make_ref(&name(&free[0]), first, RefRules::default())
            .await
            .unwrap();
        api.make_tag(
            &name(&free[1]),
            Tag {
                changeset: head,
                annotation: None,
            },
        )
        .await
        .unwrap();
        // Commits of a source: a whole id that starts a longer one, and two ids that share
        // their first four digits.
        let git = source("git");
        api.declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let whole = vec![0x12; 20];
        let longer = [whole.clone(), vec![0x34; 12]].concat();
        let one = [vec![0x56, 0x78, 0x01], vec![0; 17]].concat();
        let other = [vec![0x56, 0x78, 0x02], vec![0; 17]].concat();
        api.map_ids(
            &git,
            vec![
                (SourceId::new(whole.clone()).unwrap(), first),
                (SourceId::new(longer.clone()).unwrap(), head),
                (SourceId::new(one.clone()).unwrap(), first),
                (SourceId::new(other.clone()).unwrap(), head),
            ],
        )
        .await
        .unwrap();

        assert_eq!(resolve(api, "@").await.unwrap(), head);
        let mut resolver = Resolver::new(api);
        assert_eq!(resolver.head().await.unwrap(), Some(head));
        assert_eq!(resolve(api, "@~1").await.unwrap(), first);
        assert_eq!(resolve(api, &format!("{head}~0")).await.unwrap(), head);
        // Hex digits in lowercase that name a ref, or a tag, and start no id.
        assert_eq!(resolve(api, &free[0]).await.unwrap(), first);
        assert_eq!(resolve(api, &free[1]).await.unwrap(), head);
        // A whole id names its commit, though a longer one starts with it.
        assert_eq!(
            resolve(api, &format!("git#{}", hex(&whole))).await.unwrap(),
            first
        );
        assert_eq!(
            resolve(api, &format!("git#{}", hex(&longer)))
                .await
                .unwrap(),
            head
        );
        // The start of both is ambiguous, as is the start of two others.
        for (digits, found) in [("1212", [&whole, &longer]), ("5678", [&one, &other])] {
            let refused = resolve(api, &format!("git#{digits}")).await.unwrap_err();
            let Unresolved::Ambiguous(Ambiguity::Mapped {
                source,
                prefix,
                first,
                more,
            }) = refused
            else {
                panic!("{digits}: {refused:?}");
            };
            assert_eq!(source, git);
            assert_eq!(prefix, digits.parse::<SourceIdPrefix>().unwrap());
            let ids: Vec<&[u8]> = first.iter().map(|(id, _)| id.as_bytes()).collect();
            assert_eq!(ids, found.map(Vec::as_slice), "{digits}");
            assert!(!more);
        }
    });
}

#[test]
fn the_forms_that_name_each_of_an_ambiguous_name_alone() {
    let prefix: IdPrefix = "cafe".parse().unwrap();
    let both = |reference, tag| Ambiguity::NameAndIds {
        name: name("cafe"),
        reference,
        tag,
        prefix,
        first: Vec::new(),
        more: false,
    };
    assert_eq!(
        Ambiguity::RefAndTag { name: name("main") }.forms(),
        ["ref#main", "tag#main"]
    );
    assert_eq!(both(true, false).forms(), ["ref#cafe"]);
    assert_eq!(both(false, true).forms(), ["tag#cafe"]);
    assert_eq!(both(true, true).forms(), ["ref#cafe", "tag#cafe"]);
    let ids = Ambiguity::Ids {
        prefix,
        first: Vec::new(),
        more: true,
    };
    assert_eq!(ids.forms(), Vec::<String>::new());
    let mapped = Ambiguity::Mapped {
        source: source("git"),
        prefix: "cafe".parse().unwrap(),
        first: Vec::new(),
        more: false,
    };
    assert_eq!(mapped.forms(), Vec::<String>::new());
}

#[test]
fn what_each_refusal_says() {
    let id = ChangesetId::from_hash(Hash::from_bytes([0xab; 32]));
    let prefix: IdPrefix = "abcd".parse().unwrap();
    let digits: SourceIdPrefix = "1a2b".parse().unwrap();
    for (refused, says) in [
        (
            Unresolved::NoHistory,
            "the repository has no history yet".to_owned(),
        ),
        (
            Unresolved::NoMatch { prefix },
            "no changeset's id starts with abcd".to_owned(),
        ),
        (
            Unresolved::NoName { name: name("main") },
            "no ref or tag has that name".to_owned(),
        ),
        (
            Unresolved::NoRef { name: name("main") },
            "no ref has that name".to_owned(),
        ),
        (
            Unresolved::NoTag { name: name("main") },
            "no tag has that name".to_owned(),
        ),
        (
            Unresolved::UnknownSource {
                source: source("svn"),
            },
            "nothing was imported from a source `svn`".to_owned(),
        ),
        (
            Unresolved::NotMapped {
                source: source("git"),
                id: digits.clone(),
            },
            "no commit imported from `git` has an id that starts with 1a2b".to_owned(),
        ),
        (
            Unresolved::PastRoot { from: id, back: 3 },
            format!("the line of first parents of {id} ends before 3 steps back"),
        ),
        (
            Unresolved::Ambiguous(Ambiguity::Ids {
                prefix,
                first: vec![id],
                more: true,
            }),
            "the ids of several changesets start with abcd".to_owned(),
        ),
        (
            Unresolved::Ambiguous(Ambiguity::RefAndTag { name: name("main") }),
            "a ref and a tag have that name".to_owned(),
        ),
        (
            Unresolved::Ambiguous(Ambiguity::NameAndIds {
                name: name("abcd"),
                reference: true,
                tag: false,
                prefix,
                first: vec![id],
                more: false,
            }),
            "it names a ref or a tag, and starts the id of a changeset".to_owned(),
        ),
        (
            Unresolved::Ambiguous(Ambiguity::Mapped {
                source: source("git"),
                prefix: digits,
                first: Vec::new(),
                more: false,
            }),
            "the ids of several commits of `git` start with 1a2b".to_owned(),
        ),
        (
            Unresolved::Failed(Error::Unknown(id)),
            Error::Unknown(id).to_string(),
        ),
    ] {
        assert_eq!(refused.to_string(), says, "{refused:?}");
    }
}
