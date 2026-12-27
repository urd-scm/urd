//! A listing by cookie: for a backend whose kernel goes on with a listing from a cookie it
//! kept, which no change of the directory may move, as an NFS client.

use urd_env::{Env, FileOf};

use crate::error::Errno;
use crate::overlay::Overlay;
use crate::request::{DirEntry, Kind, ROOT};
use crate::source::Source;
use crate::vfs::Vfs;
use crate::vfs::state::{Cookied, State, Stop};

/// The cookie of `.`, the first entry of a listing by cookie.
pub const COOKIE_DOT: u64 = 1;

/// The cookie of `..`, the second.
pub const COOKIE_DOTDOT: u64 = 2;

/// The cookie of the entry named `name` in a listing by cookie: the 64-bit FNV-1a hash of
/// the name, shifted right by one bit, so that it fits a signed 64-bit offset too, and 3 at
/// least, past the cookies of `.` and `..`.
#[must_use]
pub fn cookie_of(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash >> 1).max(3)
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    /// Lists the directory `dir` by cookie, from the entry after the cookie `after` (0 for
    /// the start): `.` and `..`, then its entries in the order of their cookies
    /// ([`cookie_of`]), with their attributes if `plus`. The entries of a cookie are handed
    /// to `add` together, a single one most often, each entry's `next` its cookie: `add`
    /// takes them all and says so, or none and says to stop. A listing with attributes
    /// counts a lookup of each entry taken but `.` and `..`, as a lookup does, if lookups
    /// are counted.
    ///
    /// Gives whether the listing reached the end.
    ///
    /// # Errors
    ///
    /// `ENOTDIR` if `dir` is not a directory, `ESTALE` if it is gone, or what reading the
    /// tree of the directory gave.
    pub async fn list(
        &self,
        dir: u64,
        after: u64,
        plus: bool,
        add: &mut (dyn FnMut(&[DirEntry<'_>]) -> bool + Send),
    ) -> Result<bool, Errno> {
        self.run(|state| Self::list_in(state, dir, after, plus, add))
            .await
    }

    fn list_in(
        state: &mut State<FileOf<E>>,
        dir: u64,
        after: u64,
        plus: bool,
        add: &mut (dyn FnMut(&[DirEntry<'_>]) -> bool + Send),
    ) -> Result<bool, Stop> {
        // What may stop for a tree comes before the first entry handed on: a step made
        // again hands on nothing twice.
        state.ensure_live(dir)?;
        state.dir(dir)?;
        let order = state.cookie_order(dir, cookie_of)?;
        let parent = match state.node(dir)?.parent {
            0 => dir,
            _ if dir == ROOT => ROOT,
            parent => parent,
        };
        for (cookie, name, ino) in [(COOKIE_DOT, ".", dir), (COOKIE_DOTDOT, "..", parent)] {
            if after >= cookie {
                continue;
            }
            let entry = DirEntry {
                name,
                ino,
                kind: Kind::Dir,
                next: cookie,
                attr: if plus { Some(state.attr(ino)?) } else { None },
            };
            if !add(&[entry]) {
                return Ok(false);
            }
        }
        let mut at = order.partition_point(|entry| entry.cookie <= after);
        let mut group = Vec::new();
        while at < order.len() {
            let cookie = order[at].cookie;
            let end = at + order[at..].partition_point(|entry| entry.cookie == cookie);
            let same: &[Cookied] = &order[at..end];
            if plus {
                for entry in same {
                    state.child(dir, entry.name.as_str())?;
                }
            }
            group.clear();
            for entry in same {
                group.push(DirEntry {
                    name: entry.name.as_str(),
                    ino: entry.ino,
                    kind: entry.kind,
                    next: cookie,
                    attr: if plus {
                        Some(state.attr(entry.ino)?)
                    } else {
                        None
                    },
                });
            }
            if !add(&group) {
                return Ok(false);
            }
            if plus && !state.uncounted {
                for entry in same {
                    state.node_mut(entry.ino)?.lookups += 1;
                }
            }
            at = end;
        }
        Ok(true)
    }
}
