//! The questions a caller asks of a repository's history: which changesets an abbreviated
//! id names, ranges of history in pages, ancestry; and what changed: the file changes a
//! changeset lists, and the files that differ between two changesets, in pages.

use std::convert::Infallible;
use std::ops::Bound;
use std::sync::Arc;

use urd_derive::{DeriveError, StoredRecords, What};
use urd_env::Env;
use urd_graph::stored::{self, QueryError, Range};
use urd_meta::{KeyRange, MetaBackend};
use urd_store::{ObjectBackend, ObjectBackendExt, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChanges, file_changes_after_async, file_changes_async};
use urd_types::id::{ChangesetId, IdPrefix};
use urd_types::path::RepoPath;
use urd_types::shard::{DiffError, FetchError};
use urd_types::tree::{self, Leaf};

use crate::engine::{Engine, Known};
use crate::join::join_all;
use crate::scope::Scoped;
use crate::state::{INDEX_PREFIX, decode_index, index_key};
use crate::{
    ChangesPage, Damage, Error, FilesPage, Found, HistoryPage, HistoryRange, MAX_MATCHES, MAX_PAGE,
    MAX_RANGE, Refusal,
};

/// The known changesets whose ids start with `prefix`: a whole id is looked at as every
/// question looks at a changeset given; a shorter prefix is one scan of the index over the
/// ids it names. See [`RepoApi::find_changesets`](crate::RepoApi::find_changesets).
pub(crate) async fn find_changesets<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    prefix: &IdPrefix,
) -> Result<Found, Error> {
    if prefix.digits() == IdPrefix::MAX_DIGITS {
        // Known with its index entry or without it (a creation stopped between the two),
        // as the other questions take it.
        let id = ChangesetId::from_hash(prefix.first());
        return Ok(match engine.known(id).await? {
            Known::Indexed | Known::Unindexed => Found::One(id),
            Known::No => Found::None,
        });
    }
    let first = index_key(ChangesetId::from_hash(prefix.first()));
    let last = index_key(ChangesetId::from_hash(prefix.last()));
    let range = KeyRange::new(Bound::Included(first), Bound::Included(last));
    let read = engine
        .meta
        .scan(range, MAX_MATCHES + 1)
        .await
        .map_err(Error::meta)?;
    let mut ids = Vec::with_capacity(read.value.len());
    for (key, entry) in read.value {
        let id =
            index_id(&key).ok_or_else(|| Error::damaged(Damage::IndexKey { key: key.clone() }))?;
        // One of a workspace's bubble, only where the engine sees it.
        let seen = match decode_index(&key, &entry.value)? {
            None => true,
            Some(bubble) => engine.sees_bubble(bubble, id).await?,
        };
        if seen {
            ids.push(id);
        }
    }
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
pub(crate) fn index_id(key: &[u8]) -> Option<ChangesetId> {
    let bytes = key.strip_prefix(INDEX_PREFIX)?;
    let bytes = <[u8; Hash::LEN]>::try_from(bytes).ok()?;
    Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))
}

/// The limit of a page: `limit` cut to [`MAX_PAGE`]; a limit of 0 is refused.
pub(crate) fn page_limit(limit: usize) -> Result<usize, Error> {
    if limit == 0 {
        return Err(Error::Refused(Refusal::ZeroLimit));
    }
    Ok(limit.min(MAX_PAGE))
}

/// Refuses a side of a range of history of `count` changesets, past [`MAX_RANGE`].
fn check_side(count: usize) -> Result<(), Error> {
    if count > MAX_RANGE {
        return Err(Error::Refused(Refusal::TooManyItems {
            count,
            max: MAX_RANGE,
        }));
    }
    Ok(())
}

/// A page of the range of history `include` minus `exclude`, of at most `limit`
/// changesets, and the range of what follows. See
/// [`RepoApi::history`](crate::RepoApi::history).
pub(crate) async fn history<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    include: &[ChangesetId],
    exclude: &[ChangesetId],
    limit: usize,
) -> Result<HistoryPage, Error> {
    let limit = page_limit(limit)?;
    check_side(include.len())?;
    check_side(exclude.len())?;
    let mut range = match stored::range(records(engine), exclude, include).await {
        Ok(range) => range,
        Err(error) => return Err(graph_error(engine, error).await),
    };
    let mut ids = Vec::new();
    while ids.len() < limit {
        match step(engine, &mut range).await? {
            Some(id) => ids.push(id),
            None => break,
        }
    }
    let mut rest = None;
    if ids.len() == limit {
        // The page is full: something follows if the range gives one more, and the state
        // before that step is the range of the rest.
        let state = range.state();
        if !state.is_done() && step(engine, &mut range).await?.is_some() {
            rest = Some(state);
        }
    }
    if let Some(state) = &rest
        && (state.include.len() > MAX_RANGE || state.exclude.len() > MAX_RANGE)
    {
        return Err(Error::Refused(Refusal::TooWide {
            include: state.include.len(),
            exclude: state.exclude.len(),
            max: MAX_RANGE,
        }));
    }
    let read = join_all(ids.iter().map(|&id| read_changeset(engine, id))).await;
    let changesets = ids
        .into_iter()
        .zip(read)
        .map(|(id, changeset)| changeset.map(|changeset| (id, changeset)))
        .collect::<Result<_, _>>()?;
    Ok(HistoryPage {
        changesets,
        rest: rest.map(|state| HistoryRange {
            include: state.include,
            exclude: state.exclude,
        }),
    })
}

/// The next changeset of `range`, over the graph records of `engine`'s store.
async fn step<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    range: &mut Range,
) -> Result<Option<ChangesetId>, Error> {
    match range.next(records(engine)).await {
        Ok(next) => Ok(next),
        Err(error) => Err(graph_error(engine, error).await),
    }
}

/// The changeset `id`, which has its graph record: it is known, so it is stored.
async fn read_changeset<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Changeset, Error> {
    match engine.objects.get_object::<Changeset>(id).await {
        Ok(Some(changeset)) => Ok(changeset),
        Ok(None) => Err(Error::damaged(Damage::Derived(DeriveError::Missing {
            what: What::Changeset,
            id: id.hash(),
        }))),
        Err(error) => Err(Error::objects(error)),
    }
}

/// Whether `ancestor` is `of` or an ancestor of it.
pub(crate) async fn is_ancestor<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ancestor: ChangesetId,
    of: ChangesetId,
) -> Result<bool, Error> {
    match stored::is_ancestor(records(engine), ancestor, of).await {
        Ok(answer) => Ok(answer),
        Err(error) => Err(graph_error(engine, error).await),
    }
}

/// The merge bases of `a` and `b`.
pub(crate) async fn merge_bases<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    a: ChangesetId,
    b: ChangesetId,
) -> Result<Vec<ChangesetId>, Error> {
    match stored::merge_bases(records(engine), a, b).await {
        Ok(answer) => Ok(answer),
        Err(error) => Err(graph_error(engine, error).await),
    }
}

/// The changeset `n` first parents down from `of`.
pub(crate) async fn first_parent_ancestor<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
    n: u64,
) -> Result<Option<ChangesetId>, Error> {
    match stored::first_parent_ancestor(records(engine), of, n).await {
        Ok(answer) => Ok(answer),
        Err(error) => Err(graph_error(engine, error).await),
    }
}

/// A page of the file changes changeset `of` lists, after the path `after` if given. See
/// [`RepoApi::file_changes`](crate::RepoApi::file_changes).
pub(crate) async fn file_changes<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<ChangesPage, Error> {
    let limit = page_limit(limit)?;
    let Some(changeset) = engine.changeset(of).await? else {
        return Err(Error::Unknown(of));
    };
    let mut page = ChangesPage::default();
    match changeset.file_changes {
        FileChanges::Inline(changes) => {
            let start = after.map_or(Bound::Unbounded, |path| Bound::Excluded(path.clone()));
            let mut changes = changes.range((start, Bound::Unbounded));
            page.changes = changes
                .by_ref()
                .take(limit)
                .map(|(path, change)| (path.clone(), change.clone()))
                .collect();
            page.more = changes.next().is_some();
        }
        FileChanges::Sharded(top) => {
            let fetch = StoreFetch::new(&engine.objects);
            let mut walk = match after {
                None => file_changes_async(top, fetch),
                Some(path) => file_changes_after_async(top, path, fetch),
            };
            while let Some(next) = walk.next().await {
                // The list was checked whole when its changeset was created.
                let change = next.map_err(|error| match error {
                    FetchError::Fetch(error) => Error::objects(error),
                    FetchError::Read(error) => Error::damaged(Damage::ChangeList { top, error }),
                })?;
                if page.changes.len() == limit {
                    page.more = true;
                    break;
                }
                page.changes.push(change);
            }
        }
    }
    Ok(page)
}

/// A page of the files that differ between the trees of `from` and `to`, after the path
/// `after` if given. See [`RepoApi::changed_files`](crate::RepoApi::changed_files).
pub(crate) async fn changed_files<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
    after: Option<&RepoPath>,
    limit: usize,
) -> Result<FilesPage, Error> {
    let limit = page_limit(limit)?;
    if from == to {
        // One tree: nothing differs. The changeset must be known all the same.
        if let Some(id) = from
            && engine.known(id).await? == Known::No
        {
            return Err(Error::Unknown(id));
        }
        return Ok(FilesPage::default());
    }
    let before = match from {
        Some(id) => Some(engine.tree_at(id).await?),
        None => None,
    };
    let after_tree = match to {
        Some(id) => Some(engine.tree_at(id).await?),
        None => None,
    };
    let fetch = StoreFetch::new(&engine.objects);
    let mut diff = match after {
        None => tree::diff_leaves_async(before, after_tree, fetch),
        Some(path) => tree::diff_leaves_after_async(before, after_tree, path, fetch),
    };
    let mut page = FilesPage::default();
    while let Some(next) = diff.next().await {
        let (path, change) = next.map_err(|error| {
            let error = match error {
                DiffError::Fetch(error) => return Error::objects(error),
                DiffError::Read { side, error } => DiffError::Read { side, error },
                DiffError::Path(error) => DiffError::Path(error),
            };
            Error::damaged(Damage::Diff {
                before,
                after: after_tree,
                error,
            })
        })?;
        if page.files.len() == limit {
            page.more = true;
            break;
        }
        let conflicted = change.before().and_then(Leaf::conflict).is_some()
            || change.after().and_then(Leaf::conflict).is_some();
        let file = tree::file_change(&change);
        if conflicted {
            page.conflicted.push((path.clone(), change));
        }
        if let Some(file) = file {
            page.files.push((path, file));
        }
    }
    Ok(page)
}

/// The graph records of `engine`'s store, as the source of the queries of
/// [`urd_graph::stored`].
fn records<E, O, M>(engine: &Engine<E, O, M>) -> StoredRecords<'_, Scoped<O>> {
    StoredRecords::new(&engine.objects)
}

/// The error of a query over the graph records of `engine`'s store, of the kind it is.
///
/// The record of a changeset is written once it is known (after its object and its tree),
/// so a changeset given that has a record is known, and one that has none is not, unless
/// the index says it is: then it lost its record, which is damage. A record that names a
/// changeset without one, or that contradicts the records it names, is damage too: every
/// ancestor of a known changeset is known.
async fn graph_error<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    error: QueryError<DeriveError>,
) -> Error {
    match error {
        QueryError::Source(error) => Error::derive(error),
        QueryError::Unknown(id) => match engine.known(id).await {
            Ok(Known::No) => Error::Unknown(id),
            Ok(Known::Indexed | Known::Unindexed) => {
                Error::damaged(Damage::Derived(DeriveError::Missing {
                    what: What::Mapping,
                    id: id.hash(),
                }))
            }
            Err(error) => error,
        },
        QueryError::Missing { id, needed_by } => {
            Error::damaged(Damage::Derived(DeriveError::MissingNamed { id, needed_by }))
        }
        QueryError::Inconsistent { id } => Error::damaged(Damage::Derived(DeriveError::Damaged {
            what: What::Mapping,
            id: id.hash(),
            cause: Arc::new(QueryError::<Infallible>::Inconsistent { id }),
        })),
    }
}
