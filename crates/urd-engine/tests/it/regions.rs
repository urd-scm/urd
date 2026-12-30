//! An engine with regions: the contents of a path in a region put, checked and read in the
//! region's namespace, and missing for it elsewhere; a region the repository does not have
//! refused; and the changesets, trees and their ids the same with regions or without. The
//! regions are kept up to the largest value of the metadata store, and an implementation
//! that keeps none has none and refuses every one.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::bare::Bare;
use common::stores::Counting;
use common::{
    Clock, EPOCH_MILLIS, Repo, changes, changeset, content, default_ws, encoded, path, refusal,
    refused, run, write,
};
use urd_derive::ContentInfo;
use urd_engine::state::encode_regions;
use urd_engine::{
    ChangesetRefusal, Engine, Initialised, Refusal, Region, RegionAccess, RegionLogPage, RegionMap,
    RegionRefusal, RepoApi,
};
use urd_meta::MemMeta;
use urd_store::{MemObjects, Namespace, ObjectBackend, ObjectBackendExt, RegionId};
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::tree::Entry;

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn region(text: &str) -> Namespace {
    Namespace::Region(id(text))
}

/// The regions of the tests: `hr` protects `people`, `pay` protects `people/pay`, inside it.
fn regions() -> RegionMap {
    RegionMap::new()
        .with(Region::new(id("hr"), path("people")))
        .with(Region::new(id("pay"), path("people/pay")))
}

/// Sets each region of `map` in the repository of `engine`.
async fn set_regions<A: RepoApi>(engine: &A, map: &RegionMap) {
    for region in map.regions() {
        engine.set_region(region).await.unwrap();
    }
}

/// A repository in memory with the regions of `map`.
async fn repo_with(map: RegionMap) -> Repo {
    let repo = Repo::new().await;
    set_regions(&repo.engine, &map).await;
    assert_eq!(repo.engine.regions().await.unwrap(), map);
    repo
}

#[test]
fn the_innermost_region_holds_a_path() {
    let map = regions();
    assert_eq!(map.namespace_of(&path("people/ada.txt")), region("hr"));
    assert_eq!(map.namespace_of(&path("people")), region("hr"));
    assert_eq!(
        map.namespace_of(&path("people/pay/2026.csv")),
        region("pay")
    );
    assert_eq!(map.namespace_of(&path("people/payroll.txt")), region("hr"));
    assert_eq!(map.namespace_of(&path("peoples/a.txt")), Namespace::Public);
    assert_eq!(map.namespace_of(&path("README")), Namespace::Public);
    let ids = |found: Vec<&Region>| {
        found
            .into_iter()
            .map(|region| region.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(map.regions_of(&path("people/pay/2026.csv"))),
        [id("hr"), id("pay")]
    );
    assert_eq!(ids(map.regions_of(&path("people/a"))), [id("hr")]);
    assert_eq!(ids(map.regions_of(&path("src/a"))), Vec::<RegionId>::new());
    assert!(map.contains(&id("pay")) && !map.contains(&id("ops")));
    assert_eq!(
        RegionMap::new().namespace_of(&path("people/a")),
        Namespace::Public
    );
    let collected: RegionMap = map.regions().into_iter().cloned().collect();
    assert_eq!(collected, map);
}

#[test]
fn a_region_holds_its_folder_and_what_is_inside_it_and_a_map_knows_where_regions_are() {
    let hr = Region::new(id("hr"), path("people"));
    for (inside, held) in [
        ("people", true),
        ("people/ada.txt", true),
        ("people/pay/2026.csv", true),
        ("peoples", false),
        ("peoples/a.txt", false),
        ("people.txt", false),
        ("src/people", false),
    ] {
        assert_eq!(hr.holds(&path(inside)), held, "{inside}");
    }

    let map = regions();
    assert_eq!(map.len(), 2);
    assert_eq!(RegionMap::new().len(), 0);
    // A directory touches a region if it is the folder of one, inside one or holds one; the
    // root holds every region.
    for (dir, touched) in [
        ("", true),
        ("people", true),
        ("people/pay", true),
        ("people/pay/2026", true),
        ("people/a", true),
        ("peoples", false),
        ("src", false),
    ] {
        assert_eq!(map.touches(dir), touched, "{dir:?}");
    }
    assert!(!RegionMap::new().touches(""));
    let one = RegionMap::new().with(Region::new(id("pay"), path("people/pay")));
    assert!(one.touches("people"));
    assert!(one.touches("people/pay"));
    assert!(!one.touches("people/payroll"));
    // A region strictly inside a folder: not the folder itself.
    for (folder, holds) in [
        ("people", true),
        ("people/pay", false),
        ("people/pay/2026", false),
        ("peoples", false),
        ("src", false),
    ] {
        assert_eq!(map.has_inside(&path(folder)), holds, "{folder}");
    }
}

#[test]
fn a_changeset_in_a_region_has_its_contents_there_and_reads_them_back() {
    run(async {
        let repo = repo_with(regions()).await;
        let engine = &repo.engine;
        let (secret, pay, open) = (content(1), content(2), content(3));
        let hr = regions().namespace_of(&path("people/ada.txt"));
        assert_eq!(hr, region("hr"));
        let ids = engine
            .put_contents_in(&hr, vec![secret.clone()])
            .await
            .unwrap();
        assert_eq!(ids, [ContentId::of(&secret)]);
        engine
            .put_contents_in(&region("pay"), vec![pay.clone()])
            .await
            .unwrap();
        engine.put_contents(vec![open.clone()]).await.unwrap();

        let first = changeset(
            &[],
            changes([
                ("people/ada.txt", write(&secret)),
                ("people/pay/2026.csv", write(&pay)),
                ("src/main.rs", write(&open)),
            ]),
            EPOCH_MILLIS,
        );
        let (bytes, first_id) = encoded(&first);
        let created = engine
            .create_changesets(&default_ws(), vec![bytes], 1)
            .await
            .unwrap();
        assert_eq!(created.head, first_id);

        // Each content in its namespace, and in no other.
        let secret_id = ContentId::of(&secret);
        assert!(repo.objects.has_in(&hr, secret_id.hash()).await.unwrap());
        assert!(!repo.objects.has(secret_id.hash()).await.unwrap());
        assert!(
            !repo
                .objects
                .has_in(&region("pay"), secret_id.hash())
                .await
                .unwrap()
        );
        assert_eq!(engine.has_contents(&[secret_id]).await.unwrap(), [false]);
        assert_eq!(
            engine.has_contents_in(&hr, &[secret_id]).await.unwrap(),
            [true]
        );

        // Read back by the path: its entry, then its contents in its namespace.
        for (file, bytes) in [
            ("people/ada.txt", &secret),
            ("people/pay/2026.csv", &pay),
            ("src/main.rs", &open),
        ] {
            let file = path(file);
            let Some(Entry::File { content, size, .. }) =
                engine.entry(first_id, &file).await.unwrap()
            else {
                panic!("no file {file}");
            };
            assert_eq!(size, bytes.len() as u64);
            let ns = regions().namespace_of(&file);
            assert_eq!(
                engine.read_content_in(&ns, content).await.unwrap().as_ref(),
                Some(bytes)
            );
            if !ns.is_public() {
                assert_eq!(engine.read_content(content).await.unwrap(), None);
            }
        }
        // Records too, in the namespace alone.
        let (_, info) = ContentInfo::of(&secret);
        assert_eq!(
            engine.content_infos_in(&hr, &[secret_id]).await.unwrap(),
            [Some(info)]
        );
        assert_eq!(engine.content_infos(&[secret_id]).await.unwrap(), [None]);
        let blob = info.git.unwrap();
        assert_eq!(
            engine.contents_of_git_blobs_in(&hr, &[blob]).await.unwrap(),
            [Some(secret_id)]
        );
        assert_eq!(engine.contents_of_git_blobs(&[blob]).await.unwrap(), [None]);
    });
}

#[test]
fn contents_put_only_in_public_are_missing_for_a_path_in_a_region() {
    run(async {
        let repo = repo_with(regions()).await;
        let engine = &repo.engine;
        let secret = content(1);
        // Public, and in the outer region: neither is the namespace of a path in `pay`.
        engine.put_contents(vec![secret.clone()]).await.unwrap();
        engine
            .put_contents_in(&region("hr"), vec![secret.clone()])
            .await
            .unwrap();
        for file in ["people/pay/2026.csv", "people/pay/deep/x"] {
            let first = changeset(&[], changes([(file, write(&secret))]), EPOCH_MILLIS);
            let (bytes, first_id) = encoded(&first);
            assert_eq!(
                refusal(
                    engine
                        .create_changesets(&default_ws(), vec![bytes], 1)
                        .await
                ),
                refused(
                    0,
                    first_id,
                    ChangesetRefusal::MissingContent {
                        path: path(file),
                        content: ContentId::of(&secret),
                    }
                )
            );
        }
        // The same bytes at a public path and in `hr` are found: each in its namespace.
        let first = changeset(
            &[],
            changes([
                ("people/ada.txt", write(&secret)),
                ("README", write(&secret)),
            ]),
            EPOCH_MILLIS,
        );
        let (bytes, first_id) = encoded(&first);
        let created = engine
            .create_changesets(&default_ws(), vec![bytes], 1)
            .await
            .unwrap();
        assert_eq!(created.head, first_id);
        // Put in `pay`, the changeset is made.
        engine
            .put_contents_in(&region("pay"), vec![secret.clone()])
            .await
            .unwrap();
        let second = changeset(
            &[first_id],
            changes([("people/pay/2026.csv", write(&secret))]),
            EPOCH_MILLIS + 1,
        );
        let (bytes, _) = encoded(&second);
        engine
            .create_changesets(&default_ws(), vec![bytes], created.version)
            .await
            .unwrap();
    });
}

#[test]
fn a_content_of_a_region_put_without_its_records_is_healed_there_when_met() {
    run(async {
        let repo = repo_with(regions()).await;
        let secret = content(1);
        let hr = region("hr");
        // Straight into the store, without records: the creation reads it once, there.
        repo.objects
            .put_content_in(&hr, secret.clone())
            .await
            .unwrap();
        let first = changeset(
            &[],
            changes([("people/ada.txt", write(&secret))]),
            EPOCH_MILLIS,
        );
        let (bytes, _) = encoded(&first);
        repo.engine
            .create_changesets(&default_ws(), vec![bytes], 1)
            .await
            .unwrap();
        let (_, info) = ContentInfo::of(&secret);
        assert_eq!(
            repo.engine
                .content_infos_in(&hr, &[ContentId::of(&secret)])
                .await
                .unwrap(),
            [Some(info)]
        );
    });
}

#[test]
fn a_region_the_repository_does_not_have_is_refused() {
    run(async {
        let repo = repo_with(regions()).await;
        let plain = Repo::new().await;
        let ops = region("ops");
        let unknown = Refusal::UnknownRegion { region: id("ops") };
        let some = ContentId::of(&content(1));
        for engine in [&repo.engine, &plain.engine] {
            assert_eq!(
                refusal(engine.put_contents_in(&ops, vec![content(1)]).await),
                unknown
            );
            assert_eq!(
                refusal(
                    engine
                        .put_framed_contents_in(&ops, vec![(content(1), Vec::new())])
                        .await
                ),
                unknown
            );
            assert_eq!(
                refusal(engine.has_contents_in(&ops, &[some]).await),
                unknown
            );
            assert_eq!(refusal(engine.read_content_in(&ops, some).await), unknown);
            assert_eq!(
                refusal(engine.content_infos_in(&ops, &[some]).await),
                unknown
            );
            assert_eq!(
                refusal(engine.contents_of_git_blobs_in(&ops, &[]).await),
                unknown
            );
        }
        // A repository without regions has none.
        assert_eq!(
            refusal(
                plain
                    .engine
                    .put_contents_in(&region("hr"), vec![content(1)])
                    .await
            ),
            Refusal::UnknownRegion { region: id("hr") }
        );
        assert_eq!(repo.objects.counts().objects, 0);
        assert_eq!(unknown.to_string(), "no region ops in the repository");
    });
}

/// A history of three changesets over public paths and paths in both regions, its contents
/// put in the namespaces of `map`; the id of each, its root tree, and git's tree of it.
async fn history(map: RegionMap) -> Vec<(ChangesetId, TreeId, String)> {
    let repo = repo_with(map.clone()).await;
    let engine = &repo.engine;
    let files = [
        ("people/ada.txt", 1),
        ("people/pay/2026.csv", 2),
        ("src/main.rs", 3),
        ("people/bob.txt", 4),
        ("people/pay/2027.csv", 5),
    ];
    for (file, n) in files {
        let ns = map.namespace_of(&path(file));
        engine.put_contents_in(&ns, vec![content(n)]).await.unwrap();
    }
    let mut made = Vec::new();
    let mut parents = Vec::new();
    let mut expected = 1;
    let steps: [&[(&str, u64)]; 3] = [
        &[("people/ada.txt", 1), ("src/main.rs", 3)],
        &[("people/pay/2026.csv", 2), ("people/bob.txt", 4)],
        &[("people/pay/2027.csv", 5), ("src/main.rs", 1)],
    ];
    for (version, step) in (0_i64..).zip(steps) {
        // The third writes the bytes of `ada.txt` at a public path: put there too.
        if version == 2 {
            engine.put_contents(vec![content(1)]).await.unwrap();
        }
        let next: Changeset = changeset(
            &parents,
            changes(step.iter().map(|&(file, n)| (file, write(&content(n))))),
            EPOCH_MILLIS + version,
        );
        let (bytes, next_id) = encoded(&next);
        let created = engine
            .create_changesets(&default_ws(), vec![bytes], expected)
            .await
            .unwrap();
        assert_eq!(created.head, next_id);
        expected = created.version;
        // Git's tree reads the git blob id of each file's contents, in a region or not.
        let git = engine.git_tree(next_id).await.unwrap().unwrap();
        made.push((
            next_id,
            engine.root_tree(next_id).await.unwrap(),
            git.to_string(),
        ));
        parents = vec![next_id];
    }
    made
}

#[test]
fn changesets_trees_and_git_trees_are_the_same_with_regions_or_without() {
    run(async {
        let with = history(regions()).await;
        let without = history(RegionMap::new()).await;
        assert_eq!(with, without);
    });
}

#[test]
fn creating_a_changeset_in_a_region_reads_no_content() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let (engine, made) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        assert_eq!(made, Initialised::Made);
        set_regions(&engine, &regions()).await;
        let (secret, pay) = (content(1), content(2));
        engine
            .put_contents_in(&region("hr"), vec![secret.clone()])
            .await
            .unwrap();
        engine
            .put_contents_in(&region("pay"), vec![pay.clone()])
            .await
            .unwrap();
        objects.take();
        let first = changeset(
            &[],
            changes([
                ("people/ada.txt", write(&secret)),
                ("people/pay/2026.csv", write(&pay)),
            ]),
            EPOCH_MILLIS,
        );
        let (bytes, first_id) = encoded(&first);
        engine
            .create_changesets(&default_ws(), vec![bytes], 1)
            .await
            .unwrap();
        engine
            .changed_files(None, Some(first_id), None, 100)
            .await
            .unwrap();
        let log = objects.take();
        assert_eq!(log.gets_of(urd_types::object::ObjectType::Content), 0);
        assert_eq!(log.region_gets, []);
        // The records read are those of each region.
        assert_eq!(log.records_of(b"content/region/hr/info/1/"), 1);
        assert_eq!(log.records_of(b"content/region/pay/info/1/"), 1);
        assert_eq!(log.records_of(b"content/info/1/"), 0);
    });
}

#[test]
fn an_implementation_that_keeps_no_regions_has_none_and_refuses_every_one() {
    run(async {
        let repo = Repo::new().await;
        let bare = Bare(&repo.engine);
        let hr = id("hr");
        let refused = Refusal::UnknownRegion { region: hr.clone() };
        assert_eq!(bare.regions().await.unwrap(), RegionMap::new());
        assert_eq!(bare.region(&hr).await.unwrap(), None);
        assert_eq!(bare.region_access().await.unwrap(), RegionAccess::default());
        let people = Region::new(hr.clone(), path("people"));
        assert_eq!(refusal(bare.set_region(&people).await), refused);
        assert_eq!(refusal(bare.remove_region(&hr).await), refused);
        assert_eq!(
            bare.region_log(None, None, 10).await.unwrap(),
            RegionLogPage::default()
        );
        assert_eq!(
            refusal(bare.region_log(Some(&hr), None, 0).await),
            Refusal::ZeroLimit
        );
        assert_eq!(bare.withdrawn(&[]).await.unwrap(), None);
        // The public namespace is that of the calls without one; a region's is refused.
        let ids = bare
            .put_contents_in(&Namespace::Public, vec![content(1)])
            .await
            .unwrap();
        assert_eq!(
            bare.has_contents_in(&Namespace::Public, &ids)
                .await
                .unwrap(),
            [true]
        );
        assert_eq!(
            bare.read_content_in(&Namespace::Public, ids[0])
                .await
                .unwrap(),
            Some(content(1))
        );
        assert_eq!(
            refusal(bare.put_contents_in(&region("hr"), vec![content(2)]).await),
            refused
        );
        assert_eq!(
            refusal(bare.has_contents_in(&region("hr"), &ids).await),
            refused
        );
        assert_eq!(
            refusal(bare.read_content_in(&region("hr"), ids[0]).await),
            refused
        );
    });
}

/// The region `name` over the folder `name`, read by `count` users of `len` bytes each,
/// every name its own.
fn read_by(name: &str, count: usize, len: usize) -> Region {
    let users = (0..count).map(|n| {
        let user = format!("{name}-{n}-");
        format!("{user:x<len$}")
    });
    Region::new(id(name), path(name)).reading(users)
}

#[test]
fn the_regions_are_kept_up_to_the_largest_value_and_refused_past_it() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let max = urd_meta::Limits::default().max_value_len;
        // Four regions of about a quarter of a megabyte each: each change logged fits too.
        for name in ["r0", "r1", "r2", "r3"] {
            engine.set_region(&read_by(name, 950, 250)).await.unwrap();
        }
        let before = engine.regions().await.unwrap();
        let len = |region: &Region| encode_regions(&before.clone().with(region.clone())).len();
        // A fifth that makes them exactly as large as a value may be: as many users as fit,
        // then names made longer, each byte of a name a byte of the value.
        let mut count = (max - len(&read_by("r4", 0, 250))) / 252;
        while len(&read_by("r4", count, 250)) > max {
            count -= 1;
        }
        while len(&read_by("r4", count + 1, 250)) <= max {
            count += 1;
        }
        let mut users: Vec<String> = read_by("r4", count, 250).readers.into_iter().collect();
        let region_of =
            |users: &[String]| Region::new(id("r4"), path("r4")).reading(users.iter().cloned());
        for at in 0..users.len() {
            let short = max - len(&region_of(&users));
            if short == 0 {
                break;
            }
            let room = urd_engine::MAX_USER_LEN - users[at].len();
            users[at].extend(std::iter::repeat_n('x', short.min(room)));
        }
        let last = region_of(&users);
        assert_eq!(len(&last), max);
        engine.set_region(&last).await.unwrap();
        assert_eq!(engine.region(&id("r4")).await.unwrap(), Some(last.clone()));

        // One more user, of a byte: too large, and nothing changes.
        let past = last.clone().reading(["a"]);
        let refused = refusal(engine.set_region(&past).await);
        assert_eq!(
            refused,
            Refusal::Region {
                region: id("r4"),
                why: RegionRefusal::TooLarge { len: max + 2, max }
            }
        );
        assert_eq!(
            refused.to_string(),
            format!(
                "region r4: the regions would take {} bytes, more than {max}",
                max + 2
            )
        );
        assert_eq!(engine.region(&id("r4")).await.unwrap(), Some(last));
    });
}
