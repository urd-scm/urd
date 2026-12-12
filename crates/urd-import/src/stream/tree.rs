//! The tree a stream's file commands work on, in memory, and what differs between two.
//!
//! A commit's file commands say what its tree is from its first parent's: a path set, a path
//! or a directory removed, copied or renamed, everything removed. They are applied here to a
//! copy of the first parent's tree; then the two trees are compared, and what differs is the
//! changeset's file changes, and the changes of what it keeps outside Urd's tree. So a
//! command that writes a file as it was changes nothing, and `deleteall` followed by every
//! file again lists only what differs.
//!
//! # Sharing
//!
//! A directory is held behind an [`Arc`], and a copy of a tree is a copy of its root's
//! pointer. A change copies the directories on its path only (copy on write), so the trees of
//! many commits share every directory they did not change, and two directories that are one
//! object are equal without being looked into: the comparison goes only where the two trees
//! differ.
//!
//! # Entries
//!
//! A tree holds files, with their contents, sizes and kinds, and entries kept outside Urd's
//! tree (a gitlink, `160000`, or what an import of git kept outside), with their mode and
//! id. A directory holds at least one entry: removing the last removes the directory.
//!
//! # Size
//!
//! A directory is a sorted list of names and entries, sixteen bytes each, the files and the
//! entries kept outside behind pointers of their own: a change copies the directories on
//! its path, so what a copy costs is what the trees held for their children cost.

use std::sync::Arc;

use urd_git::oid::Oid;
use urd_types::changeset::FileKind;
use urd_types::id::ContentId;
use urd_types::path::RepoPath;

/// A file of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct File {
    /// Its contents.
    pub(crate) content: ContentId,
    /// Their size, in bytes.
    pub(crate) size: u64,
    /// Its kind.
    pub(crate) kind: FileKind,
}

/// An entry kept outside Urd's tree.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Outside {
    /// Its mode, as git writes it: `160000` for a gitlink.
    pub(crate) mode: Arc<str>,
    /// Its id.
    pub(crate) id: Oid,
}

/// An entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Node {
    /// A file.
    File(Arc<File>),
    /// An entry kept outside Urd's tree.
    Outside(Arc<Outside>),
    /// A directory, which holds at least one entry.
    Dir(Arc<Dir>),
}

/// A directory: its entries, sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Dir(Vec<(Arc<str>, Node)>);

impl Dir {
    /// Where `name` is, or would go.
    fn find(&self, name: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(at, _)| (**at).cmp(name))
    }

    /// The entry `name`, if there is one.
    pub(crate) fn get(&self, name: &str) -> Option<&Node> {
        self.find(name).ok().map(|at| &self.0[at].1)
    }

    fn get_mut(&mut self, name: &str) -> Option<&mut Node> {
        self.find(name).ok().map(|at| &mut self.0[at].1)
    }

    /// Puts `node` at `name`, in place of what was there.
    pub(crate) fn insert(&mut self, name: Arc<str>, node: Node) {
        match self.find(&name) {
            Ok(at) => self.0[at].1 = node,
            Err(at) => self.0.insert(at, (name, node)),
        }
    }

    fn remove(&mut self, name: &str) -> Option<Node> {
        self.find(name).ok().map(|at| self.0.remove(at).1)
    }

    /// The entries, in the order of names.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &Node)> + '_ {
        self.0.iter().map(|(name, node)| (name, node))
    }

    /// Whether it holds nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A tree: its root directory, which may be empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tree {
    root: Arc<Dir>,
}

/// A change of a file: its path, and what it is now, or `None` if it is removed.
pub(crate) type FileChange = (RepoPath, Option<File>);

/// A change of an entry kept outside: its path, and what it is now, or `None` if it is
/// removed.
pub(crate) type OutsideChange = (RepoPath, Option<Outside>);

impl Tree {
    /// The tree of `root`.
    pub(crate) fn of(root: Arc<Dir>) -> Self {
        Self { root }
    }

    /// Removes everything.
    pub(crate) fn clear(&mut self) {
        self.root = Arc::default();
    }

    /// The entry at `path`, if there is one.
    pub(crate) fn get(&self, path: &RepoPath) -> Option<&Node> {
        let mut dir = &self.root;
        let mut names = path.components().peekable();
        while let Some(name) = names.next() {
            let node = dir.get(name)?;
            if names.peek().is_none() {
                return Some(node);
            }
            match node {
                Node::Dir(below) => dir = below,
                Node::File(_) | Node::Outside(_) => return None,
            }
        }
        None
    }

    /// Puts `node` at `path`, in place of what was there. A file or an entry kept outside
    /// on the way becomes a directory, as in git.
    pub(crate) fn set(&mut self, path: &RepoPath, node: Node) {
        let names: Vec<&str> = path.components().collect();
        set_in(&mut self.root, &names, node);
    }

    /// Removes what is at `path`, a file, an entry or a directory, and gives it; the
    /// directories it leaves empty go too. Nothing at `path` is not an error, as in git.
    pub(crate) fn remove(&mut self, path: &RepoPath) -> Option<Node> {
        self.get(path)?;
        let names: Vec<&str> = path.components().collect();
        remove_in(&mut self.root, &names)
    }

    /// What differs from `old` to `new`, in Urd's order of paths: each file changed to
    /// `files`, each entry kept outside changed to `outside`.
    ///
    /// The file changes are those a changeset lists: a file in the place of a directory
    /// says nothing of the files below the directory, which it replaces; a directory in the
    /// place of a file comes after the file's removal. Every entry kept outside that goes
    /// is said, as what is kept outside is: nothing is removed because Urd's tree changed.
    pub(crate) fn diff(
        old: &Self,
        new: &Self,
        files: &mut impl FnMut(FileChange),
        outside: &mut impl FnMut(OutsideChange),
    ) {
        let mut out = Out { files, outside };
        diff_dirs(None, &old.root, &new.root, &mut out);
    }
}

fn set_in(dir: &mut Arc<Dir>, names: &[&str], node: Node) {
    let Some((&first, rest)) = names.split_first() else {
        return;
    };
    let entries = Arc::make_mut(dir);
    if rest.is_empty() {
        entries.insert(Arc::from(first), node);
        return;
    }
    if !matches!(entries.get(first), Some(Node::Dir(_))) {
        entries.insert(Arc::from(first), Node::Dir(Arc::default()));
    }
    if let Some(Node::Dir(below)) = entries.get_mut(first) {
        set_in(below, rest, node);
    }
}

fn remove_in(dir: &mut Arc<Dir>, names: &[&str]) -> Option<Node> {
    let (&first, rest) = names.split_first()?;
    let entries = Arc::make_mut(dir);
    if rest.is_empty() {
        return entries.remove(first);
    }
    let Some(Node::Dir(below)) = entries.get_mut(first) else {
        return None;
    };
    let removed = remove_in(below, rest);
    if below.is_empty() {
        entries.remove(first);
    }
    removed
}

/// Where the differences go.
struct Out<'a, F, O> {
    files: &'a mut F,
    outside: &'a mut O,
}

impl<F: FnMut(FileChange), O: FnMut(OutsideChange)> Out<'_, F, O> {
    fn file(&mut self, path: RepoPath, file: Option<File>) {
        (self.files)((path, file));
    }

    fn outside(&mut self, path: RepoPath, entry: Option<Outside>) {
        (self.outside)((path, entry));
    }
}

/// The path of `name` in the directory `dir` (the root if `None`). The names of a tree are
/// names of Urd's paths, and its paths are within their bounds: made of `RepoPath`s.
fn join(dir: Option<&RepoPath>, name: &str) -> Option<RepoPath> {
    match dir {
        Some(dir) => urd_types::path::Name::new(name)
            .ok()
            .and_then(|name| dir.join(&name).ok()),
        None => RepoPath::new(name).ok(),
    }
}

fn diff_dirs<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    at: Option<&RepoPath>,
    old: &Arc<Dir>,
    new: &Arc<Dir>,
    out: &mut Out<'_, F, O>,
) {
    if Arc::ptr_eq(old, new) {
        return;
    }
    let mut olds = old.iter().peekable();
    let mut news = new.iter().peekable();
    loop {
        let (name, before, after) = match (olds.peek(), news.peek()) {
            (None, None) => return,
            (Some((name, node)), None) => {
                let pair = (Arc::clone(name), Some(*node), None);
                olds.next();
                pair
            }
            (None, Some((name, node))) => {
                let pair = (Arc::clone(name), None, Some(*node));
                news.next();
                pair
            }
            (Some((a, x)), Some((b, y))) => match a.cmp(b) {
                std::cmp::Ordering::Less => {
                    let pair = (Arc::clone(a), Some(*x), None);
                    olds.next();
                    pair
                }
                std::cmp::Ordering::Greater => {
                    let pair = (Arc::clone(b), None, Some(*y));
                    news.next();
                    pair
                }
                std::cmp::Ordering::Equal => {
                    let pair = (Arc::clone(a), Some(*x), Some(*y));
                    olds.next();
                    news.next();
                    pair
                }
            },
        };
        let Some(path) = join(at, &name) else {
            continue;
        };
        diff_entry(path, before, after, out);
    }
}

fn diff_entry<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    path: RepoPath,
    before: Option<&Node>,
    after: Option<&Node>,
    out: &mut Out<'_, F, O>,
) {
    match (before, after) {
        (None, None) => {}
        (None, Some(node)) => added(path, node, out),
        (Some(node), None) => removed(path, node, out),
        (Some(Node::File(a)), Some(Node::File(b))) => {
            if a != b {
                out.file(path, Some(**b));
            }
        }
        (Some(Node::Outside(a)), Some(Node::Outside(b))) => {
            if a != b {
                out.outside(path, Some((**b).clone()));
            }
        }
        (Some(Node::Dir(a)), Some(Node::Dir(b))) => diff_dirs(Some(&path), a, b, out),
        // A file in the place of a directory replaces it whole: the files below go with it,
        // unsaid; the entries kept outside below it are said to go.
        (Some(Node::Dir(dir)), Some(Node::File(file))) => {
            out.file(path.clone(), Some(**file));
            removed_outside(&path, dir, out);
        }
        // An entry kept outside in the place of a directory: every file below goes.
        (Some(Node::Dir(dir)), Some(Node::Outside(entry))) => {
            out.outside(path.clone(), Some((**entry).clone()));
            removed_dir(&path, dir, out);
        }
        (Some(Node::File(_)), Some(node @ (Node::Dir(_) | Node::Outside(_)))) => {
            out.file(path.clone(), None);
            added(path, node, out);
        }
        (Some(Node::Outside(_)), Some(node @ (Node::Dir(_) | Node::File(_)))) => {
            out.outside(path.clone(), None);
            added(path, node, out);
        }
    }
}

/// Says `node`, new at `path`.
fn added<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    path: RepoPath,
    node: &Node,
    out: &mut Out<'_, F, O>,
) {
    match node {
        Node::File(file) => out.file(path, Some(**file)),
        Node::Outside(entry) => out.outside(path, Some((**entry).clone())),
        Node::Dir(dir) => {
            for (name, node) in dir.iter() {
                if let Some(below) = join(Some(&path), name) {
                    added(below, node, out);
                }
            }
        }
    }
}

/// Says `node`, gone from `path`.
fn removed<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    path: RepoPath,
    node: &Node,
    out: &mut Out<'_, F, O>,
) {
    match node {
        Node::File(_) => out.file(path, None),
        Node::Outside(_) => out.outside(path, None),
        Node::Dir(dir) => removed_dir(&path, dir, out),
    }
}

/// Says every file and entry of the directory `dir` at `path`, gone.
fn removed_dir<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    path: &RepoPath,
    dir: &Dir,
    out: &mut Out<'_, F, O>,
) {
    for (name, node) in dir.iter() {
        if let Some(below) = join(Some(path), name) {
            removed(below, node, out);
        }
    }
}

/// Says every entry kept outside of the directory `dir` at `path`, gone.
fn removed_outside<F: FnMut(FileChange), O: FnMut(OutsideChange)>(
    path: &RepoPath,
    dir: &Dir,
    out: &mut Out<'_, F, O>,
) {
    for (name, node) in dir.iter() {
        let Some(below) = join(Some(path), name) else {
            continue;
        };
        match node {
            Node::File(_) => {}
            Node::Outside(_) => out.outside(below, None),
            Node::Dir(dir) => removed_outside(&below, dir, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use urd_types::Hash;

    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    fn file(n: u8) -> Node {
        Node::File(Arc::new(File {
            content: ContentId::from_hash(Hash::from_bytes([n; 32])),
            size: u64::from(n),
            kind: FileKind::Regular,
        }))
    }

    fn link(n: u8) -> Node {
        Node::Outside(Arc::new(Outside {
            mode: Arc::from("160000"),
            id: Oid::from_sha1([n; 20]),
        }))
    }

    /// The leaves of a tree, by path.
    fn leaves(tree: &Tree) -> BTreeMap<String, Node> {
        fn walk(at: &str, dir: &Dir, out: &mut BTreeMap<String, Node>) {
            assert!(!dir.is_empty() || at.is_empty(), "an empty directory {at}");
            for (name, node) in dir.iter() {
                let path = if at.is_empty() {
                    name.to_string()
                } else {
                    format!("{at}/{name}")
                };
                match node {
                    Node::Dir(below) => walk(&path, below, out),
                    leaf => {
                        out.insert(path, leaf.clone());
                    }
                }
            }
        }
        let mut out = BTreeMap::new();
        walk("", &tree.root, &mut out);
        out
    }

    /// Paths, and whether each is put (else removed).
    type Said = Vec<(String, bool)>;

    /// The changes of `old` to `new`, as text: of files, then of entries kept outside.
    fn changes(old: &Tree, new: &Tree) -> (Said, Said) {
        let (mut files, mut outside) = (Vec::new(), Vec::new());
        Tree::diff(
            old,
            new,
            &mut |(path, file): FileChange| files.push((path.as_str().to_owned(), file.is_some())),
            &mut |(path, entry): OutsideChange| {
                outside.push((path.as_str().to_owned(), entry.is_some()));
            },
        );
        (files, outside)
    }

    #[test]
    fn set_and_remove_keep_no_empty_directory_and_share_what_they_do_not_touch() {
        let mut tree = Tree::default();
        tree.set(&path("a/b/c"), file(1));
        tree.set(&path("a/d"), file(2));
        tree.set(&path("e"), link(3));
        let before = tree.clone();
        tree.set(&path("a/b/c/below"), file(4));
        assert_eq!(
            leaves(&tree).keys().map(String::as_str).collect::<Vec<_>>(),
            ["a/b/c/below", "a/d", "e"]
        );
        assert_eq!(tree.remove(&path("a/b/c/below")), Some(file(4)));
        assert_eq!(
            leaves(&tree).keys().map(String::as_str).collect::<Vec<_>>(),
            ["a/d", "e"]
        );
        assert_eq!(tree.remove(&path("nowhere/at/all")), None);
        assert_eq!(tree.remove(&path("a/d/below")), None);
        // The tree before is as it was.
        assert_eq!(
            leaves(&before)
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a/b/c", "a/d", "e"]
        );
    }

    #[test]
    fn what_differs_is_said_as_a_changeset_says_it() {
        let mut old = Tree::default();
        old.set(&path("dir/x"), file(1));
        old.set(&path("dir/sub"), link(1));
        old.set(&path("f"), file(2));
        old.set(&path("g"), link(2));
        let mut new = old.clone();
        // A file over a directory, a directory over a file, a gitlink over a file.
        new.set(&path("dir"), file(3));
        new.set(&path("f/inside"), file(4));
        new.set(&path("g"), file(5));
        assert_eq!(
            changes(&old, &new),
            (
                vec![
                    ("dir".to_owned(), true),
                    ("f".to_owned(), false),
                    ("f/inside".to_owned(), true),
                    ("g".to_owned(), true),
                ],
                vec![("dir/sub".to_owned(), false), ("g".to_owned(), false)]
            )
        );
        assert_eq!(changes(&old, &old), (Vec::new(), Vec::new()));
    }

    /// An edit of a tree, drawn.
    #[derive(Clone, Debug)]
    enum Edit {
        Set(String, u8, bool),
        Remove(String),
    }

    fn edit() -> impl Strategy<Value = Edit> {
        let path = prop::collection::vec(prop::sample::select(vec!["a", "b", "c"]), 1..4)
            .prop_map(|names| names.join("/"));
        prop_oneof![
            (path.clone(), 0u8..4, any::<bool>()).prop_map(|(p, n, l)| Edit::Set(p, n, l)),
            path.prop_map(Edit::Remove),
        ]
    }

    fn apply(tree: &mut Tree, edits: &[Edit]) {
        for edit in edits {
            match edit {
                Edit::Set(p, n, true) => tree.set(&path(p), link(*n)),
                Edit::Set(p, n, false) => tree.set(&path(p), file(*n)),
                Edit::Remove(p) => {
                    tree.remove(&path(p));
                }
            }
        }
    }

    proptest! {
        /// The changes said, applied to the old tree's leaves as a changeset's apply (a file
        /// over a directory replaces it), give the new tree's leaves; files and entries kept
        /// outside each come in Urd's order of paths, each path once.
        #[test]
        fn the_changes_said_make_the_new_tree_of_the_old(
            first in prop::collection::vec(edit(), 0..12),
            second in prop::collection::vec(edit(), 0..12),
        ) {
            let mut old = Tree::default();
            apply(&mut old, &first);
            let mut new = old.clone();
            apply(&mut new, &second);
            // Urd's tree and what is kept outside, changed each by its own changes.
            let (mut files_of, mut kept_of): (BTreeMap<String, Node>, BTreeMap<String, Node>) =
                leaves(&old)
                    .into_iter()
                    .partition(|(_, node)| matches!(node, Node::File(_)));
            let (mut files, mut outside) = (Vec::new(), Vec::new());
            Tree::diff(&old, &new, &mut |change| files.push(change), &mut |change| outside.push(change));
            for pair in files.windows(2) {
                prop_assert!(pair[0].0 < pair[1].0);
            }
            for pair in outside.windows(2) {
                prop_assert!(pair[0].0 < pair[1].0);
            }
            for (path, file) in &files {
                let text = path.as_str();
                match file {
                    Some(file) => {
                        let below = format!("{text}/");
                        files_of.retain(|p, _| !p.starts_with(&below));
                        files_of.insert(text.to_owned(), Node::File(Arc::new(*file)));
                    }
                    None => {
                        prop_assert!(files_of.remove(text).is_some());
                    }
                }
            }
            for (path, entry) in &outside {
                let text = path.as_str();
                match entry {
                    Some(entry) => {
                        kept_of.insert(text.to_owned(), Node::Outside(Arc::new(entry.clone())));
                    }
                    None => {
                        prop_assert!(kept_of.remove(text).is_some());
                    }
                }
            }
            // No file at or below an entry kept outside.
            for path in kept_of.keys() {
                let below = format!("{path}/");
                prop_assert!(!files_of.keys().any(|p| p == path || p.starts_with(&below)));
            }
            files_of.extend(kept_of);
            let leaves_of = files_of;
            prop_assert_eq!(leaves_of, leaves(&new));
        }
    }
}
