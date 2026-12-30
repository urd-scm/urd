//! A listing by cookie ([`Vfs::list`]), for a backend whose kernel goes on with a listing
//! from a cookie it kept, as an NFS client: `.` and `..` first, then the entries in the
//! order of their cookies, a cookie being a hash of the name, which no change of the
//! directory moves; two names of the same cookie are given together, never split between
//! two pages, so that each is given once.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use std::collections::BTreeMap;

use support::{BaseItem, MemVfs, Place, build_base, runtime};
use urd_vfs::{
    COOKIE_DOT, COOKIE_DOTDOT, Errno, Kind, Lookups, MemSource, OpenFlags, Options, ROOT,
    RenameFlags, RequestFs, cookie_of,
};

/// Two names whose cookies are the same: their hashes differ in the lowest bit only.
const PAIR: [&str; 2] = ["3865367f444cb8c5", "35a3f0b26dd252ba"];

/// The files of the base's directory.
const FILES: usize = 1000;

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

/// The 64-bit FNV-1a hash of `bytes`.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn place(what: &str, lookups: Lookups) -> Place {
    let source = MemSource::new();
    let mut items: Vec<(String, BaseItem)> = (0..FILES)
        .map(|n| (format!("dir/f{n:04}"), file(b"f")))
        .collect();
    items.push((format!("dir/{}", PAIR[0]), file(b"pair")));
    items.push(("dir/sub/x".to_owned(), file(b"x")));
    items.push(("top".to_owned(), file(b"top")));
    let (base, _) = build_base(&source, &items);
    let options = Options {
        lookups,
        ..Options::default()
    };
    Place::new(what, source, base, options)
}

/// An entry as a listing gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Given {
    name: String,
    ino: u64,
    kind: Kind,
    next: u64,
    size: Option<u64>,
}

/// Lists `dir` whole, in pages of `page` entries at most, but a page always takes its
/// first group, from `after`: the groups given, and the cookie of each page's last.
async fn list_all(
    vfs: &MemVfs,
    dir: u64,
    page: usize,
    plus: bool,
) -> Result<(Vec<Vec<Given>>, Vec<u64>), Errno> {
    let mut groups = Vec::new();
    let mut ends = Vec::new();
    let mut after = 0;
    loop {
        let mut taken: Vec<Vec<Given>> = Vec::new();
        let mut count = 0;
        let eof = vfs
            .list(dir, after, plus, &mut |group| {
                if !taken.is_empty() && count + group.len() > page {
                    return false;
                }
                count += group.len();
                taken.push(
                    group
                        .iter()
                        .map(|entry| Given {
                            name: entry.name.to_owned(),
                            ino: entry.ino,
                            kind: entry.kind,
                            next: entry.next,
                            size: entry.attr.map(|attr| attr.size),
                        })
                        .collect(),
                );
                true
            })
            .await?;
        if let Some(last) = taken.last() {
            after = last[0].next;
            ends.push(after);
        }
        assert!(
            eof || !taken.is_empty(),
            "a page that took nothing and is not the end"
        );
        groups.extend(taken);
        if eof {
            return Ok((groups, ends));
        }
    }
}

#[test]
fn a_cookie_is_the_hash_of_the_name_past_those_of_dot_and_dotdot() {
    assert_eq!((COOKIE_DOT, COOKIE_DOTDOT), (1, 2));
    for name in [
        "a",
        "f0001",
        "top",
        "a longer name, with spaces",
        PAIR[0],
        PAIR[1],
    ] {
        assert_eq!(
            cookie_of(name),
            (fnv1a(name.as_bytes()) >> 1).max(3),
            "{name}"
        );
    }
    assert_eq!(cookie_of(PAIR[0]), cookie_of(PAIR[1]));
    assert_ne!(fnv1a(PAIR[0].as_bytes()), fnv1a(PAIR[1].as_bytes()));
    assert!(cookie_of("") >= 3);
}

#[test]
fn a_listing_by_cookie_gives_each_name_once_in_pages_never_splitting_a_collision() {
    let place = place("listing-pages", Lookups::Counted);
    runtime().block_on(async {
        let vfs = place.open().await;
        let dir = vfs.lookup(ROOT, b"dir").await.unwrap().attr.ino;
        // Entries of the overlay too: the other name of the pair, a file, a directory.
        let (entry, opened) = vfs
            .create(dir, PAIR[1].as_bytes(), 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        vfs.mkdir(dir, b"made", 0o755).await.unwrap();
        vfs.unlink(dir, b"f0007").await.unwrap();
        let mut expected: BTreeMap<String, u64> = BTreeMap::new();
        let fh = vfs.opendir(dir).await.unwrap();
        vfs.readdir(dir, fh, 0, false, &mut |entry| {
            expected.insert(entry.name.to_owned(), entry.ino);
            true
        })
        .await
        .unwrap();
        vfs.releasedir(dir, fh).await.unwrap();
        assert_eq!(expected.len(), FILES + 3);

        for page in [1, 2, 7, 100, 5000] {
            for plus in [false, true] {
                let what = format!("pages of {page}, plus {plus}");
                let (groups, _) = list_all(&vfs, dir, page, plus).await.unwrap();
                let flat: Vec<&Given> = groups.iter().flatten().collect();
                assert_eq!(flat[0].name, ".", "{what}");
                assert_eq!(
                    (flat[0].ino, flat[0].next, flat[0].kind),
                    (dir, 1, Kind::Dir),
                    "{what}"
                );
                assert_eq!(flat[1].name, "..", "{what}");
                assert_eq!(
                    (flat[1].ino, flat[1].next, flat[1].kind),
                    (ROOT, 2, Kind::Dir),
                    "{what}"
                );
                let mut seen = BTreeMap::new();
                for given in &flat[2..] {
                    assert_eq!(given.next, cookie_of(&given.name), "{what}: {given:?}");
                    assert_eq!(
                        expected.get(&given.name),
                        Some(&given.ino),
                        "{what}: {given:?}"
                    );
                    assert!(
                        seen.insert(given.name.clone(), given.ino).is_none(),
                        "{what}: {} given twice",
                        given.name
                    );
                    if plus {
                        let attr = vfs.getattr(given.ino).await.unwrap();
                        assert_eq!(given.size, Some(attr.size), "{what}: {given:?}");
                    } else {
                        assert_eq!(given.size, None, "{what}");
                    }
                }
                assert_eq!(seen, expected, "{what}");
                // In cookie order, a cookie in one group only.
                let cookies: Vec<u64> = flat.iter().map(|given| given.next).collect();
                assert!(cookies.is_sorted(), "{what}");
                for group in &groups {
                    assert!(
                        group.iter().all(|given| given.next == group[0].next),
                        "{what}: a group of several cookies"
                    );
                }
                let pair = groups
                    .iter()
                    .find(|group| group.iter().any(|given| given.name == PAIR[0]))
                    .unwrap();
                let mut names: Vec<&str> = pair.iter().map(|given| given.name.as_str()).collect();
                names.sort_unstable();
                assert_eq!(names, [PAIR[1], PAIR[0]], "{what}: the pair, together");
            }
        }
    });
    place.remove();
}

#[test]
fn a_listing_goes_on_from_a_cookie_after_the_directory_changed() {
    let place = place("listing-resume", Lookups::Uncounted);
    runtime().block_on(async {
        let vfs = place.open().await;
        let dir = vfs.lookup(ROOT, b"dir").await.unwrap().attr.ino;
        let (groups, ends) = list_all(&vfs, dir, 50, false).await.unwrap();
        let before: Vec<Given> = groups.into_iter().flatten().skip(2).collect();
        // The entry a page ended on goes, one past it is renamed in the directory, others
        // come.
        let end = ends[3];
        let last = before.iter().find(|given| given.next == end).unwrap();
        vfs.unlink(dir, last.name.as_bytes()).await.unwrap();
        let later = before
            .iter()
            .find(|given| given.next > end)
            .unwrap()
            .clone();
        vfs.rename(
            dir,
            later.name.as_bytes(),
            dir,
            b"renamed",
            RenameFlags::default(),
        )
        .await
        .unwrap();
        vfs.mkdir(dir, b"new", 0o755).await.unwrap();
        let mut rest = Vec::new();
        let mut after = end;
        loop {
            let eof = vfs
                .list(dir, after, false, &mut |group| {
                    for entry in group {
                        rest.push((entry.name.to_owned(), entry.next));
                        after = entry.next;
                    }
                    true
                })
                .await
                .unwrap();
            if eof {
                break;
            }
        }
        // What follows the cookie: every name of a cookie past it, as it is now.
        let mut expected: Vec<(String, u64)> = before
            .iter()
            .filter(|given| given.next > end && given.name != later.name)
            .map(|given| (given.name.clone(), given.next))
            .collect();
        for name in ["renamed", "new"] {
            if cookie_of(name) > end {
                expected.push((name.to_owned(), cookie_of(name)));
            }
        }
        expected.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        rest.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        assert_eq!(rest, expected);
        // The cookies of the names that stayed are the same.
        let (groups, _) = list_all(&vfs, dir, 5000, false).await.unwrap();
        let now: BTreeMap<String, u64> = groups
            .into_iter()
            .flatten()
            .map(|given| (given.name, given.next))
            .collect();
        for given in &before {
            if let Some(cookie) = now.get(&given.name) {
                assert_eq!(*cookie, given.next, "{}", given.name);
            }
        }
        // A cookie past every entry ends the listing at once.
        let mut any = false;
        let eof = vfs
            .list(dir, u64::MAX, false, &mut |_| {
                any = true;
                true
            })
            .await
            .unwrap();
        assert!(eof && !any);
        // The parent of a directory below, and errors.
        let sub = vfs.lookup(dir, b"sub").await.unwrap().attr.ino;
        let (groups, _) = list_all(&vfs, sub, 10, true).await.unwrap();
        let flat: Vec<Given> = groups.into_iter().flatten().collect();
        let names: Vec<(&str, u64)> = flat
            .iter()
            .map(|given| (given.name.as_str(), given.ino))
            .collect();
        let x = vfs.lookup(sub, b"x").await.unwrap().attr.ino;
        assert_eq!(names, [(".", sub), ("..", dir), ("x", x)]);
        assert_eq!(flat[2].size, Some(1));
        let top = vfs.lookup(ROOT, b"top").await.unwrap().attr.ino;
        assert_eq!(
            vfs.list(top, 0, false, &mut |_| true).await,
            Err(Errno::NotDir)
        );
        vfs.unlink(sub, b"x").await.unwrap();
        vfs.rmdir(dir, b"sub").await.unwrap();
        assert_eq!(
            vfs.list(sub, 0, false, &mut |_| true).await,
            Err(Errno::Stale)
        );
    });
    place.remove();
}

#[test]
fn a_listing_stops_where_it_is_told_and_one_with_attributes_counts_a_lookup_of_each_entry() {
    let place = place("plus-lookups", Lookups::Counted);
    runtime().block_on(async {
        let vfs = place.open().await;
        let dir = vfs.lookup(ROOT, b"dir").await.unwrap().attr.ino;
        // `.` refused: nothing more is handed on.
        let mut calls = 0;
        let refused = vfs
            .list(dir, 0, false, &mut |_| {
                calls += 1;
                false
            })
            .await;
        assert_eq!((refused, calls), (Ok(false), 1));
        // All taken: the end, in one call.
        let mut taken = 0;
        let all = vfs
            .list(dir, 0, false, &mut |group| {
                taken += group.len();
                true
            })
            .await;
        assert_eq!((all, taken), (Ok(true), 2 + FILES + 2));

        // An entry handed on with its attributes is looked up: a forget of the lookup
        // after it doesn't let it go.
        assert_eq!(vfs.list(dir, 0, true, &mut |_| true).await, Ok(true));
        let loaded = vfs.loaded_inodes();
        let f = vfs.lookup(dir, b"f0001").await.unwrap().attr.ino;
        vfs.forget(f, 1);
        assert_eq!(vfs.loaded_inodes(), loaded);

        // So with `readdir`.
        let sub = vfs.lookup(dir, b"sub").await.unwrap().attr.ino;
        let fh = vfs.opendir(sub).await.unwrap();
        vfs.readdir(sub, fh, 0, true, &mut |_| true).await.unwrap();
        vfs.releasedir(sub, fh).await.unwrap();
        let loaded = vfs.loaded_inodes();
        let x = vfs.lookup(sub, b"x").await.unwrap().attr.ino;
        vfs.forget(x, 1);
        assert_eq!(vfs.loaded_inodes(), loaded);
    });
    place.remove();
}
