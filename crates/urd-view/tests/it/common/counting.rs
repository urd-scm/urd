//! A door to a repository that counts the calls that read history and lists of changes, and
//! can give pages of changes smaller than asked, as a server may.

use std::sync::Mutex;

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

/// The calls through a [`Counting`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Calls {
    /// The limit of each page of history asked, in order.
    pub history: Vec<usize>,
    /// The pages of the changes of a changeset asked.
    pub file_changes: u64,
    /// The pages of the files that differ asked.
    pub changed_files: u64,
}

/// A door to `inner` that counts calls; pages of changes hold at most `page` changes.
pub struct Counting<'a, A> {
    pub inner: &'a A,
    pub page: usize,
    calls: Mutex<Calls>,
}

impl<'a, A: RepoApi> Counting<'a, A> {
    pub fn new(inner: &'a A) -> Self {
        Self::with_pages(inner, usize::MAX)
    }

    /// A door whose pages of changes hold at most `page` changes.
    pub fn with_pages(inner: &'a A, page: usize) -> Self {
        Self {
            inner,
            page,
            calls: Mutex::default(),
        }
    }

    /// The calls so far, which start again from none.
    pub fn take(&self) -> Calls {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl<A: RepoApi> RepoApi for Counting<'_, A> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.inner.has_contents(ids).await
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.inner.put_contents(contents).await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.inner.put_change_lists(nodes).await
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.inner.read_content(id).await
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.inner.content_infos(ids).await
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.inner.contents_of_git_blobs(blobs).await
    }

    // The calls in a namespace: those of the public one as the calls above, those of a
    // region passed on.

    async fn has_contents_in(
        &self,
        ns: &urd_store::Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<bool>, Error> {
        if ns.is_public() {
            return self.has_contents(ids).await;
        }
        self.inner.has_contents_in(ns, ids).await
    }

    async fn put_contents_in(
        &self,
        ns: &urd_store::Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        if ns.is_public() {
            return self.put_contents(contents).await;
        }
        self.inner.put_contents_in(ns, contents).await
    }

    async fn put_framed_contents_in(
        &self,
        ns: &urd_store::Namespace,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        if ns.is_public() {
            return self.put_framed_contents(contents).await;
        }
        self.inner.put_framed_contents_in(ns, contents).await
    }

    async fn read_content_in(
        &self,
        ns: &urd_store::Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        if ns.is_public() {
            return self.read_content(id).await;
        }
        self.inner.read_content_in(ns, id).await
    }

    async fn content_infos_in(
        &self,
        ns: &urd_store::Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        if ns.is_public() {
            return self.content_infos(ids).await;
        }
        self.inner.content_infos_in(ns, ids).await
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &urd_store::Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        if ns.is_public() {
            return self.contents_of_git_blobs(blobs).await;
        }
        self.inner.contents_of_git_blobs_in(ns, blobs).await
    }

    async fn region_access(&self) -> Result<urd_engine::RegionAccess, Error> {
        self.inner.region_access().await
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        self.inner.workspace(name).await
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        self.inner
            .create_changesets(workspace, changesets, expected)
            .await
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.inner.put_changesets(changesets).await
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        self.inner.caller().await
    }

    async fn regions(&self) -> Result<urd_engine::RegionMap, Error> {
        self.inner.regions().await
    }

    async fn region(&self, id: &urd_store::RegionId) -> Result<Option<urd_engine::Region>, Error> {
        self.inner.region(id).await
    }

    async fn set_region(&self, region: &urd_engine::Region) -> Result<urd_engine::Region, Error> {
        self.inner.set_region(region).await
    }

    async fn remove_region(&self, id: &urd_store::RegionId) -> Result<(), Error> {
        self.inner.remove_region(id).await
    }

    async fn region_log(
        &self,
        region: Option<&urd_store::RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::RegionLogPage, Error> {
        self.inner.region_log(region, after, limit).await
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner.make_workspace(name, base, onto).await
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        self.inner.workspace_info(name).await
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        self.inner.workspaces(owner, after, limit).await
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        self.inner.workspace_log(name, before, limit).await
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner.restore_workspace(name, version, expected).await
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner.set_workspace_onto(name, onto, expected).await
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        self.inner.delete_workspace(name, expected).await
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        self.inner.undelete_workspace(name).await
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner
            .set_workspace_expiry(name, expires, expected)
            .await
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        self.inner.reference(name).await
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        self.inner.refs(after, limit).await
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        self.inner.make_ref(name, head, rules).await
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        self.inner.move_ref(name, to, expected).await
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.inner.tag(name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.inner.tags(after, limit).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.inner.tag_changesets(after, limit).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.inner.make_tag(name, tag).await
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        self.inner.declare_source(source, config).await
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        self.inner.declaration(source).await
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        self.inner.map_ids(source, entries).await
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        self.inner.mapped_ids(source, ids).await
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.inner.find_mapped_ids(source, prefix).await
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        self.inner.changesets(ids).await
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        self.inner.entry(at, path).await
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.inner.list_dir(at, dir, after, limit).await
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        self.inner.root_tree(at).await
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        self.inner.git_tree(at).await
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.inner.list_tree(tree, after, limit).await
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        self.inner.find_changesets(prefix).await
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.calls.lock().unwrap().history.push(limit);
        self.inner.history(include, exclude, limit).await
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        self.inner.is_ancestor(ancestor, of).await
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        self.inner.merge_bases(a, b).await
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        self.inner.first_parent_ancestor(of, n).await
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        self.calls.lock().unwrap().file_changes += 1;
        self.inner
            .file_changes(of, after, limit.min(self.page))
            .await
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        self.calls.lock().unwrap().changed_files += 1;
        self.inner.changed_files(from, to, after, limit).await
    }

    async fn land(&self, request: urd_engine::LandRequest) -> Result<urd_engine::Landed, Error> {
        self.inner.land(request).await
    }

    async fn commit_files(
        &self,
        call: urd_engine::CommitFiles,
    ) -> Result<urd_engine::Committed, Error> {
        self.inner.commit_files(call).await
    }

    async fn revert(&self, call: urd_engine::Revert) -> Result<urd_engine::Applied, Error> {
        self.inner.revert(call).await
    }

    async fn graft(&self, call: urd_engine::Graft) -> Result<urd_engine::Applied, Error> {
        self.inner.graft(call).await
    }
}
