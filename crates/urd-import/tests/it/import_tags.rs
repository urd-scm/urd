//! The tags of an import: a tag is made once and never moved, and what it keeps of git's tag
//! is the tag git holds.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::support;

use std::collections::BTreeMap;

use urd_engine::{RefName, RepoApi as _, Tag};
use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid, oid};
use urd_import::config::Config;
use urd_import::convert::{INNER, RAW, SHA1};
use urd_import::error::Error;
use urd_import::memory::MemoryRepository;
use urd_import::names::Named;
use urd_import::pipeline::{Import, ImportError, Report, TagOutcome, TagRefused, import};
use urd_import::source::{Head, Reference, Repository};
use urd_types::cbor::{self, Value};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use imports::{
    MemoryApi, commit_bytes, end_state, in_memory, memory_api, proposal, source, tag_bytes,
};
use support::model::{Model, put_model};

/// A line of `count` commits, each writing the file `f` anew, `main` at the last; gives the
/// repository and its commits.
fn line(count: usize) -> (MemoryRepository, Vec<Oid>) {
    let mut repo = MemoryRepository::new();
    let mut commits = Vec::new();
    let mut model = Model::default();
    for i in 0..count {
        let blob = repo
            .insert(Kind::Blob, format!("version {i}\n").into_bytes())
            .unwrap();
        model
            .files
            .insert(RepoPath::new("f").unwrap(), (FileKind::Regular, blob));
        let tree = put_model(&mut repo, &model);
        let parents: Vec<Oid> = commits.last().copied().into_iter().collect();
        let id = repo
            .insert(
                Kind::Commit,
                commit_bytes(tree, &parents, 100 + i as u64, &format!("{i}")),
            )
            .unwrap();
        commits.push(id);
    }
    repo.set_reference("refs/heads/main", commits[count - 1]);
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    (repo, commits)
}

/// Imports `from` into `api` as `import_` says.
async fn run<R>(from: R, api: &MemoryApi, import_: Import) -> Result<Report, ImportError>
where
    R: Repository + 'static,
    R::Reader: 'static,
    R::Commits: 'static,
{
    import(&RealEnv::new(), from, api, in_memory(), import_).await
}

/// An import of every reference `repo` names.
fn of_all(repo: &MemoryRepository) -> Import {
    Import::new(source(), Config::default()).with_proposal(&proposal(repo))
}

/// The tag `name` of `api`.
async fn tag(api: &MemoryApi, name: &str) -> Option<Tag> {
    api.tag(&RefName::new(name).unwrap()).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_changed_at_the_source_is_reported_and_stays_as_it_was() {
    let (mut repo, commits) = line(3);
    repo.set_reference("refs/tags/light", commits[1]);
    let first = repo
        .insert(Kind::Tag, tag_bytes(commits[1], Kind::Commit, "note", true))
        .unwrap();
    repo.set_reference("refs/tags/note", first);
    let api = memory_api().await;
    let report = run(repo.clone(), &api, of_all(&repo)).await.unwrap();
    assert!(
        report
            .tags
            .iter()
            .all(|done| matches!(done.outcome, TagOutcome::Made { .. })),
        "{:?}",
        report.tags
    );
    let before: BTreeMap<&str, Tag> = BTreeMap::from([
        ("light", tag(&api, "light").await.unwrap()),
        ("note", tag(&api, "note").await.unwrap()),
    ]);

    // At the source, the lightweight tag moves to another commit, and the annotated one is
    // made again at the same commit with another message.
    repo.set_reference("refs/tags/light", commits[2]);
    let mut again = tag_bytes(commits[1], Kind::Commit, "note", true);
    again.extend_from_slice(b"with a line more\n");
    let second = repo.insert(Kind::Tag, again).unwrap();
    repo.set_reference("refs/tags/note", second);
    let report = run(repo.clone(), &api, of_all(&repo)).await.unwrap();
    assert_eq!(report.tags.len(), 2);
    for done in &report.tags {
        let there = before[done.name.as_str()].clone();
        assert_eq!(
            done.outcome,
            TagOutcome::Refused(TagRefused::Exists {
                there: Box::new(there.clone())
            }),
            "the tag {}",
            done.name
        );
        assert_eq!(
            tag(&api, done.name.as_str()).await,
            Some(there),
            "the tag {} stays as it was",
            done.name
        );
    }
}

/// A repository in memory whose walk peels the tags it starts from by a table it was given,
/// as a git might from its packed references, without reading them: the walk of a
/// repository promises no check of the tags it peels, so what an import makes of a tag is
/// checked where the tag is read for it.
struct PeeledWalk {
    inner: MemoryRepository,
    peeled: BTreeMap<Oid, Oid>,
}

impl Repository for PeeledWalk {
    type Reader = <MemoryRepository as Repository>::Reader;
    type Commits = <MemoryRepository as Repository>::Commits;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        self.inner.references()
    }

    fn head(&self) -> Result<Head, Error> {
        self.inner.head()
    }

    fn reader(&self) -> Result<Self::Reader, Error> {
        self.inner.reader()
    }

    fn unchecked_reader(&self) -> Result<Self::Reader, Error> {
        self.inner.unchecked_reader()
    }

    fn commits(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<Self::Commits, Error> {
        let reach: Vec<Oid> = reach
            .iter()
            .map(|id| self.peeled.get(id).copied().unwrap_or(*id))
            .collect();
        self.inner.commits(&reach, leave_out)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_annotated_tag_whose_bytes_have_another_id_fails_the_import_naming_it() {
    let (mut repo, commits) = line(2);
    // The tag `v2`, given the bytes of the tag `v1` by the repository.
    let named = oid(Kind::Tag, &tag_bytes(commits[1], Kind::Commit, "v2", true)).unwrap();
    let bytes = tag_bytes(commits[1], Kind::Commit, "v1", true);
    repo.insert_under(named, Kind::Tag, bytes.clone());
    let found = oid(Kind::Tag, &bytes).unwrap();
    let mut import_ = of_all(&repo);
    import_.tags = vec![Named {
        name: RefName::new("v2").unwrap(),
        reference: Reference {
            name: b"refs/tags/v2".to_vec(),
            target: named,
            peeled: Some(commits[1]),
            symbolic: None,
        },
    }];
    let lie = |answer: Result<Report, ImportError>| match answer {
        Err(ImportError::Read(Error::HashMismatch { id, found: hashed })) => {
            assert_eq!((id, hashed), (named, found));
        }
        other => panic!("{other:?}"),
    };

    // The walk of the repository in memory peels the tag through a reader that checks: it
    // fails there, naming the tag.
    let api = memory_api().await;
    lie(run(repo.clone(), &api, import_.clone()).await);

    // A walk that does not read the tag lets the commits in; the tag is read again for its
    // annotation, and fails there, naming it, before any ref or tag is made.
    let api = memory_api().await;
    let walk = PeeledWalk {
        inner: repo,
        peeled: BTreeMap::from([(named, commits[1])]),
    };
    lie(run(walk, &api, import_).await);
    let end = end_state(&api, &source(), &commits).await;
    assert!(
        end.map.iter().all(|(_, at)| at.is_some()),
        "the commits are in"
    );
    assert_eq!(end.refs, []);
    assert_eq!(end.tags, []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tags_a_tag_of_a_tag_names_are_kept_in_turn_outermost_first() {
    let (mut repo, commits) = line(2);
    let inner = tag_bytes(commits[1], Kind::Commit, "inner", true);
    let inner_id = repo.insert(Kind::Tag, inner.clone()).unwrap();
    let middle = tag_bytes(inner_id, Kind::Tag, "middle", true);
    let middle_id = repo.insert(Kind::Tag, middle.clone()).unwrap();
    let outer = tag_bytes(middle_id, Kind::Tag, "outer", false);
    let outer_id = repo.insert(Kind::Tag, outer.clone()).unwrap();
    repo.set_reference("refs/tags/outer", outer_id);
    let api = memory_api().await;
    run(repo.clone(), &api, of_all(&repo)).await.unwrap();

    let tag = tag(&api, "outer").await.unwrap();
    let mapped = end_state(&api, &source(), &commits).await.map[1].1;
    assert_eq!(
        Some(tag.changeset),
        mapped,
        "at the commit at the end of the chain"
    );
    let annotation = tag.annotation.unwrap();
    assert_eq!(annotation.tagger, None, "the outer tag has no tagger");
    assert_eq!(imports::bytes_of(&annotation.extra[RAW]), outer);
    assert_eq!(
        imports::bytes_of(&annotation.extra[SHA1]),
        outer_id.as_bytes()
    );
    let Value::Array(kept) = cbor::decode(&annotation.extra[INNER]).unwrap() else {
        panic!("the inner tags are not an array")
    };
    assert_eq!(
        kept,
        [Value::Bytes(middle), Value::Bytes(inner)],
        "the tags the outer one names, in turn"
    );
}
