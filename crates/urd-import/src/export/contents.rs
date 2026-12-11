//! The contents of the stream: each written once, and those a batch of changesets writes
//! first read ahead, several at a time.
//!
//! A content is written inline the first time a file holds it, then named by its git blob
//! id. Reading the contents one by one, as the commits ask for them, leaves the store idle
//! between them; so before a batch of changesets is written, the contents its lists of
//! file changes write first are listed, in the order the stream writes them, and read in
//! windows of up to [`WINDOW`] bytes and [`WINDOW_ITEMS`] contents, all of a window at
//! the same time. A content of a sharded list, which is read in pages as it is written, is
//! read alone.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use urd_engine::{MAX_ITEMS, RepoApi};
use urd_git::oid::Oid;
use urd_types::changeset::{Changeset, FileChange, FileChanges};
use urd_types::id::{ChangesetId, ContentId};

use super::ExportError;
use super::join::join_all;

/// The most bytes of contents read ahead and not written yet.
pub(crate) const WINDOW: u64 = 64 << 20;

/// The most contents read at the same time.
pub(crate) const WINDOW_ITEMS: usize = 256;

/// What became of a content met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Met {
    /// It was written: later files name it by its git blob id.
    Written(Oid),
    /// It has no git blob id: git can't hold it, and it is never written.
    NoBlobId,
}

/// The contents of the stream: those written, and those read ahead.
#[derive(Default)]
pub(crate) struct Contents {
    /// Each content written, or met without a git blob id and not written: its git blob
    /// id.
    written: BTreeMap<ContentId, Option<Oid>>,
    /// The git blob ids of contents found, not written yet.
    found: BTreeMap<ContentId, Option<Oid>>,
    /// The contents the batch writes first, in that order, with their sizes, not read yet.
    queue: VecDeque<(ContentId, u64)>,
    /// The contents of the queue.
    queued: BTreeSet<ContentId>,
    /// Contents read, not written yet.
    read: BTreeMap<ContentId, Vec<u8>>,
}

impl Contents {
    /// How many contents were written, or met without a git blob id.
    pub(crate) fn len(&self) -> usize {
        self.written.len()
    }

    /// What became of `content`, if it was met.
    pub(crate) fn written(&self, content: &ContentId) -> Option<Met> {
        self.written.get(content).map(|git| match git {
            Some(git) => Met::Written(*git),
            None => Met::NoBlobId,
        })
    }

    /// Notes that `content`, whose git blob id is `git`, is written (or, without one, never
    /// will be).
    pub(crate) fn wrote(&mut self, content: ContentId, git: Option<Oid>) {
        self.found.remove(&content);
        self.written.insert(content, git);
    }

    /// The git blob id of `content`, not written yet, as [`find`](Self::find) found it:
    /// `None` if it has none, or was not found.
    pub(crate) fn found(&self, content: &ContentId) -> Option<Oid> {
        self.found.get(content).copied().flatten()
    }

    /// Lists the contents the lists of file changes held in `changesets` write first, in
    /// the order the stream writes them, and finds their git blob ids; what was read ahead
    /// of the batch before goes.
    pub(crate) async fn ahead<A: RepoApi>(
        &mut self,
        api: &A,
        changesets: &[(ChangesetId, u32, Changeset)],
    ) -> Result<(), ExportError> {
        self.queue.clear();
        self.queued.clear();
        self.read.clear();
        let mut new = Vec::new();
        for (id, _, changeset) in changesets {
            let FileChanges::Inline(changes) = &changeset.file_changes else {
                continue;
            };
            for change in changes.values() {
                if let FileChange::Change { content, size, .. } = change
                    && !self.written.contains_key(content)
                    && self.queued.insert(*content)
                {
                    self.queue.push_back((*content, *size));
                    new.push((*id, *content));
                }
            }
        }
        self.find(api, &new).await?;
        // A content without a git blob id is never written, so never read.
        let found = &self.found;
        self.queue
            .retain(|(content, _)| found.get(content).copied().flatten().is_some());
        Ok(())
    }

    /// Finds the git blob ids of `contents`, each of the changeset beside it, not found
    /// yet.
    pub(crate) async fn find<A: RepoApi>(
        &mut self,
        api: &A,
        contents: &[(ChangesetId, ContentId)],
    ) -> Result<(), ExportError> {
        let missing: Vec<(ChangesetId, ContentId)> = contents
            .iter()
            .filter(|(_, content)| {
                !self.written.contains_key(content) && !self.found.contains_key(content)
            })
            .copied()
            .collect();
        for chunk in missing.chunks(MAX_ITEMS) {
            let ids: Vec<ContentId> = chunk.iter().map(|(_, content)| *content).collect();
            for (&(changeset, content), info) in chunk.iter().zip(api.content_infos(&ids).await?) {
                let Some(info) = info else {
                    return Err(missing_content(changeset, content));
                };
                self.found.insert(content, info.git);
            }
        }
        Ok(())
    }

    /// The bytes of `content`, of the changeset `changeset`: read ahead with the window it
    /// comes first in, or read alone if the batch did not list it.
    pub(crate) async fn take<A: RepoApi>(
        &mut self,
        api: &A,
        changeset: ChangesetId,
        content: ContentId,
    ) -> Result<Vec<u8>, ExportError> {
        if let Some(bytes) = self.read.remove(&content) {
            return Ok(bytes);
        }
        if self.queued.contains(&content) {
            // Those before it in the queue were written another way (a sharded list wrote
            // them first) or not at all (a name git refuses): they are not read.
            while let Some(&(first, _)) = self.queue.front()
                && first != content
            {
                self.queue.pop_front();
                self.queued.remove(&first);
            }
            let mut window = Vec::new();
            let mut bytes = 0;
            while let Some(&(next, size)) = self.queue.front() {
                if !window.is_empty() && (bytes + size > WINDOW || window.len() >= WINDOW_ITEMS) {
                    break;
                }
                self.queue.pop_front();
                self.queued.remove(&next);
                window.push(next);
                bytes += size;
            }
            let read = join_all(window.iter().map(|&next| api.read_content(next))).await;
            for (next, bytes) in window.into_iter().zip(read) {
                let Some(bytes) = bytes? else {
                    return Err(missing_content(changeset, next));
                };
                self.read.insert(next, bytes);
            }
            if let Some(bytes) = self.read.remove(&content) {
                return Ok(bytes);
            }
        }
        api.read_content(content)
            .await?
            .ok_or_else(|| missing_content(changeset, content))
    }
}

/// The error of a content of `changeset` the repository does not hold.
fn missing_content(changeset: ChangesetId, content: ContentId) -> ExportError {
    ExportError::Damaged {
        changeset,
        what: format!("the content {content} is missing"),
    }
}
