//! A region declared over a folder that already has files in history: written copying, the
//! contents of every past version of its files copied into its namespace, served to its
//! readers meanwhile from where they were, then the public copies no public path uses
//! withdrawn, and the region active; changesets made during the copy, and removals during
//! and after it. A copy reads every changeset the repository knows, however many.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod common;

use common::stores::Paused;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, content, default_ws, encoded, path,
    refusal, refused, run,
};
use urd_engine::state::{REGIONS_KEY, WITHDRAWN_PREFIX};
use urd_engine::{ChangesetRefusal, CopyProgress, Engine, Refusal, Region, RegionState, RepoApi};
use urd_meta::MetaBackend;
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::changeset::FileChange;
use urd_types::id::{ChangesetId, ContentId};

fn hr_id() -> RegionId {
    RegionId::new("hr").unwrap()
}

fn hr_ns() -> Namespace {
    Namespace::Region(hr_id())
}

/// `hr` over `people`: read by ada, written by grace.
fn hr() -> Region {
    Region::new(hr_id(), path("people"))
        .reading(["ada"])
        .writing(["grace"])
}

fn id(n: u64) -> ContentId {
    ContentId::of(&content(n))
}

/// The change that writes `content(n)`.
fn file(n: u64) -> FileChange {
    common::write(&content(n))
}

/// Creates a changeset of `files` (each a path and the number of its contents) on `parents`,
/// on the default workspace at `expected`, its contents put by `engine` in the namespaces
/// the regions give their paths: its id and the workspace's new version.
async fn commit(
    engine: &MemEngine,
    parents: &[ChangesetId],
    files: &[(&str, u64)],
    expected: u64,
) -> (ChangesetId, u64) {
    let regions = engine.regions().await.unwrap();
    for &(file, n) in files {
        let ns = regions.namespace_of(&path(file));
        engine.put_contents_in(&ns, vec![content(n)]).await.unwrap();
    }
    let next = changeset(
        parents,
        changes(files.iter().map(|&(name, n)| (name, file(n)))),
        EPOCH_MILLIS + i64::try_from(expected).unwrap(),
    );
    let (bytes, next_id) = encoded(&next);
    let created = engine
        .create_changesets(&default_ws(), vec![bytes], expected)
        .await
        .unwrap();
    (next_id, created.version)
}

/// A repository with two changesets of files in `people` and outside it: `people/ada.txt`
/// at 1 then 2, `people/bob.txt` at 4 in the second; `README` at 3, and `wiki/same.txt` at
/// 5 in the first, whose bytes `people/team/same.txt` holds too. With the head and the
/// version of the default workspace.
async fn history() -> (Repo, ChangesetId, u64) {
    let repo = Repo::new().await;
    let (first, version) = commit(
        &repo.engine,
        &[],
        &[
            ("people/ada.txt", 1),
            ("README", 3),
            ("wiki/same.txt", 5),
            ("people/team/same.txt", 5),
        ],
        1,
    )
    .await;
    let (second, version) = commit(
        &repo.engine,
        &[first],
        &[("people/ada.txt", 2), ("people/bob.txt", 4)],
        version,
    )
    .await;
    (repo, second, version)
}

/// Whether the public namespace serves `n`, by each of its reads.
async fn public(engine: &MemEngine, n: u64) -> bool {
    let read = engine.read_content(id(n)).await.unwrap().is_some();
    let has = engine.has_contents(&[id(n)]).await.unwrap() == [true];
    let info = engine.content_infos(&[id(n)]).await.unwrap()[0].is_some();
    assert!(
        read == has && has == info,
        "{n}: read {read}, has {has}, info {info}"
    );
    read
}

#[test]
fn a_region_over_a_folder_with_history_copies_it_then_withdraws_the_public_copies() {
    run(async {
        let (repo, _, _) = history().await;
        let engine = &repo.engine;
        let set = engine.set_region(&hr()).await.unwrap();
        assert_eq!(set.state, RegionState::Copying(CopyProgress::default()));
        let listed = engine.region(&hr_id()).await.unwrap().unwrap();
        assert!(listed.state.is_copying(), "{listed:?}");
        let made = engine.region_log(None, None, 10).await.unwrap().changes;
        assert_eq!(made.len(), 1);
        assert!(made[0].after.as_ref().unwrap().state.is_copying());

        assert_eq!(engine.copy_regions().await.unwrap(), [hr_id()]);
        let active = engine.region(&hr_id()).await.unwrap().unwrap();
        assert_eq!(active.state, RegionState::Active);
        assert_eq!(active, hr().normalized());
        // The step is logged, by no one: the repository made it.
        let log = engine.region_log(None, None, 10).await.unwrap().changes;
        assert_eq!(log.len(), 2);
        assert!(log[1].before.as_ref().unwrap().state.is_copying());
        assert_eq!(log[1].after.as_ref(), Some(&active));
        assert_eq!(log[1].by, None);
        // Nothing left to copy.
        assert_eq!(engine.copy_regions().await.unwrap(), []);

        // Every old version reads through the region, for its readers alone.
        let ada = engine.clone().checked_for("ada");
        for n in [1, 2, 4, 5] {
            assert_eq!(
                ada.read_content_in(&hr_ns(), id(n)).await.unwrap(),
                Some(content(n)),
                "{n}"
            );
        }
        assert_eq!(
            ada.has_contents_in(&hr_ns(), &[id(1), id(2), id(3)])
                .await
                .unwrap(),
            [true, true, false]
        );
        let bob = engine.clone().checked_for("bob");
        assert_eq!(
            refusal(bob.read_content_in(&hr_ns(), id(1)).await),
            Refusal::NotReader { region: hr_id() }
        );

        // The public copies no public path uses are withdrawn; the others stay.
        for n in [1, 2, 4] {
            assert!(!public(engine, n).await, "{n}");
            assert!(!public(&bob, n).await, "{n}");
        }
        assert!(public(engine, 3).await);
        assert!(public(engine, 5).await, "the same bytes at a public path");
        assert_eq!(
            engine
                .withdrawn(&[id(1), id(2), id(3), id(4), id(5)])
                .await
                .unwrap(),
            Some(vec![true, true, false, true, false])
        );
        // By git's id too.
        let git_id = engine.content_infos_in(&hr_ns(), &[id(1)]).await.unwrap()[0]
            .unwrap()
            .git
            .unwrap();
        assert_eq!(
            engine.contents_of_git_blobs(&[git_id]).await.unwrap(),
            [None]
        );
        assert_eq!(
            engine
                .contents_of_git_blobs_in(&hr_ns(), &[git_id])
                .await
                .unwrap(),
            [Some(id(1))]
        );
        // The bytes are still in the store, for a compaction to remove.
        assert!(repo.objects.has(id(1).hash()).await.unwrap());
    });
}

#[test]
fn a_repository_that_withdrew_nothing_says_so() {
    run(async {
        let (repo, _, _) = history().await;
        assert_eq!(repo.engine.withdrawn(&[id(1)]).await.unwrap(), None);
        // A region over a folder with no history is active at once, and withdraws nothing.
        let fresh = Region::new(RegionId::new("new").unwrap(), path("fresh"));
        assert_eq!(
            repo.engine.set_region(&fresh).await.unwrap().state,
            RegionState::Active
        );
        assert_eq!(repo.engine.copy_regions().await.unwrap(), []);
        assert_eq!(repo.engine.withdrawn(&[id(1)]).await.unwrap(), None);
    });
}

#[test]
fn bytes_a_public_path_held_in_any_changeset_stay_public() {
    run(async {
        let (repo, head, version) = history().await;
        let engine = &repo.engine;
        // `people/bob.txt`'s bytes at a public path in a changeset whose file is gone since.
        let (third, version) = commit(engine, &[head], &[("tmp/bob.txt", 4)], version).await;
        let gone = changeset(
            &[third],
            changes([("tmp/bob.txt", FileChange::Delete)]),
            EPOCH_MILLIS + 100,
        );
        let (bytes, _) = encoded(&gone);
        engine
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        engine.set_region(&hr()).await.unwrap();
        engine.copy_regions().await.unwrap();
        assert!(public(engine, 4).await);
        assert!(!public(engine, 1).await);
    });
}

#[test]
fn while_it_copies_a_reader_reads_what_is_not_copied_yet_and_no_one_else_does() {
    run(async {
        let (repo, _, _) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        // Nothing is copied yet.
        assert!(!repo.objects.has_in(&hr_ns(), id(1).hash()).await.unwrap());
        let ada = engine.clone().checked_for("ada");
        assert_eq!(
            ada.read_content_in(&hr_ns(), id(1)).await.unwrap(),
            Some(content(1))
        );
        assert_eq!(
            ada.has_contents_in(&hr_ns(), &[id(1), id(9)])
                .await
                .unwrap(),
            [true, false]
        );
        assert!(ada.content_infos_in(&hr_ns(), &[id(2)]).await.unwrap()[0].is_some());
        let bob = engine.clone().checked_for("bob");
        assert_eq!(
            refusal(bob.read_content_in(&hr_ns(), id(1)).await),
            Refusal::NotReader { region: hr_id() }
        );
        assert_eq!(
            refusal(bob.has_contents_in(&hr_ns(), &[id(1)]).await),
            Refusal::NotReader { region: hr_id() }
        );
        // The public copies are not withdrawn yet: no one gets anything new, nor loses it.
        assert!(public(&bob, 1).await);
        assert_eq!(engine.withdrawn(&[id(1)]).await.unwrap(), None);
    });
}

#[test]
fn changesets_made_during_the_copy_land_in_the_region_or_keep_their_contents_public() {
    run(async {
        let (repo, head, version) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        // A new version under the folder lands in the region, put there by its writer; an old
        // version named again under it, without its bytes, is copied in for the changeset.
        let grace = engine.clone().checked_for("grace");
        grace
            .put_contents_in(&hr_ns(), vec![content(6)])
            .await
            .unwrap();
        let next = changeset(
            &[head],
            changes([("people/ada.txt", file(6)), ("people/again.txt", file(1))]),
            EPOCH_MILLIS + 50,
        );
        let (bytes, _) = encoded(&next);
        let created = grace
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        assert!(repo.objects.has_in(&hr_ns(), id(1).hash()).await.unwrap());
        assert!(!repo.objects.has(id(6).hash()).await.unwrap());

        // The last step waits; meanwhile an old version of `people/ada.txt` is named at a
        // public path, its public copy not withdrawn yet.
        let (paused, reached, go) = Paused::on(repo.meta.clone(), REGIONS_KEY);
        let job = Engine::open(Clock::new(), repo.objects.clone(), paused)
            .await
            .unwrap();
        let (copied, ()) = tokio::join!(job.copy_regions(), async {
            reached.await.unwrap();
            let public = changeset(
                &[created.head],
                changes([("wiki/old-ada.txt", file(2))]),
                EPOCH_MILLIS + 60,
            );
            let (bytes, _) = encoded(&public);
            engine
                .create_changesets(&default_ws(), vec![bytes], created.version)
                .await
                .unwrap();
            go.send(()).unwrap();
        });
        assert_eq!(copied.unwrap(), [hr_id()]);
        assert!(
            !engine
                .region(&hr_id())
                .await
                .unwrap()
                .unwrap()
                .state
                .is_copying()
        );
        // Used at a public path since: public. The others are withdrawn.
        assert!(public(engine, 2).await);
        assert!(!public(engine, 1).await);
        assert!(!public(engine, 4).await);
        let ada = engine.clone().checked_for("ada");
        for n in [1, 2, 4, 6] {
            assert_eq!(
                ada.read_content_in(&hr_ns(), id(n)).await.unwrap(),
                Some(content(n)),
                "{n}"
            );
        }
    });
}

#[test]
fn a_changeset_made_between_the_walk_and_the_keys_keeps_its_contents_public() {
    run(async {
        let (repo, head, version) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        // The keys that withdraw wait; meanwhile a public path names an old version.
        let (paused, reached, go) = Paused::on(repo.meta.clone(), WITHDRAWN_PREFIX);
        let job = Engine::open(Clock::new(), repo.objects.clone(), paused)
            .await
            .unwrap();
        let (copied, ()) = tokio::join!(job.copy_regions(), async {
            reached.await.unwrap();
            commit(engine, &[head], &[("wiki/bob.txt", 4)], version).await;
            go.send(()).unwrap();
        });
        assert_eq!(copied.unwrap(), [hr_id()]);
        assert!(public(engine, 4).await);
        assert!(!public(engine, 1).await);
        assert!(!public(engine, 2).await);
    });
}

#[test]
fn a_withdrawn_copy_is_missing_for_a_public_changeset_until_its_bytes_are_put_again() {
    run(async {
        let (repo, head, version) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        engine.copy_regions().await.unwrap();
        let (bytes, refused_id) = encoded(&changeset(
            &[head],
            changes([("wiki/ada.txt", file(1))]),
            EPOCH_MILLIS + 70,
        ));
        assert_eq!(
            refusal(
                engine
                    .create_changesets(&default_ws(), vec![bytes.clone()], version)
                    .await
            ),
            refused(
                0,
                refused_id,
                ChangesetRefusal::MissingContent {
                    path: path("wiki/ada.txt"),
                    content: id(1),
                }
            )
        );
        // Whoever puts the bytes has them: public again.
        engine.put_contents(vec![content(1)]).await.unwrap();
        assert!(public(engine, 1).await);
        engine
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        assert!(!public(engine, 2).await);
    });
}

#[test]
fn the_people_of_a_region_copying_change_and_it_stays_copying() {
    run(async {
        let (repo, _, _) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        let more = engine.set_region(&hr().reading(["bob"])).await.unwrap();
        assert!(more.state.is_copying());
        assert!(more.readers.contains("bob"));
        engine.copy_regions().await.unwrap();
        let bob = engine.clone().checked_for("bob");
        assert_eq!(
            bob.read_content_in(&hr_ns(), id(1)).await.unwrap(),
            Some(content(1))
        );
    });
}

#[test]
fn removing_a_region_during_its_copy_leaves_every_old_version_public() {
    run(async {
        let (repo, _, _) = history().await;
        let engine = &repo.engine;
        // Before anything is copied.
        engine.set_region(&hr()).await.unwrap();
        engine.remove_region(&hr_id()).await.unwrap();
        assert_eq!(engine.copy_regions().await.unwrap(), []);
        for n in [1, 2, 4, 5] {
            assert!(public(engine, n).await, "{n}");
        }

        // With every content copied and its keys written, before the region is active.
        engine.set_region(&hr()).await.unwrap();
        let (paused, reached, go) = Paused::on(repo.meta.clone(), REGIONS_KEY);
        let job = Engine::open(Clock::new(), repo.objects.clone(), paused)
            .await
            .unwrap();
        let (copied, ()) = tokio::join!(job.copy_regions(), async {
            reached.await.unwrap();
            let written = repo
                .meta
                .scan(urd_meta::KeyRange::prefix(WITHDRAWN_PREFIX), 10)
                .await
                .unwrap();
            assert_eq!(written.value.len(), 3);
            engine.remove_region(&hr_id()).await.unwrap();
            go.send(()).unwrap();
        });
        assert_eq!(copied.unwrap(), []);
        assert_eq!(engine.regions().await.unwrap().len(), 0);
        for n in [1, 2, 4, 5] {
            assert!(public(engine, n).await, "{n}");
        }
        assert_eq!(engine.withdrawn(&[id(1)]).await.unwrap(), None);
        assert_eq!(repo.objects.regions_held().await.unwrap(), []);
    });
}

#[test]
fn removing_a_region_after_its_copy_makes_every_old_version_public_again() {
    run(async {
        let (repo, _, _) = history().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        engine.copy_regions().await.unwrap();
        assert!(!public(engine, 1).await);
        engine.remove_region(&hr_id()).await.unwrap();
        for n in [1, 2, 4, 5] {
            assert!(public(engine, n).await, "{n}");
        }
        assert_eq!(engine.withdrawn(&[id(1)]).await.unwrap(), None);
        assert_eq!(repo.objects.regions_held().await.unwrap(), []);
        // And declared again, the copy runs again.
        engine.set_region(&hr()).await.unwrap();
        engine.copy_regions().await.unwrap();
        assert!(!public(engine, 1).await);
        let ada = engine.clone().checked_for("ada");
        assert_eq!(
            ada.read_content_in(&hr_ns(), id(2)).await.unwrap(),
            Some(content(2))
        );
    });
}

#[test]
fn a_region_inside_another_copies_from_it_and_its_removal_keeps_its_contents_there() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        // `hr` over `people`, made over an empty folder; files land in it.
        engine.set_region(&hr()).await.unwrap();
        let (first, version) = commit(
            engine,
            &[],
            &[("people/pay/2026.csv", 1), ("people/ada.txt", 2)],
            1,
        )
        .await;
        commit(engine, &[first], &[("people/pay/2027.csv", 3)], version).await;
        // `pay` inside it, over a folder with history: copied from `hr`.
        let pay_id = RegionId::new("pay").unwrap();
        let pay = Region::new(pay_id.clone(), path("people/pay"))
            .reading(["ada"])
            .writing(["grace"]);
        assert!(engine.set_region(&pay).await.unwrap().state.is_copying());
        assert_eq!(
            engine.copy_regions().await.unwrap(),
            std::slice::from_ref(&pay_id)
        );
        let pay_ns = Namespace::Region(pay_id.clone());
        let ada = engine.clone().checked_for("ada");
        for n in [1, 3] {
            assert_eq!(
                ada.read_content_in(&pay_ns, id(n)).await.unwrap(),
                Some(content(n)),
                "{n}"
            );
        }
        // Never public: nothing to withdraw there, or to give back.
        for n in [1, 2, 3] {
            assert!(!public(engine, n).await, "{n}");
        }
        engine.remove_region(&pay_id).await.unwrap();
        assert!(
            ada.read_content_in(&hr_ns(), id(3))
                .await
                .unwrap()
                .is_some()
        );
        for n in [1, 2, 3] {
            assert!(!public(engine, n).await, "{n}");
        }
    });
}

#[test]
fn a_copy_reads_every_changeset_past_a_page_of_the_index() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        // More changesets than a page of the index, each with a version of a file of the
        // folder that no other has.
        let count = 1_001;
        engine
            .put_contents((0..count).map(content).collect())
            .await
            .unwrap();
        let mut batch = Vec::new();
        let mut parents = Vec::new();
        for n in 0..count {
            let next = changeset(
                &parents,
                changes([("people/ada.txt", file(n))]),
                EPOCH_MILLIS + i64::try_from(n).unwrap(),
            );
            let (bytes, id) = encoded(&next);
            batch.push(bytes);
            parents = vec![id];
        }
        engine
            .create_changesets(&default_ws(), batch, 1)
            .await
            .unwrap();

        engine.set_region(&hr()).await.unwrap();
        assert_eq!(engine.copy_regions().await.unwrap(), [hr_id()]);
        let ids: Vec<ContentId> = (0..count).map(id).collect();
        let ada = engine.clone().checked_for("ada");
        let held = ada.has_contents_in(&hr_ns(), &ids).await.unwrap();
        let missing: Vec<u64> = (0..count)
            .zip(held)
            .filter_map(|(n, held)| (!held).then_some(n))
            .collect();
        assert_eq!(missing, Vec::<u64>::new());
    });
}
