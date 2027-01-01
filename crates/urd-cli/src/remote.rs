//! A repository on a server, seen from a working copy: [`Remote`], the interface of the
//! repository ([`RepoApi`]) that sends each call to the server, but for what the working
//! copy holds itself and what a cache can answer.
//!
//! **What the working copy holds itself** is its checkout ([`Checkout`]): the workspace or
//! the ref it follows, and the changeset its files are at. The workspace `default` of a
//! remote repository is that checkout, read from `.urd/wc/checkout` and never from the
//! server, so that a status asks the server nothing.
//!
//! **The regions** the working copy knows, with which of them the user reads and writes, are
//! its own too: what the server said at the last clone, sync or switch, read from
//! `.urd/wc/regions` ([`crate::access`]), and given for [`RepoApi::region_access`]. A fetch
//! asks for the contents of the regions the user reads, each in its region, and is given
//! the others' withheld. The calls that list and change the regions ask the server.
//!
//! A commit of a working copy that follows a workspace creates its changeset on the
//! workspace, on the server, on the condition that the workspace is at the version the
//! checkout holds; the checkout then takes the workspace's new version. Where another
//! moved the workspace meanwhile, the commit fails as a lost race, and `urd sync` brings
//! the working copy to it first.
//!
//! A commit of a working copy that follows a ref makes its changeset on the server, moves
//! the checkout to it, then moves the ref forward on the server if the ref is where the
//! checkout was, or behind the new changeset; where someone moved the ref elsewhere
//! meanwhile, the ref stays, and the commit says so in a warning.
//!
//! **The cache** is the store in `.urd/store`: the objects read from the server that never
//! change (nodes of trees, contents and changesets), and the root tree of each changeset
//! whose tree was read. A second read of any of them asks the server nothing. Each object is
//! kept in the namespace it was read from, as the server keeps it: a content read in a
//! region is in the cache's store of that region, and never read for another. Refs, tags
//! and the graph of history are always asked of the server, which alone knows where they
//! are now. A command that only reads opens the cache for reading: what it fetched is kept
//! in memory, and written to the cache when the command closes the repository
//! ([`Remote::take_fetched`]).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use urd_engine::{Applied, CommitFiles, Graft, Revert};
use urd_engine::{
    ChangesPage, ContentInfo, Created, Error, Failure as EngineFailure, FilesPage, Found,
    FoundMapped, HistoryPage, Listing, LogPage, MAX_LISTING, Moves, NoGitTree, Oid, Ref, RefName,
    RefRules, RefsPage, Region, RegionAccess, RegionLogPage, RegionMap, RepoApi, SourceId,
    SourceIdPrefix, SourceName, Tag, TagChangesetsPage, TagsPage, Transport, TransportKind,
    Workspace, WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_env::Env;
use urd_local::Local;
use urd_rpc::{FetchProgress, ObjectsClient, ObjectsError, RemoteClient, Trees};
use urd_store::{Namespace, ObjectBackend, RegionId, StoreError};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Fetch;
use urd_types::tree::{self, Entry};

use crate::checkout::{self, Checkout, Follows};
use crate::node::Route;
use crate::repository::Location;

/// The prefix of the records of the cache that hold the root tree of a changeset: the
/// changeset's id follows it, and the tree's id is the value.
pub const ROOT_TREE_RECORD: &[u8] = b"urd-cli/root-tree/";

/// The key of the record of the root tree of `changeset`.
pub fn root_tree_key(changeset: ChangesetId) -> Vec<u8> {
    let mut key = ROOT_TREE_RECORD.to_vec();
    key.extend_from_slice(changeset.hash().as_bytes());
    key
}

/// A repository on a server, through its client, with the checkout of the working copy and
/// the cache in `.urd/store`. Clones share everything.
pub struct Remote<E: Env> {
    inner: Arc<Inner<E>>,
}

impl<E: Env> Clone for Remote<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E: Env> std::fmt::Debug for Remote<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("url", &self.inner.url)
            .finish_non_exhaustive()
    }
}

/// What a [`Remote`] holds.
struct Inner<E: Env> {
    env: E,
    location: Location,
    /// The name of the remote it is, as the configuration names it.
    remote: String,
    url: String,
    client: RemoteClient,
    objects: ObjectsClient,
    /// The way through the daemon of the machine, if one runs: for the reads and the fetches.
    node: Option<Route>,
    cache: Local<E>,
    checkout: Mutex<Checkout>,
    /// The regions the working copy knows.
    regions: Mutex<RegionAccess>,
    fetched: Mutex<Fetched>,
    notes: Mutex<Vec<String>>,
}

/// An object fetched: its type, its bytes, and the frame it came in, if it came in one.
pub type FetchedObject = (ObjectType, Vec<u8>, Option<Vec<u8>>);

/// What a [`Remote`] fetched from the server that the cache did not hold, to write to it:
/// objects, each with the frame it came in if it came in one, and records of root trees.
#[derive(Debug, Default)]
pub struct Fetched {
    /// The objects, by the namespace they were read from and their id: type, bytes, frame.
    pub objects: BTreeMap<(Namespace, Hash), FetchedObject>,
    /// The records, by key.
    pub records: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Fetched {
    /// Whether it holds nothing.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty() && self.records.is_empty()
    }

    /// Writes it to `store`: each object in its namespace, with its frame if it has one;
    /// each record once.
    ///
    /// # Errors
    ///
    /// If the store fails. A record the store holds already is no failure.
    pub async fn write<B: ObjectBackend>(self, store: &B) -> Result<(), StoreError> {
        for ((ns, id), (ty, bytes, frame)) in self.objects {
            match frame {
                Some(frame) => store.put_frame_in(&ns, ty, id, bytes, frame).await?,
                None => store.put_in(&ns, ty, id, bytes).await?,
            };
        }
        for (key, value) in self.records {
            match store.set_record(key, value).await {
                Ok(_) | Err(StoreError::RecordConflict { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// What says that the repository at `url`, the remote `remote`, moved to the name `now` on
/// its server, which still answers it by the name it had until another repository takes
/// that name.
pub fn moved_note(remote: &str, url: &crate::url::RepoUrl, now: &str) -> String {
    format!(
        "the repository moved to {now}: `urd remote set-url {remote} {}/{now}` follows it, \
         before another repository takes the name {}",
        url.origin(),
        url.name()
    )
}

/// Locks `mutex`, whatever a panic left in it: what it holds stays whole between calls.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl<E: Env> Remote<E> {
    /// The repository at `url`, the remote `remote` of the configuration, through `client`,
    /// for the working copy at `location`, whose checkout is `checkout` and whose cache is
    /// `cache`; its reads and fetches through the daemon of the machine first, if `node` is
    /// the way to it ([`crate::node`]).
    pub fn new(
        env: E,
        location: Location,
        (remote, url): (&str, String),
        (client, node): (RemoteClient, Option<Route>),
        cache: Local<E>,
        checkout: Checkout,
    ) -> Self {
        let objects = client.objects();
        Self {
            inner: Arc::new(Inner {
                env,
                location,
                remote: remote.to_owned(),
                url,
                client,
                objects,
                node,
                cache,
                checkout: Mutex::new(checkout),
                regions: Mutex::new(RegionAccess::default()),
                fetched: Mutex::new(Fetched::default()),
                notes: Mutex::new(Vec::new()),
            }),
        }
    }

    /// The URL of the repository.
    pub fn url(&self) -> &str {
        &self.inner.url
    }

    /// The client of the repository.
    pub fn client(&self) -> &RemoteClient {
        &self.inner.client
    }

    /// The client of the repository's objects.
    pub fn objects(&self) -> &ObjectsClient {
        &self.inner.objects
    }

    /// Takes the version of the workspace `name` that a call which kept its head set, `set`,
    /// from the version `expected`: a checkout of the workspace at that version moves to the
    /// new one, or its next commit would be refused as a move of another.
    async fn head_kept(
        &self,
        name: &WorkspaceName,
        expected: u64,
        set: &WorkspaceInfo,
    ) -> Result<(), Error> {
        let checkout = self.checkout();
        if checkout.follows == Follows::Workspace(name.clone())
            && checkout.version == expected
            && checkout.base == set.head
            && checkout.target.is_none()
            && set.version != expected
        {
            let moved = Checkout {
                version: set.version,
                ..checkout
            };
            self.set_checkout(moved)
                .await
                .map_err(|failure| checkout_failure(&failure))?;
        }
        Ok(())
    }

    /// The way through the daemon of the machine, while the daemon is to be asked.
    fn route(&self) -> Option<&Route> {
        self.inner.node.as_ref().filter(|route| route.up())
    }

    /// The answer of `call`, made through the daemon of the machine if one is on the way;
    /// made straight to the server if none is, or if the daemon failed it.
    async fn read<T, F, Fut>(&self, call: F) -> Result<T, Error>
    where
        F: Fn(RemoteClient) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        if let Some(route) = self.route() {
            match call(route.client.clone()).await {
                Err(error) if route.failed(&error) => {}
                answer => return answer,
            }
        }
        call(self.inner.client.clone()).await
    }

    /// Fetches the trees under `root`, with their contents, into the cache: through the
    /// daemon of the machine if one is on the way, then straight from the server for what is
    /// left if the daemon failed. Counts what it fetched in `progress`.
    ///
    /// # Errors
    ///
    /// The fetch's, from the server.
    /// The contents are asked for as the regions the working copy knows say: those of a
    /// region the user reads in their region, the others not at all.
    pub async fn fetch(&self, root: TreeId, progress: &FetchProgress) -> Result<(), ObjectsError> {
        let cache = &self.inner.cache;
        let regions = self.regions();
        if let Some(route) = self.route() {
            match route
                .objects
                .fetch_with_regions(root, cache, Trees::Auto, &regions, progress)
                .await
            {
                Err(error) if route.failed_objects(&error) => {}
                fetched => return fetched.map(drop),
            }
        }
        self.inner
            .objects
            .fetch_with_regions(root, cache, Trees::Auto, &regions, progress)
            .await
            .map(drop)
    }

    /// The objects of the repository's trees, read through the cache, for a reader of
    /// trees: an object the cache lacks is fetched, and kept to write to it.
    pub fn trees(&self) -> impl Fetch<Error = Error> + Send + '_ {
        Through(self)
    }

    /// The cache.
    pub fn cache(&self) -> &Local<E> {
        &self.inner.cache
    }

    /// The checkout of the working copy, as it is now.
    pub fn checkout(&self) -> Checkout {
        lock(&self.inner.checkout).clone()
    }

    /// The workspace on the server that a call naming `name` moves: the one the checkout
    /// follows for `default`, if it follows one; `name` itself otherwise.
    fn followed(&self, name: WorkspaceName) -> WorkspaceName {
        if name != WorkspaceName::default_workspace() {
            return name;
        }
        match self.checkout().follows {
            Follows::Workspace(followed) => followed,
            Follows::Ref(_) => name,
        }
    }

    /// Writes `checkout` as the checkout of the working copy, durably, and holds it.
    ///
    /// # Errors
    ///
    /// `io` if the disk fails: then the checkout is as it was.
    pub async fn set_checkout(&self, checkout: Checkout) -> Result<(), crate::failure::Failure> {
        checkout::write(&self.inner.env, &self.inner.location, &checkout).await?;
        *lock(&self.inner.checkout) = checkout;
        Ok(())
    }

    /// The regions the working copy knows, as they are now.
    pub fn regions(&self) -> RegionAccess {
        lock(&self.inner.regions).clone()
    }

    /// Holds `regions` as the regions the working copy knows, read from its file.
    pub fn hold_regions(&self, regions: RegionAccess) {
        *lock(&self.inner.regions) = regions;
    }

    /// Writes `regions` as the regions the working copy knows, durably, and holds them.
    ///
    /// # Errors
    ///
    /// `io` if the disk fails: then the regions are as they were.
    pub async fn set_regions(&self, regions: RegionAccess) -> Result<(), crate::failure::Failure> {
        crate::access::write(&self.inner.env, &self.inner.location, &regions).await?;
        self.hold_regions(regions);
        Ok(())
    }

    /// The same repository and working copy, its calls made in the workspace `name`: for a
    /// command that moves the working copy to that workspace, whose unlanded work only a call
    /// made in it reads. It starts with the checkout, the regions and the cache of this one;
    /// [`take_from`](Self::take_from) brings back the checkout it sets, what it fetches and
    /// what it notes.
    #[must_use]
    pub fn in_workspace(&self, name: &WorkspaceName) -> Self {
        let inner = &self.inner;
        let route = inner
            .node
            .as_ref()
            .map(|route| Route::new(route.client.clone()));
        let clients = crate::repo::in_followed(
            (inner.client.clone(), route),
            &Follows::Workspace(name.clone()),
        );
        let remote = Self::new(
            inner.env.clone(),
            inner.location.clone(),
            (inner.remote.as_str(), inner.url.clone()),
            clients,
            inner.cache.clone(),
            self.checkout(),
        );
        remote.hold_regions(self.regions());
        remote
    }

    /// Takes from `other`, made by [`in_workspace`](Self::in_workspace), the checkout it
    /// set, what it fetched and what it noted, as if this one had done it.
    pub fn take_from(&self, other: &Self) {
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return;
        }
        let (checkout, fetched, notes) =
            (other.checkout(), other.take_fetched(), other.take_notes());
        *lock(&self.inner.checkout) = checkout;
        let mut kept = lock(&self.inner.fetched);
        kept.objects.extend(fetched.objects);
        kept.records.extend(fetched.records);
        drop(kept);
        lock(&self.inner.notes).extend(notes);
    }

    /// What it fetched that the cache did not hold, taken: for the close, which writes it
    /// to the cache.
    pub fn take_fetched(&self) -> Fetched {
        std::mem::take(&mut *lock(&self.inner.fetched))
    }

    /// The warnings of its calls, taken: what a command tells besides its answer. Once a
    /// call was answered from a new name of the repository, the server having renamed it,
    /// the last says where it moved, and how to follow it.
    pub fn take_notes(&self) -> Vec<String> {
        let mut notes = std::mem::take(&mut *lock(&self.inner.notes));
        notes.extend(self.moved_note());
        notes
    }

    /// What says that the repository moved, if the server answered a call from its new name:
    /// the name it gave, and the command that follows it.
    fn moved_note(&self) -> Option<String> {
        let now = self.inner.client.moved_to()?;
        let url = crate::url::RepoUrl::parse(&self.inner.url).ok()?;
        Some(moved_note(&self.inner.remote, &url, &now))
    }

    /// Notes a warning.
    fn note(&self, note: String) {
        lock(&self.inner.notes).push(note);
    }

    /// Keeps the record `key` to write to the cache.
    fn keep_record(&self, key: Vec<u8>, value: Vec<u8>) {
        lock(&self.inner.fetched).records.insert(key, value);
    }

    /// Keeps an object read from the namespace `ns`, to write to the cache in it.
    fn keep_object(
        &self,
        ns: Namespace,
        (ty, id): (ObjectType, Hash),
        bytes: Vec<u8>,
        frame: Option<Vec<u8>>,
    ) {
        lock(&self.inner.fetched)
            .objects
            .insert((ns, id), (ty, bytes, frame));
    }

    /// The bytes of the object `id` that the cache holds in the namespace `ns`, or that this
    /// command fetched from it; or `None`.
    async fn cached(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> Result<Option<(ObjectType, Vec<u8>)>, Error> {
        if let Some((ty, bytes, _)) = lock(&self.inner.fetched).objects.get(&(ns.clone(), id)) {
            return Ok(Some((*ty, bytes.clone())));
        }
        let stored = self
            .inner
            .cache
            .get_in(ns, id)
            .await
            .map_err(store_failure)?;
        Ok(stored.map(|stored| (stored.ty, stored.bytes)))
    }

    /// The bytes of the object `id`, of the public namespace: from the cache, else from the
    /// server, kept to write to the cache. `None` if the server lacks it.
    async fn object(&self, id: Hash) -> Result<Option<Vec<u8>>, Error> {
        if let Some((_, bytes)) = self.cached(Namespace::PUBLIC, id).await? {
            return Ok(Some(bytes));
        }
        if let Some(route) = self.route() {
            match self.get(&route.objects, id).await {
                Err(error) if route.failed_objects(&error) => {}
                found => return found.map_err(objects_failure),
            }
        }
        self.get(&self.inner.objects, id)
            .await
            .map_err(objects_failure)
    }

    /// The bytes of the object `id`, asked of `objects`, kept to write to the cache with
    /// what else came; `None` if the server lacks it.
    async fn get(
        &self,
        objects: &ObjectsClient,
        id: Hash,
    ) -> Result<Option<Vec<u8>>, ObjectsError> {
        let mut answer = objects.get(&[id]).await?;
        let mut found = None;
        while let Some(part) = answer.next().await? {
            for object in part.objects {
                if object.id == id {
                    found = Some(object.bytes.clone());
                }
                self.keep_object(
                    part.namespace.clone(),
                    (object.ty, object.id),
                    object.bytes,
                    Some(object.frame),
                );
            }
        }
        Ok(found)
    }

    /// The root tree of `at`: from the cache, else from the server, kept to write to it.
    async fn root(&self, at: ChangesetId) -> Result<TreeId, Error> {
        let key = root_tree_key(at);
        let held = lock(&self.inner.fetched).records.get(&key).cloned();
        let held = match held {
            Some(value) => Some(value),
            None => self.inner.cache.record(&key).await.map_err(store_failure)?,
        };
        if let Some(value) = held
            && let Ok(bytes) = <[u8; Hash::LEN]>::try_from(value.as_slice())
        {
            return Ok(TreeId::from_hash(Hash::from_bytes(bytes)));
        }
        let tree = self
            .read(|client| async move { client.root_tree(at).await })
            .await?;
        self.keep_record(key, tree.hash().as_bytes().to_vec());
        Ok(tree)
    }

    /// The entry at `path` in the tree `root`, read through the cache; `None` if missing,
    /// or if a node is missing everywhere.
    async fn entry_in(&self, root: TreeId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        let mut tree = root;
        let mut names = path.as_str().split('/').peekable();
        while let Some(name) = names.next() {
            let found = tree::lookup_async(tree, name, Through(self))
                .await
                .map_err(|error| fetch_failure(tree, error))?;
            match found {
                Some(entry) if names.peek().is_none() => return Ok(Some(entry)),
                Some(Entry::Dir { tree: below, .. }) => tree = below,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// A page of the tree `tree`, read through the cache: as the server would give it, if
    /// its top node is to be found.
    async fn listing(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Option<Listing>, Error> {
        if self.object(tree.hash()).await?.is_none() {
            return Ok(None);
        }
        let mut entries = match after {
            Some(name) => tree::entries_after_async(tree, name, Through(self)),
            None => tree::entries_async(tree, Through(self)),
        };
        let mut listing = Listing::default();
        while let Some(entry) = entries.next().await {
            let entry = entry.map_err(|error| fetch_failure(tree, error))?;
            if listing.entries.len() == limit {
                listing.more = true;
                break;
            }
            listing.entries.push(entry);
        }
        Ok(Some(listing))
    }

    /// The changesets `ids` that the cache holds, decoded; `None` for the others.
    async fn cached_changesets(
        &self,
        ids: &[ChangesetId],
    ) -> Result<Vec<Option<Changeset>>, Error> {
        let mut found = Vec::with_capacity(ids.len());
        for id in ids {
            let changeset = match self.cached(Namespace::PUBLIC, id.hash()).await? {
                Some((ObjectType::Changeset, bytes)) => Changeset::from_bytes(&bytes).ok(),
                _ => None,
            };
            found.push(changeset);
        }
        Ok(found)
    }

    /// Moves the ref the checkout follows, `reference`, from where the checkout was,
    /// `from`, to `to`, on the server: made if missing, moved if it is at `from` or behind
    /// `to`, left where it is otherwise, with a warning. Every failure is a warning: the
    /// changeset is on the server already, and `urd sync` moves the ref later.
    async fn follow(&self, reference: &RefName, from: Option<ChangesetId>, to: ChangesetId) {
        // A ref moved by someone else between the read and the move is read again.
        for _ in 0..8 {
            let moved = match self.inner.client.reference(reference).await {
                Ok(None) => self
                    .inner
                    .client
                    .make_ref(
                        reference,
                        to,
                        RefRules {
                            moves: Moves::Forward,
                            ..RefRules::default()
                        },
                    )
                    .await
                    .map(|_| ()),
                Ok(Some(now)) if now.head == to => Ok(()),
                Ok(Some(now)) => {
                    let behind = Some(now.head) == from
                        || match self.inner.client.is_ancestor(now.head, to).await {
                            Ok(behind) => behind,
                            Err(error) => {
                                self.note(not_moved(reference, &error));
                                return;
                            }
                        };
                    if !behind {
                        self.note(format!(
                            "`{reference}` moved on the server to {}, which this commit is not \
                             on: the ref stays there, and the working copy at the commit",
                            now.head
                        ));
                        return;
                    }
                    self.inner
                        .client
                        .move_ref(reference, to, now.version)
                        .await
                        .map(|_| ())
                }
                Err(error) => Err(error),
            };
            match moved {
                Ok(()) => return,
                Err(Error::RefMoved { .. }) => {}
                Err(error) => {
                    self.note(not_moved(reference, &error));
                    return;
                }
            }
        }
        self.note(format!(
            "`{reference}` kept moving on the server: it was not moved to the commit; `urd sync` \
             moves it"
        ));
    }
}

/// The warning of a ref that could not be moved to a commit.
fn not_moved(reference: &RefName, error: &Error) -> String {
    format!(
        "the commit is on the server, but `{reference}` could not be moved to it: {error}; \
         `urd sync` moves it"
    )
}

/// The error of a checkout that could not be written, after a commit's changeset was made
/// on the server.
fn checkout_failure(failure: &crate::failure::Failure) -> Error {
    store_failure(StoreError::Failed(Arc::new(std::io::Error::other(
        failure.message.clone(),
    ))))
}

/// The error of a cache that failed.
fn store_failure(error: StoreError) -> Error {
    Error::Failed(EngineFailure::Objects(error))
}

/// The error of a call of the service of objects that failed.
pub fn objects_failure(error: ObjectsError) -> Error {
    match error {
        ObjectsError::Remote(error) => error,
        ObjectsError::Store(error) => store_failure(error),
        ObjectsError::Missing(ids) => Error::Transport(Transport {
            kind: TransportKind::Malformed,
            detail: format!("the server lacks {} objects it named", ids.len()),
        }),
        other => Error::Transport(Transport {
            kind: TransportKind::Malformed,
            detail: other.to_string(),
        }),
    }
}

/// The error of a reader of the tree `root` through the cache.
fn fetch_failure(root: TreeId, error: urd_types::shard::FetchError<Error>) -> Error {
    match error {
        urd_types::shard::FetchError::Fetch(error) => error,
        urd_types::shard::FetchError::Read(error) => {
            Error::Damaged(Box::new(urd_engine::Damage::Tree { root, error }))
        }
    }
}

/// The objects of a [`Remote`], read through its cache.
struct Through<'a, E: Env>(&'a Remote<E>);

impl<E: Env> Fetch for Through<'_, E> {
    type Error = Error;

    fn fetch(&mut self, hash: Hash) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send {
        self.0.object(hash)
    }
}

impl<E: Env> RepoApi for Remote<E> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.inner.client.has_contents(ids).await
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.inner.client.has_contents_in(ns, ids).await
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.inner.client.put_contents(contents).await
    }

    async fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        self.inner.client.put_contents_in(ns, contents).await
    }

    async fn put_framed_contents(
        &self,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        self.inner.client.put_framed_contents(contents).await
    }

    async fn put_framed_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        self.inner.client.put_framed_contents_in(ns, contents).await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        self.inner.client.put_change_lists(nodes).await
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.read_content_in(Namespace::PUBLIC, id).await
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        if let Some((ObjectType::Content, bytes)) = self.cached(ns, id.hash()).await? {
            return Ok(Some(bytes));
        }
        let read = self
            .read(|client| async move { client.read_content_in(ns, id).await })
            .await?;
        if let Some(bytes) = &read
            && ObjectType::Content.hash(bytes) == id.hash()
        {
            self.keep_object(
                ns.clone(),
                (ObjectType::Content, id.hash()),
                bytes.clone(),
                None,
            );
        }
        Ok(read)
    }

    async fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> Result<Option<urd_types::conflict::Conflict>, Error> {
        use urd_types::object::Object as _;
        if let Some((ObjectType::Conflict, bytes)) = self.cached(ns, id.hash()).await?
            && let Ok(conflict) = urd_types::conflict::Conflict::from_bytes(&bytes)
        {
            return Ok(Some(conflict));
        }
        let read = self
            .read(|client| async move { client.read_conflict_in(ns, id).await })
            .await?;
        if let Some(conflict) = &read {
            self.keep_object(
                ns.clone(),
                (ObjectType::Conflict, id.hash()),
                conflict.to_bytes(),
                None,
            );
        }
        Ok(read)
    }

    async fn conflicts(&self, at: ChangesetId) -> Result<Vec<urd_engine::ConflictAt>, Error> {
        self.read(|client| async move { client.conflicts(at).await })
            .await
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.inner.client.content_infos(ids).await
    }

    async fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.inner.client.content_infos_in(ns, ids).await
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.inner.client.contents_of_git_blobs(blobs).await
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        self.inner.client.contents_of_git_blobs_in(ns, blobs).await
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        if *name != WorkspaceName::default_workspace() {
            return self.inner.client.workspace(name).await;
        }
        let checkout = self.checkout();
        Ok(Some(Workspace {
            head: checkout.base,
            version: checkout.version,
        }))
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        if *workspace != WorkspaceName::default_workspace() {
            return self
                .inner
                .client
                .create_changesets(workspace, changesets, expected)
                .await;
        }
        let checkout = self.checkout();
        if checkout.version != expected {
            return Err(Error::Moved {
                now: Some(Workspace {
                    head: checkout.base,
                    version: checkout.version,
                }),
            });
        }
        let reference = match &checkout.follows {
            Follows::Ref(reference) => reference.clone(),
            Follows::Workspace(name) => {
                let created = self
                    .inner
                    .client
                    .create_changesets(name, changesets, expected)
                    .await?;
                let moved = Checkout {
                    base: Some(created.head),
                    version: created.version,
                    ..checkout
                };
                self.set_checkout(moved)
                    .await
                    .map_err(|failure| checkout_failure(&failure))?;
                return Ok(created);
            }
        };
        let made = self.inner.client.put_changesets(changesets).await?;
        let Some(&head) = made.last() else {
            return Err(Error::Refused(urd_engine::Refusal::EmptyBatch));
        };
        let moved = Checkout {
            base: Some(head),
            version: checkout.version + 1,
            ..checkout.clone()
        };
        let version = moved.version;
        self.set_checkout(moved)
            .await
            .map_err(|failure| checkout_failure(&failure))?;
        self.follow(&reference, checkout.base, head).await;
        Ok(Created { head, version })
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.inner.client.put_changesets(changesets).await
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        self.inner.client.caller().await
    }

    async fn regions(&self) -> Result<RegionMap, Error> {
        self.inner.client.regions().await
    }

    async fn region(&self, id: &RegionId) -> Result<Option<Region>, Error> {
        self.inner.client.region(id).await
    }

    fn region_access(&self) -> impl Future<Output = Result<RegionAccess, Error>> + Send {
        std::future::ready(Ok(self.regions()))
    }

    async fn set_region(&self, region: &Region) -> Result<Region, Error> {
        self.inner.client.set_region(region).await
    }

    async fn remove_region(&self, id: &RegionId) -> Result<(), Error> {
        self.inner.client.remove_region(id).await
    }

    async fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        self.inner.client.region_log(region, after, limit).await
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner.client.make_workspace(name, base, onto).await
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        self.inner.client.workspace_info(name).await
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        self.inner.client.workspaces(owner, after, limit).await
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        self.inner.client.workspace_log(name, before, limit).await
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        self.inner
            .client
            .restore_workspace(name, version, expected)
            .await
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        let set = self
            .inner
            .client
            .set_workspace_onto(name, onto, expected)
            .await?;
        self.head_kept(name, expected, &set).await?;
        Ok(set)
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        self.inner.client.delete_workspace(name, expected).await
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        self.inner.client.undelete_workspace(name).await
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        let set = self
            .inner
            .client
            .set_workspace_expiry(name, expires, expected)
            .await?;
        self.head_kept(name, expected, &set).await?;
        Ok(set)
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        self.read(|client| async move { client.reference(name).await })
            .await
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        self.read(|client| async move { client.refs(after, limit).await })
            .await
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        self.inner.client.make_ref(name, head, rules).await
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        self.inner.client.move_ref(name, to, expected).await
    }

    async fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> Result<Ref, Error> {
        self.inner.client.set_ref_rules(name, rules, expected).await
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        self.inner.client.tag(name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        self.inner.client.tags(after, limit).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        self.inner.client.tag_changesets(after, limit).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        self.inner.client.make_tag(name, tag).await
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        self.inner.client.declare_source(source, config).await
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        self.inner.client.declaration(source).await
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        self.inner.client.map_ids(source, entries).await
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        self.inner.client.mapped_ids(source, ids).await
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        self.inner.client.find_mapped_ids(source, prefix).await
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        let mut found = self.cached_changesets(ids).await?;
        let missing: Vec<ChangesetId> = ids
            .iter()
            .zip(&found)
            .filter(|(_, changeset)| changeset.is_none())
            .map(|(id, _)| *id)
            .collect();
        if missing.is_empty() {
            return Ok(found);
        }
        let missing = &missing;
        let mut asked = self
            .read(|client| async move { client.changesets(missing).await })
            .await?
            .into_iter();
        for (id, slot) in ids.iter().zip(found.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            let Some(changeset) = asked.next().flatten() else {
                continue;
            };
            let bytes = changeset.to_bytes();
            if ObjectType::Changeset.hash(&bytes) == id.hash() {
                self.keep_object(
                    Namespace::Public,
                    (ObjectType::Changeset, id.hash()),
                    bytes,
                    None,
                );
            }
            *slot = Some(changeset);
        }
        Ok(found)
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        let root = self.root(at).await?;
        self.entry_in(root, path).await
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        if limit <= MAX_LISTING {
            let root = self.root(at).await?;
            let tree = match dir {
                None => Some(root),
                Some(dir) => match self.entry_in(root, dir).await? {
                    Some(Entry::Dir { tree, .. }) => Some(tree),
                    _ => None,
                },
            };
            if let Some(tree) = tree
                && let Some(listing) = self.listing(tree, after, limit).await?
            {
                return Ok(listing);
            }
        }
        // What the server says of a directory that is not one, or of a limit too large.
        self.inner.client.list_dir(at, dir, after, limit).await
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        self.root(at).await
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        self.inner.client.git_tree(at).await
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        if limit <= MAX_LISTING
            && let Some(listing) = self.listing(tree, after, limit).await?
        {
            return Ok(listing);
        }
        self.inner.client.list_tree(tree, after, limit).await
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        if prefix.digits() == IdPrefix::MAX_DIGITS {
            let id = ChangesetId::from_hash(prefix.first());
            if let [Some(_)] = self.cached_changesets(&[id]).await?.as_slice() {
                return Ok(Found::One(id));
            }
        }
        self.inner.client.find_changesets(prefix).await
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.inner.client.history(include, exclude, limit).await
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        self.inner.client.is_ancestor(ancestor, of).await
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        self.inner.client.merge_bases(a, b).await
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        self.inner.client.first_parent_ancestor(of, n).await
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        self.inner.client.file_changes(of, after, limit).await
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        self.inner
            .client
            .changed_files(from, to, after, limit)
            .await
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
        self.inner
            .client
            .attest(of, about, kind, note, expires, agent)
            .await
    }

    async fn attestations(&self, of: ChangesetId) -> Result<urd_engine::Attestations, Error> {
        self.inner.client.attestations(of).await
    }

    async fn attest_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.inner
            .client
            .attest_tree(tree, kind, note, expires, agent)
            .await
    }

    async fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.inner.client.revoke_tree(tree, kind, by, agent).await
    }

    async fn revoke(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.inner.client.revoke(of, about, kind, by, agent).await
    }

    async fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttestationLogPage, Error> {
        self.inner.client.attestation_log(after, limit).await
    }

    async fn land(&self, request: urd_engine::LandRequest) -> Result<urd_engine::Landed, Error> {
        self.inner.client.land(request).await
    }

    async fn commit_files(&self, mut call: CommitFiles) -> Result<urd_engine::Committed, Error> {
        call.workspace = self.followed(call.workspace);
        self.inner.client.commit_files(call).await
    }

    async fn revert(&self, mut call: Revert) -> Result<Applied, Error> {
        call.workspace = self.followed(call.workspace);
        self.inner.client.revert(call).await
    }

    async fn graft(&self, mut call: Graft) -> Result<Applied, Error> {
        call.workspace = self.followed(call.workspace);
        self.inner.client.graft(call).await
    }

    async fn sync(&self, mut call: urd_engine::SyncRequest) -> Result<urd_engine::Synced, Error> {
        call.workspace = self.followed(call.workspace);
        self.inner.client.sync(call).await
    }

    async fn amend(&self, mut call: urd_engine::Amend) -> Result<urd_engine::Amended, Error> {
        let checkout = self.checkout();
        let Follows::Workspace(name) = &checkout.follows else {
            return self.inner.client.amend(call).await;
        };
        if call.workspace != WorkspaceName::default_workspace() {
            return self.inner.client.amend(call).await;
        }
        if checkout.version != call.expected {
            return Err(Error::Moved {
                now: Some(Workspace {
                    head: checkout.base,
                    version: checkout.version,
                }),
            });
        }
        call.workspace = name.clone();
        let amended = self.inner.client.amend(call).await?;
        if amended.changed() {
            // The files are those of the new head already: only the checkout moves.
            let moved = Checkout {
                base: amended.workspace.head,
                version: amended.workspace.version,
                ..checkout
            };
            self.set_checkout(moved)
                .await
                .map_err(|failure| checkout_failure(&failure))?;
        }
        Ok(amended)
    }

    async fn change_versions(
        &self,
        change: urd_types::id::ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::VersionsPage, Error> {
        self.inner
            .client
            .change_versions(change, after, limit)
            .await
    }

    async fn set_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.inner
            .client
            .set_attachment(subject, kind, name, content, expected)
            .await
    }

    async fn attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
    ) -> Result<Option<urd_engine::Attachment>, Error> {
        self.inner.client.attachment(subject, kind, name).await
    }

    async fn attachments(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: Option<&urd_engine::AttachmentKind>,
    ) -> Result<Vec<urd_engine::Attachment>, Error> {
        self.inner.client.attachments(subject, kind).await
    }

    async fn remove_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.inner
            .client
            .remove_attachment(subject, kind, name, expected)
            .await
    }

    async fn redact_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        reason: &str,
    ) -> Result<urd_engine::Redacted, Error> {
        self.inner
            .client
            .redact_attachment(subject, kind, name, reason)
            .await
    }

    async fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentLogPage, Error> {
        self.inner.client.attachment_log(after, limit).await
    }

    async fn attachment_history(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentHistoryPage, Error> {
        self.inner
            .client
            .attachment_history(subject, kind, name, before, limit)
            .await
    }

    async fn attachment_version(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        version: u64,
    ) -> Result<urd_engine::Attachment, Error> {
        self.inner
            .client
            .attachment_version(subject, kind, name, version)
            .await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use urd_store::{MemObjects, RegionId};

    use super::*;

    #[tokio::test]
    async fn what_was_fetched_is_written_in_the_namespace_it_came_from() {
        let hr = Namespace::Region(RegionId::new("hr").unwrap());
        let (both, alone) = (b"in both".to_vec(), b"in hr alone".to_vec());
        let (both_id, alone_id) = (
            ObjectType::Content.hash(&both),
            ObjectType::Content.hash(&alone),
        );
        let mut fetched = Fetched::default();
        for (ns, id, bytes) in [
            (Namespace::Public, both_id, &both),
            (hr.clone(), both_id, &both),
            (hr.clone(), alone_id, &alone),
        ] {
            fetched
                .objects
                .insert((ns, id), (ObjectType::Content, bytes.clone(), None));
        }
        let store = MemObjects::new();
        fetched.write(&store).await.unwrap();
        assert!(store.has(both_id).await.unwrap());
        assert!(store.has_in(&hr, both_id).await.unwrap());
        assert!(store.has_in(&hr, alone_id).await.unwrap());
        assert!(!store.has(alone_id).await.unwrap());
    }
}
