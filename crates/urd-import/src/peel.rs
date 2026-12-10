//! The ids a walk is given, brought to the commits they name.
//!
//! Git walks from a commit, or from a tag that it peels to its end; it ignores a tree or a
//! blob, and fails on an id it does not have. Both readers peel the ids they are given here,
//! through their own reader of objects, before they walk: so they agree on what a walk
//! starts from, and an id that is not there is named, whichever reader is asked.

use urd_git::oid::{Kind, Oid};
use urd_git::tag::Tag;

use crate::error::Error;
use crate::source::{Object, ObjectReader};

/// The commits that `ids` come to, in their order: a commit as it is, a tag peeled to the end
/// of its chain of tags. An id that comes to anything else is left out.
///
/// # Errors
///
/// [`Error::Missing`] for an id, or the target of a tag, that the repository does not have;
/// [`Error::Corrupt`] for a tag that names no object; any error of the reader.
pub(crate) fn to_commits<R: ObjectReader>(reader: &mut R, ids: &[Oid]) -> Result<Vec<Oid>, Error> {
    // The id each given id has come to so far, `None` once it came to something else.
    let mut ends: Vec<Option<Oid>> = ids.iter().copied().map(Some).collect();
    // The indexes of the ids whose end is not known yet.
    let mut open: Vec<usize> = (0..ids.len()).collect();
    while !open.is_empty() {
        // The kinds first: their bytes are not needed, unless they are tags.
        let mut tags = Vec::new();
        for (at, object) in answers(reader, &ends, &open, 0)? {
            match object.kind {
                Kind::Commit => {}
                Kind::Tag => tags.push(at),
                Kind::Tree | Kind::Blob => ends[at] = None,
            }
        }
        for (at, object) in answers(reader, &ends, &tags, u64::MAX)? {
            let id = ends[at].ok_or(Error::Stopped)?;
            ends[at] = Some(target(id, &object)?);
        }
        open = tags;
    }
    Ok(ends.into_iter().flatten().collect())
}

/// If `id` is a tag, the object at the end of its chain of tags, which is not a tag; `None`
/// if `id` is not a tag.
///
/// # Errors
///
/// [`Error::Missing`] for `id`, or an object on the way, that the repository does not have;
/// [`Error::Corrupt`] for a tag that names no object; any error of the reader.
pub(crate) fn to_end<R: ObjectReader>(reader: &mut R, id: Oid) -> Result<Option<Oid>, Error> {
    let mut at = id;
    let mut peeled = false;
    loop {
        let object = reader.read(at, 0)?.ok_or(Error::Missing(at))?;
        if object.kind != Kind::Tag {
            return Ok(peeled.then_some(at));
        }
        let object = reader.read(at, u64::MAX)?.ok_or(Error::Missing(at))?;
        at = target(at, &object)?;
        peeled = true;
    }
}

/// The object that the tag `id`, read whole as `object`, names.
fn target(id: Oid, object: &Object) -> Result<Oid, Error> {
    object
        .bytes
        .as_deref()
        .and_then(|bytes| Tag::parse(bytes).ok())
        .and_then(|tag| tag.object())
        .ok_or_else(|| Error::Corrupt {
            id,
            what: "a tag that names no object".to_owned(),
        })
}

/// The objects that the ids of `ends` at the indexes `at` name, each with its index, read
/// with `limit`.
fn answers<R: ObjectReader>(
    reader: &mut R,
    ends: &[Option<Oid>],
    at: &[usize],
    limit: u64,
) -> Result<Vec<(usize, Object)>, Error> {
    let asked: Vec<Oid> = at.iter().filter_map(|&at| ends[at]).collect();
    let mut found = Vec::with_capacity(asked.len());
    for (&at, answer) in at.iter().zip(reader.read_many(asked, limit)) {
        let (id, object) = answer?;
        found.push((at, object.ok_or(Error::Missing(id))?));
    }
    // A reader gives one answer per id, or an error: fewer answers is a reader that stopped.
    if found.len() == at.len() {
        Ok(found)
    } else {
        Err(Error::Stopped)
    }
}
