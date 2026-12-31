//! A repository of Urd seen through a probe: each call goes through as it is, and the
//! probe notes the changesets put, the writes of the map and the references made, and may
//! hold a call forever once it answered, at a point a test chose, so that a power cut lands
//! right there. The calls an import makes run with their names in [`CALL`], so that a
//! world that counts its blocking works can tell which call made each.

use std::future::{Future, pending};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

tokio::task_local! {
    /// The name of the call of the repository being run through a probe: set only while
    /// the call's future is polled, so what the call spawns runs without it.
    pub static CALL: &'static str;
}

/// `call`, polled with its name `name` in [`CALL`].
async fn named<T>(name: &'static str, call: impl Future<Output = T>) -> T {
    CALL.scope(name, call).await
}

/// Where a probe holds a call forever, once it answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// After the `n`-th write of the map, counted from 1: between a batch's map and its
    /// barrier.
    AfterMap(usize),
    /// After the `n`-th ref or tag made or moved, counted from 1.
    AfterRef(usize),
}

/// What a probe saw.
#[derive(Debug, Default)]
pub struct Seen {
    /// Every changeset put, in order.
    pub puts: Vec<ChangesetId>,
    /// The writes of the map answered.
    pub maps: usize,
    /// The refs and tags made or moved.
    pub refs: usize,
    /// Where to hold.
    pub hold: Option<Hold>,
    /// Whether a call is held.
    pub held: bool,
}

/// A repository seen through a probe.
#[derive(Clone)]
pub struct Probe<A> {
    pub inner: A,
    pub seen: Arc<Mutex<Seen>>,
    /// Called with the number of changesets put so far, after each put.
    pub on_put: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

impl<A> Probe<A> {
    pub fn new(inner: A, seen: Arc<Mutex<Seen>>) -> Self {
        Self {
            inner,
            seen,
            on_put: None,
        }
    }

    pub fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds forever if `point` is where to hold.
    async fn hold_at(&self, point: Hold) {
        let hold = {
            let mut seen = self.seen();
            let hold = seen.hold == Some(point);
            if hold {
                seen.held = true;
            }
            hold
        };
        if hold {
            pending::<()>().await;
        }
    }

    async fn made_ref(&self) {
        let n = {
            let mut seen = self.seen();
            seen.refs += 1;
            seen.refs
        };
        self.hold_at(Hold::AfterRef(n)).await;
    }
}

impl<A: RepoApi> RepoApi for Probe<A> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.inner.has_contents(ids).await
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        named("put_contents", self.inner.put_contents(contents)).await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        named("put_change_lists", self.inner.put_change_lists(nodes)).await
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.inner.read_content(id).await
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        named("content_infos", self.inner.content_infos(ids)).await
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        named(
            "contents_of_git_blobs",
            self.inner.contents_of_git_blobs(blobs),
        )
        .await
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
        let put = named("put_changesets", self.inner.put_changesets(changesets)).await?;
        let count = {
            let mut seen = self.seen();
            seen.puts.extend(&put);
            seen.puts.len()
        };
        if let Some(on_put) = &self.on_put {
            on_put(count);
        }
        Ok(put)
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
        let made = self.inner.make_ref(name, head, rules).await?;
        self.made_ref().await;
        Ok(made)
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        let moved = self.inner.move_ref(name, to, expected).await?;
        self.made_ref().await;
        Ok(moved)
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.inner.tag(name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.inner.tags(after, limit).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.inner.make_tag(name, tag).await?;
        self.made_ref().await;
        Ok(())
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
        named("map_ids", self.inner.map_ids(source, entries)).await?;
        let n = {
            let mut seen = self.seen();
            seen.maps += 1;
            seen.maps
        };
        self.hold_at(Hold::AfterMap(n)).await;
        Ok(())
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        named("mapped_ids", self.inner.mapped_ids(source, ids)).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.inner.tag_changesets(after, limit).await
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
        named("git_tree", self.inner.git_tree(at)).await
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
        self.inner.file_changes(of, after, limit).await
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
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
