//! The questions a caller asks of a repository's history: which changesets an abbreviated
//! id names.

use std::ops::Bound;

use urd_env::Env;
use urd_meta::{KeyRange, MetaBackend};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::id::{ChangesetId, IdPrefix};

use crate::engine::Engine;
use crate::state::{INDEX_PREFIX, index_key};
use crate::{Damage, Error, Found, MAX_MATCHES};

/// The known changesets whose ids start with `prefix`: one scan of the index over the ids
/// the prefix names. See [`RepoApi::find_changesets`](crate::RepoApi::find_changesets).
pub(crate) async fn find_changesets<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    prefix: &IdPrefix,
) -> Result<Found, Error> {
    let first = index_key(ChangesetId::from_hash(prefix.first()));
    let last = index_key(ChangesetId::from_hash(prefix.last()));
    let range = KeyRange::new(Bound::Included(first), Bound::Included(last));
    let read = engine
        .meta
        .scan(range, MAX_MATCHES + 1)
        .await
        .map_err(Error::meta)?;
    let mut ids = read
        .value
        .into_iter()
        .map(|(key, _)| index_id(&key).ok_or_else(|| Error::damaged(Damage::IndexKey { key })))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match ids.as_slice() {
        [] => Found::None,
        [id] => Found::One(*id),
        _ => {
            let more = ids.len() > MAX_MATCHES;
            ids.truncate(MAX_MATCHES);
            Found::Several { first: ids, more }
        }
    })
}

/// The changeset whose entry of the index has the key `key`, if it is the key of one.
fn index_id(key: &[u8]) -> Option<ChangesetId> {
    let bytes = key.strip_prefix(INDEX_PREFIX)?;
    let bytes = <[u8; Hash::LEN]>::try_from(bytes).ok()?;
    Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))
}
