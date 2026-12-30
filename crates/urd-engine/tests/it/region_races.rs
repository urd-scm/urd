//! A region set while changesets are made known, through two engines over the same stores:
//! no lock, and never a region active over a folder that a known changeset has files in
//! with its contents outside the region; nor a changeset left unknown by a region elsewhere.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::stores::Paused;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, changes, changeset, content, default_ws, encoded, path, run,
    write,
};
use urd_engine::state::REGIONS_KEY;
use urd_engine::{ChangesetRefusal, Engine, Error, RefName, RefRules, Refusal, Region, RepoApi};
use urd_meta::MemMeta;
use urd_store::{MemObjects, Namespace, RegionId};
use urd_types::id::{ChangesetId, ContentId};

/// `hr` over `people`, read and written by ada.
fn hr() -> Region {
    Region::new(RegionId::new("hr").unwrap(), path("people")).writing(["ada"])
}

/// A repository whose default workspace is at a changeset with a file `README`: its engine
/// over stores in memory, the stores, the changeset and the workspace's version.
async fn repository() -> (MemEngine, MemObjects, MemMeta, ChangesetId, u64) {
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let (id, version) = commit(&engine, &[], "README", 1, 1).await;
    (engine, objects, meta, id, version)
}

/// The changeset of `file`, whose contents are `content(n)`, on `parents`: its bytes and
/// its id.
fn of_file(parents: &[ChangesetId], file: &str, n: u64) -> (Vec<u8>, ChangesetId) {
    let next = changeset(
        parents,
        changes([(file, write(&content(n)))]),
        EPOCH_MILLIS + i64::try_from(n).unwrap(),
    );
    encoded(&next)
}

/// Creates the changeset of `file` on `parents` with `engine`, its contents put in the
/// public namespace, on the default workspace at `expected`: its id and the new version.
async fn commit(
    engine: &MemEngine,
    parents: &[ChangesetId],
    file: &str,
    n: u64,
    expected: u64,
) -> (ChangesetId, u64) {
    engine
        .put_contents_in(&Namespace::Public, vec![content(n)])
        .await
        .unwrap();
    let (bytes, id) = of_file(parents, file, n);
    let created = engine
        .create_changesets(&default_ws(), vec![bytes], expected)
        .await
        .unwrap();
    (id, created.version)
}

#[test]
fn a_changeset_made_known_between_the_scan_and_the_write_of_a_region_makes_it_copy_it() {
    run(async {
        let (plain, objects, meta, first, version) = repository().await;
        let (paused, reached, go) = Paused::on(meta, REGIONS_KEY);
        let setter = Engine::open(Clock::new(), objects, paused).await.unwrap();

        // The setter scanned the history, found nothing in `people`, and waits to write;
        // meanwhile a changeset with a file there, its contents public, is made known.
        let region = hr();
        let (set, raced) = tokio::join!(setter.set_region(&region), async {
            reached.await.unwrap();
            let (id, _) = commit(&plain, &[first], "people/ada.txt", 2, version).await;
            go.send(()).unwrap();
            id
        });
        assert!(set.unwrap().state.is_copying());
        assert_eq!(
            plain.workspace(&default_ws()).await.unwrap().unwrap().head,
            Some(raced)
        );
        assert_eq!(
            plain.copy_regions().await.unwrap(),
            std::slice::from_ref(&region.id)
        );
        let ada = plain.clone().checked_for("ada");
        assert_eq!(
            ada.read_content_in(
                &Namespace::Region(region.id.clone()),
                ContentId::of(&content(2))
            )
            .await
            .unwrap(),
            Some(content(2))
        );
        assert_eq!(
            plain
                .read_content(ContentId::of(&content(2)))
                .await
                .unwrap(),
            None
        );
    });
}

#[test]
fn a_changeset_whose_index_lost_the_race_to_a_region_is_checked_again_against_it() {
    run(async {
        let (plain, objects, meta, first, version) = repository().await;
        let (paused, reached, go) = Paused::on(meta, b"idx/cs/");
        let creator = Engine::open(Clock::new(), objects, paused).await.unwrap();
        plain
            .put_contents_in(&Namespace::Public, vec![content(2)])
            .await
            .unwrap();
        let (bytes, raced) = of_file(&[first], "people/ada.txt", 2);

        // The creator checked the changeset against no region, and waits to make it known;
        // meanwhile `people` becomes a region, its history empty.
        let (region, ws) = (hr(), default_ws());
        let (created, ()) = tokio::join!(
            creator.create_changesets(&ws, vec![bytes], version),
            async {
                reached.await.unwrap();
                plain.set_region(&region).await.unwrap();
                go.send(()).unwrap();
            }
        );
        // Checked again, its contents are not in the region: refused, and never known.
        match created {
            Err(Error::Refused(Refusal::Changeset { id, why, .. })) => {
                assert_eq!(id, raced);
                assert!(
                    matches!(*why, ChangesetRefusal::MissingContent { ref path, .. } if path.as_str() == "people/ada.txt"),
                    "{why:?}"
                );
            }
            other => panic!("a changeset with public contents in a region: {other:?}"),
        }
        assert_eq!(
            plain.workspace(&default_ws()).await.unwrap().unwrap().head,
            Some(first)
        );
        // Nor does a name make it known.
        let rules = RefRules::default();
        assert!(matches!(
            plain.make_ref(&RefName::new("leak").unwrap(), raced, rules).await,
            Err(Error::Refused(Refusal::UnknownChangeset(id))) if id == raced
        ));
    });
}

#[test]
fn a_changeset_stored_without_its_index_entry_is_known_once_checked_against_the_regions() {
    run(async {
        let (plain, objects, meta, first, version) = repository().await;
        let (paused, reached, go) = Paused::on(meta, b"idx/cs/");
        let creator = Engine::open(Clock::new(), objects, paused).await.unwrap();
        plain
            .put_contents_in(&Namespace::Public, vec![content(2)])
            .await
            .unwrap();
        let (bytes, stored) = of_file(&[first], "people/ada.txt", 2);

        // The creation stops before the index entry: the changeset is stored, unknown.
        let ws = default_ws();
        let creation = creator.create_changesets(&ws, vec![bytes], version);
        tokio::select! {
            created = creation => panic!("made known through a paused store: {created:?}"),
            told = reached => told.unwrap(),
        }
        drop(go);
        let rules = RefRules::default();
        let name = RefName::new("kept").unwrap();
        // Meanwhile a folder it has no file in becomes a region.
        let wiki = Region::new(RegionId::new("wiki").unwrap(), path("wiki"));
        plain.set_region(&wiki).await.unwrap();

        // Named, it is checked against the regions as they are now: its contents are where
        // they want them, and it is known.
        plain.make_ref(&name, stored, rules).await.unwrap();
        assert_eq!(plain.reference(&name).await.unwrap().unwrap().head, stored);
    });
}

#[test]
fn a_changeset_made_known_elsewhere_during_the_scan_makes_it_scan_again_and_set_the_region() {
    run(async {
        let (plain, objects, meta, first, version) = repository().await;
        let (paused, reached, go) = Paused::on(meta, REGIONS_KEY);
        let setter = Engine::open(Clock::new(), objects, paused).await.unwrap();

        // A changeset made known meanwhile, with no file in `people`: the first write is
        // refused, the history scanned again, and the region made.
        let region = hr();
        let (set, ()) = tokio::join!(setter.set_region(&region), async {
            reached.await.unwrap();
            commit(&plain, &[first], "src/lib.rs", 2, version).await;
            go.send(()).unwrap();
        });
        assert_eq!(set.unwrap(), region.clone().normalized());
        assert_eq!(
            plain.region(&region.id).await.unwrap(),
            Some(region.normalized())
        );
        let log = plain.region_log(None, None, 10).await.unwrap();
        assert_eq!(log.changes.len(), 1);
    });
}

#[test]
fn a_changeset_stored_without_its_index_entry_is_unknown_once_its_public_contents_are_withdrawn() {
    run(async {
        let (plain, objects, meta, first, version) = repository().await;
        let (second, version) = commit(&plain, &[first], "people/ada.txt", 2, version).await;
        // `people` becomes a region over its history: copying, nothing withdrawn yet.
        assert!(plain.set_region(&hr()).await.unwrap().state.is_copying());

        // Two changesets stored without their index entries, each by a creation that
        // stopped before it: one names the bytes of `README` at a public path, the other the
        // old version of `people/ada.txt`.
        let mut stored = Vec::new();
        for (n, file) in [(1, "notes/readme.txt"), (2, "notes/old-ada.txt")] {
            let (paused, reached, _go) = Paused::on(meta.clone(), b"idx/cs/");
            let creator = Engine::open(Clock::new(), objects.clone(), paused)
                .await
                .unwrap();
            let next = changeset(
                &[second],
                changes([(file, write(&content(n)))]),
                EPOCH_MILLIS + 10,
            );
            let (bytes, id) = encoded(&next);
            let ws = default_ws();
            let creation = creator.create_changesets(&ws, vec![bytes], version);
            tokio::select! {
                created = creation => panic!("made known through a paused store: {created:?}"),
                told = reached => told.unwrap(),
            }
            stored.push(id);
        }
        let [readme, old] = stored[..] else {
            unreachable!()
        };

        // The copy reads the changesets the index holds: no public path uses the old
        // version, and its public copy is withdrawn.
        assert_eq!(plain.copy_regions().await.unwrap(), [hr().id]);
        assert_eq!(
            plain
                .withdrawn(&[ContentId::of(&content(2)), ContentId::of(&content(1))])
                .await
                .unwrap(),
            Some(vec![true, false])
        );

        // Named, each is checked against the regions and the withdrawn copies as they are
        // now: the first is known, the second stays unknown.
        let rules = RefRules::default();
        let kept = RefName::new("kept").unwrap();
        plain.make_ref(&kept, readme, rules.clone()).await.unwrap();
        assert_eq!(plain.reference(&kept).await.unwrap().unwrap().head, readme);
        assert!(matches!(
            plain.make_ref(&RefName::new("leak").unwrap(), old, rules).await,
            Err(Error::Refused(Refusal::UnknownChangeset(id))) if id == old
        ));
    });
}
