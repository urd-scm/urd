//! A door to the engine that counts the calls through it, and can play tricks on a commit:
//! another commit that wins the race, contents that never reach the engine, a store that
//! fails; and on a move of a ref, another move that wins the race.

use std::io;
use std::sync::{Arc, Mutex};

use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, Failure, FilesPage, Found, FoundMapped, HistoryPage,
    Listing, LogPage, NoGitTree, Oid, Ref, RefName, RefRules, RefsPage, RepoApi, SourceId,
    SourceIdPrefix, SourceName, Tag, TagChangesetsPage, TagsPage, Workspace, WorkspaceInfo,
    WorkspaceName, WorkspacesPage,
};
use urd_meta::MetaError;
use urd_types::Hash;
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

/// What a [`Spy`] does besides passing the calls on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trick {
    /// Nothing.
    None,
    /// Once the status is taken, at the first question about contents, another command
    /// moves the default workspace: an empty changeset on its head.
    Race,
    /// Contents put are answered with their ids, and dropped.
    Drop,
    /// A listing, by path or by id, and a page of refs or of tags, gives at most two
    /// entries.
    SmallPages,
    /// Contents put fail as a store under the engine fails: its disk refused.
    StoreFails,
    /// A move of a ref meets another that wins the race: a move past it, to a child of the
    /// changeset it moves to, made first.
    RefRace,
}

/// The calls through a [`Spy`], by method.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Calls {
    pub has_contents: u64,
    /// The ids asked about, all calls together.
    pub asked: u64,
    pub put_contents: u64,
    /// The contents put, all calls together.
    pub put: u64,
    /// The most contents put in one call.
    pub largest_put: u64,
    /// The most bytes of contents put in one call.
    pub largest_put_bytes: u64,
    pub put_change_lists: u64,
    /// The nodes put, all calls together.
    pub nodes: u64,
    pub read_content: u64,
    pub workspace: u64,
    pub create_changesets: u64,
    pub changesets: u64,
    pub entry: u64,
    pub list_dir: u64,
    pub list_tree: u64,
    pub root_tree: u64,
    pub find_changesets: u64,
    pub history: u64,
    /// The largest limit a page of history was asked with.
    pub largest_history: u64,
    pub first_parent_ancestor: u64,
    pub changed_files: u64,
    /// The largest limit a page of the files that differ was asked with.
    pub largest_changed_files: u64,
    pub reference: u64,
    pub refs: u64,
    pub tag: u64,
    pub tags: u64,
    pub tag_changesets: u64,
    pub declaration: u64,
    pub find_mapped_ids: u64,
}

/// What a [`Spy`] calls with the name of each call that a commit or a status makes, before
/// passing it on: a mark in the trace, say.
pub type Marks<'a> = Box<dyn Fn(&str) + Send + Sync + 'a>;

/// A door to `inner` that counts the calls, and plays `trick`.
pub struct Spy<'a, A> {
    pub inner: &'a A,
    pub trick: Trick,
    pub calls: Mutex<Calls>,
    pub marks: Option<Marks<'a>>,
}

impl<'a, A: RepoApi> Spy<'a, A> {
    pub fn new(inner: &'a A, trick: Trick) -> Self {
        Self {
            inner,
            trick,
            calls: Mutex::default(),
            marks: None,
        }
    }

    /// A door to `inner` that plays no trick, and calls `marks` with the name of each call
    /// that a commit or a status makes.
    pub fn marking(inner: &'a A, marks: Marks<'a>) -> Self {
        Self {
            marks: Some(marks),
            ..Self::new(inner, Trick::None)
        }
    }

    fn mark(&self, call: &str) {
        if let Some(marks) = &self.marks {
            marks(call);
        }
    }

    /// The calls so far.
    pub fn calls(&self) -> Calls {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, what: impl FnOnce(&mut Calls)) {
        what(&mut self.calls.lock().unwrap());
    }

    /// The limit of a page asked with `limit`, as the trick cuts it.
    fn page(&self, limit: usize) -> usize {
        if self.trick == Trick::SmallPages {
            limit.min(2)
        } else {
            limit
        }
    }

    /// Moves the workspace `name` to an empty changeset on its head.
    async fn race(&self, name: &WorkspaceName) -> ChangesetId {
        let now = self.inner.workspace(name).await.unwrap();
        let mut racer = Changeset::new(
            Person {
                name: "Charles Babbage".to_owned(),
                email: "charles@example.com".to_owned(),
            },
            Timestamp {
                millis: 0,
                offset_minutes: 0,
            },
        );
        "first".clone_into(&mut racer.message);
        racer.parents = now.and_then(|now| now.head).into_iter().collect();
        let created = self
            .inner
            .create_changesets(
                name,
                vec![racer.to_bytes()],
                now.map_or(0, |now| now.version),
            )
            .await
            .unwrap();
        created.head
    }
}

impl<A: RepoApi> RepoApi for Spy<'_, A> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.mark("has_contents");
        self.count(|calls| {
            calls.has_contents += 1;
            calls.asked += ids.len() as u64;
        });
        if self.trick == Trick::Race && self.calls().has_contents == 1 {
            self.race(&WorkspaceName::default_workspace()).await;
        }
        self.inner.has_contents(ids).await
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.mark("put_contents");
        self.count(|calls| {
            calls.put_contents += 1;
            calls.put += contents.len() as u64;
            calls.largest_put = calls.largest_put.max(contents.len() as u64);
            let bytes = contents.iter().map(|bytes| bytes.len() as u64).sum();
            calls.largest_put_bytes = calls.largest_put_bytes.max(bytes);
        });
        match self.trick {
            Trick::Drop => return Ok(contents.iter().map(|bytes| ContentId::of(bytes)).collect()),
            Trick::StoreFails => {
                let refused = io::Error::new(io::ErrorKind::PermissionDenied, "the disk refused");
                return Err(Error::Failed(Failure::Meta(MetaError::Io(Arc::new(
                    refused,
                )))));
            }
            _ => {}
        }
        self.inner.put_contents(contents).await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.mark("put_change_lists");
        self.count(|calls| {
            calls.put_change_lists += 1;
            calls.nodes += nodes.len() as u64;
        });
        self.inner.put_change_lists(nodes).await
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.count(|calls| calls.read_content += 1);
        self.inner.read_content(id).await
    }

    // What is known of contents without reading them, which no command asks yet: passed on,
    // not counted.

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
        self.count(|calls| {
            calls.has_contents += 1;
            calls.asked += ids.len() as u64;
        });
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
        self.count(|calls| {
            calls.put_contents += 1;
            calls.put += contents.len() as u64;
        });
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
        self.count(|calls| {
            calls.put_contents += 1;
            calls.put += contents.len() as u64;
        });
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
        self.count(|calls| calls.read_content += 1);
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
        self.mark("workspace");
        self.count(|calls| calls.workspace += 1);
        self.inner.workspace(name).await
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        self.mark("create_changesets");
        self.count(|calls| calls.create_changesets += 1);
        self.inner
            .create_changesets(workspace, changesets, expected)
            .await
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        self.count(|calls| calls.changesets += 1);
        self.inner.changesets(ids).await
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        self.count(|calls| calls.entry += 1);
        self.inner.entry(at, path).await
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.mark("list_dir");
        self.count(|calls| calls.list_dir += 1);
        let limit = if self.trick == Trick::SmallPages {
            limit.min(2)
        } else {
            limit
        };
        self.inner.list_dir(at, dir, after, limit).await
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        self.mark("root_tree");
        self.count(|calls| calls.root_tree += 1);
        self.inner.root_tree(at).await
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        self.mark("git_tree");
        self.inner.git_tree(at).await
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.mark("list_tree");
        self.count(|calls| calls.list_tree += 1);
        let limit = if self.trick == Trick::SmallPages {
            limit.min(2)
        } else {
            limit
        };
        self.inner.list_tree(tree, after, limit).await
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        self.count(|calls| calls.find_changesets += 1);
        self.inner.find_changesets(prefix).await
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.count(|calls| {
            calls.history += 1;
            calls.largest_history = calls.largest_history.max(limit as u64);
        });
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
        self.count(|calls| calls.first_parent_ancestor += 1);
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
        self.count(|calls| {
            calls.changed_files += 1;
            calls.largest_changed_files = calls.largest_changed_files.max(limit as u64);
        });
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
        self.count(|calls| calls.reference += 1);
        self.inner.reference(name).await
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        self.count(|calls| calls.refs += 1);
        self.inner.refs(after, self.page(limit)).await
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.count(|calls| calls.tag += 1);
        self.inner.tag(name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.count(|calls| calls.tags += 1);
        self.inner.tags(after, self.page(limit)).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.count(|calls| calls.tag_changesets += 1);
        self.inner.tag_changesets(after, self.page(limit)).await
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        self.count(|calls| calls.declaration += 1);
        self.inner.declaration(source).await
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.count(|calls| calls.find_mapped_ids += 1);
        self.inner.find_mapped_ids(source, prefix).await
    }

    // What an import writes and reads, which no command asks yet: passed on, not counted.

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.inner.put_changesets(changesets).await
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
        if self.trick == Trick::RefRace {
            let mut racer = Changeset::new(
                Person {
                    name: "Charles Babbage".to_owned(),
                    email: "charles@example.com".to_owned(),
                },
                Timestamp {
                    millis: 0,
                    offset_minutes: 0,
                },
            );
            "past it".clone_into(&mut racer.message);
            racer.parents = vec![to];
            let ids = self
                .inner
                .put_changesets(vec![racer.to_bytes()])
                .await
                .unwrap();
            self.inner.move_ref(name, ids[0], expected).await.unwrap();
        }
        self.inner.move_ref(name, to, expected).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.inner.make_tag(name, tag).await
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        self.inner.declare_source(source, config).await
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
}
