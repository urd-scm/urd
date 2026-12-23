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
/// mapping, whose value it keeps. Each changeset it found is derived once, as soon as its
/// parents have their values, and its mapping written once the value's data is in the
/// store; its value goes to the child the walk came from. So the changeset the walk read is
/// the one derived, and a parent's mapping the walk read is the value given.
///
/// It never recurses once per changeset, and holds for each changeset waiting the ids of its
/// parents; for the 64 nearest the changeset asked, besides, its content and the values of
/// its parents found so far. A changeset past those is read again to be derived, and the
/// mappings of its parents too. So a history of any length takes a small stack, and memory
/// for a few changesets.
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

/// How many changesets a walk keeps the content of, with the values of their parents found:
/// those nearest the changeset asked. One derived on its own, as a line is, a changeset at a
/// time, needs one.
const KEPT: usize = 64;

/// One changeset whose value is not derived, waiting for its parents'.
struct Pending<T> {
    id: ChangesetId,
    /// Its parents, in order.
    parents: Vec<ChangesetId>,
    /// The next parent to look at.
    next: usize,
    /// The changeset, as the walk read it; `None` past the first [`KEPT`] on the walk.
    changeset: Option<Changeset>,
    /// The value of each parent, when the walk found its mapping or derived it, and keeps
    /// it.
    values: Vec<Option<T>>,
}

impl<T> Pending<T> {
    /// The changeset `id`, read as `changeset`, kept if `keep`.
    fn new(id: ChangesetId, changeset: Changeset, keep: bool) -> Self {
        let parents = changeset.parents.clone();
        Self {
            id,
            values: parents.iter().map(|_| None).collect(),
            parents,
            next: 0,
            changeset: keep.then_some(changeset),
        }
    }

    /// Keeps `value` as the value of its parent at `slot`, if it keeps what it is given.
    fn keep(&mut self, slot: usize, value: T) {
        if self.changeset.is_some()
            && let Some(kept) = self.values.get_mut(slot)
        {
            *kept = Some(value);
        }
    }
}

/// [`derive()`], each value computed as `how` says.
///
/// A depth-first walk, with a stack of its own rather than recursion: the changeset at the
/// top is derived once all its parents have their values, and gives its own to the one
/// below it, whose parent it is.
async fn derive_by<T: Derived, B: ObjectBackend>(
    store: &B,
    changeset: ChangesetId,
    how: &impl How<T>,
) -> Result<T, DeriveError> {
    if let Some(value) = derived::<T, B>(store, changeset).await? {
        return Ok(value);
    }
    let mut seen = BTreeSet::from([changeset]);
    let read = read_changeset(store, changeset).await?;
    let mut top = Pending::<T>::new(changeset, read, true);
    let mut below: Vec<Pending<T>> = Vec::new();
    loop {
        if let Some(&parent) = top.parents.get(top.next) {
            let slot = top.next;
            top.next += 1;
            // A parent seen already was derived on the way, or found with its mapping: its
            // value is read again when its child is derived.
            if !seen.insert(parent) {
                continue;
            }
            if let Some(value) = derived::<T, B>(store, parent).await? {
                top.keep(slot, value);
                continue;
            }
            let read = read_changeset(store, parent).await?;
            // The changesets kept are the first on the walk, nearest the one asked.
            let keep = below.len() + 1 < KEPT;
            below.push(std::mem::replace(
                &mut top,
                Pending::new(parent, read, keep),
            ));
            continue;
        }
        // On the heap: the derivation of a changeset is a large future (git's tree of a
        // changeset derives its tree inside it), which the walk would otherwise hold and
        // move through its own frame, on a stack that must stay small.
        let value = Box::pin(derive_one::<T, B>(store, top, how)).await?;
        let Some(child) = below.pop() else {
            return Ok(value);
        };
        top = child;
        // The changeset derived is the parent it looked at last.
        if let Some(slot) = top.next.checked_sub(1) {
            top.keep(slot, value);
        }
    }
}

/// The changeset `id`, read from the store.
async fn read_changeset<B: ObjectBackend>(
    store: &B,
    id: ChangesetId,
) -> Result<Changeset, DeriveError> {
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

/// Derives the value of `T` for the changeset `pending`, whose parents all have their
/// mappings, as `how` says, and writes its mapping. The changeset and the values of its
/// parents are those the walk kept; what it did not keep is read.
async fn derive_one<T: Derived, B: ObjectBackend>(
    store: &B,
    pending: Pending<T>,
    how: &impl How<T>,
) -> Result<T, DeriveError> {
    let Pending {
        id,
        changeset,
        values,
        ..
    } = pending;
    let changeset = match changeset {
        Some(changeset) => changeset,
        None => read_changeset(store, id).await?,
    };
    let mut parents = Vec::with_capacity(changeset.parents.len());
    for (&parent, kept) in changeset.parents.iter().zip(values) {
        if let Some(value) = kept {
            parents.push(value);
            continue;
        }
        // Rule 1: the mapping of every parent is read, not assumed.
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
    write_mapping::<T, B>(store, id, &value).await?;
    Ok(value)
}

/// Writes the mapping of the changeset `id` to `value`, once everything `value` points to
/// is durable and the mappings of the changeset's parents are written (rule 1).
///
/// # Errors
///
/// [`DeriveError::Conflict`] if the store holds another value for it (rule 5), and
/// [`DeriveError::Store`] if the store fails.
pub(crate) async fn write_mapping<T: Derived, B: ObjectBackend>(
    store: &B,
    id: ChangesetId,
    value: &T,
) -> Result<(), DeriveError> {
    let bytes = value.to_bytes();
    match store.set_record(mapping_key::<T>(id), bytes.clone()).await {
        Ok(_) => Ok(()),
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
