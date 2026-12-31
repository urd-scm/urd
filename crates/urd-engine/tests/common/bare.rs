//! A door to a repository that passes on every call an implementation must make, and makes
//! none of the others: the forms of the content calls that take a namespace, and the calls
//! of regions, are those the trait gives by default, of an implementation that keeps no
//! regions.

use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    LogPage, NoGitTree, Oid, Ref, RefName, RefRules, RefsPage, RepoApi, SourceId, SourceIdPrefix,
    SourceName, Tag, TagChangesetsPage, TagsPage, Workspace, WorkspaceInfo, WorkspaceName,
    WorkspacesPage,
};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

/// A door to the repository of its engine with only the calls an implementation must make.
pub struct Bare<'a, A>(pub &'a A);

impl<A: RepoApi> RepoApi for Bare<'_, A> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.0.has_contents(ids).await
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.0.put_contents(contents).await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.0.put_change_lists(nodes).await
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.0.read_content(id).await
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.0.content_infos(ids).await
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.0.contents_of_git_blobs(blobs).await
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        self.0.workspace(name).await
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        self.0
            .create_changesets(workspace, changesets, expected)
            .await
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.0.put_changesets(changesets).await
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        self.0.caller().await
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        self.0.make_workspace(name, base, onto).await
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        self.0.workspace_info(name).await
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        self.0.workspaces(owner, after, limit).await
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        self.0.workspace_log(name, before, limit).await
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.0.restore_workspace(name, version, expected).await
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.0.set_workspace_onto(name, onto, expected).await
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        self.0.delete_workspace(name, expected).await
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        self.0.undelete_workspace(name).await
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.0.set_workspace_expiry(name, expires, expected).await
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        self.0.reference(name).await
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        self.0.refs(after, limit).await
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        self.0.make_ref(name, head, rules).await
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        self.0.move_ref(name, to, expected).await
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.0.tag(name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.0.tags(after, limit).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.0.tag_changesets(after, limit).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.0.make_tag(name, tag).await
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        self.0.declare_source(source, config).await
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        self.0.declaration(source).await
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        self.0.map_ids(source, entries).await
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        self.0.mapped_ids(source, ids).await
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.0.find_mapped_ids(source, prefix).await
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        self.0.changesets(ids).await
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        self.0.entry(at, path).await
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.0.list_dir(at, dir, after, limit).await
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        self.0.root_tree(at).await
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        self.0.git_tree(at).await
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.0.list_tree(tree, after, limit).await
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        self.0.find_changesets(prefix).await
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.0.history(include, exclude, limit).await
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        self.0.is_ancestor(ancestor, of).await
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        self.0.merge_bases(a, b).await
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        self.0.first_parent_ancestor(of, n).await
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        self.0.file_changes(of, after, limit).await
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        self.0.changed_files(from, to, after, limit).await
    }

    async fn commit_files(
        &self,
        call: urd_engine::CommitFiles,
    ) -> Result<urd_engine::Committed, Error> {
        self.0.commit_files(call).await
    }

    async fn revert(&self, call: urd_engine::Revert) -> Result<urd_engine::Applied, Error> {
        self.0.revert(call).await
    }

    async fn graft(&self, call: urd_engine::Graft) -> Result<urd_engine::Applied, Error> {
        self.0.graft(call).await
    }
}
