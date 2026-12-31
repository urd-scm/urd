//! A commit in a mounted working copy, up to the server: its changes taken from the core's
//! status, their contents read from the core and sent to the server in their namespaces,
//! and the changeset built as a materialized working copy builds it
//! ([`urd_wc::commit`]); then whether the server took a changeset whose answer was lost,
//! and the ref it moves forward.

use std::collections::{BTreeMap, BTreeSet};

use urd_engine::{
    Contents, Edit, Error, MAX_CALL_BYTES, MAX_ITEMS, MAX_PAGE, Moves, RefName, RefRules,
    RegionAccess, RepoApi, WorkspaceName,
};
use urd_env::{Env, FileOf};
use urd_proto::node::v1 as pn;
use urd_rpc::RemoteClient;
use urd_store::Namespace;
use urd_types::agent::{Agent, AgentError, AgentId, AgentProgram, Model};
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;
use urd_vfs::{Errno, Kind, OpenFlags, Overlay, ROOT, RequestFs as _, Source, Vfs};
use urd_wc::FileState;
use urd_wc::commit::Record;
use urd_wc::conflict::Record as Conflicts;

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

/// The agent that records the commit of `request` for its user, as it names itself: `None`
/// for none.
///
/// # Errors
///
/// An agent whose model, id or program breaks its rules, as `invalid_argument`.
pub(super) fn agent(
    request: &pn::CommitRequest,
) -> Result<Option<Agent>, connectrpc::ConnectError> {
    let Some(agent) = request.agent.as_option() else {
        return Ok(None);
    };
    let bad =
        |error: AgentError| connectrpc::ConnectError::invalid_argument(format!("agent: {error}"));
    Ok(Some(Agent {
        model: Model::new(&agent.model).map_err(bad)?,
        id: agent
            .id
            .as_deref()
            .map(AgentId::new)
            .transpose()
            .map_err(bad)?,
        program: agent
            .program
            .as_deref()
            .map(AgentProgram::new)
            .transpose()
            .map_err(bad)?,
    }))
}

/// Takes the changes of `vfs` at `paths` (every change if none), from its status: sends
/// their contents that `client`'s server lacks, each in the namespace of its path, and the
/// nodes of their list if it is sharded; and builds the changeset on `parent` that records
/// them, as `request` says who wrote it, when and why. A change that touches a conflict of
/// `shown` is refused.
///
/// # Errors
///
/// The failures of the server, as its own errors; of the core, as `unavailable`.
pub(super) async fn prepare<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    client: &RemoteClient,
    (parent, shown): (ChangesetId, &Conflicts),
    request: &pn::CommitRequest,
) -> Result<Prepared, connectrpc::ConnectError> {
    let change_id = <[u8; ChangeId::LEN]>::try_from(request.change_id.as_slice())
        .map(ChangeId::from_bytes)
        .map_err(|_| {
            connectrpc::ConnectError::invalid_argument(format!(
                "change_id: an id of {} bytes, not {}",
                request.change_id.len(),
                ChangeId::LEN
            ))
        })?;
    let changes = match changes_taken(vfs, client, request, shown, None).await? {
        Ok(changes) => changes,
        Err(refusal) => return Ok(Prepared::Refused(refusal)),
    };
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
        provenance: agent(request)?.map(|agent| agent.provenance()),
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

/// The changes of `vfs` at the paths `request` names (every change if none), from its
/// status, their contents that `client`'s server lacks sent, each in the namespace of its
/// path; or the daemon's refusal: of no change (unless `amend` says that an amend with a
/// message takes none), of a change at a conflicted path of `shown` or at a side file shown
/// for one (before the server is asked anything), of a change in a region the user doesn't
/// write, or of a file that changed as it was read. For an amend, `amend` holds the head
/// and the changeset amended: below the head, a change at a path a changeset above it
/// changes is refused.
async fn changes_taken<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    client: &RemoteClient,
    request: &pn::CommitRequest,
    shown: &Conflicts,
    amend: Option<(ChangesetId, ChangesetId)>,
) -> Result<Result<Vec<urd_wc::Change>, pn::Refused>, connectrpc::ConnectError> {
    let mut paths = Vec::with_capacity(request.paths.len());
    for path in &request.paths {
        paths.push(RepoPath::new(path.as_str()).map_err(|error| {
            connectrpc::ConnectError::invalid_argument(format!("{path}: {error}"))
        })?);
    }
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
    let what = if request.amend { "amend" } else { "commit" };
    // An amend may give a new message alone.
    if changes.is_empty() && (!request.amend || request.message.is_empty()) {
        let message = if paths.is_empty() {
            format!("nothing to {what}: no file differs from the head")
        } else {
            format!("nothing to {what}: no file differs from the head at the paths given")
        };
        return Ok(Err(refused(
            pn::Refusal::REFUSAL_NOTHING_TO_COMMIT,
            message,
        )));
    }
    if let Some(refusal) = super::conflicts::conflicted(&shown.touched(&changes), request.amend) {
        return Ok(Err(refusal));
    }
    let above = match amend {
        Some((head, target)) if head != target => changed_above(client, head, target).await?,
        _ => BTreeSet::new(),
    };
    if let Some(change) = changes.iter().find(|change| above.contains(change.path())) {
        let path = change.path();
        return Ok(Err(pn::Refused {
            refusal: pn::Refusal::REFUSAL_CHANGED_ABOVE.into(),
            message: format!(
                "`{path}` is changed by a changeset above the one amended: its change can't go \
                 below them"
            ),
            path: path.as_str().to_owned(),
            ..Default::default()
        }));
    }
    if changes.is_empty() {
        return Ok(Ok(changes));
    }
    let access = client
        .region_access()
        .await
        .map_err(|error| upstream(&error))?;
    if let Some(refusal) = not_written(&changes, &access) {
        return Ok(Err(refusal));
    }
    if let Some(refusal) = put_contents(vfs, client, &changes, &access).await? {
        return Ok(Err(refusal));
    }
    Ok(Ok(changes))
}

/// The edits of an amend made of a working copy's changes, not yet sent.
pub(super) struct Edits {
    pub(super) files: BTreeMap<RepoPath, Edit>,
    pub(super) added: u64,
    pub(super) modified: u64,
    pub(super) removed: u64,
}

/// What became of an amend before it was sent.
pub(super) enum PreparedAmend {
    /// The edits, with their contents on the server.
    Made(Edits),
    /// The daemon refused it: nothing was sent, or only contents.
    Refused(pn::Refused),
}

/// The paths the changesets above `target`, up to `head`, change.
///
/// # Errors
///
/// The failures of the server, as its own errors.
async fn changed_above(
    client: &RemoteClient,
    head: ChangesetId,
    target: ChangesetId,
) -> Result<BTreeSet<RepoPath>, connectrpc::ConnectError> {
    let mut above = BTreeSet::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = client
            .changed_files(Some(target), Some(head), after.as_ref(), MAX_PAGE)
            .await
            .map_err(|error| upstream(&error))?;
        after = page.files.last().map(|(path, _)| path.clone());
        above.extend(page.files.into_iter().map(|(path, _)| path));
        if !page.more {
            return Ok(above);
        }
    }
}

/// Takes the changes of `vfs` at the paths `request` names (every change if none), as
/// [`prepare`] does, for an amend of `target` in a working copy on `head` that shows the
/// conflicts `shown`: refused if one is at a path a changeset above `target` changes; sends
/// their contents, and gives the edits that fold them into `target`.
///
/// # Errors
///
/// The failures of the server, as its own errors; of the core, as `unavailable`.
pub(super) async fn prepare_amend<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    client: &RemoteClient,
    (head, target, shown): (ChangesetId, ChangesetId, &Conflicts),
    request: &pn::CommitRequest,
) -> Result<PreparedAmend, connectrpc::ConnectError> {
    let amend = Some((head, target));
    let changes = match changes_taken(vfs, client, request, shown, amend).await? {
        Ok(changes) => changes,
        Err(refusal) => return Ok(PreparedAmend::Refused(refusal)),
    };
    let mut edits = BTreeMap::new();
    for change in &changes {
        let edit = match change.now() {
            Some(now) => Edit::Put {
                contents: Contents::Id(now.content),
                kind: now.kind,
            },
            None => Edit::Delete,
        };
        edits.insert(change.path().clone(), edit);
    }
    let count =
        |kind: fn(&urd_wc::Change) -> bool| changes.iter().filter(|c| kind(c)).count() as u64;
    Ok(PreparedAmend::Made(Edits {
        files: edits,
        added: count(|change| matches!(change, urd_wc::Change::Added { .. })),
        modified: count(|change| matches!(change, urd_wc::Change::Modified { .. })),
        removed: count(|change| matches!(change, urd_wc::Change::Removed { .. })),
    }))
}

/// The change of the core's status as a working copy's status gives it; `None` for one of
/// no file.
pub(super) fn wc_change(change: &urd_vfs::Change) -> Option<urd_wc::Change> {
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
pub(super) async fn put_contents<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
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
pub(super) async fn read_file<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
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
                        ..RefRules::default()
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

    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use urd_engine::{Engine, Initialised, Region, RegionMap, RegionState};
    use urd_env::{Fs as _, Listener as _, Net as _, RealEnv};
    use urd_meta::MemMeta;
    use urd_store::{MemObjects, RegionId};
    use urd_types::changeset::{Changeset, FileChange, FileChangeList, FileChanges, FileKind};
    use urd_types::path::Name;
    use urd_types::tree::{Entry, Tree};
    use urd_vfs::{FileCache, MemSource, Options, StoreOverlay};

    type MemEngine = Engine<RealEnv, MemObjects, MemMeta>;
    type MemVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    /// A repository on a server of the loopback, and the calls it took, by method.
    struct Upstream {
        engine: Arc<MemEngine>,
        client: RemoteClient,
        url: String,
        calls: Arc<Mutex<BTreeMap<String, usize>>>,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Upstream {
        async fn start() -> Self {
            let env = RealEnv::new();
            let (engine, made) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
                .await
                .unwrap();
            assert_eq!(made, Initialised::Made);
            let engine = Arc::new(engine);
            let served = Arc::clone(&engine);
            let calls = Arc::new(Mutex::new(BTreeMap::new()));
            let counted = Arc::clone(&calls);
            let router =
                urd_rpc::router(move |name: &str| (name == "mono").then(|| Arc::clone(&served)))
                    .layer(axum::middleware::from_fn(
                        move |request: axum::extract::Request, next: axum::middleware::Next| {
                            let method = request
                                .uri()
                                .path()
                                .rsplit('/')
                                .next()
                                .unwrap_or("")
                                .to_owned();
                            *counted
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .entry(method)
                                .or_default() += 1;
                            next.run(request)
                        },
                    ));
            let listener = env.net().bind(0).await.unwrap();
            let port = listener.local_port().unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            tokio::spawn(urd_rpc::serve(listener, router, async move {
                drop(stopped.await);
            }));
            let url = format!("http://127.0.0.1:{port}/mono");
            let client = RemoteClient::new(&env, &url).unwrap();
            Self {
                engine,
                client,
                url,
                calls,
                stop: Some(stop),
            }
        }

        /// How many calls of `method` it took since the last time it was asked.
        fn calls(&self, method: &str) -> usize {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(method)
                .unwrap_or(0)
        }

        /// A changeset on `parents` that writes `bytes` at `at`, made known: its contents
        /// put first.
        async fn changeset(
            &self,
            parents: &[ChangesetId],
            at: &str,
            bytes: &[u8],
        ) -> (Vec<u8>, ChangesetId) {
            self.engine
                .put_contents(vec![bytes.to_vec()])
                .await
                .unwrap();
            let mut changeset = Changeset::new(
                Person {
                    name: "Ada".into(),
                    email: "ada@example.com".into(),
                },
                Timestamp {
                    millis: 1,
                    offset_minutes: 0,
                },
            );
            changeset.parents = parents.to_vec();
            changeset.file_changes = FileChanges::Inline(BTreeMap::from([(
                path(at),
                FileChange::Change {
                    content: ContentId::of(bytes),
                    size: bytes.len() as u64,
                    kind: FileKind::Regular,
                    copy_from: None,
                },
            )]));
            let bytes = changeset.to_bytes();
            let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
            (bytes, id)
        }

        /// The same, made known.
        async fn known(&self, parents: &[ChangesetId], at: &str, bytes: &[u8]) -> ChangesetId {
            let (encoded, id) = self.changeset(parents, at, bytes).await;
            self.engine.put_changesets(vec![encoded]).await.unwrap();
            id
        }
    }

    impl Drop for Upstream {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                stop.send(()).ok();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_whose_answer_was_lost_was_taken_if_the_head_is_it_or_comes_after_it() {
        let up = Upstream::start().await;
        let ada = Followed::Workspace(WorkspaceName::new("ada").unwrap());
        let (first, c1) = up.changeset(&[], "a", b"one").await;
        assert_eq!(
            taken(&up.client, &ada, c1, 0).await.unwrap(),
            None,
            "no workspace"
        );
        let name = WorkspaceName::new("ada").unwrap();
        let made = up
            .engine
            .create_changesets(&name, vec![first], 0)
            .await
            .unwrap();
        // The head is it: the version it moved to.
        assert_eq!(
            taken(&up.client, &ada, c1, 0).await.unwrap(),
            Some(made.version)
        );
        assert_ne!(made.version, 0);
        // Another moved the workspace on since: the version the commit was made at.
        let (second, c2) = up.changeset(&[c1], "a", b"two").await;
        let moved = up
            .engine
            .create_changesets(&name, vec![second], made.version)
            .await
            .unwrap();
        assert_ne!(moved.version, 7);
        assert_eq!(taken(&up.client, &ada, c1, 7).await.unwrap(), Some(7));
        // A changeset the head does not come after, or one the server does not know.
        let beside = up.known(&[c1], "b", b"beside").await;
        assert_eq!(taken(&up.client, &ada, beside, 7).await.unwrap(), None);
        let (_, unknown) = up.changeset(&[c2], "c", b"unknown").await;
        assert_eq!(taken(&up.client, &ada, unknown, 7).await.unwrap(), None);
        // A ref's commit is taken once the server knows it: the next version.
        let main = Followed::Ref(RefName::new("main").unwrap());
        assert_eq!(taken(&up.client, &main, beside, 4).await.unwrap(), Some(5));
        assert_eq!(taken(&up.client, &main, unknown, 4).await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_ref_followed_moves_forward_to_a_commit_and_stays_where_another_moved_it() {
        let up = Upstream::start().await;
        let c1 = up.known(&[], "a", b"one").await;
        let c2 = up.known(&[c1], "a", b"two").await;
        let c3 = up.known(&[c2], "a", b"three").await;
        let beside = up.known(&[c1], "b", b"beside").await;
        let head = |name: &str| {
            let name = RefName::new(name).unwrap();
            let engine = Arc::clone(&up.engine);
            async move {
                engine
                    .reference(&name)
                    .await
                    .unwrap()
                    .map(|found| found.head)
            }
        };
        let main = RefName::new("main").unwrap();
        // Missing: made at the commit.
        assert_eq!(
            follow_ref(&up.client, &main, c1, c2).await,
            Vec::<String>::new()
        );
        assert_eq!(head("main").await, Some(c2));
        // At the commit already: it stays.
        assert_eq!(
            follow_ref(&up.client, &main, c1, c2).await,
            Vec::<String>::new()
        );
        assert_eq!(head("main").await, Some(c2));
        // At what the commit was made on: moved to it.
        assert_eq!(
            follow_ref(&up.client, &main, c2, c3).await,
            Vec::<String>::new()
        );
        assert_eq!(head("main").await, Some(c3));
        // Behind what the commit was made on: moved to it too.
        let rules = RefRules {
            moves: Moves::Forward,
            ..RefRules::default()
        };
        let behind = RefName::new("behind").unwrap();
        up.engine
            .make_ref(&behind, c1, rules.clone())
            .await
            .unwrap();
        assert_eq!(
            follow_ref(&up.client, &behind, c2, c3).await,
            Vec::<String>::new()
        );
        assert_eq!(head("behind").await, Some(c3));
        // Moved by another where the commit is not: it stays, and the warning says so.
        let topic = RefName::new("topic").unwrap();
        up.engine.make_ref(&topic, beside, rules).await.unwrap();
        let warnings = follow_ref(&up.client, &topic, c2, c3).await;
        assert_eq!(
            warnings,
            [format!(
                "`topic` moved on the server to {beside}, which this commit is not on: the ref \
                 stays there, and the working copy at the commit"
            )]
        );
        assert_eq!(head("topic").await, Some(beside));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_nodes_of_a_sharded_list_go_in_calls_of_at_most_the_items_a_call_takes() {
        let up = Upstream::start().await;
        put_nodes(&up.client, Vec::new()).await.unwrap();
        assert_eq!(up.calls("PutChangeLists"), 0);
        let nodes: Vec<Vec<u8>> = (0..=MAX_ITEMS)
            .map(|n| {
                FileChangeList::Changes(BTreeMap::from([(
                    path(&format!("f{n}")),
                    FileChange::Delete,
                )]))
                .to_bytes()
            })
            .collect();
        put_nodes(&up.client, nodes[..2].to_vec()).await.unwrap();
        assert_eq!(up.calls("PutChangeLists"), 1, "a few in one call");
        put_nodes(&up.client, nodes).await.unwrap();
        assert_eq!(
            up.calls("PutChangeLists"),
            2,
            "the most in a call, then the rest"
        );
    }

    #[test]
    fn a_change_in_a_region_the_user_does_not_write_is_refused_naming_the_region() {
        let region = |id: &str, readers: &[&str]| Region {
            id: RegionId::new(id).unwrap(),
            folder: path(id),
            readers: readers.iter().map(|&user| user.to_owned()).collect(),
            writers: BTreeSet::new(),
            state: RegionState::Active,
        };
        let removed = |at: &str| urd_wc::Change::Removed {
            path: path(at),
            was: FileState {
                content: ContentId::of(b""),
                size: 0,
                kind: FileKind::Regular,
            },
        };
        let none = RegionAccess::of(RegionMap::new(), Some("ada"));
        assert_eq!(not_written(&[removed("hr/pay")], &none), None);
        let map = RegionMap::new()
            .with(region("hr", &["ada"]))
            .with(region("ops", &[]));
        let access = RegionAccess::of(map, Some("ada"));
        assert_eq!(not_written(&[removed("a"), removed("b/c")], &access), None);
        assert_eq!(
            not_written(
                &[removed("a"), removed("hr/pay"), removed("ops/x")],
                &access
            ),
            Some(pn::Refused {
                refusal: pn::Refusal::REFUSAL_DENIED.into(),
                message: "`hr/pay` is written only by the writers of region hr, and you are not \
                          one: it can't be committed"
                    .to_owned(),
                path: "hr/pay".to_owned(),
                region: "hr".to_owned(),
                ..Default::default()
            })
        );
        assert_eq!(
            not_written(&[removed("ops/x")], &access),
            Some(pn::Refused {
                refusal: pn::Refusal::REFUSAL_DENIED.into(),
                message: "`ops/x` is in region ops, whose files you don't read: it can't be \
                          committed"
                    .to_owned(),
                path: "ops/x".to_owned(),
                region: "ops".to_owned(),
                ..Default::default()
            })
        );
        assert_eq!(
            refused(pn::Refusal::REFUSAL_MOVED, "moved".to_owned()),
            pn::Refused {
                refusal: pn::Refusal::REFUSAL_MOVED.into(),
                message: "moved".to_owned(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_change_of_the_core_is_the_working_copy_s_of_its_two_sides() {
        let info = |bytes: &[u8], kind| urd_vfs::FileInfo {
            kind,
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
        };
        let state = |bytes: &[u8], kind| FileState {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind,
        };
        let change = |before, after| urd_vfs::Change {
            path: path("a"),
            before,
            after,
        };
        let (was, now) = (
            info(b"was", FileKind::Regular),
            info(b"now!", FileKind::Executable),
        );
        assert_eq!(
            wc_change(&change(None, Some(now))),
            Some(urd_wc::Change::Added {
                path: path("a"),
                now: state(b"now!", FileKind::Executable)
            })
        );
        assert_eq!(
            wc_change(&change(Some(was), None)),
            Some(urd_wc::Change::Removed {
                path: path("a"),
                was: state(b"was", FileKind::Regular)
            })
        );
        assert_eq!(
            wc_change(&change(Some(was), Some(now))),
            Some(urd_wc::Change::Modified {
                path: path("a"),
                was: state(b"was", FileKind::Regular),
                now: state(b"now!", FileKind::Executable)
            })
        );
        assert_eq!(wc_change(&change(None, None)), None);
    }

    /// A working copy in the folder `dir`, on a base of `files`, its state in memory.
    async fn working_copy(dir: &Path, files: &[(&str, &[u8])]) -> Arc<MemVfs> {
        let env = RealEnv::new();
        let source = MemSource::new();
        let mut tree = Tree::default();
        for (name, bytes) in files {
            tree.entries.insert(
                Name::new(*name).unwrap(),
                Entry::File {
                    content: source.put_content(bytes),
                    size: bytes.len() as u64,
                    kind: FileKind::Regular,
                },
            );
        }
        let base = tree.build(|object| source.put_node(object));
        let overlay = StoreOverlay::new(env.clone(), &dir.join("ws"), MemMeta::new())
            .await
            .unwrap();
        let cache = FileCache::open(env.clone(), &dir.join("cache"))
            .await
            .unwrap();
        Arc::new(
            Vfs::open(env, source, overlay, cache, base, Options::default())
                .await
                .unwrap(),
        )
    }

    /// Writes `bytes` in the file `name` of the top of `vfs`, made if it is not there.
    async fn write_top(vfs: &MemVfs, name: &str, bytes: &[u8]) {
        let truncate = OpenFlags {
            truncate: true,
            ..OpenFlags::read_write()
        };
        let (entry, opened) = vfs
            .create(ROOT, name.as_bytes(), 0o644, truncate)
            .await
            .unwrap();
        vfs.write(entry.attr.ino, opened.fh, 0, bytes)
            .await
            .unwrap();
        vfs.flush(entry.attr.ino, opened.fh).await.unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        vfs.forget(entry.attr.ino, 1);
    }

    /// A new, empty folder in the system's temporary folder, named after `what`.
    fn scratch(env: &RealEnv, what: &str) -> PathBuf {
        let name = format!("urd-commit-{what}-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        dir
    }

    /// A request to commit the changes of a working copy at `paths`, all if none.
    fn request(paths: &[&str]) -> pn::CommitRequest {
        pn::CommitRequest {
            message: "a commit".to_owned(),
            author_name: "Ada".to_owned(),
            author_email: "ada@example.com".to_owned(),
            millis: 1_000,
            change_id: vec![9; ChangeId::LEN],
            paths: paths.iter().map(|&path| path.to_owned()).collect(),
            ..Default::default()
        }
    }

    /// The end of `work`, run on a thread of its own: a test waits a minute for it, and
    /// fails if it never ends, though it never gives its thread back.
    #[allow(
        clippy::disallowed_methods,
        reason = "work that never yields must not hold the test's runtime, which would never end"
    )]
    async fn ending<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
        let (sent, got) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            drop(sent.send(runtime.block_on(work)));
        });
        tokio::time::timeout(Duration::from_secs(60), got)
            .await
            .expect("the work ends within a minute")
            .unwrap()
    }

    /// What `prepare` made of `vfs`'s changes at `paths`, within a time a commit takes.
    async fn prepared(
        vfs: &Arc<MemVfs>,
        up: &Upstream,
        parent: ChangesetId,
        paths: &[&str],
    ) -> Prepared {
        prepared_holding(vfs, up, (parent, Conflicts::default()), paths).await
    }

    /// What `prepare` made of `vfs`'s changes at `paths`, its head holding the conflicts
    /// `held`.
    async fn prepared_holding(
        vfs: &Arc<MemVfs>,
        up: &Upstream,
        (parent, held): (ChangesetId, Conflicts),
        paths: &[&str],
    ) -> Prepared {
        let (vfs, url, request) = (Arc::clone(vfs), up.url.clone(), request(paths));
        ending(async move {
            let client = RemoteClient::new(&RealEnv::new(), &url).unwrap();
            prepare(&vfs, &client, (parent, &held), &request).await
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_at_a_conflict_or_its_side_file_is_refused_before_the_server_is_asked() {
        use urd_types::conflict::Kind as Clash;
        use urd_wc::conflict::{Form, Shown};
        let env = RealEnv::new();
        let dir = scratch(&env, "conflicted");
        let up = Upstream::start().await;
        let parent = up.known(&[], "kept", b"kept").await;
        let vfs = working_copy(
            &dir,
            &[("a", b"<<<<<<<"), ("d.~ours", b"\0"), ("kept", b"k")],
        )
        .await;
        let file = |bytes: &[u8]| urd_types::tree::File {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind: FileKind::Regular,
        };
        let mut held = Conflicts::default();
        for (at, form) in [
            ("a", Form::Markers(file(b"<<<<<<<"))),
            (
                "d",
                Form::Sides {
                    ours: Some(file(b"\0")),
                    theirs: None,
                },
            ),
        ] {
            let shown = Shown {
                conflict: urd_types::id::ConflictId::from_hash(urd_types::Hash::from_bytes(
                    [at.as_bytes()[0]; urd_types::Hash::LEN],
                )),
                kind: Clash::BothChanged,
                form,
                why: Vec::new(),
            };
            held.held.insert(path(at), shown);
        }
        write_top(&vfs, "a", b"settled").await;
        vfs.unlink(ROOT, b"d.~ours").await.unwrap();
        write_top(&vfs, "kept", b"changed").await;
        let Prepared::Refused(refusal) =
            prepared_holding(&vfs, &up, (parent, held.clone()), &[]).await
        else {
            panic!("a change at a conflict is refused");
        };
        assert_eq!(
            refusal.refusal,
            buffa::EnumValue::Known(pn::Refusal::REFUSAL_CONFLICTED)
        );
        assert_eq!(refusal.paths, ["a", "d"]);
        let asked: usize = up.calls.lock().unwrap().values().sum();
        assert_eq!(asked, 0, "refused before the server is asked");
        // The others go.
        let Prepared::Made(made) = prepared_holding(&vfs, &up, (parent, held), &["kept"]).await
        else {
            panic!("a change elsewhere is committed");
        };
        assert_eq!(made.modified, 1);
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }

    /// What `put_contents` made of `changes` of `vfs`, within a time a commit takes.
    async fn put_read(
        vfs: &Arc<MemVfs>,
        up: &Upstream,
        changes: Vec<urd_wc::Change>,
        access: &RegionAccess,
    ) -> Option<pn::Refused> {
        let (vfs, url, access) = (Arc::clone(vfs), up.url.clone(), access.clone());
        ending(async move {
            let client = RemoteClient::new(&RealEnv::new(), &url).unwrap();
            put_contents(&vfs, &client, &changes, &access).await
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_sends_the_contents_the_server_lacks_and_counts_what_it_changes() {
        let env = RealEnv::new();
        let dir = scratch(&env, "prepare");
        let up = Upstream::start().await;
        let parent = up.known(&[], "kept", b"kept").await;
        let vfs = working_copy(&dir, &[("a", b"one"), ("gone", b"bye"), ("kept", b"kept")]).await;
        write_top(&vfs, "a", b"ONE").await;
        write_top(&vfs, "new", b"new file").await;
        vfs.symlink(ROOT, b"link", b"a").await.unwrap();
        vfs.unlink(ROOT, b"gone").await.unwrap();

        // At paths no change is at: nothing to commit.
        let Prepared::Refused(refusal) = prepared(&vfs, &up, parent, &["kept", "nowhere"]).await
        else {
            panic!("nothing to commit is refused");
        };
        assert_eq!(
            refusal,
            refused(
                pn::Refusal::REFUSAL_NOTHING_TO_COMMIT,
                "nothing to commit: no file differs from the head at the paths given".to_owned()
            )
        );
        assert_eq!(up.calls("PutContents"), 0);

        // At a path, the change at it alone.
        let Prepared::Made(made) = prepared(&vfs, &up, parent, &["a"]).await else {
            panic!("a change is committed");
        };
        assert_eq!((made.added, made.modified, made.removed), (0, 1, 0));
        assert_eq!(made.parents, [parent]);
        assert_eq!(up.calls("PutContents"), 1);
        assert_eq!(
            up.engine.read_content(ContentId::of(b"ONE")).await.unwrap(),
            Some(b"ONE".to_vec())
        );

        // All: each content the server lacks is sent, in one call, read whole from the file
        // or the link.
        let Prepared::Made(made) = prepared(&vfs, &up, parent, &[]).await else {
            panic!("the changes are committed");
        };
        assert_eq!((made.added, made.modified, made.removed), (2, 1, 1));
        assert_eq!(
            made.id,
            ChangesetId::from_hash(ObjectType::Changeset.hash(&made.bytes))
        );
        assert_eq!(up.calls("PutContents"), 1);
        for bytes in [&b"new file"[..], b"a"] {
            assert_eq!(
                up.engine.read_content(ContentId::of(bytes)).await.unwrap(),
                Some(bytes.to_vec())
            );
        }
        // Sent again, none is.
        let Prepared::Made(_) = prepared(&vfs, &up, parent, &[]).await else {
            panic!("the changes are committed again");
        };
        assert_eq!(up.calls("PutContents"), 0);
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_holds_what_the_status_did_not_say_is_refused_as_changed() {
        let env = RealEnv::new();
        let dir = scratch(&env, "changed");
        let up = Upstream::start().await;
        let vfs = working_copy(&dir, &[]).await;
        write_top(&vfs, "a", b"what it holds").await;
        let added = |at: &str, bytes: &[u8]| urd_wc::Change::Added {
            path: path(at),
            now: FileState {
                content: ContentId::of(bytes),
                size: bytes.len() as u64,
                kind: FileKind::Regular,
            },
        };
        let access = RegionAccess::of(RegionMap::new(), None);
        for at in ["a", "gone"] {
            let changes = vec![added(at, b"what the status said")];
            let refusal = put_read(&vfs, &up, changes, &access).await;
            assert_eq!(
                refusal,
                Some(pn::Refused {
                    refusal: pn::Refusal::REFUSAL_CHANGED_DURING_READ.into(),
                    message: format!("{at} changed while the commit read it"),
                    path: at.to_owned(),
                    ..Default::default()
                })
            );
        }
        assert_eq!(up.calls("PutContents"), 0);
        let changes = vec![added("a", b"what it holds")];
        assert_eq!(put_read(&vfs, &up, changes, &access).await, None);
        assert_eq!(up.calls("PutContents"), 1);
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_contents_of_a_commit_go_in_calls_within_the_bounds_of_a_call() {
        let env = RealEnv::new();
        let dir = scratch(&env, "bounds");
        let up = Upstream::start().await;
        let vfs = working_copy(&dir, &[]).await;
        // One more file than a call takes.
        for n in 0..=MAX_ITEMS {
            write_top(&vfs, &format!("f{n}"), format!("file {n}").as_bytes()).await;
        }
        let parent = up.known(&[], "kept", b"kept").await;
        let Prepared::Made(made) = prepared(&vfs, &up, parent, &[]).await else {
            panic!("the changes are committed");
        };
        assert_eq!(made.added, MAX_ITEMS as u64 + 1);
        assert_eq!(up.calls("PutContents"), 2);
        assert_eq!(up.calls("HasContents"), 2);
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }

    #[tokio::test]
    async fn the_contents_of_a_commit_fill_a_call_up_to_its_bytes_and_no_further() {
        let env = RealEnv::new();
        let dir = scratch(&env, "bytes");
        let up = Upstream::start().await;
        let vfs = working_copy(&dir, &[]).await;
        let half = usize::try_from(MAX_CALL_BYTES / 2).unwrap();
        write_top(&vfs, "a", &vec![b'a'; half]).await;
        write_top(&vfs, "b", &vec![b'b'; half]).await;
        let parent = up.known(&[], "kept", b"kept").await;
        let Prepared::Made(_) = prepared(&vfs, &up, parent, &[]).await else {
            panic!("the changes are committed");
        };
        assert_eq!(up.calls("PutContents"), 1, "two halves in one call");
        // The server has those: only the new ones go, a byte more each, a call each.
        write_top(&vfs, "c", &vec![b'c'; half + 1]).await;
        write_top(&vfs, "d", &vec![b'd'; half + 1]).await;
        let Prepared::Made(_) = prepared(&vfs, &up, parent, &[]).await else {
            panic!("the changes are committed");
        };
        assert_eq!(up.calls("PutContents"), 2);
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }
}
