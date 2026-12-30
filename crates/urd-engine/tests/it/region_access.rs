//! The record of the regions and who reads and writes them: set, listed, shown, logged and
//! removed; refused over a folder with files in history; a checked engine reading and
//! writing only where its user may; and a removal that copies the region's contents where
//! its files fall, but those of the regions inside it, a batch at a time, finished when it
//! stopped half way.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::stores::InFlight;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, content, default_ws, encoded, path,
    refusal, refused, run, write,
};
use urd_engine::state::{
    REGION_LOG_PREFIX, REGIONS_KEY, decode_region_change, decode_regions, encode_region_change,
    encode_regions,
};
use urd_engine::{
    ChangesetRefusal, Engine, Refusal, Region, RegionChange, RegionMap, RegionRefusal, RegionState,
    RepoApi,
};
use urd_meta::{MemMeta, MetaBackend, Txn, Write};
use urd_store::{MemObjects, Namespace, ObjectBackend, RegionId};
use urd_types::changeset::FileChange;
use urd_types::id::{ChangesetId, ContentId};

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn ns(text: &str) -> Namespace {
    Namespace::Region(id(text))
}

/// `hr` over `people`: read by ada, written by grace.
fn hr() -> Region {
    Region::new(id("hr"), path("people"))
        .reading(["ada"])
        .writing(["grace"])
}

/// `pay` over `people/pay`, inside `hr`: read by bob, written by grace and carol.
fn pay() -> Region {
    Region::new(id("pay"), path("people/pay"))
        .reading(["bob"])
        .writing(["grace", "carol"])
}

/// Creates a changeset of `files` on the default workspace at `expected`, its contents put
/// by `engine` in the namespaces of the repository's regions.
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
        changes(files.iter().map(|&(file, n)| (file, write(&content(n))))),
        EPOCH_MILLIS + i64::try_from(expected).unwrap(),
    );
    let (bytes, next_id) = encoded(&next);
    let created = engine
        .create_changesets(&default_ws(), vec![bytes], expected)
        .await
        .unwrap();
    assert_eq!(created.head, next_id);
    (next_id, created.version)
}

/// A changeset refused to a user: who makes it, its changes, the path refused and the
/// region the user does not write.
type Case<'a> = (&'a MemEngine, Vec<(&'a str, FileChange)>, &'a str, &'a str);

#[test]
fn a_region_is_set_listed_shown_logged_and_removed() {
    run(async {
        let repo = Repo::new().await;
        let admin = repo.engine.clone().acting_for("root");
        assert_eq!(admin.regions().await.unwrap(), RegionMap::new());
        assert_eq!(admin.region_log(None, None, 10).await.unwrap().changes, []);

        // A writer is kept among the readers.
        repo.clock.set(EPOCH_MILLIS + 5);
        let set = admin.set_region(&hr()).await.unwrap();
        assert_eq!(set, hr().reading(["grace"]));
        assert_eq!(set, hr().normalized());
        assert_eq!(admin.region(&id("hr")).await.unwrap(), Some(set.clone()));
        assert_eq!(admin.region(&id("pay")).await.unwrap(), None);
        assert_eq!(
            admin.regions().await.unwrap(),
            RegionMap::new().with(set.clone())
        );
        // The same again changes nothing, and logs nothing.
        assert_eq!(admin.set_region(&hr()).await.unwrap(), set);
        // The people change; the folder stays.
        let more = admin.set_region(&hr().reading(["bob"])).await.unwrap();
        assert!(more.readers.contains("bob"));
        admin.set_region(&pay()).await.unwrap();
        admin.remove_region(&id("hr")).await.unwrap();
        let left = admin.regions().await.unwrap();
        assert_eq!(left, RegionMap::new().with(pay().normalized()));

        let log = admin.region_log(None, None, 10).await.unwrap();
        assert!(!log.more);
        let seen: Vec<_> = log
            .changes
            .iter()
            .map(|change| {
                (
                    change.region.as_str().to_owned(),
                    change.before.clone(),
                    change.after.clone(),
                    change.by.clone(),
                )
            })
            .collect();
        let root = Some("root".to_owned());
        assert_eq!(
            seen,
            [
                ("hr".to_owned(), None, Some(set.clone()), root.clone()),
                (
                    "hr".to_owned(),
                    Some(set.clone()),
                    Some(more.clone()),
                    root.clone()
                ),
                (
                    "pay".to_owned(),
                    None,
                    Some(pay().normalized()),
                    root.clone()
                ),
                ("hr".to_owned(), Some(more.clone()), None, root.clone()),
            ]
        );
        assert_eq!(log.changes[0].millis, EPOCH_MILLIS + 5);
        assert!(
            log.changes
                .windows(2)
                .all(|pair| pair[0].sequence < pair[1].sequence)
        );

        // In pages, and of one region.
        let first = admin.region_log(None, None, 3).await.unwrap();
        assert_eq!(first.changes, log.changes[..3]);
        assert!(first.more);
        let rest = admin
            .region_log(None, Some(first.changes[2].sequence), 3)
            .await
            .unwrap();
        assert_eq!(rest.changes, log.changes[3..]);
        assert!(!rest.more);
        let of_hr = admin.region_log(Some(&id("hr")), None, 2).await.unwrap();
        assert_eq!(
            of_hr.changes,
            [log.changes[0].clone(), log.changes[1].clone()]
        );
        assert!(of_hr.more);
        let of_pay = admin.region_log(Some(&id("pay")), None, 10).await.unwrap();
        assert_eq!(of_pay.changes, [log.changes[2].clone()]);
        assert_eq!(
            refusal(admin.region_log(None, None, 0).await),
            Refusal::ZeroLimit
        );
        assert_eq!(
            refusal(admin.remove_region(&id("hr")).await),
            Refusal::UnknownRegion { region: id("hr") }
        );

        // The record is one value, as its encoding writes it.
        let stored = repo.meta.get(REGIONS_KEY).await.unwrap().value.unwrap();
        assert_eq!(stored.value, encode_regions(&left));
        assert_eq!(decode_regions(REGIONS_KEY, &stored.value).unwrap(), left);
    });
}

#[test]
fn a_region_over_a_folder_with_files_in_history_copies_it_first() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        // A file in `people` in the first changeset only: deleted by the second.
        let (first, version) =
            commit(engine, &[], &[("people/ada.txt", 1), ("README", 2)], 1).await;
        let gone = changeset(
            &[first],
            changes([("people/ada.txt", FileChange::Delete)]),
            EPOCH_MILLIS + 10,
        );
        let (bytes, _) = encoded(&gone);
        engine
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        // Only in the first changeset, which no head names any more; or a file at the
        // folder's own path: copying.
        for folder in ["people", "people/ada.txt", "README"] {
            let region = Region::new(id("hr"), path(folder));
            let set = engine.set_region(&region).await.unwrap();
            assert!(set.state.is_copying(), "{folder}");
            engine.remove_region(&id("hr")).await.unwrap();
        }
        // An empty folder, or one below a file, has nothing in history: active at once.
        for folder in ["people/new", "docs", "README/below"] {
            let region = Region::new(id("ok"), path(folder));
            let set = engine.set_region(&region).await.unwrap();
            assert_eq!(set.state, RegionState::Active, "{folder}");
            engine.remove_region(&id("ok")).await.unwrap();
        }
        engine
            .set_region(&Region::new(id("new"), path("people/new")))
            .await
            .unwrap();

        // A folder has one region; a region keeps its folder; users follow the rules.
        let taken = Region::new(id("other"), path("people/new"));
        assert_eq!(
            refusal(engine.set_region(&taken).await),
            Refusal::Region {
                region: id("other"),
                why: RegionRefusal::FolderTaken { other: id("new") },
            }
        );
        let moved = Region::new(id("new"), path("docs"));
        assert_eq!(
            refusal(engine.set_region(&moved).await),
            Refusal::Region {
                region: id("new"),
                why: RegionRefusal::FolderFixed {
                    folder: path("people/new")
                },
            }
        );
        for user in ["", "a,b", "tab\there", &"x".repeat(256)] {
            let bad = Region::new(id("new"), path("people/new")).writing([user]);
            assert_eq!(
                refusal(engine.set_region(&bad).await),
                Refusal::Region {
                    region: id("new"),
                    why: RegionRefusal::BadUser {
                        user: user.to_owned()
                    },
                }
            );
        }
        assert_eq!(engine.regions().await.unwrap().len(), 1);
    });
}

/// A repository with the regions `hr`, `pay` inside it, and `ops` over `deploy/keys`
/// written by olga; and a first changeset with files in `hr`, `pay` and public, made by the
/// engine of the command line, unchecked; with the version of the default workspace.
async fn three_regions() -> (Repo, ChangesetId, u64) {
    let repo = Repo::new().await;
    let owner = &repo.engine;
    owner.set_region(&hr()).await.unwrap();
    owner.set_region(&pay()).await.unwrap();
    owner
        .set_region(&Region::new(id("ops"), path("deploy/keys")).writing(["olga"]))
        .await
        .unwrap();
    // Unchecked, the engine of the command line puts and reads anywhere.
    let (first, version) = commit(
        owner,
        &[],
        &[
            ("people/ada.txt", 1),
            ("people/pay/2026.csv", 2),
            ("README", 3),
        ],
        1,
    )
    .await;
    (repo, first, version)
}

#[test]
fn a_checked_engine_reads_and_writes_a_region_only_for_its_people() {
    run(async {
        let (repo, _, _) = three_regions().await;
        let owner = &repo.engine;
        let (secret, wage) = (ContentId::of(&content(1)), ContentId::of(&content(2)));
        let as_user = |user: &str| owner.clone().checked_for(user);

        // ada reads `hr`, not `pay`; grace reads both, as their writer.
        let ada = as_user("ada");
        assert_eq!(
            ada.read_content_in(&ns("hr"), secret).await.unwrap(),
            Some(content(1))
        );
        assert_eq!(
            refusal(ada.read_content_in(&ns("pay"), wage).await),
            Refusal::NotReader { region: id("pay") }
        );
        let grace = as_user("grace");
        assert_eq!(
            grace.read_content_in(&ns("pay"), wage).await.unwrap(),
            Some(content(2))
        );
        // bob reads `pay` alone, and nested regions are read by who reads them all.
        let bob = as_user("bob");
        assert_eq!(
            refusal(bob.read_content_in(&ns("pay"), wage).await),
            Refusal::NotReader { region: id("hr") }
        );
        // An admin is no one to a region.
        let root = as_user("root");
        for refused_call in [
            root.read_content_in(&ns("hr"), secret).await,
            root.has_contents_in(&ns("hr"), &[secret])
                .await
                .map(|_| None),
            root.content_infos_in(&ns("hr"), &[secret])
                .await
                .map(|_| None),
            root.contents_of_git_blobs_in(&ns("hr"), &[])
                .await
                .map(|_| None),
        ] {
            assert_eq!(
                refusal(refused_call),
                Refusal::NotReader { region: id("hr") }
            );
        }
        // A public read of an id that lives only in a region is missing, for anyone.
        assert_eq!(root.read_content(secret).await.unwrap(), None);
        assert_eq!(root.has_contents(&[secret]).await.unwrap(), [false]);

        // Puts need writers.
        assert_eq!(
            refusal(ada.put_contents_in(&ns("hr"), vec![content(9)]).await),
            Refusal::NotWriter { region: id("hr") }
        );
        assert_eq!(
            refusal(
                ada.put_framed_contents_in(&ns("hr"), vec![(content(9), Vec::new())])
                    .await
            ),
            Refusal::NotWriter { region: id("hr") }
        );
        let carol = as_user("carol");
        assert_eq!(
            refusal(carol.put_contents_in(&ns("pay"), vec![content(9)]).await),
            Refusal::NotWriter { region: id("hr") }
        );
        grace
            .put_contents_in(&ns("pay"), vec![content(9)])
            .await
            .unwrap();
    });
}

#[test]
fn a_caller_is_told_which_regions_it_reads_and_writes() {
    run(async {
        let (repo, _, _) = three_regions().await;
        let owner = &repo.engine;
        let access = |user: &str| {
            let engine = owner.clone().checked_for(user);
            async move { engine.region_access().await.unwrap() }
        };
        let ids = |regions: &[&str]| regions.iter().map(|text| id(text)).collect::<Vec<_>>();
        let sets = |access: &urd_engine::RegionAccess| {
            (
                access.reads.iter().cloned().collect::<Vec<_>>(),
                access.writes.iter().cloned().collect::<Vec<_>>(),
            )
        };

        // grace writes `hr` and `pay`, so reads them; ada reads `hr` alone; bob reads `pay`
        // but not `hr` around it, so reads neither: nested regions intersect.
        let grace = access("grace").await;
        assert_eq!(grace.map, owner.regions().await.unwrap());
        assert_eq!(sets(&grace), (ids(&["hr", "pay"]), ids(&["hr", "pay"])));
        assert_eq!(sets(&access("ada").await), (ids(&["hr"]), ids(&[])));
        assert_eq!(sets(&access("bob").await), (ids(&[]), ids(&[])));
        assert_eq!(sets(&access("olga").await), (ids(&["ops"]), ids(&["ops"])));
        // carol writes `pay` but not `hr` around it.
        assert_eq!(sets(&access("carol").await), (ids(&[]), ids(&[])));

        // What follows for a path: the region it is kept in, whether the caller reads and
        // writes it, and the folders a working copy of the caller leaves out.
        let ada = access("ada").await;
        assert_eq!(ada.namespace_of(&path("people/pay/x")), ns("pay"));
        assert!(ada.unread(&path("people/ada.txt")).is_none());
        assert_eq!(
            ada.unread(&path("people/pay/x")).map(|r| r.id.as_str()),
            Some("pay")
        );
        assert_eq!(
            ada.unwritten(&path("people/ada.txt"))
                .map(|r| r.id.as_str()),
            Some("hr")
        );
        assert!(ada.unwritten(&path("README")).is_none());
        let hidden: Vec<&str> = ada.hidden().iter().map(|r| r.folder.as_str()).collect();
        assert_eq!(hidden, ["deploy/keys", "people/pay"]);
        // Inside a folder left out, nothing more is: the outermost one alone.
        let bob = access("bob").await;
        let hidden: Vec<&str> = bob.hidden().iter().map(|r| r.folder.as_str()).collect();
        assert_eq!(hidden, ["deploy/keys", "people"]);
        assert!(bob.may_read_namespace(&Namespace::Public));
        assert!(!bob.may_read_namespace(&ns("pay")));

        // The engine of the command line checks no one: it reads and writes every region.
        let unchecked = owner.region_access().await.unwrap();
        assert_eq!(
            sets(&unchecked),
            (ids(&["hr", "ops", "pay"]), ids(&["hr", "ops", "pay"]))
        );
        assert_eq!(unchecked.hidden().len(), 0);
        // A repository without regions tells nothing to read.
        let empty = Repo::new().await;
        let none = empty.engine.region_access().await.unwrap();
        assert!(none.is_empty());
        assert_eq!(none.hidden().len(), 0);
    });
}

#[test]
fn a_changeset_needs_a_writer_of_every_region_that_holds_its_paths() {
    run(async {
        let (repo, first, version) = three_regions().await;
        let owner = &repo.engine;
        let [ada, bob, carol, grace, root] =
            ["ada", "bob", "carol", "grace", "root"].map(|user| owner.clone().checked_for(user));
        // A changeset that changes a path needs a writer of every region holding it.
        let changes_of = |files: Vec<(&str, FileChange)>, n: i64| {
            encoded(&changeset(&[first], changes(files), EPOCH_MILLIS + n))
        };
        let cases: [Case<'_>; 6] = [
            (
                &ada,
                vec![("people/bob.txt", write(&content(1)))],
                "people/bob.txt",
                "hr",
            ),
            (
                &ada,
                vec![("people/ada.txt", FileChange::Delete)],
                "people/ada.txt",
                "hr",
            ),
            (
                &carol,
                vec![("people/pay/2027.csv", write(&content(9)))],
                "people/pay/2027.csv",
                "hr",
            ),
            (
                &root,
                vec![
                    ("README", write(&content(3))),
                    ("people/x", write(&content(1))),
                ],
                "people/x",
                "hr",
            ),
            // A file written at a directory replaces what is in it.
            (&bob, vec![("people", write(&content(3)))], "people", "hr"),
            (
                &grace,
                vec![("deploy", write(&content(3)))],
                "deploy",
                "ops",
            ),
        ];
        for (n, (engine, files, at, region)) in (20..).zip(cases) {
            let (bytes, refused_id) = changes_of(files, n);
            assert_eq!(
                refusal(
                    engine
                        .create_changesets(&default_ws(), vec![bytes.clone()], version)
                        .await
                ),
                refused(
                    0,
                    refused_id,
                    ChangesetRefusal::NotWriter {
                        path: path(at),
                        region: id(region),
                    }
                ),
                "{at}"
            );
            assert_eq!(
                refusal(engine.put_changesets(vec![bytes]).await),
                refused(
                    0,
                    refused_id,
                    ChangesetRefusal::NotWriter {
                        path: path(at),
                        region: id(region),
                    }
                )
            );
        }
        // Public paths need nothing; grace writes both regions.
        grace
            .put_contents_in(&ns("pay"), vec![content(9)])
            .await
            .unwrap();
        let (bytes, _) = changes_of(vec![("README", write(&content(3)))], 40);
        let created = root
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        let (bytes, _) = encoded(&changeset(
            &[created.head],
            changes([
                ("people/pay/2026.csv", write(&content(9))),
                ("people/ada.txt", FileChange::Delete),
            ]),
            EPOCH_MILLIS + 41,
        ));
        grace
            .create_changesets(&default_ws(), vec![bytes], created.version)
            .await
            .unwrap();
    });
}

#[test]
fn removing_a_region_copies_its_contents_where_its_files_fall() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        engine.set_region(&pay()).await.unwrap();
        let (first, version) = commit(
            engine,
            &[],
            &[
                ("people/ada.txt", 1),
                ("people/pay/2026.csv", 2),
                ("README", 3),
            ],
            1,
        )
        .await;
        commit(
            engine,
            &[first],
            &[("people/pay/2027.csv", 4), ("people/pay/sub/x", 5)],
            version,
        )
        .await;
        let ids = |ns: &[u64]| {
            ns.iter()
                .map(|&n| ContentId::of(&content(n)))
                .collect::<Vec<_>>()
        };

        // `pay` inside `hr`: its contents fall in `hr`.
        engine.remove_region(&id("pay")).await.unwrap();
        assert_eq!(
            engine
                .has_contents_in(&ns("hr"), &ids(&[1, 2, 4, 5]))
                .await
                .unwrap(),
            [true; 4]
        );
        assert_eq!(
            engine.has_contents(&ids(&[1, 2, 4, 5])).await.unwrap(),
            [false; 4]
        );
        assert_eq!(repo.objects.regions_held().await.unwrap(), [id("hr")]);
        assert!(
            !repo
                .objects
                .has_in(&ns("pay"), ids(&[2])[0].hash())
                .await
                .unwrap()
        );
        // Its readers read them: who reads `hr`.
        let ada = engine.clone().checked_for("ada");
        assert_eq!(
            ada.read_content_in(&ns("hr"), ids(&[4])[0]).await.unwrap(),
            Some(content(4))
        );

        // `hr`, the last: every content is public, with its records.
        engine.remove_region(&id("hr")).await.unwrap();
        assert_eq!(
            engine.has_contents(&ids(&[1, 2, 3, 4, 5])).await.unwrap(),
            [true; 5]
        );
        assert!(engine.content_infos(&ids(&[1])).await.unwrap()[0].is_some());
        assert_eq!(repo.objects.regions_held().await.unwrap(), []);
        let anyone = engine.clone().checked_for("anyone");
        assert_eq!(
            anyone.read_content(ids(&[1])[0]).await.unwrap(),
            Some(content(1))
        );
        // And the files are made again by anyone, now that they are public.
        assert_eq!(engine.finish_region_removals().await.unwrap(), []);
    });
}

#[test]
fn removing_a_region_copies_its_files_but_those_of_a_region_inside_it_wherever_a_directory_is() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        // `inner` over `people/b/pay`: of the same directory at `people/a` and `people/b`,
        // the file `pay/f` is in `hr` at the first, in `inner` at the second.
        let inner = Region::new(id("inner"), path("people/b/pay"));
        engine.set_region(&hr()).await.unwrap();
        engine.set_region(&inner).await.unwrap();
        let (first, _) = commit(
            engine,
            &[],
            &[
                ("people/a/g", 2),
                ("people/a/pay/f", 1),
                ("people/b/g", 2),
                ("people/b/pay/f", 1),
                ("people/h", 3),
            ],
            1,
        )
        .await;
        let a = engine.entry(first, &path("people/a")).await.unwrap();
        let b = engine.entry(first, &path("people/b")).await.unwrap();
        assert_eq!(a, b, "one directory at both paths");
        let ids = |ns: &[u64]| {
            ns.iter()
                .map(|&n| ContentId::of(&content(n)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            engine.has_contents(&ids(&[1, 2, 3])).await.unwrap(),
            [false; 3]
        );

        // The directory is walked at each path: `people/a/pay/f` is public now.
        engine.remove_region(&id("hr")).await.unwrap();
        assert_eq!(
            engine.has_contents(&ids(&[1, 2, 3])).await.unwrap(),
            [true; 3]
        );
        assert_eq!(
            engine
                .has_contents_in(&ns("inner"), &ids(&[1]))
                .await
                .unwrap(),
            [true]
        );
        assert_eq!(
            engine.regions().await.unwrap(),
            RegionMap::new().with(inner)
        );
    });
}

/// An engine over a store that counts the puts in flight at once, with `hr`, at a changeset
/// whose files in `people` hold `contents`, put in `hr`.
async fn removable(
    contents: Vec<Vec<u8>>,
) -> (
    Engine<Clock, InFlight<MemObjects>, MemMeta>,
    InFlight<MemObjects>,
) {
    let objects = InFlight::new(MemObjects::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
        .await
        .unwrap();
    engine.set_region(&hr()).await.unwrap();
    for bytes in &contents {
        engine
            .put_contents_in(&ns("hr"), vec![bytes.clone()])
            .await
            .unwrap();
    }
    let files: Vec<(String, FileChange)> = contents
        .iter()
        .enumerate()
        .map(|(n, bytes)| (format!("people/f{n}"), write(bytes)))
        .collect();
    let made = changeset(
        &[],
        changes(
            files
                .iter()
                .map(|(file, change)| (file.as_str(), change.clone())),
        ),
        EPOCH_MILLIS,
    );
    let (bytes, _) = encoded(&made);
    engine
        .create_changesets(&default_ws(), vec![bytes], 1)
        .await
        .unwrap();
    objects.take_most();
    (engine, objects)
}

#[test]
fn a_removal_puts_what_it_copies_256_contents_or_8_mib_at_a_time() {
    run(async {
        // Small contents: 256 in a put, then the rest.
        let (engine, objects) = removable((0..300).map(content).collect()).await;
        engine.remove_region(&id("hr")).await.unwrap();
        assert_eq!(objects.take_most(), 256);
        assert_eq!(
            engine
                .has_contents(&[ContentId::of(&content(299))])
                .await
                .unwrap(),
            [true]
        );

        // Large ones: those that reach 8 MiB in a put, then the rest.
        let large: Vec<Vec<u8>> = (0..4).map(|n| vec![n; 3 << 20]).collect();
        let (engine, objects) = removable(large.clone()).await;
        engine.remove_region(&id("hr")).await.unwrap();
        assert_eq!(objects.take_most(), 3);
        let ids: Vec<ContentId> = large.iter().map(|bytes| ContentId::of(bytes)).collect();
        assert_eq!(engine.has_contents(&ids).await.unwrap(), [true; 4]);
    });
}

#[test]
fn a_removal_stopped_after_its_record_is_finished_when_the_repository_opens() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        engine.set_region(&hr()).await.unwrap();
        commit(engine, &[], &[("people/ada.txt", 1), ("README", 2)], 1).await;
        let secret = ContentId::of(&content(1));
        // The record removed and logged, and nothing copied: as a removal that stopped there.
        let (map, version) = {
            let read = repo.meta.get(REGIONS_KEY).await.unwrap().value.unwrap();
            (
                decode_regions(REGIONS_KEY, &read.value).unwrap(),
                read.version,
            )
        };
        let change = RegionChange {
            sequence: 0,
            millis: EPOCH_MILLIS,
            by: None,
            region: id("hr"),
            before: map.get(&id("hr")).cloned(),
            after: None,
        };
        let txn = Txn::new(
            vec![urd_meta::Cond::VersionEq(REGIONS_KEY.to_vec(), version)],
            vec![
                Write::Put(REGIONS_KEY.to_vec(), encode_regions(&RegionMap::new())),
                Write::Append {
                    prefix: REGION_LOG_PREFIX.to_vec(),
                    value: encode_region_change(&change),
                },
            ],
        );
        repo.meta.txn(txn).await.unwrap();
        // A store of a region never declared, with no entry in the log.
        repo.objects
            .put_in(
                &ns("stray"),
                urd_types::object::ObjectType::Content,
                ContentId::of(&content(7)).hash(),
                content(7),
            )
            .await
            .unwrap();
        assert_eq!(engine.has_contents(&[secret]).await.unwrap(), [false]);

        assert_eq!(
            engine.finish_region_removals().await.unwrap(),
            [id("hr"), id("stray")]
        );
        assert_eq!(engine.has_contents(&[secret]).await.unwrap(), [true]);
        assert_eq!(
            engine
                .has_contents(&[ContentId::of(&content(7))])
                .await
                .unwrap(),
            [false]
        );
        assert_eq!(repo.objects.regions_held().await.unwrap(), []);
        assert_eq!(engine.finish_region_removals().await.unwrap(), []);
    });
}

#[test]
fn the_record_decodes_only_as_it_is_written() {
    let good = RegionMap::new()
        .with(hr().normalized())
        .with(pay().normalized());
    let bytes = encode_regions(&good);
    assert_eq!(decode_regions(REGIONS_KEY, &bytes).unwrap(), good);
    assert_eq!(encode_regions(&RegionMap::new()), [0xa0]);
    // A writer that is not a reader is not what is written.
    let unnormal = RegionMap::new().with(hr());
    assert!(decode_regions(REGIONS_KEY, &encode_regions(&unnormal)).is_err());
    // Nor is an empty list of regions.
    assert!(decode_regions(REGIONS_KEY, &[0xa1, 0x00, 0x80]).is_err());
}

#[test]
fn the_record_holds_no_regions_out_of_order_two_over_one_folder_or_an_empty_list_of_users() {
    // The bytes of each region in a record of it alone, after the map's key and the list's
    // length.
    let alone = |region: Region| encode_regions(&RegionMap::new().with(region))[3..].to_vec();
    let record = |regions: &[Vec<u8>]| {
        let mut bytes = vec![0xa1, 0x00, 0x80 + u8::try_from(regions.len()).unwrap()];
        for region in regions {
            bytes.extend_from_slice(region);
        }
        bytes
    };
    let (a, b) = (id("a"), id("b"));
    let in_order = record(&[
        alone(Region::new(a.clone(), path("x"))),
        alone(Region::new(b.clone(), path("y"))),
    ]);
    assert!(decode_regions(REGIONS_KEY, &in_order).is_ok());
    for wrong in [
        // Out of the order of their ids.
        record(&[
            alone(Region::new(b.clone(), path("y"))),
            alone(Region::new(a.clone(), path("x"))),
        ]),
        // Two over one folder.
        record(&[
            alone(Region::new(a.clone(), path("x"))),
            alone(Region::new(b.clone(), path("x"))),
        ]),
    ] {
        assert!(decode_regions(REGIONS_KEY, &wrong).is_err(), "{wrong:x?}");
    }
    // `{0: "a", 1: "x"}`, then with readers, `2: []`: never written so.
    let plain = [0xa2, 0x00, 0x61, b'a', 0x01, 0x61, b'x'];
    assert_eq!(alone(Region::new(a.clone(), path("x"))), plain);
    let mut empty = vec![0xa3];
    empty.extend_from_slice(&plain[1..]);
    empty.extend_from_slice(&[0x02, 0x80]);
    assert!(decode_regions(REGIONS_KEY, &record(&[plain.to_vec()])).is_ok());
    assert!(decode_regions(REGIONS_KEY, &record(&[empty])).is_err());
}

#[test]
fn a_change_of_the_log_holds_a_region_of_its_own_id() {
    let change = |before: Option<Region>, after: Option<Region>| RegionChange {
        sequence: 0,
        millis: EPOCH_MILLIS,
        by: None,
        region: id("hr"),
        before,
        after,
    };
    let decoded = |change: &RegionChange| {
        decode_region_change(REGION_LOG_PREFIX, 0, &encode_region_change(change))
    };
    for good in [
        change(None, Some(hr().normalized())),
        change(Some(hr().normalized()), None),
        change(Some(hr().normalized()), Some(hr().normalized())),
    ] {
        assert_eq!(decoded(&good).unwrap(), good);
    }
    let other = pay().normalized();
    for wrong in [
        change(None, None),
        change(Some(other.clone()), None),
        change(None, Some(other.clone())),
        change(Some(other.clone()), Some(hr().normalized())),
        change(Some(hr().normalized()), Some(other)),
    ] {
        assert!(decoded(&wrong).is_err(), "{wrong:?}");
    }
}
