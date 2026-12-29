//! The public copies withdrawn by the copy of the history of a region's folder, and the reads
//! that a region copying serves from where its contents were before it.
//!
//! A key `withdrawn/<id>` ([`withdrawn_key`]) names the region whose copy wrote it: from the
//! moment that region is active, the public namespace holds no content `id` for any read.
//! While it is copying, the key withdraws nothing. A key written by the redaction of an
//! attachment names no region, and withdraws at once. A repository that never withdrew anything
//! has no such key, and each read checks that with one look at the first. A read of a few
//! ids looks each up; a read of more ids than there are keys reads every key once.

use std::collections::BTreeMap;

use urd_derive::{ContentInfo, blob_content_in, content_info_in};
use urd_env::Env;
use urd_git::oid::Oid;
use urd_meta::{KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, RegionId};
use urd_types::id::ContentId;

use crate::engine::Engine;
use crate::join::join_all;
use crate::state::{WITHDRAWN_PREFIX, WithdrawnBy, decode_withdrawn, withdrawn_key};
use crate::{Error, RegionMap};

/// The most keys a transaction that removes keys of withdrawn copies removes.
const REMOVALS: usize = 1000;

impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    /// Whether the repository has a key that withdraws a public copy: one read of the first.
    pub(crate) async fn any_withdrawn(&self) -> Result<bool, Error> {
        let read = self
            .meta
            .scan(KeyRange::prefix(WITHDRAWN_PREFIX), 1)
            .await
            .map_err(Error::meta)?;
        Ok(!read.value.is_empty())
    }

    /// Whether the public copy of each of `ids` is withdrawn, as the regions `regions` say
    /// (read if not given, and only if needed): `None` if the repository withdrew none at
    /// all, and there is nothing to look for.
    pub(crate) async fn withdrawn_of(
        &self,
        ids: &[ContentId],
        regions: Option<&RegionMap>,
    ) -> Result<Option<Vec<bool>>, Error> {
        // As many keys as there are ids, and one more: when that is every key, as when few
        // copies are withdrawn, each id is looked for among them, not looked up alone.
        let first = self
            .meta
            .scan(
                KeyRange::prefix(WITHDRAWN_PREFIX),
                ids.len().saturating_add(1),
            )
            .await
            .map_err(Error::meta)?
            .value;
        if first.is_empty() {
            return Ok(None);
        }
        let keys: Vec<Vec<u8>> = ids.iter().map(|&id| withdrawn_key(id)).collect();
        let entries: Vec<Option<Vec<u8>>> = if first.len() <= ids.len() {
            let every: BTreeMap<Vec<u8>, Vec<u8>> = first
                .into_iter()
                .map(|(key, entry)| (key, entry.value))
                .collect();
            keys.iter().map(|key| every.get(key).cloned()).collect()
        } else {
            let read = self
                .meta
                .get_many(keys.clone())
                .await
                .map_err(Error::meta)?;
            read.value
                .into_iter()
                .map(|entry| entry.map(|entry| entry.value))
                .collect()
        };
        let mut read_regions = None;
        let mut flags = Vec::with_capacity(ids.len());
        for (key, entry) in keys.iter().zip(entries) {
            let Some(value) = entry else {
                flags.push(false);
                continue;
            };
            let WithdrawnBy::Region(region) = decode_withdrawn(key, &value)? else {
                // A redaction withdraws at once, whatever the regions.
                flags.push(true);
                continue;
            };
            let map = match (regions, &read_regions) {
                (Some(map), _) | (None, Some(map)) => map,
                (None, None) => read_regions.insert(self.read_regions().await?.0),
            };
            flags.push(withdraws(map, &region));
        }
        Ok(Some(flags))
    }

    /// Removes the keys that withdraw the public copies of `ids`, if any has one: the
    /// contents are public again, as after a put of their bytes there.
    pub(crate) async fn restore_public(&self, ids: &[ContentId]) -> Result<(), Error> {
        if ids.is_empty() || !self.any_withdrawn().await? {
            return Ok(());
        }
        for part in ids.chunks(REMOVALS) {
            let keys: Vec<Vec<u8>> = part.iter().map(|&id| withdrawn_key(id)).collect();
            let read = self
                .meta
                .get_many(keys.clone())
                .await
                .map_err(Error::meta)?;
            let writes: Vec<Write> = keys
                .into_iter()
                .zip(read.value)
                .filter(|(_, entry)| entry.is_some())
                .map(|(key, _)| Write::Delete(key))
                .collect();
            if writes.is_empty() {
                continue;
            }
            match self
                .meta
                .txn(Txn::new(Vec::new(), writes))
                .await
                .map_err(Error::meta)?
            {
                Outcome::Committed { .. } | Outcome::Conflict { .. } => {}
            }
        }
        Ok(())
    }

    /// Whether the public namespace holds each of `ids` for a read: held, and not withdrawn.
    pub(crate) async fn public_has(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        let answers = join_all(ids.iter().map(|id| self.objects.has(id.hash()))).await;
        let mut held = answers
            .into_iter()
            .map(|answer| answer.map_err(Error::objects))
            .collect::<Result<Vec<bool>, Error>>()?;
        if held.iter().any(|&held| held) {
            self.hide_withdrawn(ids, &mut held, None).await?;
        }
        Ok(held)
    }

    /// Clears each answer of `found`, given for `ids` in the public namespace, whose content's
    /// public copy is withdrawn.
    pub(crate) async fn hide_withdrawn<T: Default>(
        &self,
        ids: &[ContentId],
        found: &mut [T],
        regions: Option<&RegionMap>,
    ) -> Result<(), Error> {
        if let Some(flags) = self.withdrawn_of(ids, regions).await? {
            for (answer, withdrawn) in found.iter_mut().zip(flags) {
                if withdrawn {
                    *answer = T::default();
                }
            }
        }
        Ok(())
    }

    /// The content `id` read in the public namespace, unless withdrawn.
    pub(crate) async fn public_read(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        let mut read = [self.objects.get_content(id).await.map_err(Error::objects)?];
        if read[0].is_some() {
            self.hide_withdrawn(&[id], &mut read, None).await?;
        }
        let [read] = read;
        Ok(read)
    }

    /// Looks for the contents of `ids` that the namespace of the region `region` lacks
    /// (`held` false), as it is copying the history of its folder (`regions` hold it), where
    /// it copies from: `held` becomes true for each that the namespace of the region around
    /// it holds, or the public one if its copy there is not withdrawn.
    pub(crate) async fn copied_from_has(
        &self,
        regions: &RegionMap,
        region: &RegionId,
        ids: &[ContentId],
        held: &mut [bool],
    ) -> Result<(), Error> {
        let around = regions.around(region);
        if !around.is_public() {
            for (id, held) in ids.iter().zip(held.iter_mut()) {
                if !*held {
                    *held = self
                        .objects
                        .has_in(&around, id.hash())
                        .await
                        .map_err(Error::objects)?;
                }
            }
        }
        let lacked: Vec<ContentId> = ids
            .iter()
            .zip(held.iter())
            .filter(|(_, held)| !**held)
            .map(|(id, _)| *id)
            .collect();
        if lacked.is_empty() {
            return Ok(());
        }
        let public = self.public_has(&lacked).await?;
        let mut public = public.into_iter();
        for held in held.iter_mut().filter(|held| !**held) {
            *held = public.next().unwrap_or(false);
        }
        Ok(())
    }

    /// The content `id`, which the namespace of the region `region` lacks while it copies
    /// the history of its folder, read where it copies from: the namespace its folder fell
    /// in before it, then the public one, unless withdrawn.
    pub(crate) async fn copied_from_read(
        &self,
        regions: &RegionMap,
        region: &RegionId,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        let around = regions.around(region);
        if !around.is_public()
            && let Some(bytes) = self
                .objects
                .get_content_in(&around, id)
                .await
                .map_err(Error::objects)?
        {
            return Ok(Some(bytes));
        }
        self.public_read(id).await
    }

    /// The info of the content `id`, which the namespace of the region `region` lacks while
    /// it copies the history of its folder, from the records where it copies from.
    pub(crate) async fn copied_from_info(
        &self,
        regions: &RegionMap,
        region: &RegionId,
        id: ContentId,
    ) -> Result<Option<ContentInfo>, Error> {
        let around = regions.around(region);
        if !around.is_public()
            && let Some(info) = content_info_in(&self.objects, &around, id)
                .await
                .map_err(Error::content)?
        {
            return Ok(Some(info));
        }
        let mut info = [content_info_in(&self.objects, Namespace::PUBLIC, id)
            .await
            .map_err(Error::content)?];
        if info[0].is_some() {
            self.hide_withdrawn(&[id], &mut info, Some(regions)).await?;
        }
        let [info] = info;
        Ok(info)
    }

    /// The content whose git blob id is `blob`, which the namespace of the region `region`
    /// lacks while it copies the history of its folder, from the aliases where it copies
    /// from.
    pub(crate) async fn copied_from_blob(
        &self,
        regions: &RegionMap,
        region: &RegionId,
        blob: Oid,
    ) -> Result<Option<ContentId>, Error> {
        let around = regions.around(region);
        if !around.is_public()
            && let Some(content) = blob_content_in(&self.objects, &around, blob)
                .await
                .map_err(Error::content)?
        {
            return Ok(Some(content));
        }
        let Some(content) = blob_content_in(&self.objects, Namespace::PUBLIC, blob)
            .await
            .map_err(Error::content)?
        else {
            return Ok(None);
        };
        let withdrawn = self.withdrawn_of(&[content], Some(regions)).await?;
        Ok(match withdrawn.as_deref() {
            Some([true]) => None,
            _ => Some(content),
        })
    }
}

/// Whether a key that withdraws a public copy, written by the copy of `region`, withdraws it
/// with the regions `regions`: unless that region is copying still.
pub(crate) fn withdraws(regions: &RegionMap, region: &RegionId) -> bool {
    !regions.is_copying(region)
}
