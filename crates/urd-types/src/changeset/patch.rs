//! The patch id of the file changes of a changeset: what it does, wherever it sits in
//! history. See [`FileChanges::patch_id`](super::FileChanges::patch_id).
//!
//! A copy's source names a parent by its id, and a rebase changes the parents: so the patch
//! id writes the source by the parent's place among the parents (0 for the first) instead.
//! The rest of a change is written as a list held in a changeset writes it.

use std::collections::BTreeMap;

use super::FileChange;
use crate::cbor;
use crate::hash::{Domain, Hasher};
use crate::id::{ChangesetId, PatchId};
use crate::object::ObjectType;
use crate::path::RepoPath;
use crate::schema;

/// The byte the changes of a sharded list are hashed after: the tag of its nodes. No array
/// head is that byte, so no sharded list has the patch id of an inline one.
const SHARDED: u8 = ObjectType::FileChangeList.tag();

/// The patch id of a list of changes of a changeset whose parents are `parents`, given a
/// change at a time, in the order of paths.
pub(crate) struct PatchHasher {
    parents: Vec<ChangesetId>,
    hasher: Hasher,
    /// The change being written, kept between changes for its memory.
    item: Vec<u8>,
}

impl PatchHasher {
    /// The patch id of a sharded list, before its first change: the changes follow the byte
    /// [`SHARDED`], each as it is written in an inline list, one after the other. Their
    /// number is known only at their end, where a list's head would need it at its start.
    pub(crate) fn sharded(parents: &[ChangesetId]) -> Self {
        let mut hasher = Hasher::new(Domain::Patch);
        hasher.update(&[SHARDED]);
        Self {
            parents: parents.to_vec(),
            hasher,
            item: Vec::new(),
        }
    }

    /// Adds the next change.
    pub(crate) fn push(&mut self, path: &RepoPath, change: &FileChange) {
        self.write(path, change);
        self.take();
    }

    /// Writes the next change, and adds nothing yet: [`take`](Self::take) adds it, and
    /// another write puts another in its place. So a builder adds a change only once it
    /// took it.
    pub(crate) fn write(&mut self, path: &RepoPath, change: &FileChange) {
        self.item.clear();
        write_item(&mut self.item, &self.parents, path, change);
    }

    /// Adds the change written last.
    pub(crate) fn take(&mut self) {
        self.hasher.update(&self.item);
    }

    /// The parents, whose places name the sources of copies.
    pub(crate) fn parents(&self) -> &[ChangesetId] {
        &self.parents
    }

    /// The patch id of the changes given.
    pub(crate) fn finish(&self) -> PatchId {
        PatchId::from_hash(self.hasher.finish())
    }
}

/// The patch id of an inline list of `changes` of a changeset whose parents are `parents`:
/// the hash of the list as the changeset holds it, each copy's source written by its
/// parent's place.
pub(crate) fn inline_patch_id(
    parents: &[ChangesetId],
    changes: &BTreeMap<RepoPath, FileChange>,
) -> PatchId {
    let mut list = Vec::new();
    cbor::write_array(&mut list, changes.len() as u64);
    for (path, change) in changes {
        write_item(&mut list, parents, path, change);
    }
    PatchId::of(&list)
}

/// Whether a change is a copy, whose source a patch id writes otherwise than a list does.
pub(crate) fn is_copy(change: &FileChange) -> bool {
    matches!(
        change,
        FileChange::Change {
            copy_from: Some(_),
            ..
        }
    )
}

/// Writes the change `change` at `path` of a changeset whose parents are `parents` as a
/// patch id hashes it: `[path, change]`, as a list writes it, but for the changeset of a
/// copy's source, written as the unsigned place of that parent among `parents`. A source
/// that is no parent, which only a changeset that breaks its rules has, is written by its
/// id, as a list writes it: an unsigned integer is never an id's 32 bytes.
fn write_item(out: &mut Vec<u8>, parents: &[ChangesetId], path: &RepoPath, change: &FileChange) {
    cbor::write_array(out, 2);
    cbor::write_text(out, path.as_str());
    change.write_with(out, |out, source| {
        match parents.iter().position(|parent| parent == source) {
            Some(place) => cbor::write_unsigned(out, place as u64),
            None => schema::write_hash(out, &source.hash()),
        }
    });
}
