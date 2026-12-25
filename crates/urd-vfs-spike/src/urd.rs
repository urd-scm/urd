//! Snapshots read from a real Urd repository through the engine: the trees of a few
//! changesets, with every content they name read from the store into memory, so that the
//! store is closed before anything is mounted.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use urd_engine::{Engine, MAX_LISTING, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::Name;
use urd_types::tree::Entry;

use crate::api::Kind;
use crate::tree::{Contents, DirNode, FileNode, Node, Snapshot, Source};

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// The contents of the files of the snapshots, by key.
#[derive(Debug, Default)]
pub struct StoreContents {
    by_key: HashMap<[u8; 32], Arc<[u8]>>,
}

impl Contents for StoreContents {
    fn write_to(&self, file: &FileNode, out: &mut dyn Write) -> io::Result<()> {
        let bytes = self
            .by_key
            .get(&file.key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "content not loaded"))?;
        out.write_all(bytes)
    }
}

/// The snapshots of the repository whose store is `store`: the head of the ref `head_ref`,
/// then the changesets `back` first-parent steps behind it, for each of `back`.
///
/// # Errors
///
/// Those of the store and the engine; `NotFound` for a missing ref or a history too short.
pub fn load(store: &Path, head_ref: &str, back: &[usize]) -> io::Result<Source> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(load_async(store, head_ref, back))
}

async fn load_async(store: &Path, head_ref: &str, back: &[usize]) -> io::Result<Source> {
    let env = RealEnv::new();
    let local = Local::open_reading(env.clone(), store, Options::default())
        .await
        .map_err(other)?;
    let meta = local.meta().clone();
    let engine = Engine::open(env, local.clone(), meta).await.map_err(other)?;
    let result = load_with(&engine, head_ref, back).await;
    let _ = local.close().await;
    result
}

async fn load_with<A: RepoApi>(api: &A, head_ref: &str, back: &[usize]) -> io::Result<Source> {
    let name = urd_engine::RefName::new(head_ref).map_err(other)?;
    let head = api
        .reference(&name)
        .await
        .map_err(other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no ref {head_ref}")))?
        .head;
    let mut revs = vec![(head_ref.to_owned(), head)];
    for &n in back {
        let mut at = head;
        for step in 0..n {
            let cs = api
                .changesets(&[at])
                .await
                .map_err(other)?
                .pop()
                .flatten()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown changeset"))?;
            at = *cs.parents.first().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("history ends after {step}"))
            })?;
        }
        revs.push((format!("{head_ref}~{n}"), at));
    }
    let mut contents = StoreContents::default();
    let mut dirs: HashMap<TreeId, Arc<DirNode>> = HashMap::new();
    let mut snapshots = Vec::new();
    for (label, cs) in revs {
        let root_id = api.root_tree(cs).await.map_err(other)?;
        let root = load_dir(api, root_id, &mut dirs, &mut contents).await?;
        let time = api
            .changesets(&[cs])
            .await
            .map_err(other)?
            .pop()
            .flatten()
            .map_or(0, |c| c.author_time.millis / 1000);
        snapshots.push(Arc::new(Snapshot {
            name: format!("{label} ({})", short(cs)),
            root,
            time,
        }));
    }
    Ok(Source {
        snapshots,
        contents: Arc::new(contents),
    })
}

fn short(cs: ChangesetId) -> String {
    cs.to_string().chars().take(12).collect()
}

fn content_key(id: ContentId) -> [u8; 32] {
    *id.hash().as_bytes()
}

async fn load_dir<A: RepoApi>(
    api: &A,
    tree: TreeId,
    dirs: &mut HashMap<TreeId, Arc<DirNode>>,
    contents: &mut StoreContents,
) -> io::Result<Arc<DirNode>> {
    if let Some(d) = dirs.get(&tree) {
        return Ok(d.clone());
    }
    let mut entries: Vec<(Name, Entry)> = Vec::new();
    let mut after: Option<Name> = None;
    loop {
        let page = api
            .list_tree(tree, after.as_ref(), MAX_LISTING)
            .await
            .map_err(other)?;
        after = page.entries.last().map(|(n, _)| n.clone());
        entries.extend(page.entries);
        if !page.more {
            break;
        }
    }
    let mut children = Vec::with_capacity(entries.len());
    for (name, entry) in entries {
        let node = match entry {
            Entry::Dir { tree: sub, .. } => {
                Node::Dir(Box::pin(load_dir(api, sub, dirs, contents)).await?)
            }
            Entry::File {
                content,
                size,
                kind,
            } => {
                let key = content_key(content);
                if !contents.by_key.contains_key(&key) {
                    let bytes = api.read_content(content).await.map_err(other)?.ok_or_else(
                        || io::Error::new(io::ErrorKind::NotFound, format!("no content {content}")),
                    )?;
                    contents.by_key.insert(key, bytes.into());
                }
                Node::File(FileNode {
                    key,
                    size,
                    kind: match kind {
                        FileKind::Regular => Kind::File,
                        FileKind::Executable => Kind::Exec,
                        FileKind::Symlink => Kind::Symlink,
                    },
                })
            }
        };
        children.push((name.as_str().into(), node));
    }
    let node = Arc::new(DirNode {
        id: *tree.hash().as_bytes(),
        children,
    });
    dirs.insert(tree, node.clone());
    Ok(node)
}
