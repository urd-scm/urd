//! A repository that fails every call with the error it is given: what a test of the
//! errors, and of a server that takes its time, serves. Asked for the git id of a tree, it
//! may say instead why there is none.

use std::time::Duration;

use urd_derive::{ContentInfo, NoGitTree};
use urd_engine::{
    ChangesPage, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing, LogPage, Oid,
    Ref, RefName, RefRules, RefsPage, RepoApi, SourceId, SourceIdPrefix, SourceName, Tag,
    TagChangesetsPage, TagsPage, Workspace, WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_store::Namespace;
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

/// A repository that fails every call with one error, after a delay.
pub struct Fails {
    error: Error,
    delay: Duration,
    no_git_tree: Option<NoGitTree>,
}

impl Fails {
    /// A repository that fails every call with `error` at once.
    pub fn new(error: Error) -> Self {
        Self::slow(error, Duration::ZERO)
    }

    /// A repository that fails every call with `error`, `delay` after it came.
    pub fn slow(error: Error, delay: Duration) -> Self {
        Self {
            error,
            delay,
            no_git_tree: None,
        }
    }

    /// The repository, whose every changeset's tree has no git id, for `why`.
    pub fn with_no_git_tree(self, why: NoGitTree) -> Self {
        Self {
            no_git_tree: Some(why),
            ..self
        }
    }

    async fn fail<T>(&self) -> Result<T, Error> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        Err(self.error.clone())
    }
}

impl RepoApi for Fails {
    async fn has_contents(&self, _: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.fail().await
    }
    async fn put_contents(&self, _: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.fail().await
    }
    async fn put_change_lists(&self, _: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.fail().await
    }
    async fn read_content(&self, _: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.fail().await
    }
    async fn regions(&self) -> Result<urd_engine::RegionMap, Error> {
        self.fail().await
    }
    async fn set_region(&self, _: &urd_engine::Region) -> Result<urd_engine::Region, Error> {
        self.fail().await
    }
    async fn remove_region(&self, _: &urd_store::RegionId) -> Result<(), Error> {
        self.fail().await
    }
    async fn region_log(
        &self,
        _: Option<&urd_store::RegionId>,
        _: Option<u64>,
        _: usize,
    ) -> Result<urd_engine::RegionLogPage, Error> {
        self.fail().await
    }
    async fn content_infos(&self, _: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.fail().await
    }
    async fn contents_of_git_blobs(&self, _: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.fail().await
    }
    // The calls in a namespace fail as the others, whatever the namespace.
    async fn has_contents_in(&self, _: &Namespace, _: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.fail().await
    }
    async fn put_contents_in(
        &self,
        _: &Namespace,
        _: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        self.fail().await
    }
    async fn put_framed_contents_in(
        &self,
        _: &Namespace,
        _: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        self.fail().await
    }
    async fn read_content_in(&self, _: &Namespace, _: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.fail().await
    }
    async fn content_infos_in(
        &self,
        _: &Namespace,
        _: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.fail().await
    }
    async fn contents_of_git_blobs_in(
        &self,
        _: &Namespace,
        _: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        self.fail().await
    }
    async fn region_access(&self) -> Result<urd_engine::RegionAccess, Error> {
        self.fail().await
    }
    async fn workspace(&self, _: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        self.fail().await
    }
    async fn create_changesets(
        &self,
        _: &WorkspaceName,
        _: Vec<Vec<u8>>,
        _: u64,
    ) -> Result<Created, Error> {
        self.fail().await
    }
    async fn put_changesets(&self, _: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.fail().await
    }
    async fn caller(&self) -> Result<Option<String>, Error> {
        self.fail().await
    }
    async fn make_workspace(
        &self,
        _: &WorkspaceName,
        _: Option<ChangesetId>,
        _: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        self.fail().await
    }
    async fn workspace_info(&self, _: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        self.fail().await
    }
    async fn workspaces(
        &self,
        _: Option<&str>,
        _: Option<&WorkspaceName>,
        _: usize,
    ) -> Result<WorkspacesPage, Error> {
        self.fail().await
    }
    async fn workspace_log(
        &self,
        _: &WorkspaceName,
        _: Option<u64>,
        _: usize,
    ) -> Result<LogPage, Error> {
        self.fail().await
    }
    async fn restore_workspace(
        &self,
        _: &WorkspaceName,
        _: u64,
        _: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.fail().await
    }
    async fn set_workspace_onto(
        &self,
        _: &WorkspaceName,
        _: Option<&RefName>,
        _: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.fail().await
    }
    async fn delete_workspace(&self, _: &WorkspaceName, _: u64) -> Result<(), Error> {
        self.fail().await
    }
    async fn undelete_workspace(&self, _: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        self.fail().await
    }
    async fn set_workspace_expiry(
        &self,
        _: &WorkspaceName,
        _: Option<i64>,
        _: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.fail().await
    }
    async fn reference(&self, _: &RefName) -> Result<Option<Ref>, Error> {
        self.fail().await
    }
    async fn refs(&self, _: Option<&RefName>, _: usize) -> Result<RefsPage, Error> {
        self.fail().await
    }
    async fn make_ref(&self, _: &RefName, _: ChangesetId, _: RefRules) -> Result<Ref, Error> {
        self.fail().await
    }
    async fn move_ref(&self, _: &RefName, _: ChangesetId, _: u64) -> Result<Ref, Error> {
        self.fail().await
    }
    async fn tag(&self, _: &RefName) -> Result<Option<Tag>, Error> {
        self.fail().await
    }
    async fn tags(&self, _: Option<&RefName>, _: usize) -> Result<TagsPage, Error> {
        self.fail().await
    }
    async fn tag_changesets(
        &self,
        _: Option<&RefName>,
        _: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.fail().await
    }
    async fn make_tag(&self, _: &RefName, _: Tag) -> Result<(), Error> {
        self.fail().await
    }
    async fn declare_source(&self, _: &SourceName, _: Hash) -> Result<(), Error> {
        self.fail().await
    }
    async fn declaration(&self, _: &SourceName) -> Result<Option<Hash>, Error> {
        self.fail().await
    }
    async fn map_ids(&self, _: &SourceName, _: Vec<(SourceId, ChangesetId)>) -> Result<(), Error> {
        self.fail().await
    }
    async fn mapped_ids(
        &self,
        _: &SourceName,
        _: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        self.fail().await
    }
    async fn find_mapped_ids(
        &self,
        _: &SourceName,
        _: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.fail().await
    }
    async fn changesets(&self, _: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        self.fail().await
    }
    async fn entry(&self, _: ChangesetId, _: &RepoPath) -> Result<Option<Entry>, Error> {
        self.fail().await
    }
    async fn list_dir(
        &self,
        _: ChangesetId,
        _: Option<&RepoPath>,
        _: Option<&Name>,
        _: usize,
    ) -> Result<Listing, Error> {
        self.fail().await
    }
    async fn root_tree(&self, _: ChangesetId) -> Result<TreeId, Error> {
        self.fail().await
    }
    async fn git_tree(&self, _: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        match &self.no_git_tree {
            Some(why) => Ok(Err(why.clone())),
            None => self.fail().await,
        }
    }
    async fn list_tree(&self, _: TreeId, _: Option<&Name>, _: usize) -> Result<Listing, Error> {
        self.fail().await
    }
    async fn find_changesets(&self, _: &IdPrefix) -> Result<Found, Error> {
        self.fail().await
    }
    async fn history(
        &self,
        _: &[ChangesetId],
        _: &[ChangesetId],
        _: usize,
    ) -> Result<HistoryPage, Error> {
        self.fail().await
    }
    async fn is_ancestor(&self, _: ChangesetId, _: ChangesetId) -> Result<bool, Error> {
        self.fail().await
    }
    async fn merge_bases(&self, _: ChangesetId, _: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        self.fail().await
    }
    async fn first_parent_ancestor(
        &self,
        _: ChangesetId,
        _: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        self.fail().await
    }
    async fn file_changes(
        &self,
        _: ChangesetId,
        _: Option<&RepoPath>,
        _: usize,
    ) -> Result<ChangesPage, Error> {
        self.fail().await
    }
    async fn changed_files(
        &self,
        _: Option<ChangesetId>,
        _: Option<ChangesetId>,
        _: Option<&RepoPath>,
        _: usize,
    ) -> Result<FilesPage, Error> {
        self.fail().await
    }
    async fn land(&self, _: urd_engine::LandRequest) -> Result<urd_engine::Landed, Error> {
        self.fail().await
    }

    async fn commit_files(
        &self,
        _: urd_engine::CommitFiles,
    ) -> Result<urd_engine::Committed, Error> {
        self.fail().await
    }

    async fn revert(&self, _: urd_engine::Revert) -> Result<urd_engine::Applied, Error> {
        self.fail().await
    }

    async fn graft(&self, _: urd_engine::Graft) -> Result<urd_engine::Applied, Error> {
        self.fail().await
    }
}
