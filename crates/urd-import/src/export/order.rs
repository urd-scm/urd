//! The changesets an export writes, in the order of history it goes through, and the refs
//! and tags it writes: what both of its passes follow.

use std::collections::{BTreeMap, BTreeSet};

use urd_engine::{MAX_ITEMS, MAX_PAGE, MAX_RANGE, RefName, RepoApi, Tag};
use urd_git::oid::Oid;
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use super::{Export, ExportError, RefOut};
use crate::convert;

/// What an export writes, found before anything is read for its stream.
pub(crate) struct Scope {
    /// The refs, each with its changeset.
    pub(crate) refs: Vec<(RefOut, ChangesetId)>,
    /// The tags.
    pub(crate) tags: Vec<(RefName, Tag)>,
    /// The changesets written: see [`Order`].
    pub(crate) order: Order,
    /// The changesets the target has, with their commits' ids there.
    pub(crate) has: BTreeMap<ChangesetId, Oid>,
    /// Those of them whose commit there has the id it had in git: below them, every commit
    /// has the id it had.
    pub(crate) exact_has: Vec<ChangesetId>,
    /// The changesets refs and tags name: what is known of them is kept to the end.
    pub(crate) pinned: BTreeSet<ChangesetId>,
    /// The branch the commits are made on, reset to its own changeset at the end: the
    /// first ref's, else the first tag's reference.
    pub(crate) carrier: Option<urd_git::stream::RefName>,
}

/// The changesets an export writes: those the refs and tags reach, but those the target
/// has and their ancestors.
pub(crate) struct Order {
    /// Each with the number of its children among them, children first: the export goes
    /// through them from the end.
    pub(crate) items: Vec<(ChangesetId, u32)>,
    /// The changesets not written that those written name as parents, each with the
    /// number of such children.
    pub(crate) outside: BTreeMap<ChangesetId, u32>,
}

impl Scope {
    /// The scope of `export` of `api`.
    pub(crate) async fn make<A: RepoApi>(api: &A, export: &Export) -> Result<Self, ExportError> {
        let mut refs = Vec::with_capacity(export.refs.len());
        let mut branches: Vec<Vec<u8>> = Vec::with_capacity(export.refs.len());
        for out in &export.refs {
            let Some(reference) = api.reference(&out.name).await? else {
                return Err(ExportError::NoRef(out.name.clone()));
            };
            refs.push((out.clone(), reference.head));
            branches.push([b"refs/heads/".as_slice(), out.branch.as_bytes()].concat());
        }
        // No branch twice, and none a directory of another, which git refuses.
        let mut seen: BTreeSet<&[u8]> = BTreeSet::new();
        for branch in &branches {
            if !seen.insert(branch) {
                return Err(ExportError::Branches {
                    first: branch.clone(),
                    second: branch.clone(),
                });
            }
        }
        for branch in &branches {
            let above = branch
                .iter()
                .enumerate()
                .filter(|&(_, &byte)| byte == b'/')
                .map(|(at, _)| &branch[..at])
                .find(|above| seen.contains(above));
            if let Some(above) = above {
                return Err(ExportError::Branches {
                    first: above.to_vec(),
                    second: branch.clone(),
                });
            }
        }
        let mut tags = Vec::with_capacity(export.tags.len());
        for name in &export.tags {
            let Some(tag) = api.tag(name).await? else {
                return Err(ExportError::NoTag(name.clone()));
            };
            tags.push((name.clone(), tag));
        }
        let pinned: BTreeSet<ChangesetId> = refs
            .iter()
            .map(|(_, head)| *head)
            .chain(tags.iter().map(|(_, tag)| tag.changeset))
            .collect();
        let has: BTreeMap<ChangesetId, Oid> = export.has.iter().copied().collect();
        let mut exact_has = Vec::new();
        let given: Vec<ChangesetId> = has.keys().copied().collect();
        for chunk in given.chunks(MAX_ITEMS) {
            for (id, changeset) in chunk.iter().zip(api.changesets(chunk).await?) {
                let Some(changeset) = changeset else {
                    return Err(ExportError::Api(urd_engine::Error::Unknown(*id)));
                };
                if sha1(*id, &changeset)? == has.get(id).copied() {
                    exact_has.push(*id);
                }
            }
        }
        let heads: BTreeSet<ChangesetId> = refs.iter().map(|(_, head)| *head).collect();
        let tagged: BTreeSet<ChangesetId> = tags
            .iter()
            .map(|(_, tag)| tag.changeset)
            .filter(|changeset| !heads.contains(changeset))
            .collect();
        let order = Order::of(api, &heads, &tagged, &given).await?;
        let carrier = match (refs.first(), tags.first()) {
            (Some((out, _)), _) => {
                stream_name(&[b"refs/heads/".as_slice(), out.branch.as_bytes()].concat())
            }
            (None, Some((name, _))) => {
                stream_name(&[b"refs/tags/".as_slice(), name.as_str().as_bytes()].concat())
            }
            (None, None) => None,
        };
        Ok(Self {
            refs,
            tags,
            order,
            has,
            exact_has,
            pinned,
            carrier,
        })
    }
}

/// A name of a reference of git made of a name of a ref or a tag of Urd, which git always
/// takes.
pub(crate) fn stream_name(name: &[u8]) -> Option<urd_git::stream::RefName> {
    urd_git::stream::RefName::new(name).ok()
}

impl Order {
    /// The changesets the refs' heads `heads` and the tags' changesets `tagged` reach, but
    /// those of `exclude` and their ancestors.
    ///
    /// The heads are walked first, then the tags they do not reach. A page of history is
    /// read from the changesets still to come, all of them, those the walk starts from
    /// among them: a thousand tags of old releases, waiting there from the first page to
    /// the last, would be read again for every page. The changesets only the tags reach
    /// are found first, a few: the walk of them stops at the changesets the first one
    /// reached that they name, so that it does not go down the whole history again.
    async fn of<A: RepoApi>(
        api: &A,
        heads: &BTreeSet<ChangesetId>,
        tagged: &BTreeSet<ChangesetId>,
        exclude: &[ChangesetId],
    ) -> Result<Self, ExportError> {
        let all = || heads.union(tagged).copied().collect::<Vec<_>>();
        let heads_list: Vec<ChangesetId> = heads.iter().copied().collect();
        if heads_list.is_empty() || tagged.is_empty() {
            return Self::walk(api, &all(), exclude).await;
        }
        let mut first = Self::walk(api, &heads_list, exclude).await?;
        let mut reached: Vec<ChangesetId> = first.items.iter().map(|(id, _)| *id).collect();
        reached.sort_unstable();
        let rest: Vec<ChangesetId> = tagged
            .iter()
            .filter(|changeset| reached.binary_search(changeset).is_err())
            .copied()
            .collect();
        if rest.is_empty() {
            return Ok(first);
        }
        let Some(boundary) = boundary(api, &rest, &reached, exclude).await? else {
            return Self::walk(api, &all(), exclude).await;
        };
        let mut below = exclude.to_vec();
        below.extend(boundary);
        if below.len() > MAX_RANGE {
            return Self::walk(api, &all(), exclude).await;
        }
        let second = Self::walk(api, &rest, &below).await?;
        // The changesets of the first walk that those of the second name as parents have
        // these children too; the second's are written after the first's.
        for (parent, children) in second.outside {
            if reached.binary_search(&parent).is_ok() {
                if let Some((_, count)) = first.items.iter_mut().find(|(id, _)| *id == parent) {
                    *count += children;
                }
            } else {
                *first.outside.entry(parent).or_default() += children;
            }
        }
        let mut items = second.items;
        items.append(&mut first.items);
        Ok(Self {
            items,
            outside: first.outside,
        })
    }

    /// The changesets of `include` and their ancestors, but those of `exclude` and their
    /// ancestors, as [`RepoApi::history`] gives them in pages: children first.
    async fn walk<A: RepoApi>(
        api: &A,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
    ) -> Result<Self, ExportError> {
        let mut items = Vec::new();
        // The parents named by changesets given, not given yet: their children so far.
        let mut pending: BTreeMap<ChangesetId, u32> = BTreeMap::new();
        if include.is_empty() {
            return Ok(Self {
                items,
                outside: pending,
            });
        }
        let (mut include, mut exclude) = (include.to_vec(), exclude.to_vec());
        loop {
            let page = api.history(&include, &exclude, MAX_PAGE).await?;
            for (id, changeset) in &page.changesets {
                // Every child of a changeset in the range comes before it.
                let children = pending.remove(id).unwrap_or(0);
                items.push((*id, children));
                for parent in &changeset.parents {
                    *pending.entry(*parent).or_default() += 1;
                }
            }
            match page.rest {
                Some(rest) => {
                    include = rest.include;
                    exclude = rest.exclude;
                }
                None => break,
            }
        }
        Ok(Self {
            items,
            outside: pending,
        })
    }
}

/// The changesets of `reached` that the changesets only `rest` reaches name as parents:
/// found by reading those, from `rest` down, a page at a time; `None` past
/// [`MAX_RANGE`] of them, or of those found.
async fn boundary<A: RepoApi>(
    api: &A,
    rest: &[ChangesetId],
    reached: &[ChangesetId],
    exclude: &[ChangesetId],
) -> Result<Option<BTreeSet<ChangesetId>>, ExportError> {
    let mut seen: BTreeSet<ChangesetId> = rest.iter().copied().collect();
    let mut next: Vec<ChangesetId> = rest.to_vec();
    let mut boundary = BTreeSet::new();
    while !next.is_empty() {
        let page: Vec<ChangesetId> = next.drain(..next.len().min(MAX_ITEMS)).collect();
        for (id, changeset) in page.iter().zip(api.changesets(&page).await?) {
            let Some(changeset) = changeset else {
                return Err(ExportError::Api(urd_engine::Error::Unknown(*id)));
            };
            for parent in changeset.parents {
                if reached.binary_search(&parent).is_ok() {
                    boundary.insert(parent);
                } else if !exclude.contains(&parent) && seen.insert(parent) {
                    next.push(parent);
                }
            }
        }
        if seen.len() + boundary.len() > MAX_RANGE {
            return Ok(None);
        }
    }
    Ok(Some(boundary))
}

/// The id of the commit `changeset`, of id `id`, was imported from, if it was.
pub(crate) fn sha1(id: ChangesetId, changeset: &Changeset) -> Result<Option<Oid>, ExportError> {
    convert::git_id(changeset).map_err(|error| ExportError::Damaged {
        changeset: id,
        what: error.to_string(),
    })
}
