//! What a repository lists of itself, for a store node that compares what it holds with
//! another: its live namespaces, never one dropped, in the trash or removed; the ids of the
//! objects of a namespace by ranges, without making a store; and whether a failed read met a
//! damaged copy.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::ops::Bound;

use crate::support::{in_sim, init, repo};
use urd_env::{Env, File as _, Fs, OpenOptions};
use urd_local::{BUBBLE_TRASH_PREFIX, OBJECTS_DIR, REGIONS_DIR, is_damage};
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend, RegionId};
use urd_types::Hash;
use urd_types::object::ObjectType;

fn region(id: &str) -> RegionId {
    RegionId::new(id).unwrap()
}

/// A content of `len` bytes that depends on `n`, and does not compress.
fn content(n: u8, len: usize) -> (Hash, Vec<u8>) {
    let mut x = u64::from(n).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let bytes: Vec<u8> = (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect();
    (ObjectType::Content.hash(&bytes), bytes)
}

#[test]
fn the_live_namespaces_leave_out_what_was_dropped_trashed_or_removed() {
    in_sim(1, |env| async move {
        let local = init(&env).await.unwrap();
        let (kept, dropped) = (region("a"), region("b"));
        let (x, y, z) = (
            BubbleId::from_bytes([1; 16]),
            BubbleId::from_bytes([2; 16]),
            BubbleId::from_bytes([3; 16]),
        );
        let spaces = [
            Namespace::Region(kept.clone()),
            Namespace::Region(dropped.clone()),
            Namespace::Bubble(x),
            Namespace::BubbleRegion(x, kept.clone()),
            Namespace::Bubble(y),
            Namespace::Bubble(z),
        ];
        for (n, ns) in (0u8..).zip(&spaces) {
            let (id, bytes) = content(n, 64);
            local
                .put_in(ns, ObjectType::Content, id, bytes)
                .await
                .unwrap();
        }
        let mut all = spaces.to_vec();
        all.push(Namespace::Public);
        all.sort();
        assert_eq!(local.namespaces().await.unwrap(), all);
        local.drop_region(&dropped).await.unwrap();
        local.drop_bubbles(&[y, z]).await.unwrap();
        local.remove_bubbles(&[z]).await.unwrap();
        let live = vec![
            Namespace::Public,
            Namespace::Region(kept.clone()),
            Namespace::Bubble(x),
            Namespace::BubbleRegion(x, kept),
        ];
        let mut expected = live.clone();
        expected.sort();
        assert_eq!(local.namespaces().await.unwrap(), expected);
        // Brought back from the trash: live again.
        local.restore_bubble(&y).await.unwrap();
        assert!(
            local
                .namespaces()
                .await
                .unwrap()
                .contains(&Namespace::Bubble(y))
        );
        local.close().await.unwrap();
    });
}

#[test]
fn a_namespace_whose_drop_stopped_half_way_is_not_live() {
    in_sim(4, |env| async move {
        let local = init(&env).await.unwrap();
        let bubble = BubbleId::from_bytes([5; 16]);
        let (id, bytes) = content(1, 64);
        let ns = Namespace::Bubble(bubble);
        local
            .put_in(&ns, ObjectType::Content, id, bytes.clone())
            .await
            .unwrap();
        let aside = Namespace::Region(region("r"));
        local
            .put_in(&aside, ObjectType::Content, id, bytes)
            .await
            .unwrap();
        // A drop of the bubble stopped once its key of the trash was written, before its
        // folder moved; a drop of the region stopped once its folder was set aside.
        let key = [BUBBLE_TRASH_PREFIX, bubble.to_string().as_bytes()].concat();
        let mark = Write::Put(key, b"dropped".to_vec());
        local
            .meta()
            .txn(Txn::new(Vec::new(), vec![mark]))
            .await
            .unwrap();
        local.close().await.unwrap();
        let regions = repo().join(REGIONS_DIR);
        env.fs()
            .rename(&regions.join("r"), &regions.join(".r"))
            .unwrap();
        let local = crate::support::open(&env).await.unwrap();
        assert_eq!(local.namespaces().await.unwrap(), vec![Namespace::Public]);
        local.close().await.unwrap();
    });
}

#[test]
fn the_ids_of_a_namespace_are_listed_by_ranges_and_a_listing_makes_nothing() {
    in_sim(2, |env| async move {
        let local = init(&env).await.unwrap();
        let mut ids = Vec::new();
        for n in 0..40u8 {
            let (id, bytes) = content(n, 100);
            local.put(ObjectType::Content, id, bytes).await.unwrap();
            ids.push(id);
        }
        ids.sort_unstable();
        let (mut listed, mut from) = (Vec::new(), Bound::Unbounded);
        loop {
            let page = local
                .ids_in(&Namespace::Public, from, Bound::Unbounded, 7)
                .await
                .unwrap();
            listed.extend(page.ids);
            match page.next {
                Some(next) => from = Bound::Excluded(next),
                None => break,
            }
        }
        assert_eq!(listed, ids);
        let middle = ids[20];
        let low = local
            .ids_in(
                &Namespace::Public,
                Bound::Unbounded,
                Bound::Excluded(middle),
                100,
            )
            .await
            .unwrap();
        assert_eq!(low.ids, ids[..20]);
        // A region never written holds nothing, and stays unmade.
        let never = Namespace::Region(region("never"));
        let none = local
            .ids_in(&never, Bound::Unbounded, Bound::Unbounded, 10)
            .await
            .unwrap();
        assert!(none.ids.is_empty() && none.next.is_none());
        assert!(!local.namespaces().await.unwrap().contains(&never));
        local.close().await.unwrap();
    });
}

#[test]
fn a_read_of_a_damaged_copy_says_so() {
    in_sim(3, |env| async move {
        let local = init(&env).await.unwrap();
        let (id, bytes) = content(7, 3000);
        local.put(ObjectType::Content, id, bytes).await.unwrap();
        local.close().await.unwrap();
        // A byte of the object's payload changed on the disk: its frame's checksum fails.
        let segments = env.fs().read_dir(&repo().join(OBJECTS_DIR)).unwrap();
        let segment = segments
            .iter()
            .find(|entry| {
                let name = entry.name.to_str().unwrap_or_default();
                std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("seg"))
            })
            .unwrap();
        let path = repo().join(OBJECTS_DIR).join(&segment.name);
        let file = env.fs().open(&path, &OpenOptions::read_write()).unwrap();
        let len = file.len().unwrap();
        let mut byte = [0];
        file.read_exact_at(&mut byte, len - 100).unwrap();
        byte[0] ^= 0x40;
        file.write_all_at(&byte, len - 100).unwrap();
        file.sync_data().unwrap();
        drop(file);
        let local = crate::support::open(&env).await.unwrap();
        let error = local.get(id).await.unwrap_err();
        assert!(is_damage(&error), "{error}");
        let (other, _) = content(8, 10);
        assert_eq!(local.get(other).await.unwrap(), None);
        local.close().await.unwrap();
    });
}
