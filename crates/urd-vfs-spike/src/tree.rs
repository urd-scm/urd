//! Snapshots of a tree held in memory, the contents behind their files, and what differs
//! between two snapshots.

use std::io::{self, Write};
use std::sync::Arc;

use crate::api::Kind;

/// A file of a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileNode {
    /// The key of its contents: equal keys, equal contents.
    pub key: [u8; 32],
    /// Its size in bytes.
    pub size: u64,
    /// File, executable or link.
    pub kind: Kind,
}

/// A directory of a snapshot: its children in the order of names.
#[derive(Debug)]
pub struct DirNode {
    /// The id of what it holds, to any depth: equal ids, equal directories.
    pub id: [u8; 32],
    /// Its children, sorted by name.
    pub children: Vec<(Box<str>, Node)>,
}

impl DirNode {
    /// The child `name`.
    pub fn get(&self, name: &str) -> Option<&Node> {
        self.children
            .binary_search_by(|(n, _)| (**n).cmp(name))
            .ok()
            .map(|i| &self.children[i].1)
    }

    /// The number of files at any depth below.
    pub fn count_files(&self) -> u64 {
        self.children
            .iter()
            .map(|(_, n)| match n {
                Node::Dir(d) => d.count_files(),
                Node::File(_) => 1,
            })
            .sum()
    }

    /// The number of directories at any depth below.
    pub fn count_dirs(&self) -> u64 {
        self.children
            .iter()
            .map(|(_, n)| match n {
                Node::Dir(d) => 1 + d.count_dirs(),
                Node::File(_) => 0,
            })
            .sum()
    }
}

/// An entry of a snapshot.
#[derive(Clone, Debug)]
pub enum Node {
    /// A directory.
    Dir(Arc<DirNode>),
    /// A file.
    File(FileNode),
}

impl Node {
    /// What it is.
    pub fn kind(&self) -> Kind {
        match self {
            Node::Dir(_) => Kind::Dir,
            Node::File(f) => f.kind,
        }
    }

    /// Its size (a directory's: 0).
    pub fn size(&self) -> u64 {
        match self {
            Node::Dir(_) => 0,
            Node::File(f) => f.size,
        }
    }

    /// Whether it is the same as `other`, to any depth.
    pub fn same(&self, other: &Node) -> bool {
        match (self, other) {
            (Node::Dir(a), Node::Dir(b)) => a.id == b.id,
            (Node::File(a), Node::File(b)) => a == b,
            _ => false,
        }
    }
}

/// A tree at one revision.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// A name for reports.
    pub name: String,
    /// The top directory.
    pub root: Arc<DirNode>,
    /// The time shown on every inode.
    pub time: i64,
}

impl Snapshot {
    /// The node at `path` (`/`-separated, no leading `/`; empty for the top).
    pub fn find(&self, path: &str) -> Option<Node> {
        let mut node = Node::Dir(self.root.clone());
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let Node::Dir(dir) = node else { return None };
            node = dir.get(part)?.clone();
        }
        Some(node)
    }

    /// Every file path, with its node, in the order of a depth-first walk.
    pub fn files(&self) -> Vec<(String, FileNode)> {
        fn walk(dir: &DirNode, prefix: &str, out: &mut Vec<(String, FileNode)>) {
            for (name, node) in &dir.children {
                let path = join(prefix, name);
                match node {
                    Node::Dir(d) => walk(d, &path, out),
                    Node::File(f) => out.push((path, *f)),
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, "", &mut out);
        out
    }
}

/// `prefix/name`, or `name` at the top.
pub fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

/// A path that differs between two snapshots, at any depth: below an added or removed
/// directory, every path is listed too.
#[derive(Debug, Clone)]
pub struct Changed {
    /// The path.
    pub path: String,
    /// What it was, if anything.
    pub old: Option<Node>,
    /// What it is, if anything.
    pub new: Option<Node>,
}

/// Every path that differs from `old` to `new`, descending only where ids differ.
pub fn changes(old: &Snapshot, new: &Snapshot) -> Vec<Changed> {
    let mut out = Vec::new();
    diff_dirs(&old.root, &new.root, "", &mut out);
    out
}

fn diff_dirs(old: &DirNode, new: &DirNode, prefix: &str, out: &mut Vec<Changed>) {
    if old.id == new.id {
        return;
    }
    let (mut i, mut j) = (0, 0);
    while i < old.children.len() || j < new.children.len() {
        let o = old.children.get(i);
        let n = new.children.get(j);
        let order = match (o, n) {
            (Some((a, _)), Some((b, _))) => a.cmp(b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, _) => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                let (name, node) = o.unwrap_or_else(|| unreachable!());
                removed(node, &join(prefix, name), out);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                let (name, node) = n.unwrap_or_else(|| unreachable!());
                added(node, &join(prefix, name), out);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                let ((name, a), (_, b)) = (
                    o.unwrap_or_else(|| unreachable!()),
                    n.unwrap_or_else(|| unreachable!()),
                );
                let path = join(prefix, name);
                match (a, b) {
                    (Node::Dir(x), Node::Dir(y)) => {
                        if x.id != y.id {
                            out.push(Changed {
                                path: path.clone(),
                                old: Some(a.clone()),
                                new: Some(b.clone()),
                            });
                            diff_dirs(x, y, &path, out);
                        }
                    }
                    (Node::File(x), Node::File(y)) => {
                        if x != y {
                            out.push(Changed {
                                path,
                                old: Some(a.clone()),
                                new: Some(b.clone()),
                            });
                        }
                    }
                    _ => {
                        // A change of kind: one record for the path, then what was below
                        // it and what is below it now.
                        if let Node::Dir(d) = a {
                            for (name, child) in &d.children {
                                removed(child, &join(&path, name), out);
                            }
                        }
                        out.push(Changed {
                            path: path.clone(),
                            old: Some(a.clone()),
                            new: Some(b.clone()),
                        });
                        if let Node::Dir(d) = b {
                            for (name, child) in &d.children {
                                added(child, &join(&path, name), out);
                            }
                        }
                    }
                }
                i += 1;
                j += 1;
            }
        }
    }
}

fn removed(node: &Node, path: &str, out: &mut Vec<Changed>) {
    if let Node::Dir(d) = node {
        for (name, child) in &d.children {
            removed(child, &join(path, name), out);
        }
    }
    out.push(Changed {
        path: path.to_owned(),
        old: Some(node.clone()),
        new: None,
    });
}

fn added(node: &Node, path: &str, out: &mut Vec<Changed>) {
    out.push(Changed {
        path: path.to_owned(),
        old: None,
        new: Some(node.clone()),
    });
    if let Node::Dir(d) = node {
        for (name, child) in &d.children {
            added(child, &join(path, name), out);
        }
    }
}

/// The contents behind the files of snapshots.
pub trait Contents: Send + Sync {
    /// Writes the contents of `file` to `out`.
    ///
    /// # Errors
    ///
    /// Those of `out`, or of the store.
    fn write_to(&self, file: &FileNode, out: &mut dyn Write) -> io::Result<()>;

    /// The contents of `file`, whole.
    ///
    /// # Errors
    ///
    /// As [`write_to`](Self::write_to).
    fn read_all(&self, file: &FileNode) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(usize::try_from(file.size).unwrap_or(0));
        self.write_to(file, &mut out)?;
        Ok(out)
    }
}

/// A source of snapshots and their contents.
pub struct Source {
    /// The snapshots, in the order the base moves through them (0 is mounted first).
    pub snapshots: Vec<Arc<Snapshot>>,
    /// Their contents.
    pub contents: Arc<dyn Contents>,
}
