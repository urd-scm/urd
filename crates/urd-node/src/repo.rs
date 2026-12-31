//! The calls of a repository through the daemon: the immutable reads from its cache, the
//! refs from its watches, every other call sent on to the server with the caller's token.
//!
//! Each call gets a repository of its own ([`NodeRepo`]), which knows the caller: a read
//! answered from what the daemon holds of the repository, in its cache of that repository,
//! is answered only to a token trusted for the namespace read ([`crate::trust`]); any other
//! goes to the server, whose answer is the caller's, and whose acceptance of the token for a
//! read is noted. A write the server takes trusts the token for nothing; a refusal of the
//! token, to a read or a write, forgets it. What comes from the server is checked before it is kept: a changeset or a content
//! by its id, as the client checks it.

use std::sync::Arc;

use urd_engine::{Applied, CommitFiles, Graft, Revert};
use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    LogPage, NoGitTree, Oid, Ref, RefName, RefRules, RefsPage, Region, RegionLogPage, RegionMap,
    RepoApi, SourceId, SourceIdPrefix, SourceName, Tag, TagChangesetsPage, TagsPage, Workspace,
    WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_env::Env;
use urd_rpc::{RemoteClient, Resolve};
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

use crate::Shared;
use crate::gate::Caller;
use crate::objects::refusal;
use crate::origin::RepoCache;
use crate::refs;

/// The prefix of the records of the root trees of changesets.
const ROOT_TREE_RECORD: &[u8] = b"urd-node/root-tree/";

/// What finds the repository of each call: one of its own, for its caller.
pub(crate) struct NodeResolver<E: Env> {
    pub(crate) shared: Arc<Shared<E>>,
}

impl<E: Env> Resolve for NodeResolver<E> {
    type Repo = NodeRepo<E>;

    /// None: every repository is the caller's.
    fn resolve(&self, _name: &str) -> Option<Arc<NodeRepo<E>>> {
        None
    }

    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<NodeRepo<E>>> {
        let caller = Caller::<E>::from_extensions(extensions).ok()?;
        let upstream = caller.client(name).ok()?;
        Some(Arc::new(NodeRepo {
            shared: Arc::clone(&self.shared),
            caller,
            repo: name.to_owned(),
            upstream,
        }))
    }
}

/// A repository of a server, through the daemon, for one call.
pub(crate) struct NodeRepo<E: Env> {
    shared: Arc<Shared<E>>,
    caller: Caller<E>,
    repo: String,
    /// The repository on the server, with the caller's token.
    upstream: RemoteClient,
}

impl<E: Env> NodeRepo<E> {
    /// Whether what the daemon holds in the public namespace may be served to the caller.
    fn trusted(&self) -> bool {
        self.trusted_in(Namespace::PUBLIC)
    }

    /// Whether what the daemon holds in the namespace `ns` may be served to the caller.
    fn trusted_in(&self, ns: &Namespace) -> bool {
        self.shared.trust.trusted(&self.repo, ns, self.caller.key())
    }

    /// `result`, the server's answer to the caller, noted in the daemon's trust.
    fn noted<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        self.noted_in(Namespace::PUBLIC, result)
    }

    /// `result`, the server's answer to the caller in the namespace `ns`, noted in the
    /// daemon's trust.
    fn noted_in<T>(&self, ns: &Namespace, result: Result<T, Error>) -> Result<T, Error> {
        match &result {
            Ok(_) => self.shared.trust.accept(&self.repo, ns, self.caller.key()),
            Err(error) if refusal(error) => {
                self.shared.trust.refuse(&self.repo, self.caller.key());
            }
            Err(_) => {}
        }
        result
    }

    /// `result`, the server's answer to a write of the caller: a refusal of the token
    /// forgets it, and an acceptance trusts it for nothing, as a write the server took says
    /// nothing of what the token may read.
    fn written<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(error) = &result
            && refusal(error)
        {
            self.shared.trust.refuse(&self.repo, self.caller.key());
        }
        result
    }

    /// The cache of the repository, if it opens: else nothing is read from it nor kept.
    async fn cache(&self) -> Option<Arc<RepoCache<E>>> {
        match self.caller.origin.cache(&self.repo).await {
            Ok(cache) => Some(cache),
            Err(error) => {
                tracing::warn!(repo = %self.repo, %error, "a cache does not open");
                None
            }
        }
    }

    /// The object `id` of type `ty`, if the cache holds it in the namespace `ns`.
    async fn cached(&self, ns: &Namespace, ty: ObjectType, id: Hash) -> Option<Vec<u8>> {
        match self.cache().await?.cache.get_in(ns, id).await {
            Ok(Some(stored)) if stored.ty == ty => Some(stored.bytes),
            _ => None,
        }
    }

    /// Keeps the object `bytes`, of type `ty`, in the namespace `ns`, if it is the object
    /// `id`.
    async fn keep(&self, ns: &Namespace, ty: ObjectType, id: Hash, bytes: Vec<u8>) {
        if bytes.len() > MAX_PAYLOAD_LEN as usize || ty.hash(&bytes) != id {
            return;
        }
        let Some(cache) = self.cache().await else {
            return;
        };
        let kept = cache.cache.put_in(ns, ty, id, bytes).await;
        cache.wrote();
        if let Err(error) = kept {
            tracing::warn!(repo = %self.repo, %id, %error, "the cache did not keep an object");
        }
    }

    /// Starts the watch of the refs of the repository, if none runs: the caller's token was
    /// just accepted by the server for it.
    fn watch(&self) {
        refs::watch(&self.caller.origin, &self.repo, self.caller.token.as_ref());
    }
}

/// The key of the record of the root tree of `changeset`.
fn root_tree_key(changeset: ChangesetId) -> Vec<u8> {
    let mut key = ROOT_TREE_RECORD.to_vec();
    key.extend_from_slice(changeset.hash().as_bytes());
    key
}

// The service of the repository calls only the forms of the calls of contents that take a
// namespace, and the daemon serves objects itself (`crate::objects`): the forms without a
// namespace, which the trait requires, are here those in the public namespace. The puts of
// framed contents are the trait's: they put the bytes alone, as the server's client does.
impl<E: Env> RepoApi for NodeRepo<E> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.has_contents_in(Namespace::PUBLIC, ids).await
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.noted_in(ns, self.upstream.has_contents_in(ns, ids).await)
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.put_contents_in(Namespace::PUBLIC, contents).await
    }

    async fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        self.written(self.upstream.put_contents_in(ns, contents).await)
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.written(self.upstream.put_change_lists(nodes).await)
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.read_content_in(Namespace::PUBLIC, id).await
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        if self.trusted_in(ns)
            && let Some(bytes) = self.cached(ns, ObjectType::Content, id.hash()).await
        {
            return Ok(Some(bytes));
        }
        let read = self.noted_in(ns, self.upstream.read_content_in(ns, id).await)?;
        if let Some(bytes) = &read {
            self.keep(ns, ObjectType::Content, id.hash(), bytes.clone())
                .await;
        }
        Ok(read)
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.content_infos_in(Namespace::PUBLIC, ids).await
    }

    async fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.noted_in(ns, self.upstream.content_infos_in(ns, ids).await)
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.contents_of_git_blobs_in(Namespace::PUBLIC, blobs)
            .await
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        self.noted_in(ns, self.upstream.contents_of_git_blobs_in(ns, blobs).await)
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        self.noted(self.upstream.workspace(name).await)
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        self.written(
            self.upstream
                .create_changesets(workspace, changesets, expected)
                .await,
        )
    }

    async fn commit_files(&self, call: CommitFiles) -> Result<urd_engine::Committed, Error> {
        self.written(self.upstream.commit_files(call).await)
    }

    async fn revert(&self, call: Revert) -> Result<Applied, Error> {
        self.written(self.upstream.revert(call).await)
    }

    async fn graft(&self, call: Graft) -> Result<Applied, Error> {
        self.written(self.upstream.graft(call).await)
    }

    async fn amend(&self, call: urd_engine::Amend) -> Result<urd_engine::Amended, Error> {
        self.written(self.upstream.amend(call).await)
    }

    async fn sync(&self, call: urd_engine::SyncRequest) -> Result<urd_engine::Synced, Error> {
        self.written(self.upstream.sync(call).await)
    }

    async fn change_versions(
        &self,
        change: urd_types::id::ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::VersionsPage, Error> {
        self.upstream.change_versions(change, after, limit).await
    }

    async fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> Result<Option<urd_types::conflict::Conflict>, Error> {
        use urd_types::object::Object as _;
        if self.trusted_in(ns)
            && let Some(bytes) = self.cached(ns, ObjectType::Conflict, id.hash()).await
            && let Ok(conflict) = urd_types::conflict::Conflict::from_bytes(&bytes)
        {
            return Ok(Some(conflict));
        }
        let read = self.noted_in(ns, self.upstream.read_conflict_in(ns, id).await)?;
        if let Some(conflict) = &read {
            self.keep(ns, ObjectType::Conflict, id.hash(), conflict.to_bytes())
                .await;
        }
        Ok(read)
    }

    async fn conflicts(&self, at: ChangesetId) -> Result<Vec<urd_engine::ConflictAt>, Error> {
        self.upstream.conflicts(at).await
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.written(self.upstream.put_changesets(changesets).await)
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        if self.trusted()
            && let Ok(now) = self.caller.origin.refs.reference(&self.repo, name)
        {
            return Ok(now);
        }
        let now = self.noted(self.upstream.reference(name).await)?;
        self.watch();
        Ok(now)
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        if self.trusted()
            && let Some(page) = self.caller.origin.refs.page(&self.repo, after, limit)
        {
            return Ok(page);
        }
        let page = self.noted(self.upstream.refs(after, limit).await)?;
        self.watch();
        Ok(page)
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        self.written(self.upstream.make_ref(name, head, rules).await)
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        self.noted(self.upstream.caller().await)
    }

    async fn regions(&self) -> Result<RegionMap, Error> {
        self.noted(self.upstream.regions().await)
    }

    async fn region_access(&self) -> Result<urd_engine::RegionAccess, Error> {
        self.noted(self.upstream.region_access().await)
    }

    async fn region(&self, id: &RegionId) -> Result<Option<Region>, Error> {
        self.noted(self.upstream.region(id).await)
    }

    async fn set_region(&self, region: &Region) -> Result<Region, Error> {
        self.written(self.upstream.set_region(region).await)
    }

    async fn remove_region(&self, id: &RegionId) -> Result<(), Error> {
        self.written(self.upstream.remove_region(id).await)
    }

    async fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        self.noted(self.upstream.region_log(region, after, limit).await)
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        self.written(self.upstream.make_workspace(name, base, onto).await)
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        self.noted(self.upstream.workspace_info(name).await)
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        self.noted(self.upstream.workspaces(owner, after, limit).await)
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        self.noted(self.upstream.workspace_log(name, before, limit).await)
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.written(
            self.upstream
                .restore_workspace(name, version, expected)
                .await,
        )
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.written(self.upstream.set_workspace_onto(name, onto, expected).await)
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        self.written(self.upstream.delete_workspace(name, expected).await)
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        self.written(self.upstream.undelete_workspace(name).await)
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.written(
            self.upstream
                .set_workspace_expiry(name, expires, expected)
                .await,
        )
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        self.written(self.upstream.move_ref(name, to, expected).await)
    }

    async fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> Result<Ref, Error> {
        self.written(self.upstream.set_ref_rules(name, rules, expected).await)
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.noted(self.upstream.tag(name).await)
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.noted(self.upstream.tags(after, limit).await)
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.noted(self.upstream.tag_changesets(after, limit).await)
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.written(self.upstream.make_tag(name, tag).await)
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        self.written(self.upstream.declare_source(source, config).await)
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        self.noted(self.upstream.declaration(source).await)
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        self.written(self.upstream.map_ids(source, entries).await)
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        self.noted(self.upstream.mapped_ids(source, ids).await)
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.noted(self.upstream.find_mapped_ids(source, prefix).await)
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        let mut found: Vec<Option<Changeset>> = vec![None; ids.len()];
        if self.trusted() {
            for (id, slot) in ids.iter().zip(found.iter_mut()) {
                if let Some(bytes) = self
                    .cached(Namespace::PUBLIC, ObjectType::Changeset, id.hash())
                    .await
                {
                    *slot = Changeset::from_bytes(&bytes).ok();
                }
            }
        }
        let missing: Vec<ChangesetId> = ids
            .iter()
            .zip(&found)
            .filter(|(_, changeset)| changeset.is_none())
            .map(|(id, _)| *id)
            .collect();
        if missing.is_empty() {
            return Ok(found);
        }
        let mut asked = self
            .noted(self.upstream.changesets(&missing).await)?
            .into_iter();
        for (id, slot) in ids.iter().zip(found.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            let Some(changeset) = asked.next().flatten() else {
                continue;
            };
            self.keep(
                Namespace::PUBLIC,
                ObjectType::Changeset,
                id.hash(),
                changeset.to_bytes(),
            )
            .await;
            *slot = Some(changeset);
        }
        Ok(found)
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        self.noted(self.upstream.entry(at, path).await)
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.noted(self.upstream.list_dir(at, dir, after, limit).await)
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        let key = root_tree_key(at);
        let cache = self.cache().await;
        if self.trusted()
            && let Some(cache) = &cache
            && let Ok(Some(value)) = cache.cache.record(&key).await
            && let Ok(bytes) = <[u8; Hash::LEN]>::try_from(value.as_slice())
        {
            return Ok(TreeId::from_hash(Hash::from_bytes(bytes)));
        }
        let tree = self.noted(self.upstream.root_tree(at).await)?;
        if let Some(cache) = cache {
            let kept = cache
                .cache
                .set_record(key, tree.hash().as_bytes().to_vec())
                .await;
            cache.wrote();
            if let Err(error) = kept {
                tracing::warn!(repo = %self.repo, %error, "the cache did not keep a root tree");
            }
        }
        Ok(tree)
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        self.noted(self.upstream.git_tree(at).await)
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        self.noted(self.upstream.list_tree(tree, after, limit).await)
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        self.noted(self.upstream.find_changesets(prefix).await)
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.noted(self.upstream.history(include, exclude, limit).await)
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        self.noted(self.upstream.is_ancestor(ancestor, of).await)
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        self.noted(self.upstream.merge_bases(a, b).await)
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        self.noted(self.upstream.first_parent_ancestor(of, n).await)
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        self.noted(self.upstream.file_changes(of, after, limit).await)
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        self.noted(self.upstream.changed_files(from, to, after, limit).await)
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
        self.written(
            self.upstream
                .attest(of, about, kind, note, expires, agent)
                .await,
        )
    }

    async fn attestations(&self, of: ChangesetId) -> Result<urd_engine::Attestations, Error> {
        self.noted(self.upstream.attestations(of).await)
    }

    async fn attest_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.written(
            self.upstream
                .attest_tree(tree, kind, note, expires, agent)
                .await,
        )
    }

    async fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.written(self.upstream.revoke_tree(tree, kind, by, agent).await)
    }

    async fn revoke(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.written(self.upstream.revoke(of, about, kind, by, agent).await)
    }

    async fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttestationLogPage, Error> {
        self.noted(self.upstream.attestation_log(after, limit).await)
    }

    async fn land(&self, request: urd_engine::LandRequest) -> Result<urd_engine::Landed, Error> {
        self.written(self.upstream.land(request).await)
    }

    async fn set_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.written(
            self.upstream
                .set_attachment(subject, kind, name, content, expected)
                .await,
        )
    }

    async fn attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
    ) -> Result<Option<urd_engine::Attachment>, Error> {
        self.noted(self.upstream.attachment(subject, kind, name).await)
    }

    async fn attachments(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: Option<&urd_engine::AttachmentKind>,
    ) -> Result<Vec<urd_engine::Attachment>, Error> {
        self.noted(self.upstream.attachments(subject, kind).await)
    }

    async fn remove_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.written(
            self.upstream
                .remove_attachment(subject, kind, name, expected)
                .await,
        )
    }

    async fn redact_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        reason: &str,
    ) -> Result<urd_engine::Redacted, Error> {
        self.written(
            self.upstream
                .redact_attachment(subject, kind, name, reason)
                .await,
        )
    }

    async fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentLogPage, Error> {
        self.noted(self.upstream.attachment_log(after, limit).await)
    }

    async fn attachment_history(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentHistoryPage, Error> {
        self.noted(
            self.upstream
                .attachment_history(subject, kind, name, before, limit)
                .await,
        )
    }

    async fn attachment_version(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        version: u64,
    ) -> Result<urd_engine::Attachment, Error> {
        self.noted(
            self.upstream
                .attachment_version(subject, kind, name, version)
                .await,
        )
    }
}
