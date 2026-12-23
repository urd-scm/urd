//! The interface a command reads and writes the repository through: the engine over the
//! local store, or the client of the repository's server ([`Remote`](crate::remote::Remote)).
//! A command is written once against [`RepoApi`], and runs on either.

use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    NoGitTree, Oid, Ref, RefName, RefRules, RefsPage, RepoApi, SourceId, SourceIdPrefix,
    SourceName, Tag, TagChangesetsPage, TagsPage, Workspace, WorkspaceName,
};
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
    /// A local repository.
    Local(L),
    /// A repository on a server.
    Remote(R),
}

impl<L: RepoApi, R: RepoApi> RepoApi for Api<L, R> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        match self {
            Self::Local(api) => api.has_contents(ids).await,
            Self::Remote(api) => Box::pin(api.has_contents(ids)).await,
        }
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api) => api.put_contents(contents).await,
            Self::Remote(api) => Box::pin(api.put_contents(contents)).await,
        }
    }

    async fn put_framed_contents(
        &self,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        match self {
            Self::Local(api) => api.put_framed_contents(contents).await,
            Self::Remote(api) => Box::pin(api.put_framed_contents(contents)).await,
        }
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        match self {
            Self::Local(api) => api.put_change_lists(nodes).await,
            Self::Remote(api) => Box::pin(api.put_change_lists(nodes)).await,
        }
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        match self {
            Self::Local(api) => api.read_content(id).await,
            Self::Remote(api) => Box::pin(api.read_content(id)).await,
        }
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        match self {
            Self::Local(api) => api.content_infos(ids).await,
            Self::Remote(api) => Box::pin(api.content_infos(ids)).await,
        }
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        match self {
            Self::Local(api) => api.contents_of_git_blobs(blobs).await,
            Self::Remote(api) => Box::pin(api.contents_of_git_blobs(blobs)).await,
        }
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        match self {
            Self::Local(api) => api.workspace(name).await,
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
            Self::Local(api) => api.create_changesets(workspace, changesets, expected).await,
            Self::Remote(api) => {
                Box::pin(api.create_changesets(workspace, changesets, expected)).await
            }
        }
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        match self {
            Self::Local(api) => api.put_changesets(changesets).await,
            Self::Remote(api) => Box::pin(api.put_changesets(changesets)).await,
        }
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        match self {
            Self::Local(api) => api.reference(name).await,
            Self::Remote(api) => Box::pin(api.reference(name)).await,
        }
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        match self {
            Self::Local(api) => api.refs(after, limit).await,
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
            Self::Local(api) => api.make_ref(name, head, rules).await,
            Self::Remote(api) => Box::pin(api.make_ref(name, head, rules)).await,
        }
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        match self {
            Self::Local(api) => api.move_ref(name, to, expected).await,
            Self::Remote(api) => Box::pin(api.move_ref(name, to, expected)).await,
        }
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        match self {
            Self::Local(api) => api.tag(name).await,
            Self::Remote(api) => Box::pin(api.tag(name)).await,
        }
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        match self {
            Self::Local(api) => api.tags(after, limit).await,
            Self::Remote(api) => Box::pin(api.tags(after, limit)).await,
        }
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        match self {
            Self::Local(api) => api.tag_changesets(after, limit).await,
            Self::Remote(api) => Box::pin(api.tag_changesets(after, limit)).await,
        }
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        match self {
            Self::Local(api) => api.make_tag(name, tag).await,
            Self::Remote(api) => Box::pin(api.make_tag(name, tag)).await,
        }
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        match self {
            Self::Local(api) => api.declare_source(source, config).await,
            Self::Remote(api) => Box::pin(api.declare_source(source, config)).await,
        }
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        match self {
            Self::Local(api) => api.declaration(source).await,
            Self::Remote(api) => Box::pin(api.declaration(source)).await,
        }
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        match self {
            Self::Local(api) => api.map_ids(source, entries).await,
            Self::Remote(api) => Box::pin(api.map_ids(source, entries)).await,
        }
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        match self {
            Self::Local(api) => api.mapped_ids(source, ids).await,
            Self::Remote(api) => Box::pin(api.mapped_ids(source, ids)).await,
        }
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        match self {
            Self::Local(api) => api.find_mapped_ids(source, prefix).await,
            Self::Remote(api) => Box::pin(api.find_mapped_ids(source, prefix)).await,
        }
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        match self {
            Self::Local(api) => api.changesets(ids).await,
            Self::Remote(api) => Box::pin(api.changesets(ids)).await,
        }
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        match self {
            Self::Local(api) => api.entry(at, path).await,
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
            Self::Local(api) => api.list_dir(at, dir, after, limit).await,
            Self::Remote(api) => Box::pin(api.list_dir(at, dir, after, limit)).await,
        }
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        match self {
            Self::Local(api) => api.root_tree(at).await,
            Self::Remote(api) => Box::pin(api.root_tree(at)).await,
        }
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        match self {
            Self::Local(api) => api.git_tree(at).await,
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
            Self::Local(api) => api.list_tree(tree, after, limit).await,
            Self::Remote(api) => Box::pin(api.list_tree(tree, after, limit)).await,
        }
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        match self {
            Self::Local(api) => api.find_changesets(prefix).await,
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
            Self::Local(api) => api.history(include, exclude, limit).await,
            Self::Remote(api) => Box::pin(api.history(include, exclude, limit)).await,
        }
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        match self {
            Self::Local(api) => api.is_ancestor(ancestor, of).await,
            Self::Remote(api) => Box::pin(api.is_ancestor(ancestor, of)).await,
        }
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        match self {
            Self::Local(api) => api.merge_bases(a, b).await,
            Self::Remote(api) => Box::pin(api.merge_bases(a, b)).await,
        }
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        match self {
            Self::Local(api) => api.first_parent_ancestor(of, n).await,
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
            Self::Local(api) => api.file_changes(of, after, limit).await,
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
            Self::Local(api) => api.changed_files(from, to, after, limit).await,
            Self::Remote(api) => Box::pin(api.changed_files(from, to, after, limit)).await,
        }
    }
}
