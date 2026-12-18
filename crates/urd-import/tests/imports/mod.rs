//! What the tests of the import share: a repository of Urd in memory, histories in memory
//! drawn from a seed, the state an import ends in, and the law an import must keep.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]

pub mod probe;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::{Ready, ready};

use urd_engine::{Engine, Moves, RepoApi, SourceId, SourceName, Tag};
use urd_env::RealEnv;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tag::Tag as GitTag;
use urd_import::convert::{self, INNER, RAW, SHA1};
use urd_import::memory::MemoryRepository;
use urd_import::names::Proposal;
use urd_import::source::{Head, ObjectReader, Reference, Repository};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::cbor::{self, Value};
use urd_types::changeset::FileKind;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use crate::support::model::{Model, put_model};
use crate::support::{Rng, absent_id};

/// A repository of Urd in memory.
pub type MemoryApi = Engine<RealEnv, MemObjects, MemMeta>;

/// A new repository of Urd in memory.
pub async fn memory_api() -> MemoryApi {
    Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
        .await
        .unwrap()
        .0
}

/// The barrier of a repository in memory, where everything answered is as durable as it
/// gets.
pub fn in_memory() -> impl Fn() -> Ready<Result<(), Infallible>> + Clone + Send + Sync + 'static {
    || ready(Ok(()))
}

/// The source the tests import from.
pub fn source() -> SourceName {
    SourceName::new("git").unwrap()
}

/// The id of a commit in a map.
pub fn source_id(commit: Oid) -> SourceId {
    SourceId::new(commit.as_bytes().to_vec()).unwrap()
}

/// What an import ends in: each commit's changeset, every ref and every tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct End {
    pub map: Vec<(Oid, Option<ChangesetId>)>,
    pub refs: Vec<(String, ChangesetId, Moves)>,
    pub tags: Vec<(String, Tag)>,
}

/// What `api` holds of an import of `commits` from `source`.
pub async fn end_state<A: RepoApi>(api: &A, source: &SourceName, commits: &[Oid]) -> End {
    let mut map = Vec::new();
    for chunk in commits.chunks(1000) {
        let ids: Vec<SourceId> = chunk.iter().map(|&id| source_id(id)).collect();
        let mapped = api.mapped_ids(source, &ids).await.unwrap();
        map.extend(chunk.iter().copied().zip(mapped));
    }
    let mut refs = Vec::new();
    let mut after = None;
    loop {
        let page = api.refs(after.as_ref(), 1000).await.unwrap();
        for (name, reference) in &page.refs {
            refs.push((
                name.as_str().to_owned(),
                reference.head,
                reference.rules.moves,
            ));
        }
        after = page.refs.last().map(|(name, _)| name.clone());
        if !page.more {
            break;
        }
    }
    let mut tags = Vec::new();
    let mut after = None;
    loop {
        let page = api.tags(after.as_ref(), 1000).await.unwrap();
        for (name, tag) in &page.tags {
            tags.push((name.as_str().to_owned(), tag.clone()));
        }
        after = page.tags.last().map(|(name, _)| name.clone());
        if !page.more {
            break;
        }
    }
    End { map, refs, tags }
}

/// What `api` holds of an import of `commits` from `source`, and the commits whose
/// changesets its map names that don't read.
pub async fn mapped_unreadable<A: RepoApi>(
    api: &A,
    source: &SourceName,
    commits: &[Oid],
) -> (End, Vec<Oid>) {
    let end = end_state(api, source, commits).await;
    let mapped: Vec<(Oid, ChangesetId)> = end
        .map
        .iter()
        .filter_map(|(commit, at)| Some((*commit, (*at)?)))
        .collect();
    let mut unreadable = Vec::new();
    for chunk in mapped.chunks(1000) {
        let ids: Vec<ChangesetId> = chunk.iter().map(|(_, at)| *at).collect();
        let read = api.changesets(&ids).await.unwrap();
        unreadable.extend(
            chunk
                .iter()
                .zip(read)
                .filter(|(_, read)| read.is_none())
                .map(|((commit, _), _)| *commit),
        );
    }
    (end, unreadable)
}

/// Checks the law of an import of `commits` from `repo` into `api`, as `proposal` named its
/// references: every commit is mapped, its changeset gives its bytes back and its tree's
/// id; every ref and every tag of a commit is at its changeset, an annotated tag keeps its
/// bytes; a tag of something else is not made.
pub async fn check_law<R: Repository, A: RepoApi>(
    repo: &R,
    api: &A,
    source: &SourceName,
    proposal: &Proposal,
    commits: &[Oid],
) {
    let mut reader = repo.reader().unwrap();
    let End { map, refs, tags } = end_state(api, source, commits).await;
    let mapped: BTreeMap<Oid, ChangesetId> = map
        .iter()
        .map(|(commit, changeset)| {
            (
                *commit,
                changeset.unwrap_or_else(|| panic!("{commit} is not mapped")),
            )
        })
        .collect();
    for &commit in commits {
        let bytes = reader
            .read(commit, u64::MAX)
            .unwrap()
            .unwrap()
            .bytes
            .unwrap();
        let parsed = Commit::parse(&bytes).unwrap();
        let tree = parsed.tree().unwrap();
        let changeset = mapped[&commit];
        let read = api.changesets(&[changeset]).await.unwrap()[0]
            .clone()
            .unwrap();
        assert_eq!(convert::git_id(&read).unwrap(), Some(commit));
        let mut parents = Vec::new();
        for parent in &read.parents {
            let parent = api.changesets(&[*parent]).await.unwrap()[0]
                .clone()
                .unwrap();
            parents.push(convert::git_id(&parent).unwrap().unwrap());
        }
        // The changeset's parents are the changesets of the commit's own, in order, a
        // parent named twice kept once.
        let mut own: Vec<Oid> = Vec::new();
        for parent in parsed.parents() {
            if !own.contains(parent) {
                own.push(*parent);
            }
        }
        assert_eq!(parents, own, "the parents of {commit}");
        let back = convert::git_commit(&read, tree, &parents).unwrap();
        assert_eq!(back, bytes, "the commit {commit} written back");
        assert_eq!(
            api.git_tree(changeset).await.unwrap(),
            Ok(tree),
            "the tree of {commit}"
        );
    }
    let refs: BTreeMap<String, ChangesetId> = refs
        .into_iter()
        .map(|(name, head, _)| (name, head))
        .collect();
    for named in &proposal.refs {
        let end = named.reference.peeled.unwrap_or(named.reference.target);
        let kind = reader.read(end, 0).unwrap().unwrap().kind;
        match kind {
            Kind::Commit => assert_eq!(
                refs.get(named.name.as_str()),
                Some(&mapped[&end]),
                "the ref {}",
                named.name
            ),
            _ => assert_eq!(refs.get(named.name.as_str()), None),
        }
    }
    let tags: BTreeMap<String, Tag> = tags.into_iter().collect();
    for named in &proposal.tags {
        let reference = &named.reference;
        let end = reference.peeled.unwrap_or(reference.target);
        let kind = reader.read(end, 0).unwrap().unwrap().kind;
        let tag = tags.get(named.name.as_str());
        if kind != Kind::Commit {
            assert_eq!(tag, None, "a tag of a {kind}: {}", named.name);
            continue;
        }
        let tag = tag.unwrap_or_else(|| panic!("the tag {} is not made", named.name));
        assert_eq!(tag.changeset, mapped[&end], "the tag {}", named.name);
        if reference.peeled.is_some() {
            check_annotation(&mut reader, reference, tag);
        } else {
            assert_eq!(tag.annotation, None, "a lightweight tag: {}", named.name);
        }
    }
}

/// Checks the annotation of `tag`, made from the annotated tag `reference` names.
fn check_annotation<R: ObjectReader>(reader: &mut R, reference: &Reference, tag: &Tag) {
    let name = String::from_utf8_lossy(&reference.name);
    let annotation = tag.annotation.as_ref().unwrap();
    let raw = reader
        .read(reference.target, u64::MAX)
        .unwrap()
        .unwrap()
        .bytes
        .unwrap();
    assert_eq!(bytes_of(&annotation.extra[RAW]), raw, "the raw tag {name}");
    assert_eq!(
        bytes_of(&annotation.extra[SHA1]),
        reference.target.as_bytes(),
        "the id of the tag {name}"
    );
    let parsed = GitTag::parse(&raw).unwrap();
    assert_eq!(
        annotation.tagger.is_some(),
        parsed
            .headers()
            .iter()
            .any(|header| header.name() == b"tagger"),
        "the tagger of {name}"
    );
    assert_eq!(
        annotation.message,
        String::from_utf8_lossy(parsed.message().unwrap_or_default())
    );
    // The tags a tag of a tag names in turn.
    let mut inner = Vec::new();
    let mut at = parsed.object().unwrap();
    loop {
        let object = reader.read(at, u64::MAX).unwrap().unwrap();
        if object.kind != Kind::Tag {
            break;
        }
        let bytes = object.bytes.unwrap();
        at = GitTag::parse(&bytes).unwrap().object().unwrap();
        inner.push(bytes);
    }
    let Some(value) = annotation.extra.get(INNER) else {
        assert_eq!(
            inner,
            Vec::<Vec<u8>>::new(),
            "a tag of a tag without its inner tags"
        );
        return;
    };
    let Value::Array(items) = cbor::decode(value).unwrap() else {
        panic!("inner is not an array")
    };
    let items: Vec<Vec<u8>> = items
        .into_iter()
        .map(|item| match item {
            Value::Bytes(bytes) => bytes,
            other => panic!("an inner tag: {other:?}"),
        })
        .collect();
    assert_eq!(items, inner);
}

/// The byte string a value of `extra` holds.
pub fn bytes_of(value: &[u8]) -> Vec<u8> {
    match cbor::decode(value).unwrap() {
        Value::Bytes(bytes) => bytes,
        other => panic!("not a byte string: {other:?}"),
    }
}

/// Paths of files, none a directory of another, beyond ASCII and with spaces among them.
const PATHS: [&str; 8] = ["a", "b", "c/d", "c/e", "f/g/h", "f/i", "日本/x", "z z"];

/// A history in memory, and what was made of it.
pub struct MemoryHistory {
    pub repo: MemoryRepository,
    /// Its commits, parents first.
    pub commits: Vec<Oid>,
    /// The blobs its files hold.
    pub blobs: Vec<Oid>,
}

/// The bytes of a commit of `tree` and `parents`, made at `time`.
pub fn commit_bytes(tree: Oid, parents: &[Oid], time: u64, message: &str) -> Vec<u8> {
    let mut bytes = format!("tree {tree}\n");
    for parent in parents {
        writeln!(bytes, "parent {parent}").unwrap();
    }
    writeln!(bytes, "author A U Thor <author@example.com> {time} +0100").unwrap();
    writeln!(bytes, "committer C O Mitter <c@example.com> {time} -0230").unwrap();
    write!(bytes, "\n{message}\n").unwrap();
    bytes.into_bytes()
}

/// The bytes of an annotated tag of `object`, of kind `kind`.
pub fn tag_bytes(object: Oid, kind: Kind, name: &str, tagger: bool) -> Vec<u8> {
    let mut bytes = format!("object {object}\ntype {}\ntag {name}\n", kind.name());
    if tagger {
        bytes.push_str("tagger T Agger <t@example.com> 1300000000 +0000\n");
    }
    write!(bytes, "\nthe tag {name}\n").unwrap();
    bytes.into_bytes()
}

/// A history of about `count` commits drawn from `seed`: merges, several roots, executable
/// files, links, a submodule, files removed; branches `main` (where `HEAD` is), `topic`
/// and `Upper` (no name of Urd's); tags lightweight and annotated, a tag of a tag, one
/// without a tagger, tags of a blob and of a tree.
pub fn memory_history(seed: u64, count: usize) -> MemoryHistory {
    let mut rng = Rng::new(seed);
    let mut repo = MemoryRepository::new();
    let blobs: Vec<Oid> = (0..8)
        .map(|b| {
            let mut bytes = format!("blob {b} of {seed}\n").into_bytes();
            let len = rng.below(60);
            bytes.extend(rng.bytes(len));
            repo.insert(Kind::Blob, bytes).unwrap()
        })
        .collect();
    let mut made: Vec<(Oid, Model)> = Vec::new();
    for i in 0..count {
        let mut parents = Vec::new();
        if !made.is_empty() && !rng.percent(6) {
            parents.push(made[made.len() - 1 - rng.below(made.len().min(3))].0);
            if rng.percent(25) {
                let other = made[rng.below(made.len())].0;
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let mut model = parents
            .first()
            .and_then(|first| made.iter().find(|(id, _)| id == first))
            .map_or_else(Model::default, |(_, model)| model.clone());
        for _ in 0..=rng.below(3) {
            let path = RepoPath::new(rng.pick(&PATHS)).unwrap();
            match rng.below(10) {
                0 => {
                    model.files.remove(&path);
                }
                1 => {
                    let link = absent_id(&mut rng);
                    model
                        .outside
                        .insert(b"sub".to_vec(), ("160000".to_owned(), link));
                }
                2 => {
                    model.outside.remove(b"sub".as_slice());
                }
                n => {
                    let kind = match n {
                        3 => FileKind::Executable,
                        4 => FileKind::Symlink,
                        _ => FileKind::Regular,
                    };
                    model.files.insert(path, (kind, rng.pick(&blobs)));
                }
            }
        }
        let tree = put_model(&mut repo, &model);
        let bytes = commit_bytes(tree, &parents, 1_000_000 + i as u64, &format!("commit {i}"));
        let id = repo.insert(Kind::Commit, bytes).unwrap();
        made.push((id, model));
    }
    let commits: Vec<Oid> = made.iter().map(|(id, _)| *id).collect();
    let last = commits[commits.len() - 1];
    let pick = |rng: &mut Rng| commits[rng.below(commits.len())];
    repo.set_reference("refs/heads/main", last);
    repo.set_reference("refs/heads/topic", pick(&mut rng));
    repo.set_reference("refs/heads/Upper", pick(&mut rng));
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    repo.set_reference("refs/tags/light", pick(&mut rng));
    let target = pick(&mut rng);
    let annotated = repo
        .insert(Kind::Tag, tag_bytes(target, Kind::Commit, "v1", true))
        .unwrap();
    repo.set_reference("refs/tags/v1", annotated);
    let old = repo
        .insert(
            Kind::Tag,
            tag_bytes(pick(&mut rng), Kind::Commit, "old", false),
        )
        .unwrap();
    repo.set_reference("refs/tags/old", old);
    let outer = repo
        .insert(Kind::Tag, tag_bytes(annotated, Kind::Tag, "outer", true))
        .unwrap();
    repo.set_reference("refs/tags/outer", outer);
    let of_blob = repo
        .insert(Kind::Tag, tag_bytes(blobs[0], Kind::Blob, "blob", true))
        .unwrap();
    repo.set_reference("refs/tags/of-blob", of_blob);
    let empty = repo.insert(Kind::Tree, Vec::new()).unwrap();
    repo.set_reference("refs/tags/of-tree", empty);
    MemoryHistory {
        repo,
        commits,
        blobs,
    }
}

/// The proposal for the references of `repo`.
pub fn proposal<R: Repository>(repo: &R) -> Proposal {
    urd_import::names::propose(&repo.references().unwrap(), &repo.head().unwrap())
}

/// The reference `name` of `references`.
pub fn reference(references: &[Reference], name: &str) -> Reference {
    references
        .iter()
        .find(|reference| reference.name == name.as_bytes())
        .unwrap()
        .clone()
}

/// The id of the empty tree, which no commit's tree here is.
pub fn empty_tree() -> Oid {
    oid(Kind::Tree, b"").unwrap()
}
