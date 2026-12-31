//! The tests every [`ObjectBackend`] must pass.
//!
//! Built with the `contract` feature, so that the crates that implement the trait run the
//! same tests in theirs: they take `urd-store` as a dev-dependency with this feature.
//!
//! - [`check`] tests every promise of [`ObjectBackend`] that one process can observe, each
//!   group on a new, empty store; [`check_regions`] tests those of a store that keeps
//!   regions in their namespaces (promise 10). Promise 1 only as "a later `get` finds it": what a crash
//!   keeps is each implementation's business, and so are a damaged copy (promise 4) and a
//!   failure half way (promise 8).
//! - [`agrees_with_model`] draws calls from a seed (puts of new and old objects, wrong
//!   ids, reads of present and absent ids and keys, one at a time and many at once, records
//!   set to the same and to other values, keys and values outside the limits, some calls
//!   made at once) and applies them
//!   to the store and to a [`MemObjects`]. Every answer must agree, and so must what each
//!   holds at the end. It counts the kinds of calls and answers it met in a [`Coverage`].
//!
//! Both return a [`Violation`], which names the promise broken, rather than panic. Both
//! are `async` and bring no runtime: the caller awaits them in its own, real or simulated.
//! The numbers are drawn by a small generator written here, so the feature brings no
//! dependency.
//!
//! # Calls made at once
//!
//! Nothing here spawns a task. Calls made "at once" are futures, each on its own clone of
//! the store, that one task polls in turn, in an order fixed by [`check`] or drawn from
//! the seed by [`agrees_with_model`], until all are done. A store that awaits inside its
//! calls (a disk, a lock, a network) sees them interleave at each `.await`, and a run is a
//! function of its seed. A store whose calls never wait sees them one after the other,
//! which is one of the orders they could take.
//!
//! The answers to calls made at once must be those of the same calls made one at a time,
//! in some order (promise 9), except that of several equal writes, more than one may say
//! `Stored` (promises 3 and 6). [`agrees_with_model`] tries every order of the calls on
//! the model, until one gives the answers the store gave; a step holds four calls at most,
//! so 24 orders.
//!
//! # Example
//!
//! ```
//! use urd_store::MemObjects;
//! use urd_store::contract::{self, Outcome};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! contract::check(async || MemObjects::new()).await?;
//!
//! let coverage = contract::agrees_with_model(MemObjects::new(), 7, 300).await?;
//! assert_eq!(coverage.missing(), []);
//! assert!(coverage.count(Outcome::RecordRace) > 0);
//! # Ok::<(), contract::Violation>(())
//! # }).unwrap();
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Write as _};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use urd_types::Hash;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::object::ObjectType;

use crate::{
    BubbleId, MAX_KEY_LEN, MAX_RECORDS_READ, MAX_VALUE_LEN, MemObjects, Namespace, ObjectBackend,
    Put, RegionId, SetOnce, StoreError, Stored, bubble_records_prefix, check_key, check_records,
};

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
    /// 10: a store that keeps regions keeps each namespace apart, and only the bytes of
    /// files in a region's.
    Namespaces,
    /// 11: a region dropped holds nothing, and the rest is as it was.
    Dropped,
    /// 12: a store that keeps bubbles keeps each of their namespaces apart.
    Bubbles,
    /// 13: a bubble goes through the trash, where it is refused, and from where it is
    /// restored whole or removed for good; nothing else is removed.
    Trash,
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
            Self::Namespaces => 10,
            Self::Dropped => 11,
            Self::Bubbles => 12,
            Self::Trash => 13,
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
    records_read_together(&make().await).await?;
    records_set_together(&make().await).await?;
    objects_and_records_live_apart(&make().await).await?;
    puts_at_once(&make().await).await?;
    sets_at_once(&make().await).await?;
    clones_share_one_store(&make().await).await?;
    Ok(())
}

/// Tests promise 10, and promises 1 to 5 in the namespace of a region, on a store that
/// keeps regions. `make` gives a new, empty store each time it is called.
///
/// # Errors
///
/// The first [`Violation`] found.
pub async fn check_regions<B: ObjectBackend>(
    mut make: impl AsyncFnMut() -> B,
) -> Result<(), Violation> {
    files_round_trip_in_their_region(&make().await).await?;
    namespaces_are_apart(&make().await).await?;
    only_files_live_in_a_region(&make().await).await?;
    a_dropped_region_holds_nothing(&make().await).await?;
    Ok(())
}

/// Tests promises 12 and 13, and promises 1 to 5 in the namespaces of a bubble, on a store
/// that keeps bubbles and regions. `make` gives a new, empty store each time it is called.
///
/// # Errors
///
/// The first [`Violation`] found.
pub async fn check_bubbles<B: ObjectBackend>(
    mut make: impl AsyncFnMut() -> B,
) -> Result<(), Violation> {
    bubbles_are_apart(&make().await).await?;
    a_bubble_in_the_trash_is_refused_until_restored(&make().await).await?;
    only_a_bubble_in_the_trash_is_removed(&make().await).await?;
    a_bubble_counts_its_bytes(&make().await).await?;
    Ok(())
}

/// Two bubbles, `x` and `y`.
fn two_bubbles() -> (BubbleId, BubbleId) {
    (
        BubbleId::from_bytes([0x11; 16]),
        BubbleId::from_bytes([0xee; 16]),
    )
}

/// The namespaces a test of bubbles uses: the public one, a region's, and both in each of
/// two bubbles.
struct Spaces {
    public: Namespace,
    region: Namespace,
    x: Namespace,
    x_region: Namespace,
    y: Namespace,
    y_region: Namespace,
}

impl Spaces {
    fn new() -> Result<Self, Violation> {
        let (x, y) = two_bubbles();
        let (region, _) = two_regions()?;
        Ok(Self {
            public: Namespace::Public,
            x: Namespace::PUBLIC.in_bubble(x),
            x_region: region.in_bubble(x),
            y: Namespace::PUBLIC.in_bubble(y),
            y_region: region.in_bubble(y),
            region,
        })
    }

    fn all(&self) -> [&Namespace; 6] {
        [
            &self.public,
            &self.region,
            &self.x,
            &self.x_region,
            &self.y,
            &self.y_region,
        ]
    }
}

/// Puts `object` in `ns` and expects `expected`, under promise `promise`.
async fn expect_put_as<B: ObjectBackend>(
    store: &B,
    (ns, object): (&Namespace, &Object),
    expected: &Result<Put, StoreError>,
    promise: Promise,
    when: &str,
) -> Result<(), Violation> {
    let answer = store
        .put_in(ns, object.ty, object.id, object.bytes.clone())
        .await;
    ensure!(
        same(&answer, expected),
        promise,
        "{when}: put of {object} in {ns} answered {}, not {}",
        result(&answer, |put| format!("{put:?}")),
        result(expected, |put| format!("{put:?}"))
    );
    Ok(())
}

/// Expects every read of `object` in `ns` (`get_in`, `has_in`, `has_many_in`, `frame_in`)
/// to be refused because the bubble of `ns` is in the trash.
async fn expect_in_trash<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    object: &Object,
    when: &str,
) -> Result<(), Violation> {
    let Some(&bubble) = ns.bubble() else {
        return Ok(());
    };
    let refused =
        |error: &StoreError| matches!(error, StoreError::InTrash { bubble: b } if *b == bubble);
    let get = store.get_in(ns, object.id).await;
    let has = store.has_in(ns, object.id).await;
    let many = store.has_many_in(ns, &[object.id]).await;
    let frame = store.frame_in(ns, object.id).await;
    ensure!(
        get.as_ref().is_err_and(refused)
            && has.as_ref().is_err_and(refused)
            && many.as_ref().is_err_and(refused)
            && frame.as_ref().is_err_and(refused),
        Promise::Trash,
        "{when}: in {ns}, in the trash, get answered {}, has {}, has many {}, frame {}",
        result(&get, |found| self::found(found.as_ref())),
        result(&has, ToString::to_string),
        result(&many, |held| format!("{held:?}")),
        result(&frame, |frame| format!(
            "{:?}",
            frame.as_ref().map(Vec::len)
        ))
    );
    expect_put_as(
        store,
        (ns, object),
        &Err(StoreError::InTrash { bubble }),
        Promise::Trash,
        when,
    )
    .await
}

/// Expects the record `key` to hold `value`, or nothing for `None`.
async fn expect_record_as<B: ObjectBackend>(
    store: &B,
    key: &[u8],
    value: Option<&[u8]>,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.record(key).await;
    ensure!(
        matches!(&answer, Ok(found) if found.as_deref() == value),
        Promise::Trash,
        "{when}: record \"{}\" is {}, not {}",
        key.escape_ascii(),
        result(&answer, |found| value_or_nothing(found.as_deref())),
        value_or_nothing(value)
    );
    Ok(())
}

/// Expects the bubbles in the trash to be `expected`.
async fn expect_trash<B: ObjectBackend>(
    store: &B,
    expected: &[BubbleId],
    when: &str,
) -> Result<(), Violation> {
    let answer = store.bubbles_in_trash().await;
    ensure!(
        matches!(&answer, Ok(held) if held == expected),
        Promise::Trash,
        "{when}: the bubbles in the trash are {}, not {expected:?}",
        result(&answer, |held| format!("{held:?}"))
    );
    Ok(())
}

/// An object put in one namespace of a bubble is found there alone: not in the public
/// namespace, nor a region's, nor the bubble's other namespace, nor another bubble's. A
/// bubble's public part takes every type; a region's namespace in a bubble the bytes of
/// files alone. A put in each namespace of the same object stores a copy in each.
async fn bubbles_are_apart<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let spaces = Spaces::new()?;
    for bytes in sample_bytes() {
        let object = Object::new(ObjectType::Content, bytes);
        for (n, ns) in spaces.all().into_iter().enumerate() {
            expect_put_as(
                store,
                (ns, &object),
                &Ok(Put::Stored),
                Promise::Bubbles,
                "a first put",
            )
            .await?;
            expect_put_as(
                store,
                (ns, &object),
                &Ok(Put::AlreadyThere),
                Promise::Bubbles,
                "a put again",
            )
            .await?;
            for (m, other) in spaces.all().into_iter().enumerate() {
                let when = format!("after puts in the first {} namespaces", n + 1);
                expect_in(store, other, &object, m <= n, &when).await?;
            }
        }
    }
    let tree = Object::new(ObjectType::Tree, vec![0xa0]);
    expect_put_as(
        store,
        (&spaces.x, &tree),
        &Ok(Put::Stored),
        Promise::Bubbles,
        "a tree in a bubble",
    )
    .await?;
    expect_in(store, &spaces.x, &tree, true, "after a tree in a bubble").await?;
    expect_in(
        store,
        &spaces.public,
        &tree,
        false,
        "after a tree in a bubble",
    )
    .await?;
    let Some(region) = spaces.x_region.region().cloned() else {
        return Ok(());
    };
    let refused = Err(StoreError::NotInRegion {
        ty: tree.ty,
        id: tree.id,
        region,
    });
    expect_put_as(
        store,
        (&spaces.x_region, &tree),
        &refused,
        Promise::Bubbles,
        "a tree in a region of a bubble",
    )
    .await?;
    expect_in(
        store,
        &spaces.x_region,
        &tree,
        false,
        "after a tree refused",
    )
    .await
}

/// A bubble dropped is in the trash: every call in its namespaces is refused, its records
/// stay, the rest is as it was; dropped again, it stays there. Restored, it holds what it
/// held; restored again, nothing changes. A bubble that holds nothing goes to the trash
/// too.
async fn a_bubble_in_the_trash_is_refused_until_restored<B: ObjectBackend>(
    store: &B,
) -> Result<(), Violation> {
    let spaces = Spaces::new()?;
    let (x, y) = two_bubbles();
    let object = Object::new(ObjectType::Content, b"unlanded".to_vec());
    for ns in spaces.all() {
        expect_put_as(
            store,
            (ns, &object),
            &Ok(Put::Stored),
            Promise::Bubbles,
            "a put",
        )
        .await?;
    }
    let record = [&bubble_records_prefix(&x)[..], b"tree/1"].concat();
    expect_set(
        store,
        &record,
        b"kept",
        SetOnce::Stored,
        "a record of a bubble",
    )
    .await?;
    expect_trash(store, &[], "in a new store").await?;
    for when in ["after a drop", "after a drop again"] {
        let answer = store.drop_bubbles(&[x]).await;
        ensure!(
            answer.is_ok(),
            Promise::Trash,
            "a drop of bubble {x} answered {}",
            result(&answer, |()| "()".to_owned())
        );
        expect_trash(store, &[x], when).await?;
        expect_in_trash(store, &spaces.x, &object, when).await?;
        expect_in_trash(store, &spaces.x_region, &object, when).await?;
        for ns in [&spaces.public, &spaces.region, &spaces.y, &spaces.y_region] {
            expect_in(store, ns, &object, true, when).await?;
        }
        expect_record_as(store, &record, Some(b"kept"), when).await?;
    }
    for (when, restored) in [("a restore", true), ("a restore again", false)] {
        let answer = store.restore_bubble(&x).await;
        ensure!(
            matches!(answer, Ok(done) if done == restored),
            Promise::Trash,
            "{when} of bubble {x} answered {}, not {restored}",
            result(&answer, ToString::to_string)
        );
        expect_trash(store, &[], when).await?;
        for ns in spaces.all() {
            expect_in(store, ns, &object, true, when).await?;
        }
        expect_record_as(store, &record, Some(b"kept"), when).await?;
    }
    // A bubble nothing was ever put in.
    let empty = Namespace::PUBLIC.in_bubble(BubbleId::from_bytes([0x55; 16]));
    let Some(&bubble) = empty.bubble() else {
        return Ok(());
    };
    let dropped = store.drop_bubbles(&[bubble, y]).await;
    ensure!(
        dropped.is_ok(),
        Promise::Trash,
        "a drop of two bubbles answered {}",
        result(&dropped, |()| "()".to_owned())
    );
    let mut both = vec![bubble, y];
    both.sort();
    expect_trash(store, &both, "after a drop of an empty bubble").await?;
    expect_in_trash(store, &empty, &object, "an empty bubble dropped").await?;
    expect_in_trash(
        store,
        &spaces.y_region,
        &object,
        "a bubble dropped with another",
    )
    .await?;
    let answer = store.restore_bubble(&bubble).await;
    ensure!(
        matches!(answer, Ok(true)),
        Promise::Trash,
        "a restore of an empty bubble answered {}",
        result(&answer, ToString::to_string)
    );
    expect_in(store, &empty, &object, false, "an empty bubble restored").await?;
    expect_trash(store, &[y], "after a restore of an empty bubble").await
}

/// Removing bubbles removes those in the trash alone: a bubble not in the trash keeps its
/// objects and its records. A bubble removed holds nothing, records included, and is no
/// longer in the trash nor restored; a put in it afterwards stores again. The rest is as
/// it was.
async fn only_a_bubble_in_the_trash_is_removed<B: ObjectBackend>(
    store: &B,
) -> Result<(), Violation> {
    let spaces = Spaces::new()?;
    let (x, y) = two_bubbles();
    let object = Object::new(ObjectType::Content, b"unlanded".to_vec());
    for ns in spaces.all() {
        expect_put_as(
            store,
            (ns, &object),
            &Ok(Put::Stored),
            Promise::Bubbles,
            "a put",
        )
        .await?;
    }
    let record = |bubble: &BubbleId| [&bubble_records_prefix(bubble)[..], b"tree/1"].concat();
    let public_record = b"tree/1".to_vec();
    for key in [record(&x), record(&y), public_record.clone()] {
        expect_set(store, &key, b"kept", SetOnce::Stored, "a record").await?;
    }
    let removed = store.remove_bubbles(&[x, y]).await;
    ensure!(
        removed.is_ok(),
        Promise::Trash,
        "a removal of two bubbles not in the trash answered {}",
        result(&removed, |()| "()".to_owned())
    );
    for ns in spaces.all() {
        expect_in(
            store,
            ns,
            &object,
            true,
            "after a removal of bubbles not in the trash",
        )
        .await?;
    }
    for key in [record(&x), record(&y)] {
        expect_record_as(
            store,
            &key,
            Some(b"kept"),
            "after a removal of bubbles not in the trash",
        )
        .await?;
    }
    let dropped = store.drop_bubbles(&[x]).await;
    ensure!(
        dropped.is_ok(),
        Promise::Trash,
        "a drop answered {}",
        result(&dropped, |()| "()".to_owned())
    );
    for when in ["after a removal", "after a removal again"] {
        let removed = store.remove_bubbles(&[x, y]).await;
        ensure!(
            removed.is_ok(),
            Promise::Trash,
            "{when}: it answered {}",
            result(&removed, |()| "()".to_owned())
        );
        expect_trash(store, &[], when).await?;
        expect_in(store, &spaces.x, &object, false, when).await?;
        expect_in(store, &spaces.x_region, &object, false, when).await?;
        for ns in [&spaces.public, &spaces.region, &spaces.y, &spaces.y_region] {
            expect_in(store, ns, &object, true, when).await?;
        }
        expect_record_as(store, &record(&x), None, when).await?;
        expect_record_as(store, &record(&y), Some(b"kept"), when).await?;
        expect_record_as(store, &public_record, Some(b"kept"), when).await?;
    }
    let answer = store.restore_bubble(&x).await;
    ensure!(
        matches!(answer, Ok(false)),
        Promise::Trash,
        "a restore of a bubble removed answered {}",
        result(&answer, ToString::to_string)
    );
    expect_put_as(
        store,
        (&spaces.x, &object),
        &Ok(Put::Stored),
        Promise::Trash,
        "a put after a removal",
    )
    .await?;
    expect_in(
        store,
        &spaces.x,
        &object,
        true,
        "after a put after a removal",
    )
    .await
}

/// A bubble that holds nothing takes no byte; one that holds objects takes some, in the
/// trash as out of it; removed, it takes none.
async fn a_bubble_counts_its_bytes<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let spaces = Spaces::new()?;
    let (x, _) = two_bubbles();
    let bytes = async |when: &str, held: bool| -> Result<(), Violation> {
        let answer = store.bubble_bytes(&x).await;
        ensure!(
            matches!(answer, Ok(n) if (n > 0) == held),
            Promise::Trash,
            "{when}: bubble {x} takes {} bytes",
            result(&answer, ToString::to_string)
        );
        Ok(())
    };
    bytes("in a new store", false).await?;
    let object = Object::new(ObjectType::Content, b"unlanded".to_vec());
    expect_put_as(
        store,
        (&spaces.public, &object),
        &Ok(Put::Stored),
        Promise::Bubbles,
        "a put",
    )
    .await?;
    bytes("after a put in the public namespace", false).await?;
    expect_put_as(
        store,
        (&spaces.x_region, &object),
        &Ok(Put::Stored),
        Promise::Bubbles,
        "a put",
    )
    .await?;
    bytes("after a put in the bubble", true).await?;
    let dropped = store.drop_bubbles(&[x]).await;
    ensure!(
        dropped.is_ok(),
        Promise::Trash,
        "a drop answered {}",
        result(&dropped, |()| "()".to_owned())
    );
    bytes("in the trash", true).await?;
    let removed = store.remove_bubbles(&[x]).await;
    ensure!(
        removed.is_ok(),
        Promise::Trash,
        "a removal answered {}",
        result(&removed, |()| "()".to_owned())
    );
    bytes("after a removal", false).await
}

/// The regions the store says it holds, expected to be `expected`.
async fn expect_held<B: ObjectBackend>(
    store: &B,
    expected: &[&Namespace],
    when: &str,
) -> Result<(), Violation> {
    let expected: Vec<RegionId> = expected
        .iter()
        .filter_map(|ns| ns.region().cloned())
        .collect();
    let answer = store.regions_held().await;
    ensure!(
        matches!(&answer, Ok(held) if *held == expected),
        Promise::Dropped,
        "{when}: the regions held are {}, not {expected:?}",
        result(&answer, |held| format!("{held:?}"))
    );
    Ok(())
}

/// A region dropped holds nothing, neither objects nor records under its prefix, and is no
/// longer held; the public namespace, another region and the other records are as they
/// were; a drop again changes nothing, and a put afterwards stores again. A region that
/// holds a record alone is held.
async fn a_dropped_region_holds_nothing<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let (a, b) = two_regions()?;
    let public = Namespace::PUBLIC;
    let objects: Vec<Object> = sample_bytes()
        .into_iter()
        .map(|bytes| Object::new(ObjectType::Content, bytes))
        .collect();
    expect_held(store, &[], "in a new store").await?;
    let record = |ns: &Namespace| match ns.region() {
        Some(region) => [&crate::region_records_prefix(region)[..], b"info"].concat(),
        None => b"content/info".to_vec(),
    };
    for ns in [public, &a, &b] {
        let answer = store.set_record(record(ns), b"held".to_vec()).await;
        ensure!(
            matches!(answer, Ok(SetOnce::Stored)),
            Promise::SetOnce,
            "a record of {ns} answered {}",
            result(&answer, |set| format!("{set:?}"))
        );
    }
    expect_held(store, &[&a, &b], "after a record in each of two regions").await?;
    for object in &objects {
        for ns in [public, &a, &b] {
            expect_put_in(store, ns, object, Put::Stored, "a put before a drop").await?;
        }
    }
    expect_held(store, &[&a, &b], "after puts in two regions").await?;
    let Some(region) = a.region() else {
        return Ok(());
    };
    for when in ["after a drop", "after a drop again"] {
        let answer = store.drop_region(region).await;
        ensure!(
            answer.is_ok(),
            Promise::Dropped,
            "a drop of {a} answered {}",
            result(&answer, |()| "()".to_owned())
        );
        expect_held(store, &[&b], when).await?;
        for object in &objects {
            expect_in(store, &a, object, false, when).await?;
            expect_in(store, &b, object, true, when).await?;
            expect_in(store, public, object, true, when).await?;
        }
        for (ns, held) in [(&a, false), (&b, true), (public, true)] {
            let answer = store.record(&record(ns)).await;
            ensure!(
                matches!(&answer, Ok(found) if found.is_some() == held),
                Promise::Dropped,
                "{when}: the record of {ns} is {}",
                result(&answer, |found| if found.is_some() {
                    "there"
                } else {
                    "absent"
                }
                .to_owned())
            );
        }
    }
    let object = &objects[0];
    expect_put_in(store, &a, object, Put::Stored, "a put after a drop").await?;
    expect_in(store, &a, object, true, "after a put after a drop").await?;
    expect_held(store, &[&a, &b], "after a put after a drop").await
}

/// The namespaces of two regions, `a` and `b`.
fn two_regions() -> Result<(Namespace, Namespace), Violation> {
    let region = |id| {
        RegionId::new(id).map(Namespace::Region).map_err(|error| {
            Violation::new(Promise::Namespaces, format!("no region {id:?}: {error}"))
        })
    };
    Ok((region("a")?, region("b-2")?))
}

/// Puts `object` in `ns` and expects `expected`.
async fn expect_put_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    object: &Object,
    expected: Put,
    when: &str,
) -> Result<(), Violation> {
    let answer = store
        .put_in(ns, object.ty, object.id, object.bytes.clone())
        .await;
    ensure!(
        matches!(answer, Ok(put) if put == expected),
        Promise::Namespaces,
        "{when}: put of {object} in {ns} answered {}, not {expected:?}",
        result(&answer, |put| format!("{put:?}"))
    );
    Ok(())
}

/// Expects `get_in`, `frame_in` and `has_in` to find `object` in `ns`, or nothing if
/// `found` is false.
async fn expect_in<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    object: &Object,
    found: bool,
    when: &str,
) -> Result<(), Violation> {
    let answer = store.get_in(ns, object.id).await;
    let shown = result(&answer, |object| self::found(object.as_ref()));
    let right = match &answer {
        Ok(Some(stored)) => found && stored.ty == object.ty && stored.bytes == object.bytes,
        Ok(None) => !found,
        Err(_) => false,
    };
    let expected = if found { "the object" } else { "nothing" };
    ensure!(
        right,
        Promise::Namespaces,
        "{when}: get of {object} in {ns} answered {shown}, not {expected}"
    );
    let answer = store.has_in(ns, object.id).await;
    ensure!(
        matches!(answer, Ok(has) if has == found),
        Promise::Has,
        "{when}: get of {object} in {ns} answered {shown}, but has answered {}",
        result(&answer, ToString::to_string)
    );
    let answer = store.frame_in(ns, object.id).await;
    let right = match &answer {
        Ok(Some(frame)) => {
            found
                && urd_types::frame::decode(frame).is_ok_and(|(frame, _)| {
                    // A compressed payload is the store's to unpack: its length is checked.
                    frame.id == object.id
                        && frame.tag == object.ty.tag()
                        && usize::try_from(frame.raw_len).is_ok_and(|len| len == object.bytes.len())
                        && (frame.codec != urd_types::frame::Codec::None
                            || frame.payload == object.bytes.as_slice())
                })
        }
        Ok(None) => !found,
        Err(_) => false,
    };
    ensure!(
        right,
        Promise::Namespaces,
        "{when}: frame of {object} in {ns} answered {}, not {expected}",
        result(&answer, |frame| frame.as_ref().map_or(
            "nothing".to_owned(),
            |frame| format!("{} bytes", frame.len())
        ))
    );
    Ok(())
}

/// Contents and chunks put in a region are found there, and a second put says so; the
/// public namespace and another region hold nothing of them.
async fn files_round_trip_in_their_region<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let (a, b) = two_regions()?;
    let mut objects = Vec::new();
    for bytes in sample_bytes() {
        for ty in [ObjectType::Content, ObjectType::Chunk] {
            let object = Object::new(ty, bytes.clone());
            expect_in(store, &a, &object, false, "before any put").await?;
            expect_put_in(store, &a, &object, Put::Stored, "a first put").await?;
            expect_in(store, &a, &object, true, "after a first put").await?;
            expect_put_in(store, &a, &object, Put::AlreadyThere, "a second put").await?;
            expect_in(store, &a, &object, true, "after a second put").await?;
            expect_absent(
                store,
                object.id,
                Promise::Namespaces,
                "after a put in a region",
            )
            .await?;
            expect_in(
                store,
                Namespace::PUBLIC,
                &object,
                false,
                "after a put in a region",
            )
            .await?;
            expect_in(store, &b, &object, false, "after a put in another region").await?;
            objects.push(object);
        }
    }
    for object in &objects {
        expect_in(store, &a, object, true, "after every object was put").await?;
    }
    // A wrong id is refused in a region as in the public namespace.
    let object = Object::new(ObjectType::Content, b"right".to_vec());
    let answer = store
        .put_in(&a, ObjectType::Content, object.id, b"wrong".to_vec())
        .await;
    ensure!(
        matches!(answer, Err(StoreError::WrongId { .. })),
        Promise::Checked,
        "a put in {a} of bytes that don't hash to their id answered {}",
        result(&answer, |put| format!("{put:?}"))
    );
    expect_in(store, &a, &object, false, "after a put refused").await
}

/// The same bytes put in the public namespace and in two regions are three copies: each put
/// stores, and each namespace finds its own.
async fn namespaces_are_apart<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let (a, b) = two_regions()?;
    let object = Object::new(ObjectType::Content, b"the same bytes".to_vec());
    let public = Namespace::PUBLIC;
    expect_put(
        store,
        &object,
        Put::Stored,
        Promise::PutOnce,
        "a public put",
    )
    .await?;
    expect_in(store, &a, &object, false, "after a public put").await?;
    expect_in(store, public, &object, true, "after a public put").await?;
    expect_put_in(
        store,
        &a,
        &object,
        Put::Stored,
        "a put in a region after a public one",
    )
    .await?;
    expect_put_in(store, &b, &object, Put::Stored, "a put in a second region").await?;
    expect_put_in(
        store,
        public,
        &object,
        Put::AlreadyThere,
        "a public put again",
    )
    .await?;
    for ns in [public, &a, &b] {
        expect_in(store, ns, &object, true, "after a put in each namespace").await?;
    }
    expect_found(store, &object, "after a put in each namespace").await?;
    // A frame given with an object in a region stores it there alone.
    let framed = Object::new(
        ObjectType::Chunk,
        (0..=u8::MAX).cycle().take(5000).collect(),
    );
    let frame = whole(&framed)?;
    let answer = store
        .put_frame_in(&b, framed.ty, framed.id, framed.bytes.clone(), frame)
        .await;
    ensure!(
        matches!(answer, Ok(Put::Stored)),
        Promise::Namespaces,
        "a put of {framed} with its frame in {b} answered {}",
        result(&answer, |put| format!("{put:?}"))
    );
    expect_in(store, &b, &framed, true, "after a put with its frame").await?;
    expect_in(
        store,
        &a,
        &framed,
        false,
        "after a put with its frame in another region",
    )
    .await?;
    let both = [framed.id, object.id];
    for (ns, expected) in [
        (public, [false, true]),
        (&a, [false, true]),
        (&b, [true, true]),
    ] {
        expect_many(store, ns, &both, &expected, "after a put in each namespace").await?;
    }
    expect_absent(
        store,
        framed.id,
        Promise::Namespaces,
        "after a put with its frame in a region",
    )
    .await
}

/// The frame of `object`, whole.
fn whole(object: &Object) -> Result<Vec<u8>, Violation> {
    let frame = urd_types::frame::Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: urd_types::frame::Codec::None,
        raw_len: u32::try_from(object.bytes.len()).unwrap_or(u32::MAX),
        payload: &object.bytes,
    };
    let mut bytes = Vec::new();
    urd_types::frame::encode(&frame, &mut bytes).map_err(|error| {
        Violation::new(
            Promise::Namespaces,
            format!("no frame of {object}: {error}"),
        )
    })?;
    Ok(bytes)
}

/// Trees, changesets and lists of file changes are refused in a region, and nothing is
/// stored, there or in the public namespace.
async fn only_files_live_in_a_region<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let (a, _) = two_regions()?;
    for ty in object_types() {
        if a.admits(ty) {
            continue;
        }
        let object = Object::new(ty, vec![0x20, 0x01, 0xa0]);
        let answer = store.put_in(&a, ty, object.id, object.bytes.clone()).await;
        ensure!(
            matches!(&answer, Err(StoreError::NotInRegion { ty: refused, id, region })
                if *refused == ty && *id == object.id && Some(region) == a.region()),
            Promise::Namespaces,
            "a put of {object} in {a} answered {}, not a refusal",
            result(&answer, |put| format!("{put:?}"))
        );
        expect_in(store, &a, &object, false, "after a put refused").await?;
        expect_absent(
            store,
            object.id,
            Promise::Namespaces,
            "after a put refused in a region",
        )
        .await?;
    }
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
    // Many at once, as each: in another order, one twice, one never put.
    let never = Object::new(first_type()?, b"never put".to_vec());
    let mut ids: Vec<Hash> = objects.iter().rev().map(|object| object.id).collect();
    ids.insert(ids.len() / 2, never.id);
    if let Some(first) = objects.first() {
        ids.push(first.id);
    }
    let expected: Vec<bool> = ids.iter().map(|id| *id != never.id).collect();
    expect_many(
        store,
        Namespace::PUBLIC,
        &ids,
        &expected,
        "after every object was put",
    )
    .await?;
    expect_many(store, Namespace::PUBLIC, &[], &[], "with no id").await
}

/// Expects `has_many_in` to answer `expected` for `ids` in `ns`.
async fn expect_many<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    ids: &[Hash],
    expected: &[bool],
    when: &str,
) -> Result<(), Violation> {
    let answer = store.has_many_in(ns, ids).await;
    ensure!(
        matches!(&answer, Ok(held) if held == expected),
        Promise::Has,
        "{when}: has of {} ids at once in {ns} answered {}, not {expected:?}",
        ids.len(),
        result(&answer, |held| format!("{held:?}"))
    );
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

/// Expects `records(keys)` to answer what `record` answers for each key, one after the
/// other, in the order of the keys.
async fn expect_records<B: ObjectBackend>(
    store: &B,
    keys: &[Vec<u8>],
    when: &str,
) -> Result<(), Violation> {
    let answer = store.records(keys).await;
    let mut expected = Vec::with_capacity(keys.len());
    for key in keys {
        let one = store.record(key).await;
        let Ok(value) = one else {
            return Err(Violation::new(
                Promise::Record,
                format!(
                    "{when}: record({}) answered {}",
                    bytes(key),
                    result(&one, |value| value_or_nothing(value.as_deref()))
                ),
            ));
        };
        expected.push(value);
    }
    ensure!(
        matches!(&answer, Ok(values) if *values == expected),
        Promise::Record,
        "{when}: records of {} keys ({}) answered {}, and record of each, one after the \
         other, {}",
        keys.len(),
        listed(keys),
        result(&answer, |values| values_or_nothing(values)),
        values_or_nothing(&expected)
    );
    Ok(())
}

/// Many records read at once are what a read of each gives, in the order of the keys: for
/// no key, a key twice, keys never set, an empty value, keys out of order, and the longest
/// list. A list too long, and a list that holds a key outside the limits, are refused.
async fn records_read_together<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let set: [(&[u8], &[u8]); 4] = [
        (b"r/a", b"1"),
        (b"r/b", b""),
        (b"r/c", b"3"),
        (&[0], b"zero"),
    ];
    for (key, value) in set {
        let when = "a record to read with others";
        expect_set(store, key, value, SetOnce::Stored, when).await?;
    }
    let some: [&[u8]; 5] = [b"r/c", b"r/none", b"r/a", b"r/b", &[0]];
    let lists: [Vec<Vec<u8>>; 5] = [
        Vec::new(),
        vec![b"r/b".to_vec()],
        vec![b"r/x".to_vec()],
        // Out of order, a key twice, a key never set, a key that holds nothing.
        vec![
            b"r/c".to_vec(),
            b"r/x".to_vec(),
            b"r/a".to_vec(),
            b"r/c".to_vec(),
            vec![0],
            b"r/b".to_vec(),
        ],
        (0..MAX_RECORDS_READ)
            .map(|i| some[i % some.len()].to_vec())
            .collect(),
    ];
    for keys in &lists {
        expect_records(store, keys, "records read at once").await?;
    }
    let longest = vec![b'k'; MAX_KEY_LEN];
    expect_set(store, &longest, b"v", SetOnce::Stored, "the longest key").await?;
    let keys = [longest, b"r/a".to_vec()];
    expect_records(store, &keys, "the longest key, read with another").await?;

    let too_many = vec![b"r/a".to_vec(); MAX_RECORDS_READ + 1];
    let answer = store.records(&too_many).await;
    ensure!(
        matches!(&answer, Err(error @ StoreError::TooManyKeys { count, max })
            if *count == MAX_RECORDS_READ + 1 && *max == MAX_RECORDS_READ
                && error.is_refusal()),
        Promise::Record,
        "records of {} keys, one more than the most, answered {}, not too many keys",
        MAX_RECORDS_READ + 1,
        result(&answer, |values| values_or_nothing(values))
    );
    for bad in [Vec::new(), vec![b'k'; MAX_KEY_LEN + 1]] {
        let len = bad.len();
        let keys = vec![b"r/a".to_vec(), bad, b"r/b".to_vec()];
        let answer = store.records(&keys).await;
        ensure!(
            matches!(&answer, Err(error @ StoreError::InvalidKey { len: l })
                if *l == len && error.is_refusal()),
            Promise::Record,
            "records of three keys, one of {len} bytes, answered {}, not an invalid key",
            result(&answer, |values| values_or_nothing(values))
        );
    }
    Ok(())
}

/// Many records set at once are what a set of each, one after the other, does and says:
/// for no record, new keys, keys set to the same value, a key given twice, a key set again
/// to another value in the middle (a conflict, those before it set, none after), lists
/// longer and larger than a store may write in one go, and a conflict past the first part
/// of such a list. A list that holds a record outside the limits is refused whole.
async fn records_set_together<B: ObjectBackend>(store: &B) -> Result<(), Violation> {
    let record = |key: &str, value: &str| (key.as_bytes().to_vec(), value.as_bytes().to_vec());
    let lists: Vec<(&str, Vec<Record>)> = vec![
        ("no record", Vec::new()),
        ("new keys", vec![record("s/a", "1"), record("s/b", "")]),
        (
            "the same values again, around a new key",
            vec![record("s/a", "1"), record("s/c", "3"), record("s/b", "")],
        ),
        (
            "a key set again to another value in the middle",
            vec![record("s/d", "4"), record("s/a", "9"), record("s/e", "5")],
        ),
        (
            "a key given twice, with one value",
            vec![record("s/f", "6"), record("s/f", "6")],
        ),
        (
            "a key given twice, with two values",
            vec![record("s/g", "7"), record("s/g", "8"), record("s/h", "8")],
        ),
        (
            "a key too long among others",
            vec![
                record("s/i", "1"),
                (vec![b'k'; MAX_KEY_LEN + 1], b"1".to_vec()),
                record("s/j", "1"),
            ],
        ),
        (
            "an empty key among others",
            vec![record("s/i", "1"), (Vec::new(), b"1".to_vec())],
        ),
        (
            "a value too long among others",
            vec![
                record("s/i", "1"),
                record("s/j", "1"),
                (b"s/k".to_vec(), vec![b'v'; MAX_VALUE_LEN + 1]),
            ],
        ),
        (
            "more records than a transaction of 1,024 operations holds",
            (0..1_100)
                .map(|n| {
                    (
                        format!("s/many/{n:04}").into_bytes(),
                        n.to_string().into_bytes(),
                    )
                })
                .collect(),
        ),
        (
            "more bytes than a transaction of 4 MiB holds",
            (0..100)
                .map(|n| {
                    (
                        format!("s/large/{n:03}").into_bytes(),
                        vec![b'0' + (n % 10); 60 << 10],
                    )
                })
                .collect(),
        ),
        (
            "a conflict past the first thousand records",
            (0..1_100)
                .map(|n| {
                    let key = if n == 1_050 {
                        b"s/a".to_vec()
                    } else {
                        format!("s/more/{n:04}").into_bytes()
                    };
                    (key, b"x".to_vec())
                })
                .collect(),
        ),
    ];
    for (when, records) in lists {
        expect_set_records(store, records, when).await?;
    }
    Ok(())
}

/// A record to set: its key and its value.
type Record = (Vec<u8>, Vec<u8>);

/// Expects `set_records(records)` to do and answer what `set_record` of each, one after
/// the other until one fails, does and answers on a store that holds what `store` holds
/// under their keys; and `store` to hold the same under each key after.
async fn expect_set_records<B: ObjectBackend>(
    store: &B,
    records: Vec<(Vec<u8>, Vec<u8>)>,
    when: &str,
) -> Result<(), Violation> {
    let model = MemObjects::new();
    for (key, _) in &records {
        if let Ok(Some(value)) = store.record(key).await {
            let _ = model.set_record(key.clone(), value).await;
        }
    }
    let answer = store.set_records(records.clone()).await;
    let expected = set_one_by_one(&model, &records).await;
    let show = |answer: &Result<Vec<SetOnce>, StoreError>| {
        result(answer, |sets| {
            let shown: Vec<String> = sets.iter().take(8).map(|set| format!("{set:?}")).collect();
            format!("[{}, … {} in all]", shown.join(", "), sets.len())
        })
    };
    ensure!(
        same(&answer, &expected),
        Promise::SetOnce,
        "{when}: set_records of {} records answered {}, and set_record of each, one after the \
         other, {}",
        records.len(),
        show(&answer),
        show(&expected)
    );
    for (key, _) in &records {
        if check_key(key).is_err() {
            continue;
        }
        let (held, modelled) = (store.record(key).await, model.record(key).await);
        ensure!(
            same(&held, &modelled),
            Promise::SetOnce,
            "{when}: after set_records, record({}) answered {}, and after set_record of \
             each, {}",
            bytes(key),
            result(&held, |value| value_or_nothing(value.as_deref())),
            result(&modelled, |value| value_or_nothing(value.as_deref()))
        );
    }
    Ok(())
}

/// What `set_records(records)` does and answers, made of calls of `set_record` on `model`,
/// one after the other: a list that holds a record outside the limits refused whole, then
/// each record set until one fails.
async fn set_one_by_one(
    model: &MemObjects,
    records: &[(Vec<u8>, Vec<u8>)],
) -> Result<Vec<SetOnce>, StoreError> {
    check_records(records)?;
    let mut answers = Vec::with_capacity(records.len());
    for (key, value) in records {
        answers.push(model.set_record(key.clone(), value.clone()).await?);
    }
    Ok(answers)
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
// `agrees_with_model`
// ---------------------------------------------------------------------------------------

/// A kind of call and answer that [`agrees_with_model`] can draw. [`Coverage`] counts them,
/// so that a test can check a run reached each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Outcome {
    /// A `put` stored the object.
    PutStored,
    /// A `put` found the object there already.
    PutAlreadyThere,
    /// A `put` was refused for a wrong id.
    PutWrongId,
    /// A `get` found the object.
    GetFound,
    /// A `get` found nothing.
    GetAbsent,
    /// A `has` said yes.
    HasTrue,
    /// A `has` said no.
    HasFalse,
    /// A `set_record` stored the value.
    SetStored,
    /// A `set_record` found the same value there.
    SetSame,
    /// A `set_record` found another value there.
    SetConflict,
    /// A `record` found a value.
    RecordFound,
    /// A `record` found nothing.
    RecordAbsent,
    /// A `records` read many records at once.
    RecordsRead,
    /// A `set_records` set many records at once.
    RecordsSet,
    /// A key outside the limits was refused.
    KeyRefused,
    /// A value too long was refused.
    ValueRefused,
    /// Several calls were made at once.
    AtOnce,
    /// Several calls at once put one object that was not there.
    PutRace,
    /// Several calls at once set one key that had no value to different values.
    RecordRace,
}

impl Outcome {
    /// Every outcome.
    pub const ALL: [Self; 19] = [
        Self::PutStored,
        Self::PutAlreadyThere,
        Self::PutWrongId,
        Self::GetFound,
        Self::GetAbsent,
        Self::HasTrue,
        Self::HasFalse,
        Self::SetStored,
        Self::SetSame,
        Self::SetConflict,
        Self::RecordFound,
        Self::RecordAbsent,
        Self::RecordsRead,
        Self::RecordsSet,
        Self::KeyRefused,
        Self::ValueRefused,
        Self::AtOnce,
        Self::PutRace,
        Self::RecordRace,
    ];
}

/// How often a run of [`agrees_with_model`] met each [`Outcome`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    counts: BTreeMap<Outcome, u64>,
}

impl Coverage {
    /// How often the run met `outcome`.
    pub fn count(&self, outcome: Outcome) -> u64 {
        self.counts.get(&outcome).copied().unwrap_or(0)
    }

    /// The outcomes the run never met.
    pub fn missing(&self) -> Vec<Outcome> {
        Outcome::ALL
            .into_iter()
            .filter(|&outcome| self.count(outcome) == 0)
            .collect()
    }

    /// Adds the counts of `other` to these.
    pub fn add(&mut self, other: &Self) {
        for (&outcome, &count) in &other.counts {
            let total = self.counts.entry(outcome).or_insert(0);
            *total = total.saturating_add(count);
        }
    }

    fn note(&mut self, outcome: Outcome) {
        let total = self.counts.entry(outcome).or_insert(0);
        *total = total.saturating_add(1);
    }
}

/// Applies `steps` steps drawn from `seed` to `store` and to a new [`MemObjects`], and
/// checks that every answer agrees, and that at the end both hold the same objects and
/// records under every id and key the run named. `store` must be empty.
///
/// A step is one call, or a few made at once. The run is a function of `seed`: the same
/// seed draws the same calls, in the same order, and makes them at once in the same
/// order.
///
/// # Errors
///
/// The first [`Violation`] found, with the seed and the step.
pub async fn agrees_with_model<B: ObjectBackend>(
    store: B,
    seed: u64,
    steps: usize,
) -> Result<Coverage, Violation> {
    let model = MemObjects::new();
    let mut world = World::new(seed);
    let mut coverage = Coverage::default();
    for step in 0..steps {
        let calls = world.step();
        let order = world.order(calls.len());
        let clones: Vec<B> = calls.iter().map(|_| store.clone()).collect();
        let pending = clones
            .iter()
            .zip(&calls)
            .map(|(clone, call)| boxed(call.run(clone)))
            .collect();
        let answers = at_once(pending, &order).await;

        let before = Before::read(&model, &calls).await;
        let Some(serial) = before.serial_order(&calls, &answers).await else {
            return Err(disagreement(seed, step, &calls, &order, &answers, &before).await);
        };
        for &i in &serial {
            if let Some(call) = calls.get(i) {
                call.run_model(&model).await;
            }
        }
        coverage.note_step(&calls, &answers, &before);
    }
    same_holdings(&store, &model, &world, seed).await?;
    Ok(coverage)
}

/// Builds the violation for a step whose answers no order of its calls gives.
async fn disagreement(
    seed: u64,
    step: usize,
    calls: &[Call],
    order: &[usize],
    answers: &[Answer],
    before: &Before,
) -> Violation {
    if let ([call], [answer]) = (calls, answers) {
        let expected = call.run_model(&before.restore().await).await;
        return Violation::new(
            call.promise(answer, &expected),
            format!("seed {seed}, step {step}: {call} answered {answer}, and the model {expected}"),
        );
    }
    let mut message = format!(
        "seed {seed}, step {step}: no order of these calls, made at once and polled in the \
         order {order:?}, gives their answers in the model:"
    );
    for (call, answer) in calls.iter().zip(answers) {
        // Writing to a `String` can't fail.
        let _ = write!(message, "\n  {call} answered {answer}");
    }
    Violation::new(Promise::Concurrent, message)
}

/// Checks that `store` and `model` answer `get`, `has` and `record` alike for every id
/// and key the run named.
async fn same_holdings<B: ObjectBackend>(
    store: &B,
    model: &MemObjects,
    world: &World,
    seed: u64,
) -> Result<(), Violation> {
    for &id in &world.ids {
        for call in [Call::Get(id), Call::Has(id)] {
            let (answer, expected) = (call.run(store).await, call.run(model).await);
            ensure!(
                answer.agrees(&expected, false),
                call.promise(&answer, &expected),
                "seed {seed}, at the end: {call} answered {answer}, and the model {expected}"
            );
        }
    }
    for key in &world.keys {
        let call = Call::Record(key.clone());
        let (answer, expected) = (call.run(store).await, call.run(model).await);
        ensure!(
            answer.agrees(&expected, false),
            Promise::SetOnce,
            "seed {seed}, at the end: {call} answered {answer}, and the model {expected}"
        );
    }
    Ok(())
}

/// A call to a store.
#[derive(Clone)]
enum Call {
    Put {
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    },
    Get(Hash),
    Has(Hash),
    Set {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Record(Vec<u8>),
    Records(Vec<Vec<u8>>),
    SetRecords(Vec<(Vec<u8>, Vec<u8>)>),
}

/// The answer to a [`Call`].
enum Answer {
    Put(Result<Put, StoreError>),
    Get(Result<Option<Stored>, StoreError>),
    Has(Result<bool, StoreError>),
    Set(Result<SetOnce, StoreError>),
    Record(Result<Option<Vec<u8>>, StoreError>),
    Records(Result<Vec<Option<Vec<u8>>>, StoreError>),
    SetRecords(Result<Vec<SetOnce>, StoreError>),
}

impl Call {
    async fn run<B: ObjectBackend>(&self, store: &B) -> Answer {
        match self {
            Self::Put { ty, id, bytes } => Answer::Put(store.put(*ty, *id, bytes.clone()).await),
            Self::Get(id) => Answer::Get(store.get(*id).await),
            Self::Has(id) => Answer::Has(store.has(*id).await),
            Self::Set { key, value } => {
                Answer::Set(store.set_record(key.clone(), value.clone()).await)
            }
            Self::Record(key) => Answer::Record(store.record(key).await),
            Self::Records(keys) => Answer::Records(store.records(keys).await),
            Self::SetRecords(records) => {
                Answer::SetRecords(store.set_records(records.clone()).await)
            }
        }
    }

    /// What the model answers: as [`Call::run`], but many records set at once are set one
    /// after the other, so that the store's `set_records` is checked against `set_record`.
    async fn run_model(&self, model: &MemObjects) -> Answer {
        match self {
            Self::SetRecords(records) => Answer::SetRecords(set_one_by_one(model, records).await),
            _ => self.run(model).await,
        }
    }

    /// The ids and the keys this call reads or writes, where any thing can be.
    fn targets(&self) -> Vec<Target> {
        let record = |key: &Vec<u8>| check_key(key).ok().map(|()| Target::Record(key.clone()));
        match self {
            Self::Put { id, .. } | Self::Get(id) | Self::Has(id) => vec![Target::Object(*id)],
            Self::Set { key, .. } | Self::Record(key) => record(key).into_iter().collect(),
            Self::Records(keys) => keys.iter().filter_map(record).collect(),
            Self::SetRecords(records) => {
                records.iter().filter_map(|(key, _)| record(key)).collect()
            }
        }
    }

    /// The promise an answer to this call breaks, if the model answers `expected`.
    fn promise(&self, answer: &Answer, expected: &Answer) -> Promise {
        match (self, answer, expected) {
            (Self::Put { .. }, Answer::Put(Err(_)), _)
            | (Self::Put { .. }, _, Answer::Put(Err(_))) => Promise::Checked,
            (Self::Put { .. }, ..) => Promise::PutOnce,
            (Self::Get(_), Answer::Get(Ok(None) | Err(_)), Answer::Get(Ok(Some(_)))) => {
                Promise::Durable
            }
            (Self::Get(_), ..) => Promise::Exact,
            (Self::Has(_), ..) => Promise::Has,
            (Self::Set { .. } | Self::SetRecords(_), ..) => Promise::SetOnce,
            (Self::Record(_) | Self::Records(_), ..) => Promise::Record,
        }
    }
}

/// What a call reads or writes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Object(Hash),
    Record(Vec<u8>),
}

impl fmt::Display for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Put { ty, id, bytes: b } => {
                write!(f, "put({ty:?}, {}, {})", short(*id), bytes(b))
            }
            Self::Get(id) => write!(f, "get({})", short(*id)),
            Self::Has(id) => write!(f, "has({})", short(*id)),
            Self::Set { key, value } => {
                write!(f, "set_record({}, {})", bytes(key), bytes(value))
            }
            Self::Record(key) => write!(f, "record({})", bytes(key)),
            Self::Records(keys) => write!(f, "records({})", listed(keys)),
            Self::SetRecords(records) => {
                let shown: Vec<String> = records
                    .iter()
                    .take(8)
                    .map(|(key, value)| format!("{}: {}", bytes(key), bytes(value)))
                    .collect();
                write!(f, "set_records([{}])", shown.join(", "))
            }
        }
    }
}

impl Answer {
    /// Whether the store's answer `self` agrees with the model's answer `expected`. When
    /// the call wrote something that was not there before its step (`fresh`), the store
    /// may say `Stored` where the model, which made the calls one at a time, says it was
    /// there: several equal writes at once may each store it.
    fn agrees(&self, expected: &Self, fresh: bool) -> bool {
        match (self, expected) {
            (Self::Put(Ok(Put::Stored)), Self::Put(Ok(Put::AlreadyThere)))
            | (Self::Set(Ok(SetOnce::Stored)), Self::Set(Ok(SetOnce::Same))) => fresh,
            (Self::Put(a), Self::Put(b)) => same(a, b),
            (Self::Get(a), Self::Get(b)) => same(a, b),
            (Self::Has(a), Self::Has(b)) => same(a, b),
            (Self::Set(a), Self::Set(b)) => same(a, b),
            (Self::Record(a), Self::Record(b)) => same(a, b),
            (Self::Records(a), Self::Records(b)) => same(a, b),
            // A record not there before the step may say `Stored` where the model says it
            // was there, as for one set alone.
            (Self::SetRecords(Ok(a)), Self::SetRecords(Ok(b))) if fresh => {
                a.len() == b.len()
                    && a.iter().zip(b).all(|pair| {
                        matches!(pair, (SetOnce::Stored, SetOnce::Same)) || pair.0 == pair.1
                    })
            }
            (Self::SetRecords(a), Self::SetRecords(b)) => same(a, b),
            _ => false,
        }
    }

    fn outcome(&self) -> Option<Outcome> {
        Some(match self {
            Self::Put(Ok(Put::Stored)) => Outcome::PutStored,
            Self::Put(Ok(Put::AlreadyThere)) => Outcome::PutAlreadyThere,
            Self::Put(Err(StoreError::WrongId { .. })) => Outcome::PutWrongId,
            Self::Get(Ok(Some(_))) => Outcome::GetFound,
            Self::Get(Ok(None)) => Outcome::GetAbsent,
            Self::Has(Ok(true)) => Outcome::HasTrue,
            Self::Has(Ok(false)) => Outcome::HasFalse,
            Self::Set(Ok(SetOnce::Stored)) => Outcome::SetStored,
            Self::Set(Ok(SetOnce::Same)) => Outcome::SetSame,
            Self::Set(Err(StoreError::RecordConflict { .. }))
            | Self::SetRecords(Err(StoreError::RecordConflict { .. })) => Outcome::SetConflict,
            Self::Record(Ok(Some(_))) => Outcome::RecordFound,
            Self::Record(Ok(None)) => Outcome::RecordAbsent,
            Self::Records(Ok(_)) => Outcome::RecordsRead,
            Self::SetRecords(Ok(_)) => Outcome::RecordsSet,
            Self::Set(Err(StoreError::InvalidKey { .. }))
            | Self::Record(Err(StoreError::InvalidKey { .. }))
            | Self::Records(Err(StoreError::InvalidKey { .. }))
            | Self::SetRecords(Err(StoreError::InvalidKey { .. })) => Outcome::KeyRefused,
            Self::Set(Err(StoreError::ValueTooLong { .. }))
            | Self::SetRecords(Err(StoreError::ValueTooLong { .. })) => Outcome::ValueRefused,
            _ => return None,
        })
    }
}

impl fmt::Display for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Put(answer) => result(answer, |put| format!("{put:?}")),
            Self::Get(answer) => result(answer, |object| found(object.as_ref())),
            Self::Has(answer) => result(answer, ToString::to_string),
            Self::Set(answer) => result(answer, |set| format!("{set:?}")),
            Self::Record(answer) => result(answer, |value| value_or_nothing(value.as_deref())),
            Self::Records(answer) => result(answer, |values| values_or_nothing(values)),
            Self::SetRecords(answer) => result(answer, |sets| format!("{sets:?}")),
        };
        f.write_str(&text)
    }
}

/// Whether two results are equal; errors are equal when they are the same refusal, with
/// the same details. A failure of the store is never equal to anything.
fn same<T: PartialEq>(a: &Result<T, StoreError>, b: &Result<T, StoreError>) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => a == b,
        (Err(a), Err(b)) => same_error(a, b),
        _ => false,
    }
}

fn same_error(a: &StoreError, b: &StoreError) -> bool {
    matches!((Refusal::of(a), Refusal::of(b)), (Some(a), Some(b)) if a == b)
}

/// A refusal with its details, which can be compared; a failure of the store is none.
#[derive(PartialEq)]
enum Refusal<'a> {
    WrongId(ObjectType, Hash, Hash),
    ObjectTooLong(ObjectType, Hash, usize),
    InvalidKey(usize),
    ValueTooLong(&'a [u8], usize),
    RecordConflict(&'a [u8], &'a [u8]),
    TooManyKeys(usize, usize),
    NotInRegion(ObjectType, Hash, &'a RegionId),
    NoRegions(&'a RegionId),
    NoBubbles(BubbleId),
    InTrash(BubbleId),
    BeingRemoved(BubbleId),
}

impl<'a> Refusal<'a> {
    fn of(error: &'a StoreError) -> Option<Self> {
        Some(match error {
            StoreError::WrongId { ty, given, actual } => Self::WrongId(*ty, *given, *actual),
            StoreError::ObjectTooLong { ty, id, len } => Self::ObjectTooLong(*ty, *id, *len),
            StoreError::InvalidKey { len } => Self::InvalidKey(*len),
            StoreError::ValueTooLong { key, len } => Self::ValueTooLong(key, *len),
            StoreError::RecordConflict { key, existing } => Self::RecordConflict(key, existing),
            StoreError::TooManyKeys { count, max } => Self::TooManyKeys(*count, *max),
            StoreError::NotInRegion { ty, id, region } => Self::NotInRegion(*ty, *id, region),
            StoreError::NoRegions { region } => Self::NoRegions(region),
            StoreError::NoBubbles { bubble } => Self::NoBubbles(*bubble),
            StoreError::InTrash { bubble } => Self::InTrash(*bubble),
            StoreError::BeingRemoved { bubble } => Self::BeingRemoved(*bubble),
            _ => return None,
        })
    }
}

/// What the model holds, before a step, under each id and key the step's calls name.
struct Before {
    objects: Vec<(Hash, Option<Stored>)>,
    records: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl Before {
    async fn read(model: &MemObjects, calls: &[Call]) -> Self {
        let targets: BTreeSet<Target> = calls.iter().flat_map(Call::targets).collect();
        let mut before = Self {
            objects: Vec::new(),
            records: Vec::new(),
        };
        for target in targets {
            match target {
                Target::Object(id) => {
                    let object = model.get(id).await.ok().flatten();
                    before.objects.push((id, object));
                }
                Target::Record(key) => {
                    let value = model.record(&key).await.ok().flatten();
                    before.records.push((key, value));
                }
            }
        }
        before
    }

    /// A new model that holds what this one saw.
    async fn restore(&self) -> MemObjects {
        let model = MemObjects::new();
        for (id, object) in &self.objects {
            if let Some(object) = object {
                let _ = model.put(object.ty, *id, object.bytes.clone()).await;
            }
        }
        for (key, value) in &self.records {
            if let Some(value) = value {
                let _ = model.set_record(key.clone(), value.clone()).await;
            }
        }
        model
    }

    /// Whether `call` writes something that was not there before the step.
    fn fresh(&self, call: &Call) -> bool {
        match call {
            Call::Put { id, .. } => self
                .objects
                .iter()
                .any(|(i, object)| i == id && object.is_none()),
            Call::Set { key, .. } => self
                .records
                .iter()
                .any(|(k, value)| k == key && value.is_none()),
            Call::SetRecords(records) => records.iter().any(|(key, _)| {
                self.records
                    .iter()
                    .any(|(k, value)| k == key && value.is_none())
            }),
            _ => false,
        }
    }

    /// An order in which the model, made to hold what this one saw, gives `answers` to
    /// `calls` made one at a time, if there is one. Tries every order.
    async fn serial_order(&self, calls: &[Call], answers: &[Answer]) -> Option<Vec<usize>> {
        for order in permutations(calls.len()) {
            let model = self.restore().await;
            let mut agree = true;
            for &i in &order {
                let (Some(call), Some(answer)) = (calls.get(i), answers.get(i)) else {
                    return None;
                };
                if !answer.agrees(&call.run_model(&model).await, self.fresh(call)) {
                    agree = false;
                    break;
                }
            }
            if agree {
                return Some(order);
            }
        }
        None
    }
}

/// Every order of `0..n`.
fn permutations(n: usize) -> Vec<Vec<usize>> {
    let mut all = vec![Vec::new()];
    for next in 0..n {
        all = all
            .into_iter()
            .flat_map(|order: Vec<usize>| {
                (0..=order.len()).map(move |at| {
                    let mut longer = order.clone();
                    longer.insert(at, next);
                    longer
                })
            })
            .collect();
    }
    all
}

impl Coverage {
    fn note_step(&mut self, calls: &[Call], answers: &[Answer], before: &Before) {
        for outcome in answers.iter().filter_map(Answer::outcome) {
            self.note(outcome);
        }
        if calls.len() < 2 {
            return;
        }
        self.note(Outcome::AtOnce);
        let mut puts: BTreeMap<Hash, usize> = BTreeMap::new();
        let mut sets: BTreeMap<&[u8], BTreeSet<&[u8]>> = BTreeMap::new();
        for (call, answer) in calls.iter().zip(answers) {
            match (call, answer) {
                (Call::Put { id, .. }, Answer::Put(Ok(_))) if before.fresh(call) => {
                    *puts.entry(*id).or_insert(0) += 1;
                }
                (
                    Call::Set { key, value },
                    Answer::Set(Ok(_) | Err(StoreError::RecordConflict { .. })),
                ) if before.fresh(call) => {
                    sets.entry(key).or_default().insert(value);
                }
                _ => {}
            }
        }
        if puts.values().any(|&n| n > 1) {
            self.note(Outcome::PutRace);
        }
        if sets.values().any(|values| values.len() > 1) {
            self.note(Outcome::RecordRace);
        }
    }
}

/// The calls a run draws from, and every id and key they named.
struct World {
    rng: Rng,
    types: Vec<ObjectType>,
    /// Every object drawn so far, put or not.
    objects: Vec<Object>,
    /// Every valid key drawn so far.
    keys: BTreeSet<Vec<u8>>,
    /// The same, in the order they were drawn, to draw from.
    key_list: Vec<Vec<u8>>,
    /// Every id a call named, and every id the bytes of a put have.
    ids: BTreeSet<Hash>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            rng: Rng(seed),
            types: object_types(),
            objects: Vec::new(),
            keys: BTreeSet::new(),
            key_list: Vec::new(),
            ids: BTreeSet::new(),
        }
    }

    /// The calls of the next step: one call, or two to four made at once.
    fn step(&mut self) -> Vec<Call> {
        let calls = if self.rng.percent() < 75 {
            vec![self.call()]
        } else {
            let n = 2 + self.rng.below(3);
            match self.rng.below(3) {
                0 => self.record_race(n),
                1 => self.put_race(n),
                _ => (0..n).map(|_| self.call()).collect(),
            }
        };
        for call in &calls {
            match call {
                Call::Put { ty, id, bytes } => {
                    self.ids.insert(*id);
                    self.ids.insert(ty.hash(bytes));
                }
                Call::Get(id) | Call::Has(id) => {
                    self.ids.insert(*id);
                }
                Call::Set { key, .. } | Call::Record(key) => self.note_key(key),
                Call::Records(keys) => {
                    for key in keys {
                        self.note_key(key);
                    }
                }
                Call::SetRecords(records) => {
                    for (key, _) in records {
                        self.note_key(key);
                    }
                }
            }
        }
        calls
    }

    /// Notes `key`, named by a call, if a record can have it.
    fn note_key(&mut self, key: &[u8]) {
        if check_key(key).is_ok() && self.keys.insert(key.to_vec()) {
            self.key_list.push(key.to_vec());
        }
    }

    /// An order in which to poll `n` calls made at once.
    fn order(&mut self, n: usize) -> Vec<usize> {
        let mut order: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            order.swap(i, self.rng.below(i + 1));
        }
        order
    }

    /// One call of any kind.
    fn call(&mut self) -> Call {
        match self.rng.percent() {
            0..18 => self.put(true),
            18..30 => self.put(false),
            30..36 => self.wrong_put(),
            36..48 => Call::Get(self.read_id()),
            48..58 => Call::Has(self.read_id()),
            58..70 => Call::Set {
                key: self.key(),
                value: self.value(),
            },
            70..76 => self.set_records(),
            76..86 => Call::Record(self.key()),
            86..92 => self.records(),
            92..96 => {
                let key = if self.rng.below(2) == 0 {
                    Vec::new()
                } else {
                    vec![b'k'; MAX_KEY_LEN + 1]
                };
                if self.rng.below(2) == 0 {
                    Call::Record(key)
                } else {
                    let value = self.value();
                    Call::Set { key, value }
                }
            }
            _ => Call::Set {
                key: self.key(),
                value: vec![b'v'; MAX_VALUE_LEN + 1],
            },
        }
    }

    /// A read of a few records at once, most often of keys drawn before; now and then with
    /// a key outside the limits among them.
    fn records(&mut self) -> Call {
        let mut keys: Vec<Vec<u8>> = (0..self.rng.below(6)).map(|_| self.key()).collect();
        if self.rng.percent() < 5 {
            let at = self.rng.below(keys.len() + 1);
            keys.insert(at, Vec::new());
        }
        Call::Records(keys)
    }

    /// A write of a few records at once, of keys drawn before or new, now and then one key
    /// twice; now and then with a record outside the limits among them.
    fn set_records(&mut self) -> Call {
        let mut records: Vec<(Vec<u8>, Vec<u8>)> = (0..self.rng.below(6))
            .map(|_| (self.key(), self.value()))
            .collect();
        if self.rng.percent() < 10
            && let Some(first) = records.first().cloned()
        {
            let value = if self.rng.below(2) == 0 {
                first.1
            } else {
                self.value()
            };
            records.push((first.0, value));
        }
        if self.rng.percent() < 5 {
            let at = self.rng.below(records.len() + 1);
            let bad = if self.rng.below(2) == 0 {
                (Vec::new(), self.value())
            } else {
                (self.key(), vec![b'v'; MAX_VALUE_LEN + 1])
            };
            records.insert(at, bad);
        }
        Call::SetRecords(records)
    }

    /// `n` sets of one key, most often to different values, and maybe a read of it.
    fn record_race(&mut self, n: usize) -> Vec<Call> {
        let key = if self.rng.below(3) == 0 {
            self.key()
        } else {
            self.new_key()
        };
        let mut calls: Vec<Call> = (0..n)
            .map(|_| Call::Set {
                key: key.clone(),
                value: self.value(),
            })
            .collect();
        if self.rng.below(2) == 0
            && let Some(last) = calls.last_mut()
        {
            *last = Call::Record(key);
        }
        calls
    }

    /// `n - 1` puts of one object, most often a new one, and a read of it.
    fn put_race(&mut self, n: usize) -> Vec<Call> {
        let object = if self.rng.below(5) == 0 {
            self.old_object()
        } else {
            self.new_object()
        };
        let mut calls: Vec<Call> = (1..n)
            .map(|_| Call::Put {
                ty: object.ty,
                id: object.id,
                bytes: object.bytes.clone(),
            })
            .collect();
        calls.push(if self.rng.below(2) == 0 {
            Call::Get(object.id)
        } else {
            Call::Has(object.id)
        });
        calls
    }

    /// A put of a new object, or of one drawn before.
    fn put(&mut self, new: bool) -> Call {
        let object = if new {
            self.new_object()
        } else {
            self.old_object()
        };
        Call::Put {
            ty: object.ty,
            id: object.id,
            bytes: object.bytes,
        }
    }

    /// A put whose bytes don't hash to its id.
    fn wrong_put(&mut self) -> Call {
        let object = self.old_object();
        let random = Hash::from_bytes(self.rng.array());
        let id = match self.rng.below(4) {
            0 => {
                let mut other = object.bytes.clone();
                other.push(1);
                object.ty.hash(&other)
            }
            1 => self
                .other_type(object.ty)
                .map_or(random, |ty| ty.hash(&object.bytes)),
            2 => random,
            _ => self
                .objects
                .iter()
                .map(|o| o.id)
                .find(|&id| id != object.id)
                .unwrap_or(random),
        };
        Call::Put {
            ty: object.ty,
            id,
            bytes: object.bytes,
        }
    }

    /// An id to read: most often one of an object drawn before, put or not.
    fn read_id(&mut self) -> Hash {
        match self.rng.percent() {
            0..70 => self.old_object().id,
            70..85 => Hash::from_bytes(self.rng.array()),
            _ => {
                let object = self.old_object();
                self.other_type(object.ty)
                    .map_or(object.id, |ty| ty.hash(&object.bytes))
            }
        }
    }

    fn other_type(&mut self, ty: ObjectType) -> Option<ObjectType> {
        let others: Vec<ObjectType> = self.types.iter().copied().filter(|&t| t != ty).collect();
        self.rng.pick(&others).copied()
    }

    /// A new object: random bytes, or the bytes of an object drawn before under another
    /// type.
    fn new_object(&mut self) -> Object {
        let ty = self.rng.pick(&self.types).copied();
        let ty = ty.unwrap_or(ObjectType::Content);
        let bytes = match self.rng.pick(&self.objects) {
            Some(object) if self.rng.percent() < 30 => object.bytes.clone(),
            _ => self.bytes(),
        };
        let object = Object::new(ty, bytes);
        self.objects.push(object.clone());
        object
    }

    fn old_object(&mut self) -> Object {
        match self.rng.pick(&self.objects) {
            Some(object) => object.clone(),
            None => self.new_object(),
        }
    }

    /// Bytes for an object: often short and from a tiny alphabet, so that some repeat.
    fn bytes(&mut self) -> Vec<u8> {
        match self.rng.percent() {
            0..5 => Vec::new(),
            5..35 => (0..=self.rng.below(3))
                .map(|_| if self.rng.below(2) == 0 { b'a' } else { b'b' })
                .collect(),
            35..85 => {
                let len = 1 + self.rng.below(40);
                self.rng.bytes(len)
            }
            _ => {
                let len = 41 + self.rng.below(2000);
                self.rng.bytes(len)
            }
        }
    }

    /// A key: most often one drawn before.
    fn key(&mut self) -> Vec<u8> {
        if self.rng.percent() < 60
            && let Some(key) = self.rng.pick(&self.key_list)
        {
            return key.clone();
        }
        self.new_key()
    }

    /// A key drawn now: one to four bytes from a tiny alphabet, or rarely the longest.
    fn new_key(&mut self) -> Vec<u8> {
        const ALPHABET: [u8; 5] = [0, 1, b'a', b'b', 0xff];
        if self.rng.percent() < 3 {
            let mut key = vec![b'k'; MAX_KEY_LEN];
            if let Some(last) = key.last_mut() {
                *last = b'0' + u8::try_from(self.rng.below(10)).unwrap_or(0);
            }
            return key;
        }
        (0..=self.rng.below(4))
            .map(|_| self.rng.pick(&ALPHABET).copied().unwrap_or(0))
            .collect()
    }

    /// A value: most often one of a few, so that equal and other values both come.
    fn value(&mut self) -> Vec<u8> {
        match self.rng.below(8) {
            0 => Vec::new(),
            1 | 2 => b"a".to_vec(),
            3 => b"b".to_vec(),
            4 => b"aa".to_vec(),
            5 => {
                let len = 1 + self.rng.below(200);
                self.rng.bytes(len)
            }
            6 => vec![b'v'; 1000],
            _ if self.rng.percent() < 10 => vec![b'v'; MAX_VALUE_LEN],
            _ => b"c".to_vec(),
        }
    }
}

/// A small generator of numbers (`SplitMix64`), so that the contract brings no dependency.
/// Not for anything but drawing tests.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`, or 0 if `n` is 0.
    fn below(&mut self, n: usize) -> usize {
        let n = u64::try_from(n).unwrap_or(u64::MAX);
        if n == 0 {
            return 0;
        }
        usize::try_from(self.next() % n).unwrap_or(0)
    }

    /// A number below 100.
    fn percent(&mut self) -> u64 {
        self.next() % 100
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        items.get(self.below(items.len()))
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(len + 8);
        while bytes.len() < len {
            bytes.extend_from_slice(&self.next().to_le_bytes());
        }
        bytes.truncate(len);
        bytes
    }

    fn array(&mut self) -> [u8; Hash::LEN] {
        let mut array = [0; Hash::LEN];
        for chunk in array.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes()[..chunk.len()]);
        }
        array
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

/// The values of many records: the first few, and how many in all.
fn values_or_nothing(values: &[Option<Vec<u8>>]) -> String {
    let shown: Vec<String> = values
        .iter()
        .take(8)
        .map(|value| value_or_nothing(value.as_deref()))
        .collect();
    let more = if values.len() > shown.len() {
        format!(", … {} in all", values.len())
    } else {
        String::new()
    };
    format!("[{}{more}]", shown.join(", "))
}

/// Many keys: the first few, and how many in all.
fn listed(keys: &[Vec<u8>]) -> String {
    let shown: Vec<String> = keys.iter().take(8).map(|key| bytes(key)).collect();
    let more = if keys.len() > shown.len() {
        format!(", … {} in all", keys.len())
    } else {
        String::new()
    };
    format!("[{}{more}]", shown.join(", "))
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
