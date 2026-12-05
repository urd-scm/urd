//! The tests every [`ObjectBackend`] must pass.
//!
//! Built with the `contract` feature, so that the crates that implement the trait run the
//! same tests in theirs: they take `urd-store` as a dev-dependency with this feature.
//!
//! [`check`] tests every promise of [`ObjectBackend`] that one process can observe, each
//! group on a new, empty store. Promise 1 only as "a later `get` finds it": what a crash
//! keeps is each implementation's business, and so are a damaged copy (promise 4) and a
//! failure half way (promise 8).
//!
//! It returns a [`Violation`], which names the promise broken, rather than panic. It is
//! `async` and brings no runtime: the caller awaits it in its own, real or simulated.
//!
//! # Calls made at once
//!
//! Nothing here spawns a task. Calls made "at once" are futures, each on its own clone of
//! the store, that one task polls in turn, in a fixed order, until all are done. A store
//! that awaits inside its calls (a disk, a lock, a network) sees them interleave at each
//! `.await`, and a run is always the same. A store whose calls never wait sees them one
//! after the other, which is one of the orders they could take.
//!
//! The answers to calls made at once must be those of the same calls made one at a time,
//! in some order (promise 9), except that of several equal writes, more than one may say
//! `Stored` (promises 3 and 6).
//!
//! # Example
//!
//! ```
//! use urd_store::MemObjects;
//! use urd_store::contract;
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! contract::check(async || MemObjects::new()).await?;
//! # Ok::<(), contract::Violation>(())
//! # }).unwrap();
//! ```

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use urd_types::Hash;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::object::ObjectType;

use crate::{MAX_KEY_LEN, MAX_VALUE_LEN, ObjectBackend, Put, SetOnce, StoreError, Stored};

/// A promise of [`ObjectBackend`] that the contract can observe, numbered as in its
/// documentation. Promise 8, about failures, needs a store that fails, and is not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Promise {
    /// 1: after `put` returns, every later `get` finds the object.
    Durable,
    /// 2: `put` checks the id and the length, and stores nothing it refuses.
    Checked,
    /// 3: `put` of an object that is there already stores nothing and says so.
    PutOnce,
    /// 4: `get` returns the object or nothing, never other bytes.
    Exact,
    /// 5: `has` is true exactly when `get` would return the object.
    Has,
    /// 6: `set_record` sets a key once.
    SetOnce,
    /// 7: `record` returns the value or nothing.
    Record,
    /// 9: calls made at once get the answers of the same calls made one at a time, in some
    /// order, and clones share one store.
    Concurrent,
}

impl Promise {
    /// The number of the promise in the documentation of [`ObjectBackend`].
    pub const fn number(self) -> u8 {
        match self {
            Self::Durable => 1,
            Self::Checked => 2,
            Self::PutOnce => 3,
            Self::Exact => 4,
            Self::Has => 5,
            Self::SetOnce => 6,
            Self::Record => 7,
            Self::Concurrent => 9,
        }
    }
}

/// A promise a store broke, and what the contract saw.
#[derive(Clone, PartialEq, Eq)]
pub struct Violation {
    promise: Promise,
    message: String,
}

impl Violation {
    fn new(promise: Promise, message: String) -> Self {
        Self { promise, message }
    }

    /// The promise broken.
    pub const fn promise(&self) -> Promise {
        self.promise
    }

    /// What the contract saw: the calls and their answers.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "promise {} ({:?}) broken: {}",
            self.promise.number(),
            self.promise,
            self.message
        )
    }
}

/// The same as `Display`, so that a test that unwraps a result shows the message plainly.
impl fmt::Debug for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for Violation {}

/// Returns a [`Violation`] of `$promise` from the enclosing function unless `$test` holds.
macro_rules! ensure {
    ($test:expr, $promise:expr, $($message:tt)+) => {
        if !$test {
            return Err(Violation::new($promise, format!($($message)+)));
        }
    };
}

// ---------------------------------------------------------------------------------------
// `check`
// ---------------------------------------------------------------------------------------

/// Tests every promise of [`ObjectBackend`] that one process can observe. `make` gives a
/// new, empty store each time it is called; clones of one store are made to call it from
/// several places at once.
///
/// It stores objects of every [`ObjectType`] this version of Urd knows, of up to
/// [`MAX_PAYLOAD_LEN`] bytes: the largest one is 64 MiB.
///
/// # Errors
///
/// The first [`Violation`] found.
pub async fn check<B: ObjectBackend>(mut make: impl AsyncFnMut() -> B) -> Result<(), Violation> {
    objects_round_trip(&make().await).await?;
    wrong_ids_are_refused(&make().await).await?;
    long_objects_are_refused(&make().await).await?;
    records_are_set_once(&make().await).await?;
    record_limits(&make().await).await?;
    objects_and_records_live_apart(&make().await).await?;
    puts_at_once(&make().await).await?;
    sets_at_once(&make().await).await?;
    clones_share_one_store(&make().await).await?;
    Ok(())
}

/// An object to put: its type, its id and its bytes.
#[derive(Clone)]
struct Object {
    ty: ObjectType,
    id: Hash,
    bytes: Vec<u8>,
}

impl Object {
    fn new(ty: ObjectType, bytes: Vec<u8>) -> Self {
        Self {
            ty,
            id: ty.hash(&bytes),
            bytes,
        }
    }
}

impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {:?} {} ({})",
            self.ty,
            short(self.id),
            bytes(&self.bytes)
        )
    }
}

/// Every type of object this version of Urd knows, found by tag so that a new type is
/// tested as soon as it exists.
fn object_types() -> Vec<ObjectType> {
    (0..=u8::MAX).filter_map(ObjectType::from_tag).collect()
}

/// Two different types, if this version of Urd knows two.
fn two_types() -> Option<(ObjectType, ObjectType)> {
    match object_types()[..] {
        [a, b, ..] => Some((a, b)),
        _ => None,
    }
}

fn first_type() -> Result<ObjectType, Violation> {
    object_types().first().copied().ok_or_else(|| {
        Violation::new(
            Promise::Durable,
            "this version of Urd knows no object type".to_owned(),
        )
    })
}

/// Bytes of a few shapes: empty, one byte, a word, a few kilobytes, and bytes that start
/// like a structured object.
fn sample_bytes() -> Vec<Vec<u8>> {
    vec![
        Vec::new(),
        vec![0],
        b"hello".to_vec(),
        (0..=u8::MAX).cycle().take(3000).collect(),
        vec![0x20, 0x01, 0xa0],
    ]
}

/// Puts `object` and expects `expected`.
async fn expect_put<B: ObjectBackend>(
    store: &B,
    object: &Object,
    expected: Put,
    promise: Promise,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.put(object.ty, object.id, object.bytes.clone()).await;
    ensure!(
        matches!(answer, Ok(put) if put == expected),
        promise,
        "{when}: put of {object} answered {}, not {expected:?}",
        result(&answer, |put| format!("{put:?}"))
    );
    Ok(())
}

/// Expects `get` and `has` to find `object`.
async fn expect_found<B: ObjectBackend>(
    store: &B,
    object: &Object,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.get(object.id).await;
    let shown = result(&answer, |object| found(object.as_ref()));
    match answer {
        Ok(Some(stored)) => {
            ensure!(
                stored.ty == object.ty && stored.bytes == object.bytes,
                Promise::Exact,
                "{when}: get of {object} answered {shown}"
            );
        }
        Ok(None) => {
            return Err(Violation::new(
                Promise::Durable,
                format!("{when}: get of {object}, which was put, answered nothing"),
            ));
        }
        Err(_) => {
            return Err(Violation::new(
                Promise::Durable,
                format!("{when}: get of {object} answered {shown}"),
            ));
        }
    }
    let answer = store.has(object.id).await;
    ensure!(
        matches!(answer, Ok(true)),
        Promise::Has,
        "{when}: get found {object}, but has answered {}",
        result(&answer, ToString::to_string)
    );
    Ok(())
}

/// Expects `get` and `has` to find nothing under `id`. A `get` that finds something
/// breaks `promise`.
async fn expect_absent<B: ObjectBackend>(
    store: &B,
    id: Hash,
    promise: Promise,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.get(id).await;
    ensure!(
        matches!(answer, Ok(None)),
        promise,
        "{when}: get of {}, which no put stored, answered {}",
        short(id),
        result(&answer, |object| found(object.as_ref()))
    );
    let answer = store.has(id).await;
    ensure!(
        matches!(answer, Ok(false)),
        Promise::Has,
        "{when}: get of {} found nothing, but has answered {}",
        short(id),
        result(&answer, ToString::to_string)
    );
    Ok(())
}

/// Sets `key` to `value` and expects `expected`.
async fn expect_set<B: ObjectBackend>(
    store: &B,
    key: &[u8],
    value: &[u8],
    expected: SetOnce,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.set_record(key.to_vec(), value.to_vec()).await;
    ensure!(
        matches!(answer, Ok(set) if set == expected),
        Promise::SetOnce,
        "{when}: set_record({}, {}) answered {}, not {expected:?}",
        bytes(key),
        bytes(value),
        result(&answer, |set| format!("{set:?}"))
    );
    Ok(())
}

/// Sets `key` to `value` and expects the conflict with `existing`.
async fn expect_conflict<B: ObjectBackend>(
    store: &B,
    key: &[u8],
    value: &[u8],
    existing: &[u8],
    when: &str,
) -> Result<(), Violation> {
    let answer = store.set_record(key.to_vec(), value.to_vec()).await;
    ensure!(
        matches!(&answer, Err(error @ StoreError::RecordConflict { key: k, existing: e })
            if k == key && e == existing && error.is_refusal()),
        Promise::SetOnce,
        "{when}: set_record({}, {}) on a key that holds {} answered {}, not a conflict that \
         carries the key and that value",
        bytes(key),
        bytes(value),
        bytes(existing),
        result(&answer, |set| format!("{set:?}"))
    );
    Ok(())
}

/// Expects `record(key)` to answer `expected`; another answer breaks `promise`.
async fn expect_record<B: ObjectBackend>(
    store: &B,
    key: &[u8],
    expected: Option<&[u8]>,
    promise: Promise,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.record(key).await;
    ensure!(
        matches!(&answer, Ok(value) if value.as_deref() == expected),
        promise,
        "{when}: record({}) answered {}, not {}",
        bytes(key),
        result(&answer, |value| value_or_nothing(value.as_deref())),
        value_or_nothing(expected)
    );
    Ok(())
}

/// Objects of every type round-trip, a second put says so, and the same bytes under two
/// types are two objects.
async fn objects_round_trip<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let mut objects = Vec::new();
    for bytes in sample_bytes() {
        // The same bytes under every type, one after the other: each is a new object.
        for ty in object_types() {
            let object = Object::new(ty, bytes.clone());
            expect_absent(store, object.id, Promise::Exact, "before any put").await?;
            expect_put(store, &object, Put::Stored, Promise::PutOnce, "a first put").await?;
            expect_found(store, &object, "after a first put").await?;
            expect_put(
                store,
                &object,
                Put::AlreadyThere,
                Promise::PutOnce,
                "a second put",
            )
            .await?;
            expect_found(store, &object, "after a second put").await?;
            objects.push(object);
        }
    }
    for object in &objects {
        expect_found(store, object, "after every object was put").await?;
    }
    Ok(())
}

/// A put whose bytes don't hash to its id is refused, whatever the id, and stores nothing.
async fn wrong_ids_are_refused<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let ty = first_type()?;
    let kept = Object::new(ty, b"kept".to_vec());
    expect_put(store, &kept, Put::Stored, Promise::PutOnce, "a first put").await?;

    let mut wrong = vec![
        // The id of other bytes.
        (ty, Object::new(ty, b"other".to_vec()).id, b"bytes".to_vec()),
        // An id made up.
        (ty, Hash::from_bytes([0; Hash::LEN]), Vec::new()),
        // The id of an object that is there, with other bytes.
        (ty, kept.id, b"not kept".to_vec()),
    ];
    if let Some((a, b)) = two_types() {
        // The right bytes, under the wrong type.
        wrong.push((b, a.hash(b"bytes"), b"bytes".to_vec()));
    }
    for (ty, given, bytes) in wrong {
        let actual = ty.hash(&bytes);
        let answer = store.put(ty, given, bytes.clone()).await;
        ensure!(
            matches!(&answer, Err(error @ StoreError::WrongId { ty: t, given: g, actual: a })
                if *t == ty && *g == given && *a == actual && error.is_refusal()),
            Promise::Checked,
            "put of a {ty:?} ({}) as {}, whose id is {}, answered {}, not a wrong id that \
             gives both",
            self::bytes(&bytes),
            short(given),
            short(actual),
            result(&answer, |put| format!("{put:?}"))
        );
        if given != kept.id {
            expect_absent(store, given, Promise::Checked, "after a put was refused").await?;
        }
        expect_absent(store, actual, Promise::Checked, "after a put was refused").await?;
    }
    expect_found(store, &kept, "after puts were refused").await
}

/// The largest object is stored, and a longer one refused.
async fn long_objects_are_refused<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let ty = first_type()?;
    let max = usize::try_from(MAX_PAYLOAD_LEN).unwrap_or(usize::MAX);

    // The bytes move into the store, and what comes back is checked by its hash: one copy
    // of 64 MiB at a time, besides the store's.
    let largest = vec![0x5a; max];
    let id = ty.hash(&largest);
    let answer = store.put(ty, id, largest).await;
    ensure!(
        matches!(answer, Ok(Put::Stored)),
        Promise::Checked,
        "put of the largest object, of {max} bytes, answered {}",
        result(&answer, |put| format!("{put:?}"))
    );
    let answer = store.get(id).await;
    ensure!(
        matches!(&answer, Ok(Some(stored))
            if stored.ty == ty && stored.bytes.len() == max && ty.hash(&stored.bytes) == id),
        Promise::Durable,
        "get of the largest object, after it was put, answered {}",
        result(&answer, |object| found(object.as_ref()))
    );
    drop(answer);

    let longer = Object::new(ty, vec![0x5a; max + 1]);
    let answer = store.put(ty, longer.id, longer.bytes).await;
    ensure!(
        matches!(&answer, Err(error @ StoreError::ObjectTooLong { ty: t, id, len })
            if *t == ty && *id == longer.id && *len == max + 1 && error.is_refusal()),
        Promise::Checked,
        "put of an object of {} bytes, one more than the largest, answered {}",
        max + 1,
        result(&answer, |put| format!("{put:?}"))
    );
    expect_absent(
        store,
        longer.id,
        Promise::Checked,
        "after an object too long",
    )
    .await
}

/// A record is set once; the same value again is fine, another is a conflict; an empty
/// value is a value; keys are compared byte for byte.
async fn records_are_set_once<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let key = b"tree/1";
    expect_record(store, key, None, Promise::Record, "before any set").await?;
    expect_set(store, key, b"v1", SetOnce::Stored, "a first set").await?;
    expect_record(store, key, Some(b"v1"), Promise::SetOnce, "after a set").await?;
    expect_set(store, key, b"v1", SetOnce::Same, "the same value again").await?;
    expect_conflict(store, key, b"v2", b"v1", "another value").await?;
    expect_conflict(store, key, b"", b"v1", "an empty value").await?;
    let when = "after conflicts";
    expect_record(store, key, Some(b"v1"), Promise::SetOnce, when).await?;

    expect_set(store, b"empty", b"", SetOnce::Stored, "an empty value").await?;
    let when = "after an empty value was set";
    expect_record(store, b"empty", Some(b""), Promise::Record, when).await?;
    expect_set(store, b"empty", b"", SetOnce::Same, "an empty value again").await?;
    expect_conflict(store, b"empty", b"x", b"", "a value after an empty one").await?;

    // Keys that share a prefix, differ by case or hold zero bytes are other keys.
    let others: [&[u8]; 6] = [b"tree/", b"tree/1\0", b"tree/10", b"Tree/1", &[0], &[0, 0]];
    for other in others {
        let when = "a key that was never set";
        expect_record(store, other, None, Promise::Record, when).await?;
    }
    expect_set(store, b"tree/10", b"v10", SetOnce::Stored, "a longer key").await?;
    expect_set(
        store,
        &[0],
        b"zero",
        SetOnce::Stored,
        "a key of one zero byte",
    )
    .await?;
    let when = "after keys near it were set";
    expect_record(store, key, Some(b"v1"), Promise::SetOnce, when).await?;
    expect_record(store, &[0, 0], None, Promise::Record, when).await?;
    expect_record(store, b"Tree/1", None, Promise::Record, when).await
}

/// Keys of 1 to `MAX_KEY_LEN` bytes and values of up to `MAX_VALUE_LEN` bytes are taken,
/// and nothing else.
async fn record_limits<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    for key in [Vec::new(), vec![b'k'; MAX_KEY_LEN + 1]] {
        let len = key.len();
        let answer = store.set_record(key.clone(), b"v".to_vec()).await;
        ensure!(
            matches!(&answer, Err(error @ StoreError::InvalidKey { len: l })
                if *l == len && error.is_refusal()),
            Promise::SetOnce,
            "set_record with a key of {len} bytes answered {}, not an invalid key",
            result(&answer, |set| format!("{set:?}"))
        );
        let answer = store.record(&key).await;
        ensure!(
            matches!(&answer, Err(error @ StoreError::InvalidKey { len: l })
                if *l == len && error.is_refusal()),
            Promise::Record,
            "record with a key of {len} bytes answered {}, not an invalid key",
            result(&answer, |value| value_or_nothing(value.as_deref()))
        );
    }

    let longest = vec![b'k'; MAX_KEY_LEN];
    expect_set(store, &longest, b"v", SetOnce::Stored, "the longest key").await?;
    let when = "after a set with the longest key";
    expect_record(store, &longest, Some(b"v"), Promise::SetOnce, when).await?;

    let largest = vec![1; MAX_VALUE_LEN];
    expect_set(
        store,
        b"large",
        &largest,
        SetOnce::Stored,
        "the largest value",
    )
    .await?;
    let when = "after a set of the largest value";
    expect_record(store, b"large", Some(&largest), Promise::SetOnce, when).await?;

    let answer = store
        .set_record(b"long".to_vec(), vec![1; MAX_VALUE_LEN + 1])
        .await;
    ensure!(
        matches!(&answer, Err(error @ StoreError::ValueTooLong { key, len })
            if key == b"long" && *len == MAX_VALUE_LEN + 1 && error.is_refusal()),
        Promise::SetOnce,
        "set_record with a value of {} bytes answered {}, not a value too long",
        MAX_VALUE_LEN + 1,
        result(&answer, |set| format!("{set:?}"))
    );
    let when = "after a value too long";
    expect_record(store, b"long", None, Promise::SetOnce, when).await
}

/// A record whose key is the bytes of an id says nothing about the object, and the other
/// way round.
async fn objects_and_records_live_apart<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let ty = first_type()?;
    let object = Object::new(ty, b"apart".to_vec());
    let key = object.id.as_bytes();
    expect_set(
        store,
        key,
        b"a record",
        SetOnce::Stored,
        "a key that is an id",
    )
    .await?;
    let when = "after a record was set under the bytes of its id";
    expect_absent(store, object.id, Promise::Exact, when).await?;
    expect_put(store, &object, Put::Stored, Promise::PutOnce, when).await?;

    let other = Object::new(ty, b"apart too".to_vec());
    expect_put(store, &other, Put::Stored, Promise::PutOnce, "a first put").await?;
    let when = "after an object was put";
    expect_record(store, other.id.as_bytes(), None, Promise::Record, when).await?;
    expect_record(store, key, Some(b"a record"), Promise::SetOnce, when).await
}

/// Many tasks put one object at once: all succeed, at least one stores it. Many objects
/// put at once are all stored. A get made at the same time as a put finds the object or
/// nothing.
async fn puts_at_once<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let ty = first_type()?;
    let clones: Vec<B> = (0..8).map(|_| store.clone()).collect();

    let object = Object::new(ty, b"at once".to_vec());
    let puts = clones
        .iter()
        .map(|clone| boxed(clone.put(object.ty, object.id, object.bytes.clone())))
        .collect();
    let answers = at_once(puts, &forwards(clones.len())).await;
    let mut stored = 0;
    for answer in &answers {
        ensure!(
            answer.is_ok(),
            Promise::Concurrent,
            "of {} puts of {object} at once, one answered {}",
            clones.len(),
            result(answer, |put| format!("{put:?}"))
        );
        if matches!(answer, Ok(Put::Stored)) {
            stored += 1;
        }
    }
    ensure!(
        stored > 0,
        Promise::PutOnce,
        "of {} puts of {object} at once, none said it stored it",
        clones.len()
    );
    expect_found(store, &object, "after puts at once").await?;

    let objects: Vec<Object> = (0..clones.len())
        .map(|i| Object::new(ty, format!("object {i}").into_bytes()))
        .collect();
    let puts = clones
        .iter()
        .zip(&objects)
        .map(|(clone, object)| boxed(clone.put(object.ty, object.id, object.bytes.clone())))
        .collect();
    let answers = at_once(puts, &backwards(clones.len())).await;
    for (object, answer) in objects.iter().zip(&answers) {
        ensure!(
            matches!(answer, Ok(Put::Stored)),
            Promise::Concurrent,
            "put of {object}, at once with puts of other objects, answered {}",
            result(answer, |put| format!("{put:?}"))
        );
        expect_found(store, object, "after puts of many objects at once").await?;
    }

    // Each call says whether its answer is one it may give, and what it was.
    let object = Object::new(ty, b"read at once".to_vec());
    let seen = |answer: Result<Option<Stored>, StoreError>| {
        let fine = match &answer {
            Ok(None) => true,
            Ok(Some(stored)) => stored.ty == object.ty && stored.bytes == object.bytes,
            Err(_) => false,
        };
        (
            fine,
            format!(
                "a get answered {}",
                result(&answer, |object| found(object.as_ref()))
            ),
        )
    };
    let calls = vec![
        boxed(async { seen(clones[0].get(object.id).await) }),
        boxed(async {
            let bytes = object.bytes.clone();
            let answer = clones[1].put(object.ty, object.id, bytes).await;
            let shown = result(&answer, |put| format!("{put:?}"));
            (
                matches!(answer, Ok(Put::Stored)),
                format!("the put answered {shown}"),
            )
        }),
        boxed(async { seen(clones[2].get(object.id).await) }),
    ];
    for (fine, shown) in at_once(calls, &forwards(3)).await {
        ensure!(
            fine,
            Promise::Exact,
            "of gets of {object} at once with its put, {shown}"
        );
    }
    expect_found(store, &object, "after a put and gets at once").await
}

/// Of many tasks that set one key at once to different values, exactly one wins; the
/// others get a conflict that carries its value. Of many that set it to one value, all
/// succeed, and at least one stores it.
async fn sets_at_once<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let clones: Vec<B> = (0..8).map(|_| store.clone()).collect();
    let orders = [forwards(clones.len()), backwards(clones.len())];
    for (round, order) in orders.iter().enumerate() {
        let key = format!("race {round}").into_bytes();
        let values: Vec<Vec<u8>> = (0..clones.len())
            .map(|i| format!("value {i}").into_bytes())
            .collect();
        let sets = clones
            .iter()
            .zip(&values)
            .map(|(clone, value)| boxed(clone.set_record(key.clone(), value.clone())))
            .collect();
        let answers = at_once(sets, order).await;
        let winners: Vec<&Vec<u8>> = values
            .iter()
            .zip(&answers)
            .filter(|(_, answer)| matches!(answer, Ok(SetOnce::Stored)))
            .map(|(value, _)| value)
            .collect();
        let [winner] = winners[..] else {
            return Err(Violation::new(
                Promise::SetOnce,
                format!(
                    "of {} tasks that set {} at once to different values, {} won",
                    clones.len(),
                    bytes(&key),
                    winners.len()
                ),
            ));
        };
        for (value, answer) in values.iter().zip(&answers) {
            if value == winner {
                continue;
            }
            ensure!(
                matches!(answer, Err(StoreError::RecordConflict { key: k, existing })
                    if *k == key && existing == winner),
                Promise::SetOnce,
                "set_record({}, {}) lost a race to {}, and answered {}",
                bytes(&key),
                bytes(value),
                bytes(winner),
                result(answer, |set| format!("{set:?}"))
            );
        }
        let when = "after a race";
        expect_record(store, &key, Some(winner), Promise::SetOnce, when).await?;
    }

    let key = b"same at once".to_vec();
    let sets = clones
        .iter()
        .map(|clone| boxed(clone.set_record(key.clone(), b"same".to_vec())))
        .collect();
    let answers = at_once(sets, &forwards(clones.len())).await;
    for answer in &answers {
        ensure!(
            answer.is_ok(),
            Promise::Concurrent,
            "of {} sets of {} to one value at once, one answered {}",
            clones.len(),
            bytes(&key),
            result(answer, |set| format!("{set:?}"))
        );
    }
    ensure!(
        answers
            .iter()
            .any(|answer| matches!(answer, Ok(SetOnce::Stored))),
        Promise::SetOnce,
        "of {} sets of {} to one value at once, none said it stored it",
        clones.len(),
        bytes(&key)
    );
    let when = "after sets of one value at once";
    expect_record(store, &key, Some(b"same"), Promise::SetOnce, when).await
}

/// What one clone writes, every clone reads, whether it was made before or after.
async fn clones_share_one_store<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let ty = first_type()?;
    let early = store.clone();
    let object = Object::new(ty, b"shared".to_vec());
    expect_put(store, &object, Put::Stored, Promise::PutOnce, "a first put").await?;
    let when = "in a clone made before the put";
    expect_found(&early, &object, when)
        .await
        .map_err(|v| Violation::new(Promise::Concurrent, v.message))?;
    let late = store.clone();
    let when = "in a clone made after the put";
    expect_found(&late, &object, when)
        .await
        .map_err(|v| Violation::new(Promise::Concurrent, v.message))?;
    expect_put(
        &late,
        &object,
        Put::AlreadyThere,
        Promise::Concurrent,
        "a put in a clone of an object put in another",
    )
    .await?;

    expect_set(&early, b"shared", b"v", SetOnce::Stored, "a set in a clone").await?;
    let when = "a record set in another clone";
    expect_record(&late, b"shared", Some(b"v"), Promise::Concurrent, when).await?;
    expect_record(store, b"shared", Some(b"v"), Promise::Concurrent, when).await
}

// ---------------------------------------------------------------------------------------
// Calls made at once
// ---------------------------------------------------------------------------------------

/// A call in progress.
type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn boxed<'a, T>(future: impl Future<Output = T> + Send + 'a) -> Pending<'a, T> {
    Box::pin(future)
}

fn forwards(n: usize) -> Vec<usize> {
    (0..n).collect()
}

fn backwards(n: usize) -> Vec<usize> {
    (0..n).rev().collect()
}

/// Runs `calls` at once in this task, and returns their answers in the order of `calls`.
/// At each round, it polls those not done yet in the order `order` gives, which must hold
/// each index of `calls` once.
async fn at_once<T>(calls: Vec<Pending<'_, T>>, order: &[usize]) -> Vec<T> {
    let outputs = calls.iter().map(|_| None).collect();
    AtOnce {
        calls: calls.into_iter().map(Some).collect(),
        outputs,
        order: order.to_vec(),
    }
    .await
}

struct AtOnce<'a, T> {
    calls: Vec<Option<Pending<'a, T>>>,
    outputs: Vec<Option<T>>,
    order: Vec<usize>,
}

// The calls are pinned in their boxes, and nothing is ever pinned through the fields, so
// the struct may move between polls whatever `T` is.
impl<T> Unpin for AtOnce<'_, T> {}

impl<T> Future for AtOnce<'_, T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<T>> {
        let this = self.get_mut();
        for &i in &this.order {
            let (Some(slot), Some(output)) = (this.calls.get_mut(i), this.outputs.get_mut(i))
            else {
                continue;
            };
            if let Some(call) = slot
                && let Poll::Ready(answer) = call.as_mut().poll(cx)
            {
                *output = Some(answer);
                *slot = None;
            }
        }
        if this.calls.iter().all(Option::is_none) {
            Poll::Ready(
                std::mem::take(&mut this.outputs)
                    .into_iter()
                    .flatten()
                    .collect(),
            )
        } else {
            Poll::Pending
        }
    }
}

// ---------------------------------------------------------------------------------------
// Showing calls and answers
// ---------------------------------------------------------------------------------------

/// The first 12 hexadecimal digits of an id, enough to tell the ids of one run apart.
fn short(id: Hash) -> String {
    let mut text = id.to_string();
    text.truncate(12);
    text
}

/// Short bytes as escaped text; long ones by their length and first bytes.
fn bytes(bytes: &[u8]) -> String {
    match bytes.get(..12) {
        Some(start) if bytes.len() > 16 => {
            format!("{} bytes \"{}…\"", bytes.len(), start.escape_ascii())
        }
        _ => format!("\"{}\"", bytes.escape_ascii()),
    }
}

fn value_or_nothing(value: Option<&[u8]>) -> String {
    value.map_or_else(|| "nothing".to_owned(), bytes)
}

fn found(object: Option<&Stored>) -> String {
    match object {
        Some(stored) => format!("the {:?} {}", stored.ty, bytes(&stored.bytes)),
        None => "nothing".to_owned(),
    }
}

fn result<T>(answer: &Result<T, StoreError>, show: impl Fn(&T) -> String) -> String {
    match answer {
        Ok(value) => show(value),
        Err(error) => format!("the error \"{error}\""),
    }
}
