//! The state of a workspace made from what its overlay holds.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use urd_env::{Env, File as _};
use urd_types::id::TreeId;
use urd_types::path::Name;

use crate::error::VfsError;
use crate::journal::Journal;
use crate::overlay::{NodeRecord, NodeWhat, Overlay, Snapshot, StateOp, WorkspaceRecord};
use crate::request::ROOT;
use crate::vfs::state::{Body, Content, DirBody, FileBody, LinkBody, Node, State};
use crate::vfs::{Lookups, Options};

/// The first number given to an inode after the root.
const FIRST_INO: u64 = 2;

/// How far past the first number of a run the high mark starts.
const RESERVE: u64 = 4096;

/// The state of the workspace `snapshot` holds, or of a new one over `base`, and the group
/// that records its new run (and, for a new one, the workspace and its root).
///
/// Records that nothing reaches from the root, which a crash between the groups of a large
/// change can leave, are removed; so are the overlay's files that no record names. A file
/// a record names that a crash took is an empty file: its writes were never synced.
pub(crate) fn build<E: Env, O: Overlay<File = urd_env::FileOf<E>>>(
    env: &E,
    overlay: &O,
    snapshot: Snapshot,
    base: TreeId,
    options: &Options,
) -> Result<(State<O::File>, Vec<StateOp>), VfsError> {
    let mut ops = Vec::new();
    let Snapshot {
        workspace,
        mut nodes,
        mut deltas,
        blocks,
        numbering,
        pins,
        journal,
        runs,
        high_water,
    } = snapshot;
    let workspace = workspace_of(env, workspace, base, &mut nodes, &mut ops)?;
    let (state_nodes, files) = reach(overlay, &mut nodes, &mut deltas, &mut ops)?;
    // What nothing reaches.
    for ino in nodes.into_keys() {
        ops.push(StateOp::RemoveNode(ino));
    }
    for (dir, entries) in deltas {
        for name in entries.into_keys() {
            ops.push(StateOp::RemoveDelta { dir, name });
        }
    }
    for ino in overlay.files()? {
        if !files.contains(&ino) {
            overlay.remove_file(ino)?;
        }
    }

    let run = runs.keys().next_back().map_or(1, |last| last + 1);
    let journal = Journal::new(run, runs, journal, options.journal_limit);
    ops.push(StateOp::Run {
        run,
        start: journal.run_start(),
    });

    let next_ino = high_water
        .max(FIRST_INO)
        .max(state_nodes.keys().next_back().map_or(0, |ino| ino + 1));
    let mut by_first = BTreeMap::new();
    for (&dir, &first) in &blocks {
        by_first.insert(first, dir);
    }
    let mut pinned = BTreeMap::new();
    for (&dir, names) in &pins {
        for (name, pin) in names {
            if let Some(ino) = pin.ino {
                pinned.insert(ino, (dir, name.clone()));
            }
        }
    }
    let state = State {
        nodes: state_nodes,
        dir_first: blocks,
        blocks: by_first,
        numbering,
        pins,
        pinned,
        retired: BTreeSet::new(),
        trees: BTreeMap::new(),
        next_ino,
        high_water: next_ino + RESERVE,
        handles: BTreeMap::new(),
        next_fh: 1,
        journal,
        invalidations: Vec::new(),
        lagging: BTreeSet::new(),
        base: workspace.base,
        created: workspace.created,
        clean: 0,
        ops: Vec::new(),
        broken: false,
        uncounted: options.lookups == Lookups::Uncounted,
        cookies: BTreeMap::new(),
    };
    // The numbers given before a crash and never recorded are never given again.
    ops.push(StateOp::HighWater(state.high_water));
    Ok((state, ops))
}

/// The workspace `found` names, or a new one over `base`, with its root, if it names none.
fn workspace_of<E: Env>(
    env: &E,
    found: Option<WorkspaceRecord>,
    base: TreeId,
    nodes: &mut BTreeMap<u64, NodeRecord>,
    ops: &mut Vec<StateOp>,
) -> Result<WorkspaceRecord, VfsError> {
    match found {
        Some(workspace) if workspace.base != base => Err(VfsError::OtherBase),
        Some(workspace) => Ok(workspace),
        None => {
            let created = env.now();
            let workspace = WorkspaceRecord { base, created };
            let root = NodeRecord {
                what: NodeWhat::Dir {
                    original: Some(base),
                    stamp: None,
                },
                perm: crate::vfs::state::DIR_PERM,
                mtime: created,
                ctime: created,
            };
            ops.push(StateOp::Workspace(workspace));
            ops.push(StateOp::Node(ROOT, root.clone()));
            nodes.insert(ROOT, root);
            Ok(workspace)
        }
    }
}

/// The inodes the overlay's records hold, down from the root through the deltas, and the
/// overlay's files they name. A delta whose record a crash took is removed.
#[allow(clippy::type_complexity, reason = "two results, named at the call")]
fn reach<O: Overlay>(
    overlay: &O,
    nodes: &mut BTreeMap<u64, NodeRecord>,
    deltas: &mut BTreeMap<u64, BTreeMap<Name, Option<u64>>>,
    ops: &mut Vec<StateOp>,
) -> Result<(BTreeMap<u64, Node<O::File>>, BTreeSet<u64>), VfsError> {
    let root_record = nodes
        .remove(&ROOT)
        .ok_or_else(|| VfsError::Corrupt("the workspace has no root".to_owned()))?;
    if !matches!(root_record.what, NodeWhat::Dir { .. }) {
        return Err(VfsError::Corrupt("the root is not a directory".to_owned()));
    }

    let mut state_nodes: BTreeMap<u64, Node<O::File>> = BTreeMap::new();
    let mut files: BTreeSet<u64> = BTreeSet::new();
    let root_deltas = deltas.remove(&ROOT).unwrap_or_default();
    state_nodes.insert(
        ROOT,
        node_of(
            ROOT,
            0,
            root_name(),
            root_record,
            root_deltas.clone(),
            overlay,
            &mut files,
        )?,
    );
    // Down from the root, through the deltas of the directories the overlay owns.
    let mut stack: Vec<(u64, BTreeMap<Name, Option<u64>>)> = vec![(ROOT, root_deltas)];
    while let Some((dir, entries)) = stack.pop() {
        for (name, slot) in entries {
            let Some(ino) = slot else { continue };
            let Some(record) = nodes.remove(&ino) else {
                // A record a crash took: the delta names nothing.
                ops.push(StateOp::RemoveDelta {
                    dir,
                    name: name.clone(),
                });
                if let Some(Body::Dir(body)) = state_nodes.get_mut(&dir).map(|node| &mut node.body)
                    && let Some(deltas) = &mut body.deltas
                {
                    deltas.remove(&name);
                }
                continue;
            };
            let own = if matches!(record.what, NodeWhat::Dir { .. }) {
                deltas.remove(&ino).unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            let node = node_of(ino, dir, name, record, own.clone(), overlay, &mut files)?;
            if let Some(parent) = state_nodes.get_mut(&dir) {
                parent.children += 1;
            }
            let is_dir = matches!(node.body, Body::Dir(_));
            state_nodes.insert(ino, node);
            if is_dir {
                stack.push((ino, own));
            }
        }
    }
    Ok((state_nodes, files))
}

fn root_name() -> Name {
    Name::new("root").unwrap_or_else(|_| unreachable!("a valid name"))
}

/// The inode of the record `record`, named `name` in `parent`.
fn node_of<O: Overlay>(
    ino: u64,
    parent: u64,
    name: Name,
    record: NodeRecord,
    deltas: BTreeMap<Name, Option<u64>>,
    overlay: &O,
    files: &mut BTreeSet<u64>,
) -> Result<Node<O::File>, VfsError> {
    let body = match record.what {
        NodeWhat::BaseFile { content, size } => Body::File(FileBody {
            content: Content::Base {
                id: content,
                size,
                file: None,
            },
            hash: Some(content),
            generation: 0,
            dirty: false,
            backed: false,
            copied: None,
        }),
        NodeWhat::File { file } => {
            let key = file.unwrap_or(ino);
            files.insert(key);
            let file = match overlay.open_file(key) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    overlay.create_file(key)?
                }
                Err(error) => return Err(error.into()),
            };
            let size = file.len()?;
            Body::File(FileBody {
                content: Content::Overlay {
                    file: Arc::new(file),
                    size,
                    key,
                },
                hash: None,
                generation: 0,
                dirty: false,
                backed: false,
                copied: None,
            })
        }
        NodeWhat::BaseSymlink { content, size } => Body::Link(LinkBody {
            base: Some((content, size)),
            target: None,
        }),
        NodeWhat::Symlink { target } => Body::Link(LinkBody {
            base: None,
            target: Some(target.into()),
        }),
        NodeWhat::Dir { original, stamp } => Body::Dir(DirBody {
            original,
            listing: None,
            deltas: Some(deltas),
            fold: None,
            stamp,
            numbered: None,
            pending: None,
        }),
    };
    Ok(Node {
        parent,
        name,
        lookups: 0,
        opens: 0,
        children: 0,
        changed: true,
        perm: record.perm,
        mtime: record.mtime,
        ctime: record.ctime,
        body,
    })
}
