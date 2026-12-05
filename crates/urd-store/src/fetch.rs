//! A store as the readers of stored maps see it.

use std::fmt;
use std::future::Future;

use urd_types::Hash;
use urd_types::shard::Fetch;

use crate::{ObjectBackend, StoreError};

/// A store, as the readers of stored trees and lists of file changes in
/// [`urd_types`] see it: a [`Fetch`], which gives the bytes of an object from its hash.
///
/// Those readers check each object against the hash they asked for, under the type they
/// expect. So this gives the bytes of whatever object the store holds under the hash: an
/// object of another type there is a read error of the reader
/// ([`ReadError::WrongHash`](urd_types::shard::ReadError::WrongHash)), never taken for a
/// missing one. A failure of the store passes through as
/// [`FetchError::Fetch`](urd_types::shard::FetchError::Fetch).
///
/// ```
/// use urd_store::{MemObjects, ObjectBackend, StoreFetch};
/// use urd_types::changeset::FileKind;
/// use urd_types::id::ContentId;
/// use urd_types::path::Name;
/// use urd_types::tree::{self, Entry, Tree};
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let store = MemObjects::new();
/// let file = Entry::File {
///     content: ContentId::of(b"hello\n"),
///     size: 6,
///     kind: FileKind::Regular,
/// };
/// let tree = Tree {
///     entries: [(Name::new("hello.txt")?, file)].into(),
/// };
/// let mut objects = Vec::new();
/// let id = tree.build(|object| objects.push(object));
/// for object in objects {
///     store.put(object.ty, object.hash, object.bytes).await?;
/// }
///
/// let found = tree::lookup_async(id, "hello.txt", StoreFetch::new(&store)).await?;
/// assert_eq!(found, Some(file));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// # }).unwrap();
/// ```
pub struct StoreFetch<'a, B> {
    store: &'a B,
}

impl<'a, B> StoreFetch<'a, B> {
    /// Reads from `store`.
    pub const fn new(store: &'a B) -> Self {
        Self { store }
    }
}

impl<B> Clone for StoreFetch<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B> Copy for StoreFetch<'_, B> {}

impl<B: fmt::Debug> fmt::Debug for StoreFetch<'_, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StoreFetch").field(self.store).finish()
    }
}

impl<B: ObjectBackend> Fetch for StoreFetch<'_, B> {
    type Error = StoreError;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let get = self.store.get(hash);
        async move { Ok(get.await?.map(|stored| stored.bytes)) }
    }
}
