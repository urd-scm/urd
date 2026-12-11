//! The names of changesets, as `urd log` and `urd show` give them: the refs and tags at each,
//! and the id a changeset imported from git had there.
//!
//! The refs and tags are read **once per command**, whole, a page of the engine's largest at
//! a time ([`MAX_PAGE`]), the two at the same time, and beside the first changesets the
//! command reads; a tag only as far as its changeset
//! ([`RepoApi::tag_changesets`](urd_engine::RepoApi::tag_changesets)), never its annotation,
//! which an import fills with the whole tag of git. Then they are kept by changeset: a
//! history of any length costs one look per changeset in memory, and a repository with no
//! ref and no tag costs one empty page of each. What they hold in memory is in proportion to
//! the number of refs and tags.
//!
//! The id in git is what an import kept in the changeset itself (`import.git.sha1`): it needs
//! no read, and the map of the source is not asked. It is given as a revision names it,
//! `git#<id>`: the source an import keeps its map under unless told otherwise.

use std::collections::BTreeMap;

use urd_engine::{MAX_PAGE, RefName, RepoApi};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use crate::failure::Failure;
use crate::repo::engine_failure;
use crate::repository::Location;

/// The refs and tags of a repository, by the changeset each is at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    refs: BTreeMap<ChangesetId, Vec<RefName>>,
    tags: BTreeMap<ChangesetId, Vec<RefName>>,
}

impl Names {
    /// Every ref and tag of the repository at `location`, read through `api`.
    ///
    /// # Errors
    ///
    /// The failures of the engine.
    pub async fn read<A: RepoApi>(api: &A, location: &Location) -> Result<Self, Failure> {
        let (refs, tags) = tokio::join!(all_refs(api), all_tags(api));
        let failed = |error| engine_failure(&error, location);
        Ok(Self {
            refs: refs.map_err(failed)?,
            tags: tags.map_err(failed)?,
        })
    }

    /// The refs at `id`, in the order of names.
    pub fn refs_at(&self, id: ChangesetId) -> &[RefName] {
        self.refs.get(&id).map_or(&[], Vec::as_slice)
    }

    /// The tags at `id`, in the order of names.
    pub fn tags_at(&self, id: ChangesetId) -> &[RefName] {
        self.tags.get(&id).map_or(&[], Vec::as_slice)
    }
}

/// Every ref, by the changeset it is at: a page at a time.
async fn all_refs<A: RepoApi>(
    api: &A,
) -> Result<BTreeMap<ChangesetId, Vec<RefName>>, urd_engine::Error> {
    let mut by_changeset: BTreeMap<ChangesetId, Vec<RefName>> = BTreeMap::new();
    let mut after = None;
    loop {
        let page = api.refs(after.as_ref(), MAX_PAGE).await?;
        let last = page.refs.last().map(|(name, _)| name.clone());
        for (name, found) in page.refs {
            by_changeset.entry(found.head).or_default().push(name);
        }
        match last {
            Some(last) if page.more => after = Some(last),
            _ => return Ok(by_changeset),
        }
    }
}

/// Every tag, by the changeset it names: a page at a time, each tag read only as far as its
/// changeset.
async fn all_tags<A: RepoApi>(
    api: &A,
) -> Result<BTreeMap<ChangesetId, Vec<RefName>>, urd_engine::Error> {
    let mut by_changeset: BTreeMap<ChangesetId, Vec<RefName>> = BTreeMap::new();
    let mut after = None;
    loop {
        let page = api.tag_changesets(after.as_ref(), MAX_PAGE).await?;
        let last = page.tags.last().map(|(name, _)| name.clone());
        for (name, changeset) in page.tags {
            by_changeset.entry(changeset).or_default().push(name);
        }
        match last {
            Some(last) if page.more => after = Some(last),
            _ => return Ok(by_changeset),
        }
    }
}

/// The id in git of the commit `changeset` was imported from, in lowercase hex: `None` for a
/// changeset made otherwise, or whose key does not hold an id.
pub fn git_commit(changeset: &Changeset) -> Option<String> {
    urd_import::convert::git_id(changeset)
        .ok()
        .flatten()
        .map(|id| id.to_string())
}

/// The source a person names an imported commit under: the one an import keeps its map under
/// unless told otherwise.
pub const GIT_SOURCE: &str = "git";
