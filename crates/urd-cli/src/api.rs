//! The interface a command reads and writes the repository through: the engine over the
//! local store, or the client of the repository's server ([`Remote`](crate::remote::Remote)).
//! A command is written once against [`RepoApi`], and runs on either.
//!
//! In a command, the workspace `default` is the one the working copy follows: a status, a
//! commit and the revision `@` read and move it. Of a local repository, it is the workspace
//! the checkout names ([`crate::checkout::followed`]); of a remote one, the checkout itself.
//! The calls that name workspaces to list or show them, as `urd ws` does, take each name
//! as it is.

use urd_engine::{Applied, CommitFiles, Graft, Revert};
use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    LogPage, NoGitTree, Oid, Ref, RefName, RefRules, RefsPage, Region, RegionAccess, RegionLogPage,
    RegionMap, RepoApi, SourceId, SourceIdPrefix, SourceName, Tag, TagChangesetsPage, TagsPage,
    Workspace, WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_store::{Namespace, RegionId};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

/// The repository of a command: `L`, the engine over the local store, or `R`, the client of
/// its server. Each call goes to the one it is. The calls of a server are boxed: a call of
/// a local repository costs what it cost before, and the futures of the commands stay
/// small enough for the stack of a thread.
#[derive(Clone, Debug)]
pub enum Api<L, R> {
    /// A local repository, and the workspace its working copy follows: the one a command
    /// reads and moves as `default`.
    Local(L, WorkspaceName),
    /// A repository on a server.
    Remote(R),
}

impl<L, R> Api<L, R> {
    /// The workspace that `name` is in a call of a local repository: the one the working
    /// copy follows for `default`, `name` itself otherwise.
    fn local_name<'a>(name: &'a WorkspaceName, followed: &'a WorkspaceName) -> &'a WorkspaceName {
        if name.as_str() == WorkspaceName::DEFAULT {
            followed
        } else {
            name
        }
    }
}

impl<L: RepoApi, R: RepoApi> RepoApi for Api<L, R> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        match self {
            Self::Local(api, _) => api.has_contents(ids).await,
            Self::Remote(api) => Box::pin(api.has_contents(ids)).await,
        }
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        match self {
            Self::Local(api, _) => api.has_contents_in(ns, ids).await,
            Self::Remote(api) => Box::pin(api.has_contents_in(ns, ids)).await,
        }
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api, _) => api.put_contents(contents).await,
            Self::Remote(api) => Box::pin(api.put_contents(contents)).await,
        }
    }

    async fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api, _) => api.put_contents_in(ns, contents).await,
            Self::Remote(api) => Box::pin(api.put_contents_in(ns, contents)).await,
        }
    }

    async fn put_framed_contents(
        &self,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api, _) => api.put_framed_contents(contents).await,
            Self::Remote(api) => Box::pin(api.put_framed_contents(contents)).await,
        }
    }

    async fn put_framed_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api, _) => api.put_framed_contents_in(ns, contents).await,
            Self::Remote(api) => Box::pin(api.put_framed_contents_in(ns, contents)).await,
        }
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        match self {
            Self::Local(api, _) => api.put_change_lists(nodes).await,
            Self::Remote(api) => Box::pin(api.put_change_lists(nodes)).await,
        }
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        match self {
            Self::Local(api, _) => api.read_content(id).await,
            Self::Remote(api) => Box::pin(api.read_content(id)).await,
        }
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        match self {
            Self::Local(api, _) => api.read_content_in(ns, id).await,
            Self::Remote(api) => Box::pin(api.read_content_in(ns, id)).await,
        }
    }

    async fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> Result<Option<urd_types::conflict::Conflict>, Error> {
        match self {
            Self::Local(api, _) => api.read_conflict_in(ns, id).await,
            Self::Remote(api) => Box::pin(api.read_conflict_in(ns, id)).await,
        }
    }

    async fn conflicts(&self, at: ChangesetId) -> Result<Vec<urd_engine::ConflictAt>, Error> {
        match self {
            Self::Local(api, _) => api.conflicts(at).await,
            Self::Remote(api) => Box::pin(api.conflicts(at)).await,
        }
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        match self {
            Self::Local(api, _) => api.content_infos(ids).await,
            Self::Remote(api) => Box::pin(api.content_infos(ids)).await,
        }
    }

    async fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        match self {
            Self::Local(api, _) => api.content_infos_in(ns, ids).await,
            Self::Remote(api) => Box::pin(api.content_infos_in(ns, ids)).await,
        }
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        match self {
            Self::Local(api, _) => api.contents_of_git_blobs(blobs).await,
            Self::Remote(api) => Box::pin(api.contents_of_git_blobs(blobs)).await,
        }
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        match self {
            Self::Local(api, _) => api.contents_of_git_blobs_in(ns, blobs).await,
            Self::Remote(api) => Box::pin(api.contents_of_git_blobs_in(ns, blobs)).await,
        }
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        match self {
            Self::Local(api, followed) => api.workspace(Self::local_name(name, followed)).await,
            Self::Remote(api) => Box::pin(api.workspace(name)).await,
        }
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        match self {
            Self::Local(api, followed) => {
                api.create_changesets(Self::local_name(workspace, followed), changesets, expected)
                    .await
            }
            Self::Remote(api) => {
                Box::pin(api.create_changesets(workspace, changesets, expected)).await
            }
        }
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        match self {
            Self::Local(api, _) => api.put_changesets(changesets).await,
            Self::Remote(api) => Box::pin(api.put_changesets(changesets)).await,
        }
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        match self {
            Self::Local(api, _) => api.caller().await,
            Self::Remote(api) => Box::pin(api.caller()).await,
        }
    }

    async fn regions(&self) -> Result<RegionMap, Error> {
        match self {
            Self::Local(api, _) => api.regions().await,
            Self::Remote(api) => Box::pin(api.regions()).await,
        }
    }

    async fn region(&self, id: &RegionId) -> Result<Option<Region>, Error> {
        match self {
            Self::Local(api, _) => api.region(id).await,
            Self::Remote(api) => Box::pin(api.region(id)).await,
        }
    }

    async fn region_access(&self) -> Result<RegionAccess, Error> {
        match self {
            Self::Local(api, _) => api.region_access().await,
            Self::Remote(api) => Box::pin(api.region_access()).await,
        }
    }

    async fn set_region(&self, region: &Region) -> Result<Region, Error> {
        match self {
            Self::Local(api, _) => api.set_region(region).await,
            Self::Remote(api) => Box::pin(api.set_region(region)).await,
        }
    }

    async fn remove_region(&self, id: &RegionId) -> Result<(), Error> {
        match self {
            Self::Local(api, _) => api.remove_region(id).await,
            Self::Remote(api) => Box::pin(api.remove_region(id)).await,
        }
    }

    async fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        match self {
            Self::Local(api, _) => api.region_log(region, after, limit).await,
            Self::Remote(api) => Box::pin(api.region_log(region, after, limit)).await,
        }
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        match self {
            Self::Local(api, _) => api.make_workspace(name, base, onto).await,
            Self::Remote(api) => Box::pin(api.make_workspace(name, base, onto)).await,
        }
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        match self {
            Self::Local(api, _) => api.workspace_info(name).await,
            Self::Remote(api) => Box::pin(api.workspace_info(name)).await,
        }
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        match self {
            Self::Local(api, _) => api.workspaces(owner, after, limit).await,
            Self::Remote(api) => Box::pin(api.workspaces(owner, after, limit)).await,
        }
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        match self {
            Self::Local(api, _) => api.workspace_log(name, before, limit).await,
            Self::Remote(api) => Box::pin(api.workspace_log(name, before, limit)).await,
        }
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        match self {
            Self::Local(api, _) => api.restore_workspace(name, version, expected).await,
            Self::Remote(api) => Box::pin(api.restore_workspace(name, version, expected)).await,
        }
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        match self {
            Self::Local(api, _) => api.set_workspace_onto(name, onto, expected).await,
            Self::Remote(api) => Box::pin(api.set_workspace_onto(name, onto, expected)).await,
        }
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        match self {
            Self::Local(api, _) => api.delete_workspace(name, expected).await,
            Self::Remote(api) => Box::pin(api.delete_workspace(name, expected)).await,
        }
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        match self {
            Self::Local(api, _) => api.undelete_workspace(name).await,
            Self::Remote(api) => Box::pin(api.undelete_workspace(name)).await,
        }
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        match self {
            Self::Local(api, _) => api.set_workspace_expiry(name, expires, expected).await,
            Self::Remote(api) => Box::pin(api.set_workspace_expiry(name, expires, expected)).await,
        }
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        match self {
            Self::Local(api, _) => api.reference(name).await,
            Self::Remote(api) => Box::pin(api.reference(name)).await,
        }
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        match self {
            Self::Local(api, _) => api.refs(after, limit).await,
            Self::Remote(api) => Box::pin(api.refs(after, limit)).await,
        }
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        match self {
            Self::Local(api, _) => api.make_ref(name, head, rules).await,
            Self::Remote(api) => Box::pin(api.make_ref(name, head, rules)).await,
        }
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        match self {
            Self::Local(api, _) => api.move_ref(name, to, expected).await,
            Self::Remote(api) => Box::pin(api.move_ref(name, to, expected)).await,
        }
    }

    async fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> Result<Ref, Error> {
        match self {
            Self::Local(api, _) => api.set_ref_rules(name, rules, expected).await,
            Self::Remote(api) => Box::pin(api.set_ref_rules(name, rules, expected)).await,
        }
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        match self {
            Self::Local(api, _) => api.tag(name).await,
            Self::Remote(api) => Box::pin(api.tag(name)).await,
        }
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        match self {
            Self::Local(api, _) => api.tags(after, limit).await,
            Self::Remote(api) => Box::pin(api.tags(after, limit)).await,
        }
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        match self {
            Self::Local(api, _) => api.tag_changesets(after, limit).await,
            Self::Remote(api) => Box::pin(api.tag_changesets(after, limit)).await,
        }
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        match self {
            Self::Local(api, _) => api.make_tag(name, tag).await,
            Self::Remote(api) => Box::pin(api.make_tag(name, tag)).await,
        }
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        match self {
            Self::Local(api, _) => api.declare_source(source, config).await,
            Self::Remote(api) => Box::pin(api.declare_source(source, config)).await,
        }
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        match self {
            Self::Local(api, _) => api.declaration(source).await,
            Self::Remote(api) => Box::pin(api.declaration(source)).await,
        }
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        match self {
            Self::Local(api, _) => api.map_ids(source, entries).await,
            Self::Remote(api) => Box::pin(api.map_ids(source, entries)).await,
        }
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        match self {
            Self::Local(api, _) => api.mapped_ids(source, ids).await,
            Self::Remote(api) => Box::pin(api.mapped_ids(source, ids)).await,
        }
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        match self {
            Self::Local(api, _) => api.find_mapped_ids(source, prefix).await,
            Self::Remote(api) => Box::pin(api.find_mapped_ids(source, prefix)).await,
        }
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        match self {
            Self::Local(api, _) => api.changesets(ids).await,
            Self::Remote(api) => Box::pin(api.changesets(ids)).await,
        }
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        match self {
            Self::Local(api, _) => api.entry(at, path).await,
            Self::Remote(api) => Box::pin(api.entry(at, path)).await,
        }
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        match self {
            Self::Local(api, _) => api.list_dir(at, dir, after, limit).await,
            Self::Remote(api) => Box::pin(api.list_dir(at, dir, after, limit)).await,
        }
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        match self {
            Self::Local(api, _) => api.root_tree(at).await,
            Self::Remote(api) => Box::pin(api.root_tree(at)).await,
        }
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        match self {
            Self::Local(api, _) => api.git_tree(at).await,
            Self::Remote(api) => Box::pin(api.git_tree(at)).await,
        }
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        match self {
            Self::Local(api, _) => api.list_tree(tree, after, limit).await,
            Self::Remote(api) => Box::pin(api.list_tree(tree, after, limit)).await,
        }
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        match self {
            Self::Local(api, _) => api.find_changesets(prefix).await,
            Self::Remote(api) => Box::pin(api.find_changesets(prefix)).await,
        }
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        match self {
            Self::Local(api, _) => api.history(include, exclude, limit).await,
            Self::Remote(api) => Box::pin(api.history(include, exclude, limit)).await,
        }
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        match self {
            Self::Local(api, _) => api.is_ancestor(ancestor, of).await,
            Self::Remote(api) => Box::pin(api.is_ancestor(ancestor, of)).await,
        }
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        match self {
            Self::Local(api, _) => api.merge_bases(a, b).await,
            Self::Remote(api) => Box::pin(api.merge_bases(a, b)).await,
        }
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        match self {
            Self::Local(api, _) => api.first_parent_ancestor(of, n).await,
            Self::Remote(api) => Box::pin(api.first_parent_ancestor(of, n)).await,
        }
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        match self {
            Self::Local(api, _) => api.file_changes(of, after, limit).await,
            Self::Remote(api) => Box::pin(api.file_changes(of, after, limit)).await,
        }
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        match self {
            Self::Local(api, _) => api.changed_files(from, to, after, limit).await,
            Self::Remote(api) => Box::pin(api.changed_files(from, to, after, limit)).await,
        }
    }

    async fn attest(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        match self {
            Self::Local(api, _) => api.attest(of, about, kind, note, expires, agent).await,
            Self::Remote(api) => Box::pin(api.attest(of, about, kind, note, expires, agent)).await,
        }
    }

    async fn attestations(&self, of: ChangesetId) -> Result<urd_engine::Attestations, Error> {
        match self {
            Self::Local(api, _) => api.attestations(of).await,
            Self::Remote(api) => Box::pin(api.attestations(of)).await,
        }
    }

    async fn attest_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        match self {
            Self::Local(api, _) => api.attest_tree(tree, kind, note, expires, agent).await,
            Self::Remote(api) => Box::pin(api.attest_tree(tree, kind, note, expires, agent)).await,
        }
    }

    async fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        match self {
            Self::Local(api, _) => api.revoke_tree(tree, kind, by, agent).await,
            Self::Remote(api) => Box::pin(api.revoke_tree(tree, kind, by, agent)).await,
        }
    }

    async fn revoke(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        match self {
            Self::Local(api, _) => api.revoke(of, about, kind, by, agent).await,
            Self::Remote(api) => Box::pin(api.revoke(of, about, kind, by, agent)).await,
        }
    }

    async fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttestationLogPage, Error> {
        match self {
            Self::Local(api, _) => api.attestation_log(after, limit).await,
            Self::Remote(api) => Box::pin(api.attestation_log(after, limit)).await,
        }
    }

    async fn land(&self, request: urd_engine::LandRequest) -> Result<urd_engine::Landed, Error> {
        match self {
            Self::Local(api, _) => api.land(request).await,
            Self::Remote(api) => Box::pin(api.land(request)).await,
        }
    }

    async fn commit_files(&self, mut call: CommitFiles) -> Result<urd_engine::Committed, Error> {
        match self {
            Self::Local(api, followed) => {
                call.workspace = Self::local_name(&call.workspace, followed).clone();
                Box::pin(api.commit_files(call)).await
            }
            Self::Remote(api) => Box::pin(api.commit_files(call)).await,
        }
    }

    async fn revert(&self, mut call: Revert) -> Result<Applied, Error> {
        match self {
            Self::Local(api, followed) => {
                call.workspace = Self::local_name(&call.workspace, followed).clone();
                Box::pin(api.revert(call)).await
            }
            Self::Remote(api) => Box::pin(api.revert(call)).await,
        }
    }

    async fn graft(&self, mut call: Graft) -> Result<Applied, Error> {
        match self {
            Self::Local(api, followed) => {
                call.workspace = Self::local_name(&call.workspace, followed).clone();
                Box::pin(api.graft(call)).await
            }
            Self::Remote(api) => Box::pin(api.graft(call)).await,
        }
    }

    async fn amend(&self, mut call: urd_engine::Amend) -> Result<urd_engine::Amended, Error> {
        match self {
            Self::Local(api, followed) => {
                call.workspace = Self::local_name(&call.workspace, followed).clone();
                Box::pin(api.amend(call)).await
            }
            Self::Remote(api) => Box::pin(api.amend(call)).await,
        }
    }

    async fn sync(&self, mut call: urd_engine::SyncRequest) -> Result<urd_engine::Synced, Error> {
        match self {
            Self::Local(api, followed) => {
                call.workspace = Self::local_name(&call.workspace, followed).clone();
                Box::pin(api.sync(call)).await
            }
            Self::Remote(api) => Box::pin(api.sync(call)).await,
        }
    }

    async fn change_versions(
        &self,
        change: urd_types::id::ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::VersionsPage, Error> {
        match self {
            Self::Local(api, _) => api.change_versions(change, after, limit).await,
            Self::Remote(api) => Box::pin(api.change_versions(change, after, limit)).await,
        }
    }

    async fn set_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        match self {
            Self::Local(api, _) => {
                api.set_attachment(subject, kind, name, content, expected)
                    .await
            }
            Self::Remote(api) => {
                Box::pin(api.set_attachment(subject, kind, name, content, expected)).await
            }
        }
    }

    async fn attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
    ) -> Result<Option<urd_engine::Attachment>, Error> {
        match self {
            Self::Local(api, _) => api.attachment(subject, kind, name).await,
            Self::Remote(api) => Box::pin(api.attachment(subject, kind, name)).await,
        }
    }

    async fn attachments(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: Option<&urd_engine::AttachmentKind>,
    ) -> Result<Vec<urd_engine::Attachment>, Error> {
        match self {
            Self::Local(api, _) => api.attachments(subject, kind).await,
            Self::Remote(api) => Box::pin(api.attachments(subject, kind)).await,
        }
    }

    async fn remove_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        match self {
            Self::Local(api, _) => api.remove_attachment(subject, kind, name, expected).await,
            Self::Remote(api) => {
                Box::pin(api.remove_attachment(subject, kind, name, expected)).await
            }
        }
    }

    async fn redact_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        reason: &str,
    ) -> Result<urd_engine::Redacted, Error> {
        match self {
            Self::Local(api, _) => api.redact_attachment(subject, kind, name, reason).await,
            Self::Remote(api) => Box::pin(api.redact_attachment(subject, kind, name, reason)).await,
        }
    }

    async fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentLogPage, Error> {
        match self {
            Self::Local(api, _) => api.attachment_log(after, limit).await,
            Self::Remote(api) => Box::pin(api.attachment_log(after, limit)).await,
        }
    }

    async fn attachment_history(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentHistoryPage, Error> {
        match self {
            Self::Local(api, _) => {
                api.attachment_history(subject, kind, name, before, limit)
                    .await
            }
            Self::Remote(api) => {
                Box::pin(api.attachment_history(subject, kind, name, before, limit)).await
            }
        }
    }

    async fn attachment_version(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        version: u64,
    ) -> Result<urd_engine::Attachment, Error> {
        match self {
            Self::Local(api, _) => api.attachment_version(subject, kind, name, version).await,
            Self::Remote(api) => {
                Box::pin(api.attachment_version(subject, kind, name, version)).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;
    use urd_store::ObjectBackend as _;

    use crate::testing::{Mem, make, repository};

    #[tokio::test]
    async fn each_call_goes_to_the_repository_it_is() {
        for remote in [false, true] {
            let (engine, _) = repository().await;
            let api: Api<Mem, Mem> = if remote {
                Api::Remote(engine)
            } else {
                Api::Local(engine, WorkspaceName::default_workspace())
            };
            // A store in memory keeps the bytes alone: the frame is not read.
            let put = api
                .put_framed_contents(vec![(b"framed".to_vec(), b"its frame".to_vec())])
                .await
                .unwrap();
            assert_eq!(put, [ContentId::of(b"framed")]);
            assert_eq!(
                api.read_content(put[0]).await.unwrap().as_deref(),
                Some(&b"framed"[..])
            );

            let a = make(&api, &[], &[("f", b"f")]).await;
            let b = make(&api, &[a], &[("g", b"g")]).await;
            assert!(api.is_ancestor(a, b).await.unwrap());
            assert!(!api.is_ancestor(b, a).await.unwrap());
            assert_eq!(api.merge_bases(a, b).await.unwrap(), [a]);
            let page = api.file_changes(b, None, 10).await.unwrap();
            let paths: Vec<&str> = page.changes.iter().map(|(path, _)| path.as_str()).collect();
            assert_eq!(paths, ["g"]);
            assert!(!page.more);
        }
    }

    #[tokio::test]
    async fn each_call_on_contents_goes_to_the_namespace_it_names() {
        let hr = Namespace::Region(RegionId::new("hr").unwrap());
        let region = Region::new(
            RegionId::new("hr").unwrap(),
            RepoPath::new("people").unwrap(),
        );
        for remote in [false, true] {
            let (engine, objects) = repository().await;
            engine.set_region(&region).await.unwrap();
            let api: Api<Mem, Mem> = if remote {
                Api::Remote(engine)
            } else {
                Api::Local(engine, WorkspaceName::default_workspace())
            };
            let put = api
                .put_contents_in(&hr, vec![b"secret".to_vec()])
                .await
                .unwrap();
            let framed = api
                .put_framed_contents_in(&hr, vec![(b"framed".to_vec(), b"its frame".to_vec())])
                .await
                .unwrap();
            for id in [put[0], framed[0]] {
                assert!(objects.has_in(&hr, id.hash()).await.unwrap());
                assert!(!objects.has(id.hash()).await.unwrap());
                assert_eq!(api.has_contents_in(&hr, &[id]).await.unwrap(), [true]);
                assert_eq!(api.has_contents(&[id]).await.unwrap(), [false]);
                assert_eq!(api.read_content(id).await.unwrap(), None);
                assert!(api.content_infos(&[id]).await.unwrap()[0].is_none());
                assert!(api.content_infos_in(&hr, &[id]).await.unwrap()[0].is_some());
            }
            assert_eq!(
                api.read_content_in(&hr, put[0]).await.unwrap().as_deref(),
                Some(&b"secret"[..])
            );
            assert_eq!(
                api.contents_of_git_blobs_in(&hr, &[]).await.unwrap(),
                Vec::new()
            );
        }
    }

    #[tokio::test]
    async fn each_call_on_regions_goes_to_the_repository_it_is() {
        let id = RegionId::new("hr").unwrap();
        let region = Region::new(id.clone(), RepoPath::new("people").unwrap()).writing(["ada"]);
        for remote in [false, true] {
            let (engine, _) = repository().await;
            let api: Api<Mem, Mem> = if remote {
                Api::Remote(engine)
            } else {
                Api::Local(engine, WorkspaceName::default_workspace())
            };
            let kept = api.set_region(&region).await.unwrap();
            assert_eq!(kept.readers, kept.writers);
            assert_eq!(api.region(&id).await.unwrap(), Some(kept.clone()));
            assert_eq!(api.regions().await.unwrap().regions(), [&kept]);
            api.remove_region(&id).await.unwrap();
            assert!(api.regions().await.unwrap().is_empty());
            let log = api.region_log(Some(&id), None, 10).await.unwrap();
            assert_eq!(log.changes.len(), 2);
        }
    }
}
