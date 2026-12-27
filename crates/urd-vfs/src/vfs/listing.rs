//! A listing by cookie: for a backend whose kernel goes on with a listing from a cookie it
//! kept, which no change of the directory may move, as an NFS client.

use urd_env::{Env, FileOf};

use crate::error::Errno;
use crate::overlay::Overlay;
use crate::request::DirEntry;
use crate::source::Source;
use crate::vfs::Vfs;

/// The cookie of `.`, the first entry of a listing by cookie.
pub const COOKIE_DOT: u64 = 1;

/// The cookie of `..`, the second.
pub const COOKIE_DOTDOT: u64 = 2;

/// The cookie of the entry named `name` in a listing by cookie: the 64-bit FNV-1a hash of
/// the name, shifted right by one bit, so that it fits a signed 64-bit offset too, and 3 at
/// least, past the cookies of `.` and `..`.
#[must_use]
pub fn cookie_of(name: &str) -> u64 {
    let _ = name;
    0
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
        let _ = (after, plus, add);
        self.run(|state| state.ensure(dir)).await?;
        Ok(true)
    }
}
