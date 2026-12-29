//! The references, last: each ref made, or moved forward, at the changeset of the commit
//! its branch comes to; each tag made at the changeset of the commit it comes to, an
//! annotated one with its annotation. What can't be made is reported, and what was there
//! stays.

use std::collections::BTreeMap;
use std::sync::Arc;

use urd_engine::{MAX_ITEMS, Moves, Ref, RefName, RefRules, Refusal, RepoApi, SourceName, Tag};
use urd_env::Env;
use urd_git::oid::{Kind, Oid};
use urd_git::tag::Tag as GitTag;
use urd_types::id::ChangesetId;

use super::report::{RefDone, RefOutcome, RefRefused, TagDone, TagOutcome, TagRefused};
use super::shared::Shared;
use super::walk::source_id;
use super::watch::Part;
use super::{ImportError, RefChoice, repository};
use crate::config::Config;
use crate::convert;
use crate::error::Error;
use crate::names::Named;
use crate::source::{ObjectReader, Repository};

/// What the repository of git says of a reference's target.
#[derive(Debug, Default)]
struct Read {
    /// The tags of each annotated tag's chain, by the tag's id: its id and bytes, then each
    /// tag it names in turn.
    chains: BTreeMap<Oid, Vec<(Oid, Vec<u8>)>>,
    /// The kind of each object a reference comes to that is not mapped.
    kinds: BTreeMap<Oid, Kind>,
}

/// Makes or moves `refs`, then makes `tags`, at the changesets their commits are mapped to
/// in `source`; tells `shared` of each done.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what the references need"
)]
pub(super) async fn references<E, R, A>(
    env: &E,
    repo: &Arc<R>,
    api: &A,
    source: &SourceName,
    refs: Vec<RefChoice>,
    tags: Vec<Named>,
    config: Config,
    shared: &Shared,
) -> Result<(Vec<RefDone>, Vec<TagDone>), ImportError>
where
    E: Env,
    R: Repository + 'static,
    R::Reader: 'static,
    A: RepoApi,
{
    // What each comes to: a commit, or an object of another kind.
    let mut ends: Vec<Oid> = refs
        .iter()
        .map(|choice| end(&choice.reference))
        .chain(tags.iter().map(|named| end(&named.reference)))
        .collect();
    ends.sort_unstable();
    ends.dedup();
    let mut mapped: BTreeMap<Oid, ChangesetId> = BTreeMap::new();
    for chunk in ends.chunks(MAX_ITEMS) {
        let ids = chunk
            .iter()
            .map(|&id| source_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let changesets = api
            .mapped_ids(source, &ids)
            .await
            .map_err(repository("looking references up in the map"))?;
        for (&id, changeset) in chunk.iter().zip(changesets) {
            if let Some(changeset) = changeset {
                mapped.insert(id, changeset);
            }
        }
    }
    let annotated: Vec<Oid> = tags
        .iter()
        .filter(|named| named.reference.peeled.is_some())
        .map(|named| named.reference.target)
        .collect();
    let unmapped: Vec<Oid> = ends
        .iter()
        .copied()
        .filter(|id| !mapped.contains_key(id))
        .collect();
    let read = {
        let repo = Arc::clone(repo);
        env.blocking(move || read(repo.as_ref(), &annotated, &unmapped))
            .await?
    };

    let mut refs_done = Vec::with_capacity(refs.len());
    for choice in refs {
        let at = end(&choice.reference);
        let outcome = match mapped.get(&at) {
            Some(&changeset) => make_ref(api, &choice.name, choice.moves, changeset).await?,
            None => RefOutcome::Refused(RefRefused::NotACommit {
                kind: kind(&read, at)?,
            }),
        };
        refs_done.push(RefDone {
            name: choice.name,
            git: choice.reference.name,
            outcome,
        });
        shared.counts.gave(Part::References, 1);
    }
    let mut tags_done = Vec::with_capacity(tags.len());
    for named in tags {
        let at = end(&named.reference);
        let outcome = match mapped.get(&at) {
            Some(&changeset) => {
                let annotation = if named.reference.peeled.is_some() {
                    let chain = read
                        .chains
                        .get(&named.reference.target)
                        .map_or(&[][..], Vec::as_slice);
                    Some(convert::annotation(chain, config).map_err(ImportError::Tag)?)
                } else {
                    None
                };
                let tag = Tag {
                    changeset,
                    annotation,
                };
                make_tag(api, &named.name, tag).await?
            }
            None => TagOutcome::Refused(TagRefused::NotACommit {
                kind: kind(&read, at)?,
            }),
        };
        tags_done.push(TagDone {
            name: named.name,
            git: named.reference.name,
            outcome,
        });
        shared.counts.gave(Part::References, 1);
    }
    Ok((refs_done, tags_done))
}

/// What a reference comes to: the end of its chain of tags, or its target.
fn end(reference: &crate::source::Reference) -> Oid {
    reference.peeled.unwrap_or(reference.target)
}

/// The kind of the object `id` read.
fn kind(read: &Read, id: Oid) -> Result<Kind, ImportError> {
    read.kinds
        .get(&id)
        .copied()
        .ok_or(ImportError::Read(Error::Missing(id)))
}

/// Reads the chains of the tags `annotated`, and the kinds of the objects `unmapped`,
/// through a reader that checks.
fn read<R: Repository>(repo: &R, annotated: &[Oid], unmapped: &[Oid]) -> Result<Read, Error> {
    let mut reader = repo.reader()?;
    let mut read = Read::default();
    for &tag in annotated {
        let mut chain = Vec::new();
        let mut at = tag;
        loop {
            let object = reader.read(at, 0)?.ok_or(Error::Missing(at))?;
            if object.kind != Kind::Tag {
                break;
            }
            let object = reader.read(at, u64::MAX)?.ok_or(Error::Missing(at))?;
            let bytes = object.bytes.unwrap_or_default();
            let next = GitTag::parse(&bytes)
                .ok()
                .and_then(|tag| tag.object())
                .ok_or_else(|| Error::Corrupt {
                    id: at,
                    what: "a tag that names no object".to_owned(),
                })?;
            chain.push((at, bytes));
            at = next;
        }
        read.chains.insert(tag, chain);
    }
    for &id in unmapped {
        let object = reader.read(id, 0)?.ok_or(Error::Missing(id))?;
        read.kinds.insert(id, object.kind);
    }
    Ok(read)
}

/// Makes the ref `name` at `changeset`, moving as `moves` says, or moves it there if it is
/// there already, as its own rules say.
pub(crate) async fn make_ref<A: RepoApi>(
    api: &A,
    name: &RefName,
    moves: Moves,
    changeset: ChangesetId,
) -> Result<RefOutcome, ImportError> {
    let there = api
        .reference(name)
        .await
        .map_err(repository("reading a ref"))?;
    let answer = match there {
        Some(Ref { head, .. }) if head == changeset => {
            return Ok(RefOutcome::There { at: changeset });
        }
        Some(Ref { head, version, .. }) => {
            api.move_ref(name, changeset, version)
                .await
                .map(|_| RefOutcome::Moved {
                    from: head,
                    to: changeset,
                })
        }
        None => api
            .make_ref(
                name,
                changeset,
                RefRules {
                    moves,
                    ..RefRules::default()
                },
            )
            .await
            .map(|_| RefOutcome::Made { at: changeset }),
    };
    match answer {
        Ok(outcome) => Ok(outcome),
        Err(urd_engine::Error::Refused(Refusal::NotForward { head, to, .. })) => {
            Ok(RefOutcome::Refused(RefRefused::NotForward { head, to }))
        }
        Err(urd_engine::Error::Refused(Refusal::RefClash { other, .. })) => {
            Ok(RefOutcome::Refused(RefRefused::Clash { other }))
        }
        Err(urd_engine::Error::RefMoved { now }) => {
            Ok(RefOutcome::Refused(RefRefused::Moved { now }))
        }
        Err(error) => Err(repository("making or moving a ref")(error)),
    }
}

/// Makes the tag `name`, `tag`.
pub(crate) async fn make_tag<A: RepoApi>(
    api: &A,
    name: &RefName,
    tag: Tag,
) -> Result<TagOutcome, ImportError> {
    let at = tag.changeset;
    let there = api.tag(name).await.map_err(repository("reading a tag"))?;
    match there {
        Some(there) if there == tag => return Ok(TagOutcome::There { at }),
        Some(there) => {
            return Ok(TagOutcome::Refused(TagRefused::Exists {
                there: Box::new(there),
            }));
        }
        None => {}
    }
    match api.make_tag(name, tag).await {
        Ok(()) => Ok(TagOutcome::Made { at }),
        Err(urd_engine::Error::Refused(Refusal::TagExists { there, .. })) => {
            Ok(TagOutcome::Refused(TagRefused::Exists { there }))
        }
        Err(urd_engine::Error::Refused(Refusal::TagClash { other, .. })) => {
            Ok(TagOutcome::Refused(TagRefused::Clash { other }))
        }
        Err(urd_engine::Error::Refused(Refusal::TagTooLarge { len, max })) => {
            Ok(TagOutcome::Refused(TagRefused::TooLarge { len, max }))
        }
        Err(error) => Err(repository("making a tag")(error)),
    }
}
