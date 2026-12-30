//! Histories made through the engine's interface: changesets with any parents and any
//! tree, merges and several roots among them, which no command makes yet.

use std::collections::{BTreeMap, BTreeSet};

use urd_cli::commands::commit;
use urd_engine::{MAX_BATCH, MAX_ITEMS, RepoApi, WorkspaceName};
use urd_types::changeset::{Changeset, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_wc::{Change, FileState};

/// The files of a tree: what each holds, and its kind. A link holds its target.
pub type Files = BTreeMap<RepoPath, (Vec<u8>, FileKind)>;

/// The path `text`.
pub fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// Files from pairs of a path and what a regular file there holds.
pub fn files(pairs: &[(&str, &str)]) -> Files {
    pairs
        .iter()
        .map(|(at, bytes)| (path(at), (bytes.as_bytes().to_vec(), FileKind::Regular)))
        .collect()
}

/// What a changeset made here records besides its files.
#[derive(Clone, Debug)]
pub struct Meta {
    pub message: String,
    pub millis: i64,
    pub offset_minutes: i16,
}

impl Meta {
    pub fn message(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            millis: 1_796_734_991_000,
            offset_minutes: 60,
        }
    }
}

/// The author of the changesets made here.
pub fn author() -> Person {
    Person {
        name: "Grace Hopper".to_owned(),
        email: "grace@example.com".to_owned(),
    }
}

/// The changes that turn `base` into `files`, in the order of paths, as a status gives them.
pub fn changes(base: &Files, files: &Files) -> Vec<Change> {
    let paths: BTreeSet<&RepoPath> = base.keys().chain(files.keys()).collect();
    let state = |(bytes, kind): &(Vec<u8>, FileKind)| FileState::of(bytes, *kind);
    paths
        .into_iter()
        .filter_map(|at| match (base.get(at), files.get(at)) {
            (None, Some(now)) => Some(Change::Added {
                path: at.clone(),
                now: state(now),
            }),
            (Some(was), None) => Some(Change::Removed {
                path: at.clone(),
                was: state(was),
            }),
            (Some(was), Some(now)) if was != now => Some(Change::Modified {
                path: at.clone(),
                was: state(was),
                now: state(now),
            }),
            _ => None,
        })
        .collect()
}

/// The encoded changeset on `parents` whose tree is `files`, the tree of its first parent
/// being `base`, and the nodes of its list of changes when it is long.
pub fn encode(
    parents: &[ChangesetId],
    base: &Files,
    files: &Files,
    meta: &Meta,
) -> (ChangesetId, Vec<u8>, Vec<Vec<u8>>) {
    let mut nodes = Vec::new();
    let built = commit::file_changes(parents, &changes(base, files), |node| {
        nodes.push(node.bytes);
    })
    .unwrap();
    let mut changeset = Changeset::new(
        author(),
        Timestamp {
            millis: meta.millis,
            offset_minutes: meta.offset_minutes,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.message.clone_from(&meta.message);
    changeset.file_changes = built.file_changes;
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    (id, bytes, nodes)
}

/// Puts the contents of `files` that `api` lacks.
pub async fn put_files<A: RepoApi>(api: &A, files: &Files) {
    let mut seen = BTreeSet::new();
    let contents: Vec<&Vec<u8>> = files
        .values()
        .map(|(bytes, _)| bytes)
        .filter(|bytes| seen.insert(ContentId::of(bytes)))
        .collect();
    for chunk in contents.chunks(MAX_ITEMS) {
        let ids: Vec<ContentId> = chunk.iter().map(|bytes| ContentId::of(bytes)).collect();
        let held = api.has_contents(&ids).await.unwrap();
        let wanted: Vec<Vec<u8>> = chunk
            .iter()
            .zip(held)
            .filter(|(_, held)| !held)
            .map(|(bytes, _)| (*bytes).clone())
            .collect();
        if !wanted.is_empty() {
            api.put_contents(wanted).await.unwrap();
        }
    }
}

/// Makes, through `api`, the changeset on `parents` whose tree is `files`, the tree of its
/// first parent being `base`; the head of `default` moves to it.
pub async fn make<A: RepoApi>(
    api: &A,
    parents: &[ChangesetId],
    base: &Files,
    files: &Files,
    meta: &Meta,
) -> ChangesetId {
    put_files(api, files).await;
    let (id, bytes, nodes) = encode(parents, base, files, meta);
    for chunk in nodes.chunks(64) {
        api.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    create(api, vec![bytes]).await;
    id
}

/// Creates the encoded changesets `batch` through `api`, in batches the engine takes; the
/// head of `default` moves to the last.
pub async fn create<A: RepoApi>(api: &A, batch: Vec<Vec<u8>>) {
    let name = WorkspaceName::default_workspace();
    for chunk in batch.chunks(MAX_BATCH) {
        let version = api
            .workspace(&name)
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        api.create_changesets(&name, chunk.to_vec(), version)
            .await
            .unwrap();
    }
}

/// A line of `n` changesets with no files, made through `api` on `parent`: their ids, the
/// oldest first. The head of `default` moves to the last.
pub async fn line<A: RepoApi>(api: &A, parent: Option<ChangesetId>, n: usize) -> Vec<ChangesetId> {
    let empty = Files::new();
    let mut ids = Vec::with_capacity(n);
    let mut batch = Vec::with_capacity(n);
    let mut last = parent;
    for i in 0..n {
        let parents: Vec<ChangesetId> = last.into_iter().collect();
        let (id, bytes, _) = encode(&parents, &empty, &empty, &Meta::message(&format!("{i}")));
        ids.push(id);
        batch.push(bytes);
        last = Some(id);
    }
    create(api, batch).await;
    ids
}
