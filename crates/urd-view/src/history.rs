//! History, decoded for a reader: a page of a range of history, each changeset with its
//! id and counts ([`changeset`](crate::changeset)), and optionally only the changesets that
//! change a path.
//!
//! **Unlimited**, a page is [`RepoApi::history`]'s page, decoded: the same changesets in
//! the same order, and the same rest.
//!
//! **Limited to a path**, a page holds the changesets of the range, in the same order,
//! whose file changes against their first parent touch the path: a change at it, or at a
//! path below it (so a directory's history holds every changeset that changes a file in
//! it). A merge's file changes are where it differs from its first parent, so a merge
//! that brings a change of the path from another line is in it. The range is read a page
//! of history at a time, at most [`MAX_LOOKED`] changesets a call: a page may hold fewer
//! changesets than its limit, or none, and still have a rest, which the next call goes on
//! from. The rest of a page starts right after its last changeset, or after the last
//! changeset looked at.

use std::ops::Bound;

use urd_engine::{Error, HistoryRange, MAX_PAGE, RepoApi};
use urd_types::changeset::{Changeset, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use crate::changeset::{Decoded, decode};
use crate::paths::{before, within};

/// The most changesets a page limited to a path looks at.
pub const MAX_LOOKED: usize = 10 * MAX_PAGE;

/// A page of a range of history, decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// The changesets of the page, highest generation first, then smaller id.
    pub changesets: Vec<Decoded>,
    /// The range of what follows the page: `None` when the page ends the range.
    pub rest: Option<HistoryRange>,
}

/// A page of the range of history `include` minus `exclude`, of at most `limit`
/// changesets (cut to [`MAX_PAGE`]), each decoded; limited to the changesets that touch
/// `path` if one is given. See the [module documentation](self).
///
/// # Errors
///
/// The failures of [`RepoApi::history`], of [`RepoApi::file_changes`] for a changeset
/// whose list is sharded, and of [`counts`](crate::changeset::counts).
pub async fn page<A: RepoApi>(
    api: &A,
    include: &[ChangesetId],
    exclude: &[ChangesetId],
    limit: usize,
    path: Option<&RepoPath>,
) -> Result<Page, Error> {
    let Some(path) = path else {
        let page = api.history(include, exclude, limit).await?;
        let mut changesets = Vec::with_capacity(page.changesets.len());
        for (id, changeset) in page.changesets {
            changesets.push(decode(api, id, changeset).await?);
        }
        return Ok(Page {
            changesets,
            rest: page.rest,
        });
    };
    let limit = limit.min(MAX_PAGE);
    let mut range = HistoryRange {
        include: include.to_vec(),
        exclude: exclude.to_vec(),
    };
    let mut found = Vec::new();
    let mut looked = 0;
    // Read the range a page at a time, the first as large as the page asked for (the
    // repository refuses a limit of 0), then larger as long as few changesets touch the
    // path.
    let mut chunk = limit;
    loop {
        let page = api.history(&range.include, &range.exclude, chunk).await?;
        let count = page.changesets.len();
        for (index, (id, changeset)) in page.changesets.into_iter().enumerate() {
            if !touches(api, id, &changeset, path).await? {
                continue;
            }
            found.push(decode(api, id, changeset).await?);
            if found.len() == limit {
                let rest = if index + 1 == count {
                    page.rest
                } else {
                    // The rest after this changeset: the range read again as far as it.
                    api.history(&range.include, &range.exclude, index + 1)
                        .await?
                        .rest
                };
                return Ok(Page {
                    changesets: found,
                    rest,
                });
            }
        }
        looked += count;
        let Some(rest) = page.rest else {
            return Ok(Page {
                changesets: found,
                rest: None,
            });
        };
        range = rest;
        if looked >= MAX_LOOKED {
            return Ok(Page {
                changesets: found,
                rest: Some(range),
            });
        }
        chunk = (chunk * 2).min(MAX_PAGE).min(MAX_LOOKED - looked);
    }
}

/// Whether the file changes of the changeset `id`, which is `changeset`, touch `path`: a
/// change at it, or at a path below it.
///
/// A list held in the changeset is looked at in memory; a sharded one is read from just
/// before `path`, as far as the first change past the paths below it.
///
/// # Errors
///
/// The failures of the repository.
async fn touches<A: RepoApi>(
    api: &A,
    id: ChangesetId,
    changeset: &Changeset,
    path: &RepoPath,
) -> Result<bool, Error> {
    match &changeset.file_changes {
        FileChanges::Inline(changes) => Ok(changes.contains_key(path)
            || changes
                .range::<RepoPath, _>((Bound::Excluded(path), Bound::Unbounded))
                .next()
                .is_some_and(|(next, _)| path.is_ancestor_of(next))),
        FileChanges::Sharded(_) => {
            /// How many changes a page of the search asks for: few lie between the start
            /// and `path`.
            const SEARCH_PAGE: usize = 64;
            let mut after = before(path);
            loop {
                let page = api.file_changes(id, after.as_ref(), SEARCH_PAGE).await?;
                for (at, _) in &page.changes {
                    if within(path, at) {
                        return Ok(true);
                    }
                    if at > path {
                        // Past `path`, and not below it: the paths below it come right
                        // after it, so none is changed.
                        return Ok(false);
                    }
                }
                match page.changes.last() {
                    Some((last, _)) if page.more => after = Some(last.clone()),
                    _ => return Ok(false),
                }
            }
        }
    }
}
