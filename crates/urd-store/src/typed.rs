//! Typed helpers: the rest of Urd thinks in objects and their ids, not in tags and bytes.
//!
//! They are written against [`Object`] in general, so a new type of object needs nothing
//! here. Contents, which are raw bytes rather than an `Object`, have their own pair.

use std::future::Future;

use urd_types::id::{ContentId, Id};
use urd_types::object::{Object, ObjectType};

use crate::{Namespace, ObjectBackend, StoreError};

/// Typed helpers over any [`ObjectBackend`]: put and get objects as values of their types,
/// and contents by their [`ContentId`].
///
/// Every store has them; bring the trait into scope to call them.
///
/// ```
/// use urd_store::{MemObjects, ObjectBackendExt};
/// use urd_types::id::ContentId;
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let store = MemObjects::new();
/// let id = store.put_content(b"hello\n".to_vec()).await?;
/// assert_eq!(id, ContentId::of(b"hello\n"));
/// assert_eq!(store.get_content(id).await?, Some(b"hello\n".to_vec()));
/// # Ok::<(), urd_store::StoreError>(())
/// # }).unwrap();
/// ```
pub trait ObjectBackendExt: ObjectBackend {
    /// Puts `object`, and returns its id. Putting it again stores nothing.
    ///
    /// # Errors
    ///
    /// What [`put`](ObjectBackend::put) returns: [`StoreError::ObjectTooLong`] if its bytes
    /// are longer than the largest object, [`StoreError::Failed`] if the store fails.
    fn put_object<T: Object>(
        &self,
        object: &T,
    ) -> impl Future<Output = Result<Id<T::Kind>, StoreError>> + Send {
        // The bytes and the id are made now, so that the future holds no `T`.
        let bytes = object.to_bytes();
        let id = T::TYPE.hash(&bytes);
        async move {
            self.put(T::TYPE, id, bytes).await?;
            Ok(Id::from_hash(id))
        }
    }

    /// The object named `id`, decoded, or `None` if the store doesn't hold it.
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `id` names an object of another type, and
    /// [`StoreError::Undecodable`] if the bytes don't decode as a `T`. Neither can happen
    /// in a store that only ever took what [`put_object`](Self::put_object) gave it, since
    /// ids of different kinds never share a hash: both mean a bug or damage.
    /// [`StoreError::Failed`] if the store fails.
    fn get_object<T: Object>(
        &self,
        id: Id<T::Kind>,
    ) -> impl Future<Output = Result<Option<T>, StoreError>> + Send {
        // Only the hash goes into the future, which so holds nothing of `T`.
        let id = id.hash();
        async move {
            let Some(stored) = self.get(id).await? else {
                return Ok(None);
            };
            if stored.ty != T::TYPE {
                return Err(StoreError::WrongType {
                    id,
                    expected: T::TYPE,
                    found: stored.ty,
                });
            }
            T::from_bytes(&stored.bytes)
                .map(Some)
                .map_err(|error| StoreError::Undecodable {
                    id,
                    ty: T::TYPE,
                    error,
                })
        }
    }

    /// Puts the contents of a file, and returns their id.
    ///
    /// # Errors
    ///
    /// What [`put`](ObjectBackend::put) returns: [`StoreError::ObjectTooLong`] if `bytes`
    /// is longer than the largest object (large files are cut into chunks),
    /// [`StoreError::Failed`] if the store fails.
    fn put_content(
        &self,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<ContentId, StoreError>> + Send {
        let id = ObjectType::Content.hash(&bytes);
        async move {
            self.put(ObjectType::Content, id, bytes).await?;
            Ok(ContentId::from_hash(id))
        }
    }

    /// The contents named `id`, or `None` if the store doesn't hold them.
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongType`] if `id` names an object of another type (a bug or
    /// damage), and [`StoreError::Failed`] if the store fails.
    fn get_content(
        &self,
        id: ContentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let id = id.hash();
        async move { content_of(id, self.get(id).await?) }
    }

    /// Puts the contents of a file in the namespace `ns`, and returns their id: in the
    /// public namespace, what [`put_content`](Self::put_content) does.
    ///
    /// # Errors
    ///
    /// What [`put_in`](ObjectBackend::put_in) returns.
    fn put_content_in(
        &self,
        ns: &Namespace,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<ContentId, StoreError>> + Send {
        let id = ObjectType::Content.hash(&bytes);
        async move {
            self.put_in(ns, ObjectType::Content, id, bytes).await?;
            Ok(ContentId::from_hash(id))
        }
    }

    /// Puts `object` in the namespace `ns`, and returns its id: in the public namespace,
    /// what [`put_object`](Self::put_object) does. Only a type the namespace admits
    /// ([`Namespace::admits`]) goes in a region's.
    ///
    /// # Errors
    ///
    /// What [`put_in`](ObjectBackend::put_in) returns.
    fn put_object_in<T: Object>(
        &self,
        ns: &Namespace,
        object: &T,
    ) -> impl Future<Output = Result<Id<T::Kind>, StoreError>> + Send {
        let bytes = object.to_bytes();
        let id = T::TYPE.hash(&bytes);
        async move {
            self.put_in(ns, T::TYPE, id, bytes).await?;
            Ok(Id::from_hash(id))
        }
    }

    /// The object named `id` in the namespace `ns`, decoded, or `None` if the store doesn't
    /// hold it there: in the public namespace, what [`get_object`](Self::get_object) does.
    ///
    /// # Errors
    ///
    /// Those of [`get_object`](Self::get_object), and of [`get_in`](ObjectBackend::get_in).
    fn get_object_in<T: Object>(
        &self,
        ns: &Namespace,
        id: Id<T::Kind>,
    ) -> impl Future<Output = Result<Option<T>, StoreError>> + Send {
        let id = id.hash();
        let get = self.get_in(ns, id);
        async move {
            let Some(stored) = get.await? else {
                return Ok(None);
            };
            if stored.ty != T::TYPE {
                return Err(StoreError::WrongType {
                    id,
                    expected: T::TYPE,
                    found: stored.ty,
                });
            }
            T::from_bytes(&stored.bytes)
                .map(Some)
                .map_err(|error| StoreError::Undecodable {
                    id,
                    ty: T::TYPE,
                    error,
                })
        }
    }

    /// The contents named `id` in the namespace `ns`, or `None` if the store doesn't hold
    /// them there: in the public namespace, what [`get_content`](Self::get_content) does.
    ///
    /// # Errors
    ///
    /// Those of [`get_content`](Self::get_content), and of
    /// [`get_in`](ObjectBackend::get_in).
    fn get_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let id = id.hash();
        async move { content_of(id, self.get_in(ns, id).await?) }
    }
}

/// The bytes of `stored`, the object `id` asked for as contents.
fn content_of(
    id: urd_types::Hash,
    stored: Option<crate::Stored>,
) -> Result<Option<Vec<u8>>, StoreError> {
    let Some(stored) = stored else {
        return Ok(None);
    };
    if stored.ty != ObjectType::Content {
        return Err(StoreError::WrongType {
            id,
            expected: ObjectType::Content,
            found: stored.ty,
        });
    }
    Ok(Some(stored.bytes))
}

impl<B: ObjectBackend> ObjectBackendExt for B {}
