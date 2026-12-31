//! The changesets that hold the conflicts of a head: what a resolution amends, in a
//! materialized working copy as in a virtual one.
//!
//! A conflict is held by the changeset whose own change it is: those above carry it on. So
//! walking down the stack from the head, a path's holder is the first changeset whose parent
//! does not hold the same conflict there.

use std::collections::{BTreeMap, BTreeSet};

use urd_engine::{Error, RepoApi};
use urd_types::id::{ChangesetId, ConflictId};
use urd_types::path::RepoPath;

/// The changeset of the stack below `head`, `head` included, that holds each conflict of
/// `open`, by path, with its depth below `head`: the first whose parent does not hold the
/// same conflict at the path. Two calls of `api` a changeset walked down.
///
/// # Errors
///
/// The failures of the calls of `api`.
pub async fn holders<A: RepoApi>(
    api: &A,
    head: ChangesetId,
    mut open: BTreeMap<RepoPath, ConflictId>,
) -> Result<BTreeMap<RepoPath, (usize, ChangesetId)>, Error> {
    let mut found = BTreeMap::new();
    let (mut at, mut depth) = (head, 0);
    while !open.is_empty() {
        let read = api.changesets(&[at]).await?;
        let parent = read
            .into_iter()
            .next()
            .flatten()
            .and_then(|changeset| changeset.parents.first().copied());
        let below: BTreeSet<(RepoPath, ConflictId)> = match parent {
            Some(parent) => api
                .conflicts(parent)
                .await?
                .into_iter()
                .map(|held| (held.path, held.conflict))
                .collect(),
            None => BTreeSet::new(),
        };
        open.retain(|path, conflict| {
            let carried = below.contains(&(path.clone(), *conflict));
            if !carried {
                found.insert(path.clone(), (depth, at));
            }
            carried
        });
        match parent {
            Some(parent) => (at, depth) = (parent, depth + 1),
            None => break,
        }
    }
    Ok(found)
}
