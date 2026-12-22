//! Changesets, decoded for a reader: the object as `urd-types` decodes it, with its id and
//! how many files it changes.
//!
//! **The counts** are those of the files that differ between the tree of the changeset's
//! first parent (the tree of no file, for a changeset without parents) and its own, as the
//! repository compares them ([`RepoApi::changed_files`]): a file is modified when its
//! contents or its kind differ, added or removed when one side alone holds it. A path that
//! is a file on one side and a directory on the other counts the file, added or removed,
//! and each file below it. Counting reads the two trees where they differ, a page of a
//! thousand files at a time: its cost follows the size of the change, not of the tree.

use urd_engine::{Error, MAX_PAGE, RepoApi};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_types::shard::Change;

/// How many files a changeset changes against its first parent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileCounts {
    /// Files whose contents or kind it changes.
    pub modified: u64,
    /// Files it adds.
    pub added: u64,
    /// Files it removes.
    pub removed: u64,
}

/// A changeset, with its id and how many files it changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// Its id.
    pub id: ChangesetId,
    /// The changeset, as `urd-types` decodes it.
    pub changeset: Changeset,
    /// How many files it changes.
    pub files: FileCounts,
}

/// How many files the changeset `id`, which is `changeset`, changes against its first
/// parent.
///
/// # Errors
///
/// The failures of [`RepoApi::changed_files`].
pub async fn counts<A: RepoApi>(
    api: &A,
    id: ChangesetId,
    changeset: &Changeset,
) -> Result<FileCounts, Error> {
    let first = changeset.parents.first().copied();
    let mut counts = FileCounts::default();
    let mut after: Option<RepoPath> = None;
    loop {
        let page = api
            .changed_files(first, Some(id), after.as_ref(), MAX_PAGE)
            .await?;
        for (_, change) in &page.files {
            match change {
                Change::Added(_) => counts.added += 1,
                Change::Removed(_) => counts.removed += 1,
                Change::Changed { .. } => counts.modified += 1,
            }
        }
        match page.files.into_iter().next_back() {
            Some((last, _)) if page.more => after = Some(last),
            _ => return Ok(counts),
        }
    }
}

/// The changeset `id`, which is `changeset`, decoded.
///
/// # Errors
///
/// The failures of [`counts`].
pub async fn decode<A: RepoApi>(
    api: &A,
    id: ChangesetId,
    changeset: Changeset,
) -> Result<Decoded, Error> {
    let files = counts(api, id, &changeset).await?;
    Ok(Decoded {
        id,
        changeset,
        files,
    })
}

/// The changesets `ids`, decoded, in their order: `None` for one the repository does not
/// know.
///
/// # Errors
///
/// The failures of [`RepoApi::changesets`] (at most
/// [`MAX_ITEMS`](urd_engine::MAX_ITEMS) ids) and of [`counts`].
pub async fn changesets<A: RepoApi>(
    api: &A,
    ids: &[ChangesetId],
) -> Result<Vec<Option<Decoded>>, Error> {
    let found = api.changesets(ids).await?;
    let mut decoded = Vec::with_capacity(found.len());
    for (&id, changeset) in ids.iter().zip(found) {
        decoded.push(match changeset {
            Some(changeset) => Some(decode(api, id, changeset).await?),
            None => None,
        });
    }
    Ok(decoded)
}
