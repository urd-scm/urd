//! The files of a changeset as a flat map, the model of its tree: what its changes make of
//! its first parent's, and what a stored tree holds.

use std::collections::{BTreeMap, BTreeSet};

use urd_derive::Refusal;
use urd_store::{ObjectBackend, StoreFetch};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::shard::Change;
use urd_types::tree::{Entry, File as TreeFile, Tree};

use super::rules::Problem;

/// A file: its contents, size and kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub content: ContentId,
    pub size: u64,
    pub kind: FileKind,
}

impl File {
    pub fn entry(self) -> Entry {
        Entry::File {
            content: self.content,
            size: self.size,
            kind: self.kind,
        }
    }

    /// The file as a comparison of trees gives it.
    pub fn of_tree(self) -> TreeFile {
        TreeFile {
            content: self.content,
            size: self.size,
            kind: self.kind,
        }
    }
}

/// The files of a tree, by path.
pub type Files = BTreeMap<RepoPath, File>;

/// The files that differ from `before` to `after`, in the order of paths, each added,
/// removed or changed: what a comparison of their trees must give.
pub fn differ(before: &Files, after: &Files) -> Vec<(RepoPath, Change<TreeFile>)> {
    let paths: BTreeSet<&RepoPath> = before.keys().chain(after.keys()).collect();
    paths
        .into_iter()
        .filter_map(|path| {
            let change = match (before.get(path), after.get(path)) {
                (Some(was), Some(is)) if was == is => return None,
                (Some(was), Some(is)) => Change::Changed {
                    before: was.of_tree(),
                    after: is.of_tree(),
                },
                (Some(was), None) => Change::Removed(was.of_tree()),
                (None, Some(is)) => Change::Added(is.of_tree()),
                (None, None) => return None,
            };
            Some((path.clone(), change))
        })
        .collect()
}

/// The proper ancestors of `path`, from the root down.
fn ancestors(path: &RepoPath) -> Vec<RepoPath> {
    let mut ancestors = Vec::new();
    let mut at = path.parent();
    while let Some(dir) = at {
        at = dir.parent();
        ancestors.push(dir);
    }
    ancestors.reverse();
    ancestors
}

/// The files that `changes` make of `base`, or why they don't apply: the rules of the tree
/// of a changeset, written plainly.
pub fn apply(base: &Files, changes: &BTreeMap<RepoPath, FileChange>) -> Result<Files, Refusal> {
    let mut files = base.clone();
    let mut previous: Option<(&RepoPath, bool)> = None;
    for (path, change) in changes {
        if let Some((outer, false)) = previous
            && outer.is_ancestor_of(path)
        {
            return Err(Refusal::Nested {
                path: outer.clone(),
                descendant: path.clone(),
            });
        }
        previous = Some((path, *change == FileChange::Delete));
        match change {
            FileChange::Delete => {
                if base.contains_key(path) {
                    files.remove(path);
                } else if base.keys().any(|file| path.is_ancestor_of(file)) {
                    return Err(Refusal::DeleteDirectory { path: path.clone() });
                } else {
                    return Err(Refusal::DeleteMissing { path: path.clone() });
                }
            }
            FileChange::Change {
                content,
                size,
                kind,
                ..
            } => {
                for ancestor in ancestors(path) {
                    if base.contains_key(&ancestor)
                        && changes.get(&ancestor) != Some(&FileChange::Delete)
                    {
                        return Err(Refusal::BelowFile {
                            path: path.clone(),
                            file: ancestor,
                        });
                    }
                }
                // A directory there is gone, with every file in it.
                files.retain(|file, _| !path.is_ancestor_of(file));
                files.insert(
                    path.clone(),
                    File {
                        content: *content,
                        size: *size,
                        kind: *kind,
                    },
                );
            }
            FileChange::Conflict { .. } => panic!("the model of files holds no conflict"),
        }
    }
    Ok(files)
}

/// Every file of the stored tree `root`, read whole; and fails if a directory is empty or
/// its totals are wrong.
pub async fn walk<B: ObjectBackend>(store: &B, root: TreeId) -> Result<Files, Problem> {
    let mut files = Files::new();
    let mut stack: Vec<(Option<RepoPath>, TreeId)> = vec![(None, root)];
    while let Some((dir, id)) = stack.pop() {
        let tree = Tree::read_async(id, StoreFetch::new(store)).await?;
        if dir.is_some() && tree.entries.is_empty() {
            return Err(Problem::Broken(format!("an empty directory at {dir:?}")));
        }
        for (name, entry) in tree.entries {
            let path = match &dir {
                Some(dir) => dir.join(&name).unwrap(),
                None => RepoPath::from(name),
            };
            match entry {
                Entry::File {
                    content,
                    size,
                    kind,
                } => {
                    files.insert(
                        path,
                        File {
                            content,
                            size,
                            kind,
                        },
                    );
                }
                Entry::Dir { tree, rollup } => {
                    let inner = Tree::read_async(tree, StoreFetch::new(store)).await?;
                    if inner.rollup() != rollup {
                        return Err(Problem::Broken(format!("the totals of {path}")));
                    }
                    stack.push((Some(path), tree));
                }
                Entry::Conflict { .. } => {
                    return Err(Problem::Broken(format!("a conflict at {path}")));
                }
            }
        }
    }
    Ok(files)
}

/// The names in the directory `dir` (the root if `None`) of `files`, in order, each a file
/// or a directory (`None`).
pub fn children(files: &Files, dir: Option<&RepoPath>) -> BTreeMap<String, Option<File>> {
    let mut children = BTreeMap::new();
    for (path, file) in files {
        let rest: Vec<&str> = match dir {
            None => path.components().collect(),
            Some(dir) if dir.is_ancestor_of(path) => {
                path.components().skip(dir.components().count()).collect()
            }
            Some(_) => continue,
        };
        match rest.as_slice() {
            [name] => {
                children.insert((*name).to_owned(), Some(*file));
            }
            [name, ..] => {
                children.insert((*name).to_owned(), None);
            }
            [] => {}
        }
    }
    children
}
