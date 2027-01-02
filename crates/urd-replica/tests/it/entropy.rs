//! Anti-entropy between store nodes: two nodes that diverged hold the union after one
//! round, which sends what differs and not what both hold; a node that lost its disk holds
//! again all it owns, and serves it; a damaged copy is healed, found by the scrubber or by a
//! read; and no round brings back a namespace dropped, put in the trash or removed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use urd_env::sim::SimEnv;
use urd_env::{Env, File as _, Fs, OpenOptions};
use urd_local::Options;
use urd_replica::{Bug, Config, Round, StoreNode};
use urd_store::{BubbleId, Namespace, ObjectBackend, RegionId};
use urd_types::Hash;

use crate::support::{Cluster, Object, entropy, in_sim, node, repo, settle};

/// Puts `objects` in `ns` on `on`, directly, as a write that reached it alone.
async fn put(on: &StoreNode<SimEnv>, ns: &Namespace, objects: &[Object]) {
    for chunk in objects.chunks(100) {
        let frames: Vec<_> = chunk.iter().map(Object::frame).collect();
        let answers = on.put(&repo(), ns, &frames, None).await.unwrap();
        assert!(answers.iter().all(Result::is_ok), "{answers:?}");
    }
}

/// Sets `records` on `on`, directly.
async fn set(on: &StoreNode<SimEnv>, records: &[(Vec<u8>, Vec<u8>)]) {
    on.set_records(&repo(), records.to_vec(), false)
        .await
        .unwrap();
}

/// Objects `from..to`, each of `len` bytes.
fn objects(from: u64, to: u64, len: usize) -> Vec<Object> {
    (from..to).map(|n| Object::numbered(n, len)).collect()
}

/// Records `from..to`.
fn records(from: u64, to: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
    (from..to)
        .map(|n| {
            (
                format!("key {n}").into_bytes(),
                format!("value {n}").into_bytes(),
            )
        })
        .collect()
}

/// Whether `on` holds each of `objects` in `ns`.
async fn holds_all(on: &StoreNode<SimEnv>, ns: &Namespace, objects: &[Object]) -> bool {
    let ids: Vec<Hash> = objects.iter().map(|o| o.id).collect();
    on.has(&repo(), ns, &ids)
        .await
        .unwrap()
        .into_iter()
        .all(|yes| yes)
}

/// Two nodes that share `shared` objects and 20 records; node 1 alone holds 30 more objects
/// and 3 records, node 2 alone 20 and 2. One round from node 1: what it did, then what a
/// second found.
async fn diverge_and_round(env: &SimEnv, top: &str, shared: u64) -> (Round, Round) {
    let cluster = Cluster::start_in(env, top, 2, 2, Some(entropy())).await;
    let (one, two) = (cluster.node(node(1)), cluster.node(node(2)));
    let ns = Namespace::PUBLIC.clone();
    let common = objects(0, shared, 64);
    put(one, &ns, &common).await;
    put(two, &ns, &common).await;
    set(one, &records(0, 20)).await;
    set(two, &records(0, 20)).await;
    let (mine, theirs) = (
        objects(1_000_000, 1_000_030, 64),
        objects(2_000_000, 2_000_020, 64),
    );
    put(one, &ns, &mine).await;
    put(two, &ns, &theirs).await;
    set(one, &records(100, 103)).await;
    set(two, &records(200, 202)).await;
    let round = one.round(node(2)).await.unwrap();
    for on in [one, two] {
        for part in [&common, &mine, &theirs] {
            assert!(
                holds_all(on, &ns, part).await,
                "node {} lacks objects",
                on.id()
            );
        }
        let keys: Vec<Vec<u8>> = [records(0, 20), records(100, 103), records(200, 202)]
            .concat()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        let values = on.records(&repo(), &keys).await.unwrap();
        assert!(
            values.iter().all(Option::is_some),
            "node {} lacks records",
            on.id()
        );
    }
    let again = one.round(node(2)).await.unwrap();
    (round, again)
}

#[test]
fn two_nodes_that_diverged_hold_the_union_after_one_round() {
    let ((small, small_again), (big, _)) = in_sim(1, |env| async move {
        let small = diverge_and_round(&env, "/small", 1_000).await;
        let big = diverge_and_round(&env, "/big", 8_000).await;
        (small, big)
    });
    for round in [&small, &big] {
        assert!(round.is_clean(), "{round:?}");
        assert_eq!(round.pulled.kept, 20 + 2, "{round:?}");
        assert_eq!(round.pushed.kept, 30 + 3, "{round:?}");
    }
    assert_eq!(small_again.sets_differing, 0, "{small_again:?}");
    assert_eq!(small_again.pulled.kept + small_again.pushed.kept, 0);
    // What a round sends is bounded by what differs: eight times the objects in common
    // send about the same, not eight times more.
    assert!(
        big.exchanged <= small.exchanged * 3 / 2 + 4096,
        "{} bytes for 1,000 in common, {} for 8,000",
        small.exchanged,
        big.exchanged
    );
    // The levels above 55 leaves that differ, their ids, and the reads of what was pulled:
    // far below the 34 bytes of each of 8,000 ids.
    assert!(big.exchanged < 64 << 10, "{big:?}");
    assert!(small_again.exchanged < 1024, "{small_again:?}");
}

#[test]
fn a_node_that_lost_its_disk_holds_all_it_owns_after_rounds_and_serves_it() {
    in_sim(2, |env| async move {
        let mut cluster = Cluster::start_in(&env, "/nodes", 3, 3, Some(entropy())).await;
        let store = cluster.store(Config::default());
        let written = objects(0, 200, 300);
        for object in &written {
            store
                .write(
                    Namespace::PUBLIC,
                    object.ty,
                    object.id,
                    object.bytes.clone(),
                    None,
                )
                .await
                .unwrap();
        }
        let batches: Vec<_> = (0..10).map(|b| records(b * 10, b * 10 + 10)).collect();
        for batch in &batches {
            store.set_records(batch.clone()).await.unwrap();
        }
        settle().await;
        // Node 1 comes back under its number with an empty disk.
        let empty = StoreNode::open(
            env.clone(),
            node(1),
            Path::new("/lost/n1"),
            Options::default(),
        )
        .await
        .unwrap()
        .with_entropy(
            cluster.map.clone(),
            cluster.board.transport(node(1)),
            entropy(),
        );
        cluster.replace(empty);
        let ns = Namespace::PUBLIC.clone();
        assert!(!holds_all(cluster.node(node(1)), &ns, &written[..1]).await);
        // Its own round with node 2, and node 3's with it.
        cluster.node(node(1)).round(node(2)).await.unwrap();
        cluster.node(node(3)).round(node(1)).await.unwrap();
        assert!(holds_all(cluster.node(node(1)), &ns, &written).await);
        let keys: Vec<Vec<u8>> = batches.concat().into_iter().map(|(k, _)| k).collect();
        let values = cluster.node(node(1)).records(&repo(), &keys).await.unwrap();
        assert!(values.iter().all(Option::is_some));
        // With the two others down, node 1 alone answers every read.
        cluster.down(node(2));
        cluster.down(node(3));
        let mut answered = 0;
        for object in &written {
            let found = store.get(object.id).await.unwrap().unwrap();
            assert_eq!(found.bytes, object.bytes);
            answered += 1;
        }
        for batch in &batches {
            let keys: Vec<Vec<u8>> = batch.iter().map(|(k, _)| k.clone()).collect();
            let values = store.records(&keys).await.unwrap();
            assert_eq!(
                values,
                batch
                    .iter()
                    .map(|(_, v)| Some(v.clone()))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(answered, written.len());
        let metrics = cluster.node(node(1)).entropy_metrics().unwrap();
        assert!(metrics.objects_pulled >= 200, "{metrics:?}");
    });
}

/// Flips a byte in the middle of the first segment of the public store of the tests'
/// repository on the node whose root is `root`.
fn damage(env: &SimEnv, root: &Path) {
    let dir = root
        .join(urd_replica::node::REPOS_DIR)
        .join(repo().to_string())
        .join(urd_local::OBJECTS_DIR);
    let mut segments: Vec<PathBuf> = env
        .fs()
        .read_dir(&dir)
        .unwrap()
        .into_iter()
        .filter(|entry| {
            Path::new(&entry.name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("seg"))
        })
        .map(|entry| dir.join(&entry.name))
        .collect();
    segments.sort();
    let file = env
        .fs()
        .open(&segments[0], &OpenOptions::read_write())
        .unwrap();
    let at = file.len().unwrap() / 2;
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    file.write_all_at(&[byte[0] ^ 0x55], at).unwrap();
    file.sync_data().unwrap();
}

/// How a damaged copy is found.
#[derive(Clone, Copy)]
enum Finder {
    Scrubber,
    Read,
}

/// Two nodes hold one large object and a few small ones; the large one's copy on node 1 is
/// damaged, found by `finder`, then a round runs from node 1. Whether node 1 serves a good
/// copy after it, and what it counted; the node of node 1 has the deliberate bug `bug`.
fn heal(finder: Finder, bug: Option<Bug>) -> Result<(), String> {
    in_sim(3, move |env| async move {
        let mut cluster = Cluster::start_in(&env, "/heal", 2, 2, Some(entropy())).await;
        if let Some(bug) = bug {
            let buggy = cluster.node(node(1)).clone().with_bug(bug);
            cluster.replace(buggy);
        }
        let ns = Namespace::PUBLIC.clone();
        let large = Object::numbered(7, 400_000);
        let small = objects(100, 110, 100);
        for on in [node(1), node(2)] {
            put(cluster.node(on), &ns, &small).await;
            put(cluster.node(on), &ns, std::slice::from_ref(&large)).await;
        }
        let one = cluster.node(node(1)).clone();
        one.close().await;
        damage(&env, Path::new("/heal/n1"));
        match finder {
            Finder::Scrubber => {
                let scrubbed = one.scrub(1000).await.map_err(|e| e.to_string())?;
                if scrubbed.damaged != 1 || !scrubbed.pass_ended {
                    return Err(format!("the scrubber found {scrubbed:?}"));
                }
            }
            Finder::Read => {
                let read = one.get(&repo(), &ns, &[large.id]).await.unwrap();
                if read[0].is_ok() {
                    return Err(format!(
                        "the read of a damaged copy answered {:?}",
                        read[0].as_ref().map(|f| f.as_ref().map(Vec::len))
                    ));
                }
            }
        }
        if holds_all(&one, &ns, std::slice::from_ref(&large)).await {
            return Err("the damaged copy is still said held".to_owned());
        }
        let round = one.round(node(2)).await.map_err(|e| e.to_string())?;
        let frames = one.get(&repo(), &ns, &[large.id]).await.unwrap();
        match &frames[0] {
            Ok(Some(frame)) if frame.len() > 400_000 => {}
            other => {
                return Err(format!(
                    "after {round:?}, node 1 read {:?}",
                    other.as_ref().map(|f| f.as_ref().map(Vec::len))
                ));
            }
        }
        let metrics = one.entropy_metrics().unwrap();
        if metrics.damaged_found != 1 || metrics.damaged_healed != 1 || metrics.objects_pulled != 1
        {
            return Err(format!("node 1 counted {metrics:?}"));
        }
        let again = one.scrub(1000).await.map_err(|e| e.to_string())?;
        if again.damaged != 0 || again.read != 11 {
            return Err(format!("a second pass found {again:?}"));
        }
        Ok(())
    })
}

#[test]
fn a_damaged_copy_found_by_the_scrubber_is_healed_from_a_peer() {
    heal(Finder::Scrubber, None).unwrap();
}

#[test]
fn a_damaged_copy_found_by_a_read_is_healed_from_a_peer() {
    heal(Finder::Read, None).unwrap();
}

#[test]
fn a_scrubber_that_leaves_a_damaged_copy_served_is_caught() {
    let broke = heal(Finder::Scrubber, Some(Bug::ScrubKeepsDamaged)).unwrap_err();
    assert!(broke.contains("still said held"), "{broke}");
}

/// The namespaces node `on` holds live.
async fn live(cluster: &Cluster, on: u64) -> BTreeSet<Namespace> {
    let local = cluster
        .node(node(on))
        .repository(&repo(), false)
        .await
        .unwrap()
        .unwrap();
    local.namespaces().await.unwrap().into_iter().collect()
}

/// Two nodes hold objects in regions and bubbles, each some the other lacks; then node 1
/// drops a region and puts a bubble in the trash, node 2 drops another region and removes
/// another bubble, and rounds run both ways. What broke, if anything; the nodes have the
/// deliberate bug `bug`.
fn resurrect(bug: Option<Bug>) -> Vec<String> {
    in_sim(4, move |env| async move {
        let mut cluster = Cluster::start_in(&env, "/spaces", 2, 2, Some(entropy())).await;
        if let Some(bug) = bug {
            for n in [1, 2] {
                let buggy = cluster.node(node(n)).clone().with_bug(bug);
                cluster.replace(buggy);
            }
        }
        let region = |name: &str| RegionId::new(name).unwrap();
        let (kept, one_drops, two_drops) = (region("kept"), region("one"), region("two"));
        let bubble = |b: u8| BubbleId::from_bytes([b; 16]);
        let (trashed, removed, live_bubble) = (bubble(1), bubble(2), bubble(3));
        let spaces = [
            Namespace::Region(kept.clone()),
            Namespace::Region(one_drops.clone()),
            Namespace::Region(two_drops.clone()),
            Namespace::Bubble(trashed),
            Namespace::Bubble(removed),
            Namespace::Bubble(live_bubble),
        ];
        for (at, ns) in (0u64..).zip(&spaces) {
            for n in [1, 2] {
                let on = cluster.node(node(n));
                if let Namespace::Bubble(b) = ns {
                    on.make_bubble(&repo(), b).await.unwrap();
                }
                put(on, ns, &objects(at * 100, at * 100 + 5, 80)).await;
                put(
                    on,
                    ns,
                    &objects(at * 100 + n * 10, at * 100 + n * 10 + 3, 80),
                )
                .await;
            }
        }
        let (one, two) = (cluster.node(node(1)).clone(), cluster.node(node(2)).clone());
        one.drop_region(&repo(), &one_drops).await.unwrap();
        one.drop_bubbles(&repo(), &[trashed]).await.unwrap();
        two.drop_region(&repo(), &two_drops).await.unwrap();
        two.drop_bubbles(&repo(), &[removed]).await.unwrap();
        two.remove_bubbles(&repo(), &[removed]).await.unwrap();
        let (before_one, before_two) = (live(&cluster, 1).await, live(&cluster, 2).await);
        let trash_before = one.bubbles_in_trash(&repo()).await.unwrap();
        let mut broke = Vec::new();
        for (from, to) in [(&one, 2), (&two, 1)] {
            if let Err(error) = from.round(node(to)).await {
                broke.push(format!("the round of node {} failed: {error}", from.id()));
            }
        }
        if live(&cluster, 1).await != before_one {
            broke.push(format!(
                "node 1 holds {:?}, and held {before_one:?}",
                live(&cluster, 1).await
            ));
        }
        if live(&cluster, 2).await != before_two {
            broke.push(format!(
                "node 2 holds {:?}, and held {before_two:?}",
                live(&cluster, 2).await
            ));
        }
        if one.bubbles_in_trash(&repo()).await.unwrap() != trash_before {
            broke.push("the trash of node 1 changed".to_owned());
        }
        // What both hold live, both hold whole.
        for ns in [&spaces[0], &spaces[5]] {
            let at = if ns == &spaces[0] { 0 } else { 5 };
            for n in [1, 2] {
                let on = cluster.node(node(n));
                for m in [1, 2] {
                    let theirs = objects(at * 100 + m * 10, at * 100 + m * 10 + 3, 80);
                    if !holds_all(on, ns, &theirs).await {
                        broke.push(format!("node {n} lacks objects of {ns:?}"));
                    }
                }
            }
        }
        broke
    })
}

#[test]
fn no_round_brings_back_a_namespace_dropped_trashed_or_removed() {
    let broke = resurrect(None);
    assert!(broke.is_empty(), "{broke:#?}");
}

#[test]
fn a_round_that_adds_to_a_namespace_dropped_is_caught() {
    let broke = resurrect(Some(Bug::Resurrects));
    assert!(broke.iter().any(|b| b.contains("holds")), "{broke:#?}");
}

#[test]
fn a_node_closed_cleanly_keeps_its_digests() {
    in_sim(5, |env| async move {
        let cluster = Cluster::start_in(&env, "/close", 2, 2, Some(entropy())).await;
        let one = cluster.node(node(1)).clone();
        let ns = Namespace::PUBLIC.clone();
        put(&one, &ns, &objects(0, 300, 50)).await;
        set(&one, &records(0, 30)).await;
        one.round(node(2)).await.unwrap();
        put(&one, &ns, &objects(300, 310, 50)).await;
        assert_eq!(audit(&one).await, Vec::<String>::new());
        let rebuilds = one.entropy_metrics().unwrap().rebuilds;
        one.close().await;
        // Opened again: the digests come from the disk, not from a scan.
        assert_eq!(audit(&one).await, Vec::<String>::new());
        assert_eq!(one.entropy_metrics().unwrap().rebuilds, rebuilds);
        put(&one, &ns, &objects(310, 320, 50)).await;
        assert_eq!(audit(&one).await, Vec::<String>::new());
    });
}

/// What an audit of `on` found.
async fn audit(on: &StoreNode<SimEnv>) -> Vec<String> {
    let service = urd_replica::StoreService::new(on.clone());
    match service.handle(urd_replica::Request::Audit).await {
        urd_replica::Response::Audit(differ) => differ,
        other => panic!("{other:?}"),
    }
}

/// Node 2 damages every frame it sends; node 1 runs a round to pull 20 objects from it.
/// What node 1 counted, and whether it holds any of them; its node has the deliberate bug
/// `bug`.
fn pull_damaged(bug: Option<Bug>) -> (urd_replica::Metrics, bool) {
    in_sim(6, move |env| async move {
        let mut cluster = Cluster::start_in(&env, "/damaged", 2, 2, Some(entropy())).await;
        if let Some(bug) = bug {
            let buggy = cluster.node(node(1)).clone().with_bug(bug);
            cluster.replace(buggy);
        }
        let ns = Namespace::PUBLIC.clone();
        let theirs = objects(0, 20, 500);
        put(cluster.node(node(2)), &ns, &theirs).await;
        cluster.board.damage(node(2), 1000);
        let round = cluster.node(node(1)).round(node(2)).await.unwrap();
        assert!(!round.is_clean(), "{round:?}");
        let ids: Vec<Hash> = theirs.iter().map(|o| o.id).collect();
        let held = cluster.node(node(1)).has(&repo(), &ns, &ids).await.unwrap();
        let metrics = cluster.node(node(1)).entropy_metrics().unwrap();
        (metrics, held.contains(&true))
    })
}

#[test]
fn a_frame_damaged_on_its_way_is_refused_by_the_pull() {
    let (metrics, held) = pull_damaged(None);
    assert!(!held);
    assert_eq!(metrics.pulls_refused, 20, "{metrics:?}");
    assert_eq!(metrics.store_refused, 0, "{metrics:?}");
}

#[test]
fn a_pull_kept_without_its_hash_checked_is_caught() {
    let (metrics, held) = pull_damaged(Some(Bug::PullUnverified));
    // The store hashes each object too, and refuses: the count says the pull did not.
    assert!(!held);
    assert!(metrics.store_refused > 0, "{metrics:?}");
}

/// Two nodes that hold 3,000 records and their trees; one more record set on one of them:
/// what the next round of that node read again of its records, and what node 1 counted of
/// a record holding two values over three rounds.
#[test]
fn a_record_set_rereads_its_leaf_alone_and_a_disagreement_counts_once() {
    let (reread, disagreements) = in_sim(9, |env| async move {
        let cluster = Cluster::start_in(&env, "/leaves", 2, 2, Some(entropy())).await;
        let (one, two) = (cluster.node(node(1)), cluster.node(node(2)));
        set(one, &records(0, 3_000)).await;
        set(two, &records(0, 3_000)).await;
        assert!(one.round(node(2)).await.unwrap().is_clean());
        let before = one.entropy_metrics().unwrap().records_reread;
        set(one, &records(3_000, 3_001)).await;
        let round = one.round(node(2)).await.unwrap();
        assert_eq!(round.pushed.kept, 1, "{round:?}");
        let reread = one.entropy_metrics().unwrap().records_reread - before;
        // Two values committed for one key, as no writer leaves them: planted.
        let split = vec![(b"split".to_vec(), b"one".to_vec())];
        set(one, &split).await;
        set(two, &[(b"split".to_vec(), b"two".to_vec())]).await;
        for _ in 0..3 {
            let _ = one.round(node(2)).await.unwrap();
        }
        let disagreements = one.entropy_metrics().unwrap().record_disagreements;
        (reread, disagreements)
    });
    assert!(reread <= 4, "a refresh read {reread} records again");
    assert_eq!(disagreements, 1, "counted at each round");
}

/// A round that pulls objects of a type this version does not know, from a node of a
/// newer version: counted apart, not refused as damage, and the round clean.
#[test]
fn objects_of_a_newer_type_are_not_damage_to_a_round() {
    let (round, metrics) = in_sim(10, |env| async move {
        let cluster = Cluster::start_in(&env, "/newer", 2, 2, Some(entropy())).await;
        let ns = Namespace::PUBLIC.clone();
        put(cluster.node(node(2)), &ns, &objects(0, 10, 200)).await;
        cluster.board.newer(node(2), true);
        let round = cluster.node(node(1)).round(node(2)).await.unwrap();
        (round, cluster.node(node(1)).entropy_metrics().unwrap())
    });
    assert_eq!(round.pulled.refused, 0, "{round:?}");
    assert_eq!(round.pulled.foreign, 10, "{round:?}");
    assert!(round.is_clean(), "{round:?}");
    assert_eq!(metrics.pulls_refused, 0, "{metrics:?}");
    assert_eq!(metrics.damaged_found, 0, "{metrics:?}");
}
