//! READDIR and READDIRPLUS: every name once, in pages of any size, across changes between
//! pages, two names of one cookie in one page, and a folder of thousands of names.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which panic on a failure"
)]

use crate::support;

use std::collections::{BTreeMap, BTreeSet};

use support::client::{Client, How};
use support::{Place, USER, file, runtime};
use urd_env::{RealEnv, StreamOf};
use urd_nfs::Options;
use urd_nfs::proto::Status;
use urd_vfs::cookie_of;

/// Two names whose cookies are the same.
const PAIR: [&str; 2] = ["3865367f444cb8c5", "35a3f0b26dd252ba"];

type TestClient = Client<StreamOf<RealEnv>>;

fn names(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("file-{n:05}")).collect()
}

/// The names of the listing of `dir`, each once, in pages of `size` bytes.
async fn listed(client: &mut TestClient, dir: &[u8], plus: bool, size: u32) -> BTreeSet<String> {
    let entries = client.list(dir, plus, size).await.unwrap();
    let count = entries.len();
    let names: BTreeSet<String> = entries
        .into_iter()
        .map(|entry| String::from_utf8(entry.name).unwrap())
        .collect();
    assert_eq!(names.len(), count, "a name given twice");
    names
}

#[test]
fn a_listing_gives_each_name_once_in_pages_of_any_size_never_splitting_a_collision() {
    let mut items: Vec<_> = names(300)
        .iter()
        .map(|name| file(&format!("dir/{name}"), b"f"))
        .collect();
    items.push(file(&format!("dir/{}", PAIR[0]), b"pair"));
    let place = Place::new("pages", &items);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let dir = client.find(&top, "dir").await;
        // The other name of the pair, from the overlay.
        let (status, ..) = client
            .create(&dir, PAIR[1].as_bytes(), How::Guarded { mode: 0o644 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let mut want: BTreeSet<String> = names(300).into_iter().collect();
        want.extend(PAIR.map(str::to_owned));
        want.extend([".".to_owned(), "..".to_owned()]);

        for plus in [false, true] {
            for size in [600, 1024, 4096, 32 << 10, 1 << 20] {
                assert_eq!(
                    listed(&mut client, &dir, plus, size).await,
                    want,
                    "plus {plus}, pages of {size}"
                );
            }
        }

        // Page by page: the two names of the pair always come in one page, and every
        // cookie of a page is the one of its name.
        for size in [600, 700, 800, 900, 1000] {
            let (mut cookie, mut verf) = (0, 0);
            loop {
                let page = client.readdir(&dir, cookie, verf, size).await.unwrap();
                assert_eq!(page.status, 0);
                assert_eq!(page.verf, 0, "no cookie verifier");
                verf = page.verf;
                let here: Vec<&str> = page
                    .entries
                    .iter()
                    .map(|entry| std::str::from_utf8(&entry.name).unwrap())
                    .collect();
                assert_eq!(
                    here.contains(&PAIR[0]),
                    here.contains(&PAIR[1]),
                    "a collision split at pages of {size}"
                );
                for entry in &page.entries {
                    let name = std::str::from_utf8(&entry.name).unwrap();
                    if name != "." && name != ".." {
                        assert_eq!(entry.cookie, cookie_of(name), "{name}");
                    }
                }
                if page.eof {
                    break;
                }
                cookie = page.entries.last().unwrap().cookie;
            }
        }

        // READDIRPLUS gives the attributes and handles that GETATTR and LOOKUP give.
        let entries = client.list(&dir, true, 8192).await.unwrap();
        for entry in entries
            .iter()
            .filter(|entry| entry.name.starts_with(b"file-0001"))
        {
            let fh = entry.fh.clone().unwrap();
            let (status, attr) = client.getattr(&fh).await.unwrap();
            assert_eq!(status, 0);
            assert_eq!(attr, entry.attr);
            assert_eq!(attr.unwrap().fileid, entry.fileid);
            let name = std::str::from_utf8(&entry.name).unwrap();
            assert_eq!(client.find(&dir, name).await, fh);
        }
        running.stop().await;
    });
    place.remove();
}

#[test]
fn a_listing_goes_on_from_its_cookie_across_changes_between_pages() {
    let items: Vec<_> = names(200)
        .iter()
        .map(|name| file(&format!("dir/{name}"), b"f"))
        .collect();
    let place = Place::new("changes", &items);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let dir = client.find(&top, "dir").await;

        let first = client.readdirplus(&dir, 0, 0, 1024, 2048).await.unwrap();
        assert_eq!(first.status, 0);
        assert!(!first.eof);
        let mut seen: BTreeMap<String, u64> = first
            .entries
            .iter()
            .map(|entry| (String::from_utf8(entry.name.clone()).unwrap(), entry.cookie))
            .collect();
        let cookie = first.entries.last().unwrap().cookie;

        // Between two pages: a name not yet given goes, names are made, one given goes.
        let all: Vec<String> = names(200);
        let not_yet: Vec<&String> = all
            .iter()
            .filter(|name| !seen.contains_key(*name))
            .collect();
        let gone = not_yet[not_yet.len() / 2].clone();
        let given_gone = seen
            .keys()
            .find(|name| name.starts_with("file-"))
            .unwrap()
            .clone();
        assert_eq!(client.remove(&dir, gone.as_bytes()).await.unwrap(), 0);
        assert_eq!(client.remove(&dir, given_gone.as_bytes()).await.unwrap(), 0);
        for name in ["made-1", "made-2", "zzz", "aaa"] {
            let (status, ..) = client
                .create(&dir, name.as_bytes(), How::Guarded { mode: 0o644 })
                .await
                .unwrap();
            assert_eq!(status, 0);
        }

        // The listing goes on from its cookie, which the change didn't move.
        let (mut cookie, mut done) = (cookie, false);
        while !done {
            let page = client
                .readdirplus(&dir, cookie, 0, 1024, 2048)
                .await
                .unwrap();
            assert_eq!(page.status, 0);
            for entry in &page.entries {
                let name = String::from_utf8(entry.name.clone()).unwrap();
                assert!(
                    seen.insert(name.clone(), entry.cookie).is_none(),
                    "{name} given twice"
                );
                cookie = entry.cookie;
            }
            done = page.eof;
        }
        assert!(!seen.contains_key(&gone), "a name gone before its page");
        for name in all.iter().filter(|name| **name != gone) {
            assert!(seen.contains_key(name), "{name} left out");
        }

        // From the cookie of a name gone, it goes on too.
        let page = client
            .readdir(&dir, cookie_of(&given_gone), 0, 1 << 16)
            .await
            .unwrap();
        assert_eq!(page.status, 0);
        assert!(page.eof);
        assert!(
            page.entries
                .iter()
                .all(|entry| entry.cookie > cookie_of(&given_gone))
        );
        running.stop().await;
    });
    place.remove();
}

#[test]
fn a_page_too_small_for_one_entry_is_refused() {
    let place = Place::new("toosmall", &[file("a-file-with-a-long-name", b"f")]);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let page = client.readdir(&top, 2, 0, 40).await.unwrap();
        assert_eq!(page.status, Status::TooSmall.code());
        assert!(page.dir.is_some(), "the directory's attributes");
        let a = client.find(&top, "a-file-with-a-long-name").await;
        let page = client.readdir(&a, 0, 0, 4096).await.unwrap();
        assert_eq!(page.status, Status::NotDir.code());
        running.stop().await;
    });
    place.remove();
}

#[test]
fn a_folder_of_five_thousand_names_is_listed_in_pages_without_a_loop() {
    const COUNT: usize = 5000;
    let items: Vec<_> = names(COUNT)
        .iter()
        .map(|name| file(&format!("big/{name}"), b""))
        .collect();
    let place = Place::new("big", &items);
    runtime().block_on(async {
        let running = place.start(1, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let big = client.find(&top, "big").await;
        for (plus, size) in [(true, 32 << 10), (false, 8 << 10), (true, 1 << 20)] {
            let listed = listed(&mut client, &big, plus, size).await;
            assert_eq!(listed.len(), COUNT + 2, "plus {plus}, pages of {size}");
        }
        running.stop().await;
    });
    place.remove();
}
