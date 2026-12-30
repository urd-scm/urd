//! What the tests of the import of a stream share: a stream imported into a repository in
//! memory, and what the repository then holds, read back.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::io::Cursor;

use urd_engine::{RefName, RepoApi, SourceId, SourceName, Tag};
use urd_env::RealEnv;
use urd_git::oid::Oid;
use urd_import::stream::{Refusal, StreamError, StreamImport, StreamReport, import_stream};
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use crate::imports::in_memory;

/// The source the tests import streams under.
pub fn source() -> SourceName {
    SourceName::new("stream").unwrap()
}

/// An import of a stream under [`source`], every branch and tag named as the rules name them.
pub fn import_of() -> StreamImport {
    StreamImport::new(source())
}

/// Imports `stream` into `api`, as `import` says, with nothing to make durable.
pub async fn import_bytes<A: RepoApi + Clone + 'static>(
    api: &A,
    stream: &[u8],
    import: StreamImport,
) -> Result<StreamReport, StreamError> {
    import_stream(
        &RealEnv::new(),
        Cursor::new(stream.to_vec()),
        api,
        in_memory(),
        import,
    )
    .await
}

/// Imports `stream` into `api` under [`source`]; panics if it fails.
pub async fn imported<A: RepoApi + Clone + 'static>(api: &A, stream: &[u8]) -> StreamReport {
    import_bytes(api, stream, import_of())
        .await
        .unwrap_or_else(|error| panic!("{error}"))
}

/// The refusal an import failed with; panics if it failed otherwise.
pub fn refusal(result: Result<StreamReport, StreamError>) -> Refusal {
    match result {
        Err(StreamError::Refused(refusal)) => refusal,
        Err(other) => panic!("not a refusal: {other}"),
        Ok(_) => panic!("the import did not fail"),
    }
}

/// The files of the tree of `at`: each path with its kind and its bytes.
pub async fn files<A: RepoApi>(api: &A, at: ChangesetId) -> BTreeMap<String, (FileKind, Vec<u8>)> {
    let mut files = BTreeMap::new();
    let mut dirs: Vec<Option<RepoPath>> = vec![None];
    while let Some(dir) = dirs.pop() {
        let mut after = None;
        loop {
            let listing = api
                .list_dir(at, dir.as_ref(), after.as_ref(), 1000)
                .await
                .unwrap();
            for (name, entry) in &listing.entries {
                let path = match &dir {
                    Some(dir) => dir.join(name).unwrap(),
                    None => RepoPath::new(name.as_str()).unwrap(),
                };
                match entry {
                    Entry::File { content, kind, .. } => {
                        let bytes = api.read_content(*content).await.unwrap().unwrap();
                        files.insert(path.as_str().to_owned(), (*kind, bytes));
                    }
                    Entry::Dir { .. } => dirs.push(Some(path)),
                    Entry::Conflict { .. } => panic!("a conflict at {path}"),
                }
            }
            after = listing.entries.last().map(|(name, _)| name.clone());
            if !listing.more {
                break;
            }
        }
    }
    files
}

/// The files of `at`, each with its kind and its bytes as text.
pub async fn text_files<A: RepoApi>(api: &A, at: ChangesetId) -> Vec<(String, FileKind, String)> {
    files(api, at)
        .await
        .into_iter()
        .map(|(path, (kind, bytes))| (path, kind, String::from_utf8(bytes).unwrap()))
        .collect()
}

/// The changeset the ref `name` is at, if there is one.
pub async fn ref_at<A: RepoApi>(api: &A, name: &str) -> Option<ChangesetId> {
    api.reference(&RefName::new(name).unwrap())
        .await
        .unwrap()
        .map(|reference| reference.head)
}

/// The tag `name`, if there is one.
pub async fn tag_of<A: RepoApi>(api: &A, name: &str) -> Option<Tag> {
    api.tag(&RefName::new(name).unwrap()).await.unwrap()
}

/// The changeset `id`.
pub async fn changeset<A: RepoApi>(api: &A, id: ChangesetId) -> Changeset {
    api.changesets(&[id]).await.unwrap()[0].clone().unwrap()
}

/// The changeset the original id `id` of the source is mapped to.
pub async fn mapped<A: RepoApi>(api: &A, id: &[u8]) -> Option<ChangesetId> {
    api.mapped_ids(&source(), &[SourceId::new(id.to_vec()).unwrap()])
        .await
        .unwrap()[0]
}

/// The changes of the entries `changeset` keeps outside Urd's tree: each path, and the mode
/// and id it is put with, or none for its removal.
pub fn outside(changeset: &Changeset) -> Vec<(String, Option<(String, Oid)>)> {
    let Some(bytes) = changeset.extra.get("import.git.outside") else {
        return Vec::new();
    };
    let Value::Array(items) = cbor::decode(bytes).unwrap() else {
        panic!("not an array")
    };
    items
        .into_iter()
        .map(|item| {
            let Value::Map(fields) = item else {
                panic!("not a map")
            };
            let mut fields = fields.into_iter();
            let Some((0, Value::Bytes(path))) = fields.next() else {
                panic!("no path")
            };
            let path = String::from_utf8(path).unwrap();
            match (fields.next(), fields.next()) {
                (Some((1, Value::Text(mode))), Some((2, Value::Bytes(id)))) => (
                    path,
                    Some((mode, Oid::from_sha1(<[u8; 20]>::try_from(id).unwrap()))),
                ),
                (None, None) => (path, None),
                other => panic!("an item {other:?}"),
            }
        })
        .collect()
}

/// The byte string a key of `extra` holds.
pub fn extra_bytes(changeset: &Changeset, key: &str) -> Option<Vec<u8>> {
    changeset
        .extra
        .get(key)
        .map(|value| match cbor::decode(value) {
            Ok(Value::Bytes(bytes)) => bytes,
            other => panic!("{key}: {other:?}"),
        })
}
