//! A commit in a mounted working copy, up to the server: its changes taken from the core's
//! status, their contents read from the core and sent to the server in their namespaces,
//! and the changeset built as a materialized working copy builds it
//! ([`urd_wc::commit`]); then whether the server took a changeset whose answer was lost,
//! and the ref it moves forward.

use std::collections::BTreeSet;

use urd_engine::{
    Error, MAX_CALL_BYTES, MAX_ITEMS, Moves, RefName, RefRules, RegionAccess, RepoApi,
    WorkspaceName,
};
use urd_env::{Env, FileOf};
use urd_proto::node::v1 as pn;
use urd_rpc::RemoteClient;
use urd_store::Namespace;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;
use urd_vfs::{Errno, Kind, OpenFlags, Overlay, ROOT, RequestFs as _, Source, Vfs};
use urd_wc::FileState;
use urd_wc::commit::Record;

/// What a working copy follows on its server: a workspace, whose head its commits move, or
/// a ref, which its commits move forward. Written as a materialized working copy writes it
/// in its checkout: `workspace NAME` or `ref NAME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Followed {
    Workspace(WorkspaceName),
    Ref(RefName),
}

impl Followed {
    /// What `text` names; `None` if it names nothing a working copy follows.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let (what, name) = text.split_once(' ')?;
        match what {
            "workspace" => WorkspaceName::new(name).ok().map(Self::Workspace),
            "ref" => RefName::new(name).ok().map(Self::Ref),
            _ => None,
        }
    }
}

/// A changeset made of a working copy's changes, not yet sent.
pub(super) struct Made {
    pub(super) id: ChangesetId,
    pub(super) bytes: Vec<u8>,
    pub(super) parents: Vec<ChangesetId>,
    pub(super) added: u64,
    pub(super) modified: u64,
    pub(super) removed: u64,
}

/// What became of a commit before its changeset was sent.
pub(super) enum Prepared {
    /// The changeset, with its contents and nodes on the server.
    Made(Made),
    /// The daemon refused it: nothing was sent, or only contents.
    Refused(pn::Refused),
}

/// A refusal of the daemon's own.
pub(super) fn refused(refusal: pn::Refusal, message: String) -> pn::Refused {
    pn::Refused {
        refusal: refusal.into(),
        message,
        ..Default::default()
    }
}

/// The failure of a call to the server, as the daemon answers it: the server's own error,
/// which the caller reads as if it had called the server itself.
pub(super) fn upstream(error: &Error) -> connectrpc::ConnectError {
    urd_rpc::connect_error(error)
}

/// Takes the changes of `vfs` at `paths` (every change if none), from its status: sends
/// their contents that `client`'s server lacks, each in the namespace of its path, and the
/// nodes of their list if it is sharded; and builds the changeset on `parent` that records
/// them, as `request` says who wrote it, when and why.
///
/// # Errors
///
/// The failures of the server, as its own errors; of the core, as `unavailable`.
pub(super) async fn prepare<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    client: &RemoteClient,
    parent: ChangesetId,
    request: &pn::CommitRequest,
) -> Result<Prepared, connectrpc::ConnectError> {
    let mut paths = Vec::with_capacity(request.paths.len());
    for path in &request.paths {
        paths.push(RepoPath::new(path.as_str()).map_err(|error| {
            connectrpc::ConnectError::invalid_argument(format!("{path}: {error}"))
        })?);
    }
    let change_id = <[u8; ChangeId::LEN]>::try_from(request.change_id.as_slice())
        .map(ChangeId::from_bytes)
        .map_err(|_| {
            connectrpc::ConnectError::invalid_argument(format!(
                "change_id: an id of {} bytes, not {}",
                request.change_id.len(),
                ChangeId::LEN
            ))
        })?;
    let failed = |error: urd_vfs::VfsError| {
        connectrpc::ConnectError::unavailable(format!("the working copy's status: {error}"))
    };
    // Not made durable first, which costs a sync of each file written since the last: the
    // commit records the changes on the server, and the move onto it makes the working
    // copy durable, the files it recorded let go.
    let status = vfs.status().await.map_err(failed)?;
    let changes: Vec<urd_wc::Change> = status
        .changes
        .iter()
        .filter(|change| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|path| *path == change.path || path.is_ancestor_of(&change.path))
        })
        .filter_map(wc_change)
        .collect();
    if changes.is_empty() {
        let message = if paths.is_empty() {
            "nothing to commit: no file differs from the head".to_owned()
        } else {
            "nothing to commit: no file differs from the head at the paths given".to_owned()
        };
        return Ok(Prepared::Refused(refused(
            pn::Refusal::REFUSAL_NOTHING_TO_COMMIT,
            message,
        )));
    }
    let access = client
        .region_access()
        .await
        .map_err(|error| upstream(&error))?;
    if let Some(refusal) = not_written(&changes, &access) {
        return Ok(Prepared::Refused(refusal));
    }
    if let Some(refusal) = put_contents(vfs, client, &changes, &access).await? {
        return Ok(Prepared::Refused(refusal));
    }
    let parents = vec![parent];
    let mut nodes = Vec::new();
    let built = urd_wc::commit::file_changes(&parents, &changes, |node| nodes.push(node.bytes))
        .map_err(|error| {
            connectrpc::ConnectError::internal(format!(
                "the changes can't make a changeset: {error}"
            ))
        })?;
    put_nodes(client, nodes).await?;
    let record = Record {
        message: request.message.clone(),
        author: Person {
            name: request.author_name.clone(),
            email: request.author_email.clone(),
        },
        time: Timestamp {
            millis: request.millis,
            offset_minutes: i16::try_from(request.offset_minutes).map_err(|_| {
                connectrpc::ConnectError::invalid_argument("offset_minutes: out of range")
            })?,
        },
        change_id,
    };
    let bytes = urd_wc::commit::changeset(&parents, built, record).to_bytes();
    let count =
        |kind: fn(&urd_wc::Change) -> bool| changes.iter().filter(|c| kind(c)).count() as u64;
    Ok(Prepared::Made(Made {
        id: ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
        bytes,
        parents,
        added: count(|change| matches!(change, urd_wc::Change::Added { .. })),
        modified: count(|change| matches!(change, urd_wc::Change::Modified { .. })),
        removed: count(|change| matches!(change, urd_wc::Change::Removed { .. })),
    }))
}

/// The change of the core's status as a working copy's status gives it; `None` for one of
/// no file.
fn wc_change(change: &urd_vfs::Change) -> Option<urd_wc::Change> {
    let state = |info: &urd_vfs::FileInfo| FileState {
        content: info.content,
        size: info.size,
        kind: info.kind,
    };
    let path = change.path.clone();
    match (&change.before, &change.after) {
        (None, Some(after)) => Some(urd_wc::Change::Added {
            path,
            now: state(after),
        }),
        (Some(before), None) => Some(urd_wc::Change::Removed {
            path,
            was: state(before),
        }),
        (Some(before), Some(after)) => Some(urd_wc::Change::Modified {
            path,
            was: state(before),
            now: state(after),
        }),
        (None, None) => None,
    }
}

/// The refusal of the first of `changes` in a region the user doesn't write, as `access`
/// says, if any.
fn not_written(changes: &[urd_wc::Change], access: &RegionAccess) -> Option<pn::Refused> {
    if access.is_empty() {
        return None;
    }
    changes.iter().find_map(|change| {
        let path = change.path();
        let unwritten = access.unwritten(path)?;
        let (region, message) = match access.unread(path) {
            Some(unread) => (
                &unread.id,
                format!(
                    "`{path}` is in region {}, whose files you don't read: it can't be committed",
                    unread.id
                ),
            ),
            None => (
                &unwritten.id,
                format!(
                    "`{path}` is written only by the writers of region {}, and you are not one: \
                     it can't be committed",
                    unwritten.id
                ),
            ),
        };
        Some(pn::Refused {
            refusal: pn::Refusal::REFUSAL_DENIED.into(),
            message,
            path: path.as_str().to_owned(),
            region: region.to_string(),
            ..Default::default()
        })
    })
}

/// Sends the contents of `changes` that the server lacks, each once in each namespace, in
/// the order of paths, the public namespace first, then each region's, read from `vfs`;
/// a refusal if a file no longer holds what the status said.
async fn put_contents<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    client: &RemoteClient,
    changes: &[urd_wc::Change],
    access: &RegionAccess,
) -> Result<Option<pn::Refused>, connectrpc::ConnectError> {
    let mut seen = BTreeSet::new();
    let mut wanted: Vec<(Namespace, &RepoPath, &FileState)> = changes
        .iter()
        .filter_map(|change| {
            let now = change.now()?;
            let ns = if access.is_empty() {
                Namespace::Public
            } else {
                access.namespace_of(change.path())
            };
            Some((ns, change.path(), now))
        })
        .filter(|(ns, _, now)| seen.insert((ns.clone(), now.content)))
        .collect();
    // Stable: each namespace's in the order of paths.
    wanted.sort_by(|a, b| a.0.cmp(&b.0));
    for group in wanted.chunk_by(|a, b| a.0 == b.0) {
        let ns = &group[0].0;
        let mut batch: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0u64;
        for chunk in group.chunks(MAX_ITEMS) {
            let ids: Vec<ContentId> = chunk.iter().map(|(_, _, now)| now.content).collect();
            let held = match ns {
                Namespace::Public => client.has_contents(&ids).await,
                ns @ Namespace::Region(_) => client.has_contents_in(ns, &ids).await,
            }
            .map_err(|error| upstream(&error))?;
            for (&(_, path, now), held) in chunk.iter().zip(held) {
                if held {
                    continue;
                }
                let read = match read_file(vfs, path).await {
                    Ok(read) if ContentId::of(&read) == now.content => read,
                    Ok(_) | Err(Errno::NoEnt | Errno::IsDir | Errno::NotDir) => {
                        return Ok(Some(pn::Refused {
                            refusal: pn::Refusal::REFUSAL_CHANGED_DURING_READ.into(),
                            message: format!("{path} changed while the commit read it"),
                            path: path.as_str().to_owned(),
                            ..Default::default()
                        }));
                    }
                    Err(errno) => {
                        return Err(connectrpc::ConnectError::unavailable(format!(
                            "reading {path}: {errno}"
                        )));
                    }
                };
                let len = read.len() as u64;
                if !batch.is_empty()
                    && (batch.len() == MAX_ITEMS || bytes.saturating_add(len) > MAX_CALL_BYTES)
                {
                    send_contents(client, ns, std::mem::take(&mut batch)).await?;
                    bytes = 0;
                }
                bytes = bytes.saturating_add(len);
                batch.push(read);
            }
        }
        if !batch.is_empty() {
            send_contents(client, ns, batch).await?;
        }
    }
    Ok(None)
}

async fn send_contents(
    client: &RemoteClient,
    ns: &Namespace,
    contents: Vec<Vec<u8>>,
) -> Result<(), connectrpc::ConnectError> {
    match ns {
        Namespace::Public => client.put_contents(contents).await,
        ns @ Namespace::Region(_) => client.put_contents_in(ns, contents).await,
    }
    .map(|_| ())
    .map_err(|error| upstream(&error))
}

/// Sends the nodes of a sharded list of file changes, in calls within the server's bounds.
async fn put_nodes(
    client: &RemoteClient,
    nodes: Vec<Vec<u8>>,
) -> Result<(), connectrpc::ConnectError> {
    let mut batch = Vec::new();
    let mut bytes = 0u64;
    for node in nodes {
        let len = node.len() as u64;
        if !batch.is_empty()
            && (batch.len() == MAX_ITEMS || bytes.saturating_add(len) > MAX_CALL_BYTES)
        {
            send_nodes(client, std::mem::take(&mut batch)).await?;
            bytes = 0;
        }
        bytes = bytes.saturating_add(len);
        batch.push(node);
    }
    if !batch.is_empty() {
        send_nodes(client, batch).await?;
    }
    Ok(())
}

async fn send_nodes(
    client: &RemoteClient,
    nodes: Vec<Vec<u8>>,
) -> Result<(), connectrpc::ConnectError> {
    client
        .put_change_lists(nodes)
        .await
        .map(|_| ())
        .map_err(|error| upstream(&error))
}

/// The bytes of the file at `path` in `vfs`: a link's target, as its content is. Each
/// lookup made on the way is given back.
async fn read_file<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
) -> Result<Vec<u8>, Errno> {
    let mut looked = Vec::new();
    let read = read_looked(vfs, path, &mut looked).await;
    for ino in looked {
        vfs.forget(ino, 1);
    }
    read
}

async fn read_looked<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
    looked: &mut Vec<u64>,
) -> Result<Vec<u8>, Errno> {
    let mut ino = ROOT;
    let mut kind = Kind::Dir;
    for name in path.components() {
        let entry = vfs.lookup(ino, name.as_bytes()).await?;
        ino = entry.attr.ino;
        kind = entry.attr.kind;
        looked.push(ino);
    }
    match kind {
        Kind::Dir => Err(Errno::IsDir),
        Kind::Symlink => vfs.readlink(ino).await,
        Kind::File => {
            let opened = vfs.open(ino, OpenFlags::read_only()).await?;
            let mut bytes = Vec::new();
            let read = loop {
                match vfs.read(ino, opened.fh, bytes.len() as u64, 1 << 20).await {
                    Ok(piece) if piece.is_empty() => break Ok(()),
                    Ok(piece) => bytes.extend_from_slice(&piece),
                    Err(errno) => break Err(errno),
                }
            };
            let _ = vfs.release(ino, opened.fh).await;
            read.map(|()| bytes)
        }
    }
}

/// Whether the server of `client` took the changeset `changeset`, made on what `followed`
/// names at `version`: the version that follows it there if it did, `None` if it did not.
/// A workspace took it if its head is it or comes after it; then its version, or `version`
/// if another moved it since, which a commit on it then finds stale. A ref's changeset is
/// taken once the server knows it, its version the next of `version`.
///
/// # Errors
///
/// The failures of the server: whether it took it is not known.
pub(super) async fn taken(
    client: &RemoteClient,
    followed: &Followed,
    changeset: ChangesetId,
    version: u64,
) -> Result<Option<u64>, Error> {
    match followed {
        Followed::Workspace(name) => {
            let Some(now) = client.workspace(name).await? else {
                return Ok(None);
            };
            match now.head {
                Some(head) if head == changeset => Ok(Some(now.version)),
                Some(head) => match client.is_ancestor(changeset, head).await {
                    Ok(true) => Ok(Some(version)),
                    Ok(false) | Err(Error::Unknown(_)) => Ok(None),
                    Err(error) => Err(error),
                },
                None => Ok(None),
            }
        }
        Followed::Ref(_) => match client.root_tree(changeset).await {
            Ok(_) => Ok(Some(version + 1)),
            Err(Error::Unknown(_)) => Ok(None),
            Err(error) => Err(error),
        },
    }
}

/// Moves the ref `name` forward to `to`, a commit made on `from`: where the ref is at
/// `from`, or behind `to`; made at `to` if missing. Where another moved it elsewhere, it
/// stays: the warnings say so.
pub(super) async fn follow_ref(
    client: &RemoteClient,
    name: &RefName,
    from: ChangesetId,
    to: ChangesetId,
) -> Vec<String> {
    let not_moved = |error: &Error| {
        format!(
            "`{name}` was not moved forward to the commit on the server: {error}; `urd sync` moves it"
        )
    };
    // A ref moved by someone else between the read and the move is read again.
    for _ in 0..8 {
        let moved = match client.reference(name).await {
            Ok(None) => client
                .make_ref(
                    name,
                    to,
                    RefRules {
                        moves: Moves::Forward,
                    },
                )
                .await
                .map(|_| ()),
            Ok(Some(now)) if now.head == to => Ok(()),
            Ok(Some(now)) => {
                let behind = now.head == from
                    || match client.is_ancestor(now.head, to).await {
                        Ok(behind) => behind,
                        Err(error) => return vec![not_moved(&error)],
                    };
                if !behind {
                    return vec![format!(
                        "`{name}` moved on the server to {}, which this commit is not on: the \
                         ref stays there, and the working copy at the commit",
                        now.head
                    )];
                }
                client.move_ref(name, to, now.version).await.map(|_| ())
            }
            Err(error) => Err(error),
        };
        match moved {
            Ok(()) => return Vec::new(),
            Err(Error::RefMoved { .. }) => {}
            Err(error) => return vec![not_moved(&error)],
        }
    }
    vec![format!(
        "`{name}` kept moving on the server: it was not moved to the commit; `urd sync` moves it"
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_working_copy_follows_reads_as_a_checkout_writes_it() {
        assert_eq!(
            Followed::parse("workspace ada-mono"),
            Some(Followed::Workspace(WorkspaceName::new("ada-mono").unwrap()))
        );
        assert_eq!(
            Followed::parse("ref main"),
            Some(Followed::Ref(RefName::new("main").unwrap()))
        );
        assert_eq!(Followed::parse("main"), None);
        assert_eq!(Followed::parse("branch main"), None);
    }
}
