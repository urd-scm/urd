//! Fetches in flight upstream, joined: an object asked for while a fetch of it is under way
//! waits for that fetch, and is never asked for again.
//!
//! Each fetch is a flight, numbered. An object is in at most one flight at a time, from the
//! moment a call finds that the cache lacks it until its frame is in the cache and handed
//! to every call that waits for it: so between the two, a call finds it either in flight or
//! in the cache, and never fetches it twice. A flight that fails hands its failure to every
//! call that waits for what it had not landed yet; the next call that asks starts another.
//!
//! An object is in flight in a namespace: the same id asked in two namespaces is two
//! flights, as the server answers each from its namespace alone.
//!
//! The same holds for expansions of a tree whose root the cache lacks: one expansion of a
//! root, a depth and a size at a time; the calls that come meanwhile wait for its end, then
//! read the trees from the cache.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;
use urd_rpc::ObjectsError;
use urd_store::{Namespace, RegionId};
use urd_types::Hash;

/// Why a flight, or an expansion, failed upstream.
#[derive(Debug)]
pub(crate) struct Failed {
    /// The error of the call upstream.
    pub(crate) error: ObjectsError,
    /// Whether the server refused to go on for the size of the answer.
    pub(crate) exhausted: bool,
}

/// A failure upstream, for every call that waited.
pub(crate) type Failure = Arc<Failed>;

/// What a flight landed for one object: its frame, or `None` if the server lacks it; or why
/// the flight failed.
pub(crate) type Landed = Result<Option<Arc<Vec<u8>>>, Failure>;

/// The calls that wait for an object in flight.
type Waiters = Vec<oneshot::Sender<Landed>>;

/// The objects in flight, and the calls that wait for each.
#[derive(Debug, Default)]
pub(crate) struct Flights {
    next: AtomicU64,
    /// Each object in flight, in its namespace: the number of its flight, and the calls that
    /// wait for it.
    waiting: Mutex<BTreeMap<(Namespace, Hash), (u64, Waiters)>>,
}

/// What a call gets from [`Flights::join`]: what it waits for, and the flight it starts for
/// the rest, if any.
#[derive(Debug)]
pub(crate) struct Joined {
    /// What each object it asked for will land as.
    pub(crate) waits: Vec<(Hash, oneshot::Receiver<Landed>)>,
    /// The flight the call is to fly, and the objects in it.
    pub(crate) flight: Option<(u64, Vec<Hash>)>,
}

impl Flights {
    /// Waits for each of `ids`: with the flight it is in, or with a new flight of all those
    /// in none, which the caller is then to fly ([`land`](Self::land) each, then
    /// [`end`](Self::end)).
    pub(crate) fn join(&self, ns: &Namespace, ids: &[Hash]) -> Joined {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let mut waits = Vec::with_capacity(ids.len());
        let mut mine = Vec::new();
        for id in ids {
            let (sender, receiver) = oneshot::channel();
            let entry = waiting.entry((ns.clone(), *id)).or_insert_with(|| {
                mine.push(*id);
                (number, Vec::new())
            });
            entry.1.push(sender);
            waits.push((*id, receiver));
        }
        Joined {
            waits,
            flight: (!mine.is_empty()).then_some((number, mine)),
        }
    }

    /// Hands what the flight `number` landed of `id`, in the namespace `ns`, to every call
    /// that waits for it, and takes the object out of flight: the caller put it in the cache
    /// first.
    pub(crate) fn land(&self, number: u64, ns: &Namespace, id: Hash, landed: &Landed) {
        let waiters = {
            let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            let key = (ns.clone(), id);
            match waiting.get(&key) {
                Some((flying, _)) if *flying == number => waiting.remove(&key).map(|(_, w)| w),
                _ => None,
            }
        };
        for waiter in waiters.into_iter().flatten() {
            // A call that went away waits no more.
            let _ = waiter.send(landed.clone());
        }
    }

    /// Ends the flight `number` of `ids`, in the namespace `ns`: what it did not land
    /// fails, as `failure` says.
    pub(crate) fn end(&self, number: u64, ns: &Namespace, ids: &[Hash], failure: &Failure) {
        for id in ids {
            self.land(number, ns, *id, &Err(Arc::clone(failure)));
        }
    }

    /// How many objects are in flight.
    #[cfg(test)]
    pub(crate) fn flying(&self) -> usize {
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// What an expansion is of: its root, its depth, the size of the contents it gives, and the
/// regions whose contents it gives too.
pub(crate) type ExpandKey = (Hash, Option<u32>, Option<u64>, Vec<RegionId>);

/// How an expansion of a root the cache lacks ended, for the calls that waited for it.
pub(crate) type Expanded = Result<(), Failure>;

/// The expansions in flight, and the calls that wait for each.
#[derive(Debug, Default)]
pub(crate) struct Expansions {
    waiting: Mutex<BTreeMap<ExpandKey, Vec<oneshot::Sender<Expanded>>>>,
}

impl Expansions {
    /// Waits for the expansion `key` if one is in flight; `None` if none is, and the caller
    /// is then to fly it, and [`end`](Self::end) it.
    pub(crate) fn join(&self, key: &ExpandKey) -> Option<oneshot::Receiver<Expanded>> {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waiters) = waiting.get_mut(key) {
            let (sender, receiver) = oneshot::channel();
            waiters.push(sender);
            Some(receiver)
        } else {
            waiting.insert(key.clone(), Vec::new());
            None
        }
    }

    /// Ends the expansion `key`, as `expanded` says, for every call that waits for it.
    pub(crate) fn end(&self, key: &ExpandKey, expanded: &Expanded) {
        let waiters = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        for waiter in waiters.into_iter().flatten() {
            let _ = waiter.send(expanded.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use urd_types::object::ObjectType;

    use super::*;

    fn id(n: u8) -> Hash {
        ObjectType::Content.hash(&[n])
    }

    #[tokio::test]
    async fn an_object_in_flight_is_joined_and_landed_once_for_all() {
        let flights = Flights::default();
        let public = Namespace::PUBLIC;
        let first = flights.join(public, &[id(1), id(2)]);
        let (number, ids) = first.flight.clone().unwrap();
        assert_eq!(ids, [id(1), id(2)]);
        let second = flights.join(public, &[id(2), id(3)]);
        let (other, ids) = second.flight.clone().unwrap();
        assert_eq!(ids, [id(3)], "the object in flight is joined");
        assert_ne!(number, other);
        let third = flights.join(public, &[id(1)]);
        assert!(third.flight.is_none());
        assert_eq!(flights.flying(), 3);
        let frame = Arc::new(b"frame".to_vec());
        flights.land(number, public, id(1), &Ok(Some(Arc::clone(&frame))));
        // A flight lands only what it flies.
        flights.land(other, public, id(2), &Ok(None));
        flights.land(number, public, id(2), &Ok(None));
        let failure = Arc::new(Failed {
            error: ObjectsError::Missing(Vec::new()),
            exhausted: false,
        });
        flights.end(other, public, &[id(3)], &failure);
        assert_eq!(flights.flying(), 0);
        let mut landed = BTreeMap::new();
        for joined in [first, second, third] {
            for (id, wait) in joined.waits {
                landed
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push(wait.await.unwrap().map(|frame| frame.map(|f| f.to_vec())));
            }
        }
        assert_eq!(landed[&id(1)].len(), 2);
        assert!(
            landed[&id(1)]
                .iter()
                .all(|l| l.as_ref().ok() == Some(&Some(b"frame".to_vec())))
        );
        assert!(landed[&id(2)].iter().all(|l| matches!(l, Ok(None))));
        assert!(landed[&id(3)].iter().all(Result::is_err));
        // Landed, an object is in flight no more: the next call flies it again.
        assert!(flights.join(public, &[id(1)]).flight.is_some());
    }

    #[tokio::test]
    async fn an_object_in_flight_in_one_namespace_is_not_joined_from_another() {
        let flights = Flights::default();
        let hr = Namespace::Region(RegionId::new("hr").unwrap());
        let first = flights.join(Namespace::PUBLIC, &[id(1)]);
        let second = flights.join(&hr, &[id(1)]);
        assert!(first.flight.is_some() && second.flight.is_some());
        let (number, _) = second.flight.unwrap();
        flights.land(number, Namespace::PUBLIC, id(1), &Ok(None));
        assert_eq!(flights.flying(), 2, "a flight lands in its namespace alone");
        flights.land(number, &hr, id(1), &Ok(None));
        assert_eq!(flights.flying(), 1);
    }

    #[tokio::test]
    async fn an_expansion_in_flight_is_waited_for() {
        let expansions = Expansions::default();
        let key = (id(1), None, None, Vec::new());
        assert!(expansions.join(&key).is_none());
        let waiting = expansions.join(&key).unwrap();
        assert!(
            expansions
                .join(&(id(1), Some(1), None, Vec::new()))
                .is_none()
        );
        expansions.end(&key, &Ok(()));
        assert!(waiting.await.unwrap().is_ok());
        assert!(expansions.join(&key).is_none(), "ended, it is flown again");
    }
}
