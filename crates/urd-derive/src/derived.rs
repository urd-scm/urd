//! The framework: the trait of a derived value, its mappings, and the order of derivation.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;

use urd_store::{MAX_KEY_LEN, ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use crate::{DeriveError, What};

/// A value computed for each changeset from the changeset and its parents' values, and
/// stored once, in a mapping. See the [crate documentation](crate).
///
/// A type of derived value is named by [`NAME`](Self::NAME) and [`VERSION`](Self::VERSION),
/// which are part of the key of its mappings: they are fixed once values are stored. A
/// change to what a value means, or to its bytes, takes a new version.
pub trait Derived: Sized + Clone + Send + Sync + 'static {
    /// The name of the type, in the key of its mappings: lowercase ASCII letters, digits and
    /// `-`, at most 972 bytes. Another name is refused when the crate is compiled.
    const NAME: &'static str;

    /// The version of the type, in the key of its mappings too: another version is another
    /// set of mappings.
    const VERSION: u32;

    /// The value for the changeset `changeset`, whose id is `id`, given the values of its
    /// parents, in their order.
    ///
    /// Everything the value points to must be in `store`, durable, when the future ends
    /// with `Ok`: [`derive()`] then writes the mapping. The future must give the same value
    /// for the same arguments, on every machine, forever: a mapping is written once.
    fn derive<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send;

    /// The value as the bytes of its mapping, at most
    /// [`MAX_VALUE_LEN`](urd_store::MAX_VALUE_LEN) bytes.
    fn to_bytes(&self) -> Vec<u8>;

    /// The value whose bytes are `bytes`, or `None` if they are not the bytes of a value.
    fn from_bytes(bytes: &[u8]) -> Option<Self>;
}

/// A derived value whose derivation a caller can help with something it holds, such as a
/// cache of facts that never change: [`derive_with`] passes it to each changeset's
/// derivation.
///
/// The help changes what is read, never what is derived: the value is the one
/// [`Derived::derive`] gives for the same arguments, byte for byte, and so is everything it
/// stores on the way. A mapping derived with help and one derived without are the same.
pub trait DerivedWith<H: ?Sized + Sync>: Derived {
    /// [`Derived::derive`], helped by `help`: the same value.
    fn derive_with<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
        help: &H,
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send;
}

/// How a value is computed: alone, or with help.
trait How<T: Derived>: Sync {
    fn compute<B: ObjectBackend>(
        &self,
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[T],
    ) -> impl Future<Output = Result<T, DeriveError>> + Send;
}

/// [`Derived::derive`].
struct Alone;

impl<T: Derived> How<T> for Alone {
    fn compute<B: ObjectBackend>(
        &self,
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[T],
    ) -> impl Future<Output = Result<T, DeriveError>> + Send {
        T::derive(store, id, changeset, parents)
    }
}

/// [`DerivedWith::derive_with`], with the help it holds.
struct With<'h, H: ?Sized>(&'h H);

impl<T: DerivedWith<H>, H: ?Sized + Sync> How<T> for With<'_, H> {
    fn compute<B: ObjectBackend>(
        &self,
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[T],
    ) -> impl Future<Output = Result<T, DeriveError>> + Send {
        T::derive_with(store, id, changeset, parents, self.0)
    }
}

/// The longest name of a type of derived value: what the key of a mapping leaves of
/// [`MAX_KEY_LEN`] once the prefix, the longest version, the slashes and the id are in.
const MAX_NAME_LEN: usize = MAX_KEY_LEN - PREFIX.len() - 10 - 1 - 32 - 1;

/// The start of the key of every mapping.
const PREFIX: &[u8] = b"derived/";

/// Whether `name` is a valid [`Derived::NAME`].
const fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAME_LEN {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if !matches!(bytes[i], b'a'..=b'z' | b'0'..=b'9' | b'-') {
            return false;
        }
        i += 1;
    }
    true
}

/// The key of the mapping of `changeset` to its value of type `T`: the ASCII bytes
/// `derived/<NAME>/<VERSION>/`, the version in decimal with no leading zero, then the 32
/// bytes of the changeset's id.
///
/// A type whose name breaks the rule of [`Derived::NAME`] does not compile:
///
/// ```compile_fail
/// use std::future::Future;
///
/// use urd_derive::{DeriveError, Derived, mapping_key};
/// use urd_store::ObjectBackend;
/// use urd_types::changeset::Changeset;
/// use urd_types::id::ChangesetId;
///
/// #[derive(Clone)]
/// struct Shouting;
///
/// impl Derived for Shouting {
///     const NAME: &'static str = "LOUD";
///     const VERSION: u32 = 1;
///
///     fn derive<B: ObjectBackend>(
///         _: &B,
///         _: ChangesetId,
///         _: &Changeset,
///         _: &[Self],
///     ) -> impl Future<Output = Result<Self, DeriveError>> + Send {
///         async { Ok(Shouting) }
///     }
///
///     fn to_bytes(&self) -> Vec<u8> {
///         Vec::new()
///     }
///
///     fn from_bytes(_: &[u8]) -> Option<Self> {
///         Some(Shouting)
///     }
/// }
///
/// let _ = mapping_key::<Shouting>(ChangesetId::from_hash(urd_types::Hash::from_bytes([0; 32])));
/// ```
pub fn mapping_key<T: Derived>(changeset: ChangesetId) -> Vec<u8> {
    const {
        assert!(
            valid_name(T::NAME),
            "the name of a derived type is 1 to 972 lowercase ASCII letters, digits and `-`"
        );
    }
    let version = T::VERSION.to_string();
    let mut key = Vec::with_capacity(PREFIX.len() + T::NAME.len() + version.len() + 2 + 32);
    key.extend_from_slice(PREFIX);
    key.extend_from_slice(T::NAME.as_bytes());
    key.push(b'/');
    key.extend_from_slice(version.as_bytes());
    key.push(b'/');
    key.extend_from_slice(changeset.hash().as_bytes());
    key
}

/// The value of `T` for `changeset` if it was derived already. Reads one record, derives
/// nothing.
///
/// # Errors
///
/// [`DeriveError::Store`] if the store fails, and [`DeriveError::Damaged`] for a mapping
/// whose bytes are not a value of `T`.
pub async fn derived<T: Derived, B: ObjectBackend>(
    store: &B,
    changeset: ChangesetId,
) -> Result<Option<T>, DeriveError> {
    let key = mapping_key::<T>(changeset);
    let Some(bytes) = store.record(&key).await.map_err(DeriveError::Store)? else {
        return Ok(None);
    };
    match T::from_bytes(&bytes) {
        Some(value) => Ok(Some(value)),
        None => Err(DeriveError::damaged(
            What::Mapping,
            changeset.hash(),
            Undecodable {
                name: T::NAME,
                version: T::VERSION,
                len: bytes.len(),
            },
        )),
    }
}

/// The value of `T` for `changeset`: read if it was derived, else derived and stored, with
/// the values of every ancestor that lacks one, parents first.
///
/// It reads the mapping of `changeset`. If there is none, it walks from `changeset` to its
/// parents, reading each changeset from the store, and stops at every ancestor that has a
/// mapping. Then it derives each changeset it found, each once and after all its parents,
/// and writes its mapping once the value's data is in the store. It holds the ids of the
/// changesets found and of their parents, never a changeset's content, and never recurses
/// once per changeset: a history of any length takes a small stack.
///
/// # Errors
///
/// [`DeriveError::Store`] if the store fails; [`DeriveError::Missing`] for a changeset, or
/// an object a value needs, that the store lacks; [`DeriveError::Damaged`] for an object or
/// a mapping that is wrong; [`DeriveError::Refused`] for a changeset that has no value;
/// [`DeriveError::Conflict`] if the store holds another value for a mapping being written.
/// The mappings written before the error stay, each with its data and its parents'
/// mappings: the same call again goes on from there.
pub async fn derive<T: Derived, B: ObjectBackend>(
    store: &B,
    changeset: ChangesetId,
) -> Result<T, DeriveError> {
    derive_by::<T, B>(store, changeset, &Alone).await
}

/// [`derive()`], with each changeset's value derived by [`DerivedWith::derive_with`] with
/// `help`: the same values, read and written in the same order, with what the help spares
/// not read.
///
/// # Errors
///
/// Those of [`derive()`].
pub async fn derive_with<T: DerivedWith<H>, B: ObjectBackend, H: ?Sized + Sync>(
    store: &B,
    changeset: ChangesetId,
    help: &H,
) -> Result<T, DeriveError> {
    derive_by::<T, B>(store, changeset, &With(help)).await
}

/// [`derive()`], each value computed as `how` says.
async fn derive_by<T: Derived, B: ObjectBackend>(
    store: &B,
    changeset: ChangesetId,
    how: &impl How<T>,
) -> Result<T, DeriveError> {
    if let Some(value) = derived::<T, B>(store, changeset).await? {
        return Ok(value);
    }
    for ancestor in underived::<T, B>(store, changeset).await? {
        derive_one::<T, B>(store, ancestor, how).await?;
    }
    derive_one::<T, B>(store, changeset, how).await
}

/// One changeset whose value is not derived, and the parents still to look at.
struct Pending {
    id: ChangesetId,
    parents: Vec<ChangesetId>,
    /// The next parent to look at.
    next: usize,
}

/// The ancestors of `changeset` without a mapping of `T`, parents first, each once.
/// `changeset` itself, which has none, is not in the list.
///
/// A depth-first walk, with a stack of its own rather than recursion: a changeset is listed
/// once all its parents are.
async fn underived<T: Derived, B: ObjectBackend>(
    store: &B,
    changeset: ChangesetId,
) -> Result<Vec<ChangesetId>, DeriveError> {
    let mut seen = BTreeSet::from([changeset]);
    let mut order = Vec::new();
    let mut stack = vec![Pending {
        id: changeset,
        parents: parents(store, changeset).await?,
        next: 0,
    }];
    while let Some(pending) = stack.last_mut() {
        let Some(&parent) = pending.parents.get(pending.next) else {
            let id = pending.id;
            stack.pop();
            if !stack.is_empty() {
                order.push(id);
            }
            continue;
        };
        pending.next += 1;
        if !seen.insert(parent) {
            continue;
        }
        let key = mapping_key::<T>(parent);
        if store
            .record(&key)
            .await
            .map_err(DeriveError::Store)?
            .is_some()
        {
            continue;
        }
        stack.push(Pending {
            id: parent,
            parents: parents(store, parent).await?,
            next: 0,
        });
    }
    Ok(order)
}

/// The parents of `id`, read from the store.
async fn parents<B: ObjectBackend>(
    store: &B,
    id: ChangesetId,
) -> Result<Vec<ChangesetId>, DeriveError> {
    Ok(changeset(store, id).await?.parents)
}

/// The changeset `id`, read from the store.
async fn changeset<B: ObjectBackend>(store: &B, id: ChangesetId) -> Result<Changeset, DeriveError> {
    match store.get_object::<Changeset>(id).await {
        Ok(Some(changeset)) => Ok(changeset),
        Ok(None) => Err(DeriveError::Missing {
            what: What::Changeset,
            id: id.hash(),
        }),
        Err(error @ (StoreError::WrongType { .. } | StoreError::Undecodable { .. })) => {
            Err(DeriveError::damaged(What::Changeset, id.hash(), error))
        }
        Err(error) => Err(DeriveError::Store(error)),
    }
}

/// Derives the value of `T` for `id`, whose parents all have their mappings, as `how`
/// says, and writes its mapping.
async fn derive_one<T: Derived, B: ObjectBackend>(
    store: &B,
    id: ChangesetId,
    how: &impl How<T>,
) -> Result<T, DeriveError> {
    let changeset = changeset(store, id).await?;
    let mut parents = Vec::with_capacity(changeset.parents.len());
    for &parent in &changeset.parents {
        // Rule 1: the mapping of every parent is checked, not assumed.
        match derived::<T, B>(store, parent).await? {
            Some(value) => parents.push(value),
            None => {
                return Err(DeriveError::Missing {
                    what: What::Mapping,
                    id: parent.hash(),
                });
            }
        }
    }
    let value = how.compute(store, id, &changeset, &parents).await?;
    let bytes = value.to_bytes();
    match store.set_record(mapping_key::<T>(id), bytes.clone()).await {
        Ok(_) => Ok(value),
        Err(StoreError::RecordConflict { existing, .. }) => Err(DeriveError::Conflict {
            name: T::NAME,
            version: T::VERSION,
            changeset: id,
            stored: existing,
            derived: bytes,
        }),
        Err(error) => Err(DeriveError::Store(error)),
    }
}

/// The bytes of a mapping that are not a value of its type.
#[derive(Debug)]
struct Undecodable {
    name: &'static str,
    version: u32,
    len: usize,
}

impl fmt::Display for Undecodable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "its {} bytes are not a value of `{}` version {}",
            self.len, self.name, self.version
        )
    }
}

impl std::error::Error for Undecodable {}
