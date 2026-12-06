//! The interface every caller reaches a repository through, and the plain values it takes
//! and gives.

use std::future::Future;

use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

use crate::{Error, WorkspaceName};

/// The most items one call of [`put_contents`](RepoApi::put_contents),
/// [`put_change_lists`](RepoApi::put_change_lists), [`has_contents`](RepoApi::has_contents)
/// or [`changesets`](RepoApi::changesets) may hold.
pub const MAX_ITEMS: usize = 1024;

/// The most bytes one call of [`put_contents`](RepoApi::put_contents) or
/// [`put_change_lists`](RepoApi::put_change_lists) may hold, all its items together: the
/// largest object, [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN). So a call holds
/// one content of the largest size, or many small ones.
pub const MAX_CALL_BYTES: u64 = urd_types::frame::MAX_PAYLOAD_LEN as u64;

/// The most changesets one batch of [`create_changesets`](RepoApi::create_changesets) may
/// hold.
pub const MAX_BATCH: usize = 1024;

/// The most entries one [`Listing`] holds: a larger limit is cut to it.
pub const MAX_LISTING: usize = 1000;

/// The most changesets [`Found::Several`] gives.
pub const MAX_MATCHES: usize = 10;

/// A workspace: its head, and its version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Workspace {
    /// The changeset it is at: `None` in a repository without history.
    pub head: Option<ChangesetId>,
    /// The version of its key in the metadata store: the revision of the transaction that
    /// last moved it. A creation names the version it expects; no workspace has version 0.
    pub version: u64,
}

/// What a creation of changesets gives: the workspace after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Created {
    /// The head: the last changeset of the batch.
    pub head: ChangesetId,
    /// The version of the workspace with this head.
    pub version: u64,
}

/// A page of the entries of a directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// The entries, in the order of names.
    pub entries: Vec<(Name, Entry)>,
    /// Whether more entries follow the last one: the next page starts after its name.
    pub more: bool,
}

/// The known changesets whose ids start with a prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Found {
    /// No known changeset.
    None,
    /// Exactly one.
    One(ChangesetId),
    /// Two or more.
    Several {
        /// The first of them in the order of ids, at most [`MAX_MATCHES`].
        first: Vec<ChangesetId>,
        /// Whether more follow them.
        more: bool,
    },
}

/// The interface every caller reaches a repository through: the command line on a local
/// repository today, a server's handlers and a client across a network later. No caller
/// knows where the repository is, nor whether the engine runs in its own process.
///
/// # The rules
///
/// 1. **Plain values in, plain values out**: ids, bytes, names, numbers. Nothing borrowed
///    from a store, no callback: nothing a network could not carry.
/// 2. **Errors are data** ([`Error`]): a refusal says which item, which changeset of the
///    batch, which path and which rule; a lost race gives the workspace as it is now.
/// 3. **Every write can be sent twice.** [`put_contents`](Self::put_contents) and
///    [`put_change_lists`](Self::put_change_lists) of stored items succeed with the same
///    answer. Their calls are **not atomic**: after an error some items may be stored, and
///    sending the call again is safe. [`create_changesets`](Self::create_changesets) sent
///    again after it succeeded succeeds again with the same head.
/// 4. **Bounds**: [`MAX_ITEMS`], [`MAX_CALL_BYTES`], [`MAX_BATCH`], [`MAX_LISTING`]. A
///    content is at most [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN) bytes.
/// 5. A read **at** a changeset needs a known one: an unknown one is
///    [`Error::Unknown`], not an empty answer. A path the tree lacks is `None`, or an
///    empty listing.
///
/// The futures are `Send`, so that a caller may run them on any task.
pub trait RepoApi: Send + Sync {
    /// Whether the repository holds the contents named by each of `ids`, in their order.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails.
    fn has_contents(
        &self,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Vec<bool>, Error>> + Send;

    /// Puts `contents`, the bytes of files, and gives their ids in their order. Contents
    /// put already succeed again, with the same id.
    ///
    /// The contents of one call are put **at the same time**, so that a store that groups
    /// its writes makes a few syncs for a thousand small contents, not a thousand. A call
    /// is not atomic: after an error, some contents may be stored.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`],
    /// [`Refusal::TooManyBytes`](crate::Refusal::TooManyBytes) past [`MAX_CALL_BYTES`]:
    /// then nothing is stored. [`Error::Failed`] if the store fails, for the first
    /// content in order whose put failed.
    fn put_contents(
        &self,
        contents: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<ContentId>, Error>> + Send;

    /// Puts `nodes`, the encoded nodes of sharded lists of file changes
    /// ([`FileChangeList`](urd_types::changeset::FileChangeList)), and gives their ids in
    /// their order. Each must decode as a node, alone; nothing else is checked here: a list
    /// is checked whole when a changeset that names it is created. Like
    /// [`put_contents`](Self::put_contents), the nodes of one call are put at the same
    /// time, and a call is not atomic.
    ///
    /// # Errors
    ///
    /// The refusals of [`put_contents`](Self::put_contents), and
    /// [`Refusal::NotAChangeList`](crate::Refusal::NotAChangeList) for the first node that
    /// does not decode: then nothing is stored. [`Error::Failed`] if the store fails.
    fn put_change_lists(
        &self,
        nodes: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<FileChangeListId>, Error>> + Send;

    /// The contents named `id`, or `None` if the repository does not hold them.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails.
    fn read_content(
        &self,
        id: ContentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send;

    /// The workspace `name`, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its value does not
    /// decode.
    fn workspace(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Error>> + Send;

    /// Creates `changesets`, the encoded objects, parents before children, and moves the
    /// head of `workspace` to the last of them, if the workspace is at version `expected`.
    /// An `expected` of 0 says that there is no workspace of that name yet: the creation
    /// makes it.
    ///
    /// Each changeset is checked, in order: it decodes; its parents are known, or come
    /// earlier in the batch; it is not a snapshot; its sharded list of file changes, if it
    /// has one, is whole and right; every changed file's contents are there with the size
    /// it states; every copy's source is a file of the parent it names; its changes apply
    /// to the tree of its first parent. Then it is stored and made known. When every
    /// changeset passed, one transaction moves the head. A batch whose last changeset is
    /// the head already, at version `expected`, moves nothing.
    ///
    /// **All or nothing for the head**: after a refusal or an error, the head did not
    /// move. The changesets made known before it stay known, and nothing names them: that
    /// is harmless.
    ///
    /// **Sent twice**: when the version is no longer `expected` but the head is the last
    /// changeset of the batch, the answer is the workspace as it is. So a creation whose
    /// answer was lost succeeds again with the same head.
    ///
    /// # Errors
    ///
    /// [`Refusal::EmptyBatch`](crate::Refusal::EmptyBatch),
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_BATCH`], and
    /// [`Refusal::Changeset`](crate::Refusal::Changeset) for the first changeset refused;
    /// [`Error::Moved`] if the race is lost; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if something stored is wrong.
    fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> impl Future<Output = Result<Created, Error>> + Send;

    /// The changesets `ids`, decoded, in their order: `None` for one the repository does
    /// not know.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if a store fails, [`Error::Damaged`] if a known changeset can't
    /// be read.
    fn changesets(
        &self,
        ids: &[ChangesetId],
    ) -> impl Future<Output = Result<Vec<Option<Changeset>>, Error>> + Send;

    /// The entry at `path` in the tree of changeset `at`: a file or a directory, or `None`
    /// if the tree has none there.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the tree can't be read.
    fn entry(
        &self,
        at: ChangesetId,
        path: &RepoPath,
    ) -> impl Future<Output = Result<Option<Entry>, Error>> + Send;

    /// The entries of the directory `dir` (the root if `None`) in the tree of changeset
    /// `at`, in the order of names, starting after the name `after` if one is given: at
    /// most `limit` entries, cut to [`MAX_LISTING`]. A path that is not a directory of the
    /// tree gives an empty listing.
    ///
    /// It reads one node per level of the directory's layout to find its place, never the
    /// entries before it.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the tree can't be read.
    fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> impl Future<Output = Result<Listing, Error>> + Send;

    /// The known changesets whose ids start with `prefix`: none, one, or the first
    /// [`MAX_MATCHES`] of several in the order of ids, and whether more follow.
    ///
    /// One scan of the index of changesets over the ids the prefix names, of at most
    /// [`MAX_MATCHES`]` + 1` keys, whatever the number of changesets: a prefix of 64 digits
    /// is a lookup.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a key of the index is not
    /// that of an id.
    fn find_changesets(
        &self,
        prefix: &IdPrefix,
    ) -> impl Future<Output = Result<Found, Error>> + Send;
}
