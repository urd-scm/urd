//! A page of a diff holds to its limits and says so: on pairs of trees and limits drawn at
//! random, every file that differs is named, in order, with its sides; a file whose hunks
//! are there has those of the line diff; and a file whose hunks are left out has a reason
//! that is true of it, or of the page before it. Once a page is full, it stays full.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use common::counting::Counting;
use common::{Files, Repo, file, make, path, run, sharded};
use proptest::prelude::*;
use urd_engine::{Error, RepoApi};
use urd_text::{Lines, is_text, unified};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_view::diff::{self, Asked, DiffError, Kind, Limits, LineKind, Old, Omitted, Side, Text};

/// The names of the files of the trees drawn.
const NAMES: [&str; 8] = ["a", "b", "c", "d/e", "d/f", "g h", "i", "j"];

/// The contents of a file drawn: so many numbered lines, some changed, or binary.
fn contents() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => (0..40usize, 0..5usize, any::<bool>()).prop_map(|(lines, every, last)| {
            let mut text = String::new();
            for n in 0..lines {
                if every > 0 && n % (every + 1) == 0 {
                    text.push_str("changed\n");
                } else {
                    writeln!(text, "line {n}").unwrap();
                }
            }
            if last && !text.is_empty() {
                text.pop();
            }
            text.into_bytes()
        }),
        1 => Just(b"bin\0ary\n".to_vec()),
    ]
}

fn tree() -> impl Strategy<Value = BTreeMap<usize, (Vec<u8>, FileKind)>> {
    prop::collection::btree_map(
        0..NAMES.len(),
        (
            contents(),
            prop_oneof![Just(FileKind::Regular), Just(FileKind::Executable)],
        ),
        0..=NAMES.len(),
    )
}

/// Limits drawn, those of a page at least those of a file, as the server's are.
fn limits() -> impl Strategy<Value = Limits> {
    (1..6usize, 1..80u64, 1..400u64, 0..3u64, 0..3u64).prop_map(
        |(files, file_lines, file_bytes, more_lines, more_bytes)| Limits {
            files,
            lines: file_lines * (1 + more_lines),
            bytes: file_bytes * (2 + more_bytes),
            file_lines,
            file_bytes,
        },
    )
}

/// The lines of `bytes`, if they are text.
fn text(bytes: &[u8]) -> Option<Lines<'_>> {
    if is_text(bytes) {
        Lines::new(bytes).ok()
    } else {
        None
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn a_page_holds_to_its_limits_and_says_which(
        old in tree(),
        new in tree(),
        limits in limits(),
        limit in 1..10usize,
        context in 0..4u32,
    ) {
        run(async move {
            let repo = Repo::new().await;
            let named = |tree: &BTreeMap<usize, (Vec<u8>, FileKind)>| {
                tree.iter()
                    .map(|(&n, (bytes, kind))| (path(NAMES[n]), (bytes.clone(), *kind)))
                    .collect::<BTreeMap<_, _>>()
            };
            let (old, new) = (named(&old), named(&new));
            let a = make(&repo.engine, &[], &BTreeMap::new(), &old).await;
            let b = make(&repo.engine, &[a], &old, &new).await;
            // Every file that differs, by pages.
            let mut after = None;
            let mut files = Vec::new();
            loop {
                let asked = Asked {
                    old: Old::FirstParent,
                    new: b,
                    after: after.as_ref(),
                    limit,
                    context,
                    limits,
                };
                let page = diff::page(&*repo.engine, &asked).await.unwrap();
                assert_eq!((page.from, page.to), (Some(a), b));
                assert!(page.files.len() <= limit);
                check_page(&page.files, &old, &new, limits, context);
                // The next page starts at the first file left out for the page's sake, so
                // that every file is read in some page.
                let first_full = page.files.iter().position(|file| {
                    matches!(
                        file.omitted,
                        Some(Omitted::PageFiles | Omitted::PageLines | Omitted::PageBytes)
                    )
                });
                let kept = first_full.unwrap_or(page.files.len());
                assert!(
                    kept > 0 || page.files.is_empty(),
                    "a page that starts with a file left out for its sake"
                );
                let more = page.more || kept < page.files.len();
                files.extend(page.files.into_iter().take(kept));
                if !more {
                    break;
                }
                after = Some(files.last().unwrap().path.clone());
            }
            let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
            let expected: Vec<_> = old
                .keys()
                .chain(new.keys())
                .filter(|at| old.get(*at) != new.get(*at))
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            assert_eq!(paths, expected);
        });
    }
}

/// `hunks` written as the line diff writes them.
fn written(hunks: &[diff::Hunk]) -> Vec<u8> {
    let range_text = |range: &std::ops::Range<u32>| match range.end - range.start {
        0 => format!("{},0", range.start),
        1 => format!("{}", range.start + 1),
        len => format!("{},{len}", range.start + 1),
    };
    let mut written = Vec::new();
    for hunk in hunks {
        let header = format!(
            "@@ -{} +{} @@\n",
            range_text(&hunk.before),
            range_text(&hunk.after)
        );
        written.extend(header.bytes());
        for line in &hunk.lines {
            written.push(match line.kind {
                LineKind::Unchanged => b' ',
                LineKind::Added => b'+',
                LineKind::Removed => b'-',
            });
            written.extend(&line.bytes);
            written.push(b'\n');
            if !line.newline {
                written.extend(b"\\ No newline at end of file\n");
            }
        }
    }
    written
}

/// That each file of `files`, a page of the diff from `old` to `new`, is right, and its
/// reason if its hunks are left out.
fn check_page(files: &[diff::FileDiff], old: &Files, new: &Files, limits: Limits, context: u32) {
    // What the files before have taken of the page.
    let (mut read, mut bytes, mut lines) = (0usize, 0u64, 0u64);
    let mut full: Option<Omitted> = None;
    for file in files {
        let was = old.get(&file.path);
        let now = new.get(&file.path);
        assert_eq!(
            file.before.map(|side| side.size),
            was.map(|(b, _)| b.len() as u64)
        );
        assert_eq!(
            file.after.map(|side| side.size),
            now.map(|(b, _)| b.len() as u64)
        );
        let kind = match (was, now) {
            (None, Some(_)) => Kind::Added,
            (Some(_), None) => Kind::Removed,
            (Some((x, _)), Some((y, _))) if x == y => Kind::ModeChanged,
            _ => Kind::Modified,
        };
        assert_eq!(file.kind, kind, "{}", file.path);
        let empty = Vec::new();
        let old_bytes = was.map_or(&empty, |(bytes, _)| bytes);
        let new_bytes = now.map_or(&empty, |(bytes, _)| bytes);
        let same = was.is_some() && now.is_some() && old_bytes == new_bytes;
        if same {
            assert_eq!(file.omitted, None);
            assert_eq!(file.hunks, []);
            continue;
        }
        let size = (old_bytes.len() as u64).max(new_bytes.len() as u64);
        if size > limits.file_bytes {
            assert_eq!(file.omitted, Some(Omitted::TooLarge), "{}", file.path);
            continue;
        }
        if let Some(why) = full {
            // Once full, full.
            assert_eq!(file.omitted, Some(why), "{}", file.path);
            continue;
        }
        let cost = (old_bytes.len() + new_bytes.len()) as u64;
        if read == limits.files {
            assert_eq!(file.omitted, Some(Omitted::PageFiles), "{}", file.path);
            full = file.omitted;
            continue;
        }
        if bytes + cost > limits.bytes {
            assert_eq!(file.omitted, Some(Omitted::PageBytes), "{}", file.path);
            full = file.omitted;
            continue;
        }
        read += 1;
        bytes += cost;
        let (Some(was_lines), Some(now_lines)) = (text(old_bytes), text(new_bytes)) else {
            assert_eq!(file.omitted, Some(Omitted::Binary), "{}", file.path);
            continue;
        };
        let unified = unified(&was_lines, &now_lines, context);
        let count = unified
            .hunks()
            .iter()
            .map(|hunk| u64::from(hunk.before.end - hunk.before.start))
            .sum::<u64>()
            + unified.added();
        if count > limits.file_lines {
            assert_eq!(file.omitted, Some(Omitted::TooManyLines), "{}", file.path);
            continue;
        }
        if lines + count > limits.lines {
            assert_eq!(file.omitted, Some(Omitted::PageLines), "{}", file.path);
            full = file.omitted;
            continue;
        }
        lines += count;
        assert_eq!(file.omitted, None, "{}", file.path);
        // The hunks, written back as the line diff writes them, are its text.
        let written = written(&file.hunks);
        assert_eq!(
            String::from_utf8_lossy(&written),
            String::from_utf8_lossy(&unified.to_bytes()),
            "{}",
            file.path
        );
        assert_eq!(u64::from(file.added), unified.added());
        assert_eq!(u64::from(file.removed), unified.removed());
    }
}

#[test]
fn a_rename_is_named_with_its_source_against_the_first_parent_only() {
    run(async {
        let repo = Repo::new().await;
        let text = b"some\ntext\n".to_vec();
        let kept = b"kept\n".to_vec();
        let old = BTreeMap::from([
            (path("from"), (text.clone(), FileKind::Regular)),
            (path("kept"), (kept.clone(), FileKind::Regular)),
        ]);
        let a = make(&repo.engine, &[], &BTreeMap::new(), &old).await;
        let b = common::make_with(
            &repo.engine,
            &[a],
            vec![
                (
                    path("copy"),
                    file(&kept, FileKind::Executable, Some((path("kept"), a))),
                ),
                (path("from"), FileChange::Delete),
                (
                    path("to"),
                    file(&text, FileKind::Regular, Some((path("from"), a))),
                ),
            ],
        )
        .await;
        let asked = |old| Asked {
            old,
            new: b,
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let page = diff::page(&*repo.engine, &asked(Old::FirstParent))
            .await
            .unwrap();
        let kinds: Vec<_> = page
            .files
            .iter()
            .map(|file| {
                (
                    file.path.as_str(),
                    file.kind,
                    file.from_path.as_ref().map(RepoPath::as_str),
                )
            })
            .collect();
        // `from` is gone in `b`: `to` takes its place; `kept` stays, and `copy` copies it.
        assert_eq!(
            kinds,
            [
                ("copy", Kind::Copied, Some("kept")),
                ("from", Kind::Removed, None),
                ("to", Kind::Renamed, Some("from")),
            ]
        );
        // A rename or a copy has the source's side before: the same bytes, no hunk.
        let copy = &page.files[0];
        assert_eq!(copy.before.unwrap().kind, FileKind::Regular);
        assert_eq!(copy.after.unwrap().kind, FileKind::Executable);
        assert!(copy.hunks.is_empty() && page.files[2].hunks.is_empty());
        assert_eq!(page.files[1].removed, 2);
        // The first parent named is the first parent.
        let named = diff::page(&*repo.engine, &asked(Old::Changeset(a)))
            .await
            .unwrap();
        assert_eq!(named, page);
        // Against another changeset than the first parent, no copy is known, though the
        // changeset records one against its first parent.
        let c = common::make_with(
            &repo.engine,
            &[b],
            vec![(
                path("new"),
                file(&kept, FileKind::Regular, Some((path("kept"), b))),
            )],
        )
        .await;
        let asked = Asked {
            old: Old::Changeset(a),
            new: c,
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let page = diff::page(&*repo.engine, &asked).await.unwrap();
        assert!(page.files.iter().all(|file| file.from_path.is_none()));
        let kinds: Vec<_> = page.files.iter().map(|file| file.kind).collect();
        assert_eq!(
            kinds,
            [Kind::Added, Kind::Removed, Kind::Added, Kind::Added]
        );
    });
}

#[test]
fn what_differs_between_the_bytes_of_two_sides() {
    let side = |bytes: &'static [u8]| {
        Some(Side {
            kind: FileKind::Regular,
            bytes,
        })
    };
    let link = Side {
        kind: FileKind::Symlink,
        bytes: b"a\n",
    };
    // The same bytes, whatever the kinds; and no file against an empty one.
    assert_eq!(diff::text(side(b"a\n"), Some(link), 3), Text::Same);
    assert_eq!(diff::text(None, side(b""), 3), Text::Same);
    assert_eq!(diff::text(None, None, 3), Text::Same);
    // A side that is not text.
    assert_eq!(diff::text(side(b"a\n"), side(b"a\0b\n"), 3), Text::Binary);
    assert_eq!(diff::text(side(b"\0"), None, 3), Text::Binary);
    // The hunks of the line diff, from either side.
    for (was, now) in [
        (side(b"a\nb\n"), side(b"a\nc\n")),
        (None, side(b"new\n")),
        (side(b"gone\n"), None),
    ] {
        let bytes = |side: Option<Side<'static>>| side.map_or(&b""[..], |side| side.bytes);
        let (old, new) = (
            Lines::new(bytes(was)).unwrap(),
            Lines::new(bytes(now)).unwrap(),
        );
        let Text::Hunks(hunks) = diff::text(was, now, 1) else {
            panic!("{was:?} {now:?}");
        };
        assert_eq!(hunks.to_bytes(), unified(&old, &new, 1).to_bytes());
    }
}

#[test]
fn a_diff_error_says_what_failed() {
    let content = ContentId::of(b"lost\n");
    let missing = DiffError::Missing {
        path: path("d/f"),
        content,
    };
    assert_eq!(
        missing.to_string(),
        format!("the repository is damaged: the contents {content} of `d/f` are missing")
    );
    let unknown = Error::Unknown(ChangesetId::from_hash(urd_types::Hash::from_bytes([7; 32])));
    assert_eq!(
        DiffError::from(unknown.clone()).to_string(),
        unknown.to_string()
    );
}

#[test]
fn the_contents_a_tree_names_are_read_whole_and_missing_ones_are_damage() {
    run(async {
        let repo = Repo::new().await;
        let bytes = b"some\ntext\n".to_vec();
        repo.engine.put_contents(vec![bytes.clone()]).await.unwrap();
        let read = diff::content(&*repo.engine, ContentId::of(&bytes)).await;
        assert_eq!(read.unwrap(), bytes);
        let lost = diff::content(&*repo.engine, ContentId::of(b"never put\n")).await;
        assert!(matches!(lost, Err(diff::ContentError::Missing)), "{lost:?}");
    });
}

#[test]
fn a_page_reads_a_file_and_a_page_up_to_their_limits_and_not_past_them() {
    run(async {
        let repo = Repo::new().await;
        let regular = |bytes: &[u8]| (bytes.to_vec(), FileKind::Regular);
        let old = Files::from([
            (path("a"), regular(b"a\n")),
            (path("b"), regular(b"bbbbb\n")),
            (path("c"), regular(b"c\n")),
            (path("d"), regular(b"d\n")),
            (path("e"), regular(b"e\n")),
        ]);
        let new = Files::from([
            // Its new side as large as a file may be.
            (path("a"), regular(b"aaaaa\n")),
            // Its old side as large as a file may be.
            (path("b"), regular(b"b\n")),
            // The bytes read reach the page's limit with it.
            (path("c"), regular(b"x\n")),
            // One byte larger than a file may be.
            (path("d"), regular(b"ddddddd\n")),
            // Past the page's bytes.
            (path("e"), regular(b"y\n")),
        ]);
        let a = make(&repo.engine, &[], &Files::new(), &old).await;
        let b = make(&repo.engine, &[a], &old, &new).await;
        let limits = Limits {
            files: 10,
            lines: 100,
            bytes: 20,
            file_lines: 100,
            file_bytes: 6,
        };
        let asked = Asked {
            old: Old::FirstParent,
            new: b,
            after: None,
            limit: 10,
            context: 3,
            limits,
        };
        let page = diff::page(&*repo.engine, &asked).await.unwrap();
        let omitted: Vec<_> = page
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.omitted, file.hunks.len()))
            .collect();
        assert_eq!(
            omitted,
            [
                ("a", None, 1),
                ("b", None, 1),
                ("c", None, 1),
                ("d", Some(Omitted::TooLarge), 0),
                ("e", Some(Omitted::PageBytes), 0),
            ]
        );
    });
}

#[test]
fn a_copy_recorded_against_another_parent_than_the_first_is_an_addition() {
    run(async {
        let repo = Repo::new().await;
        let text = b"some\ntext\n".to_vec();
        let base = Files::from([(path("src"), (text.clone(), FileKind::Regular))]);
        let a = make(&repo.engine, &[], &Files::new(), &base).await;
        let x = common::make_with(
            &repo.engine,
            &[a],
            vec![(path("side"), file(&text, FileKind::Regular, None))],
        )
        .await;
        // A merge that records `to` copied from `src` of its second parent.
        let merge = common::make_with(
            &repo.engine,
            &[a, x],
            vec![
                (path("side"), file(&text, FileKind::Regular, None)),
                (
                    path("to"),
                    file(&text, FileKind::Regular, Some((path("src"), x))),
                ),
            ],
        )
        .await;
        let asked = Asked {
            old: Old::FirstParent,
            new: merge,
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let page = diff::page(&*repo.engine, &asked).await.unwrap();
        let kinds: Vec<_> = page
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.kind, file.from_path.clone()))
            .collect();
        assert_eq!(
            kinds,
            [("side", Kind::Added, None), ("to", Kind::Added, None)]
        );
    });
}

#[test]
fn the_copies_of_a_sharded_list_are_read_as_far_as_the_last_file_of_the_page() {
    run(async {
        let repo = Repo::new().await;
        let same = b"same\n".to_vec();
        let base = Files::from([(path("src"), (same.clone(), FileKind::Regular))]);
        let root = make(&repo.engine, &[], &Files::new(), &base).await;
        // Two thousand files added, two of the first ten copied from `src`.
        let changes = (0..2000)
            .map(|n| {
                let copy = (n == 1 || n == 8).then(|| (path("src"), root));
                (
                    path(&format!("many/f{n:04}")),
                    file(&same, FileKind::Regular, copy),
                )
            })
            .collect();
        let child = common::make_with(&repo.engine, &[root], changes).await;
        let held = repo.engine.changesets(&[child]).await.unwrap();
        assert!(sharded(held[0].as_ref().unwrap()));
        // A repository that gives two changes a page, as a server may give fewer than asked.
        let counting = Counting::with_pages(&*repo.engine, 2);
        let asked = Asked {
            old: Old::FirstParent,
            new: child,
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let page = diff::page(&counting, &asked).await.unwrap();
        let copied: Vec<_> = page
            .files
            .iter()
            .filter(|file| file.kind == Kind::Copied)
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(page.files.len(), 10);
        assert!(page.more);
        assert_eq!(copied, ["many/f0001", "many/f0008"]);
        // From just before the first file, as far as the tenth: five pages of two.
        assert_eq!(counting.take().file_changes, 5);
    });
}

#[test]
fn a_file_in_a_region_the_caller_does_not_read_is_restricted_and_the_rest_is_shown() {
    use common::make_with;
    use urd_engine::Region;
    use urd_store::{Namespace, RegionId};

    run(async {
        let repo = Repo::new().await;
        let owner = &*repo.engine;
        let hr = RegionId::new("hr").unwrap();
        owner
            .set_region(&Region::new(hr.clone(), path("people")).reading(["ada"]))
            .await
            .unwrap();
        let ns = Namespace::Region(hr);
        let mut parent = None;
        let mut made = Vec::new();
        for version in ["one\n", "two\n"] {
            let open = format!("readme {version}").into_bytes();
            let secret = format!("wage {version}").into_bytes();
            owner.put_contents(vec![open.clone()]).await.unwrap();
            owner
                .put_contents_in(&ns, vec![secret.clone()])
                .await
                .unwrap();
            let changes = vec![
                (path("README"), file(&open, FileKind::Regular, None)),
                (
                    path("people/ada.txt"),
                    file(&secret, FileKind::Regular, None),
                ),
            ];
            let id = make_with(owner, parent.as_slice(), changes).await;
            made.push((open, secret));
            parent = Some(id);
        }
        let asked = Asked {
            old: Old::FirstParent,
            new: parent.unwrap(),
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let shown = |page: &diff::Page| -> Vec<(String, usize, Option<Omitted>)> {
            page.files
                .iter()
                .map(|file| (file.path.to_string(), file.hunks.len(), file.omitted))
                .collect()
        };

        // Each side read in the namespace of its path: a reader of the region sees all, as
        // does the command line's engine, which checks nothing.
        let ada = owner.clone().checked_for("ada");
        for api in [owner, &ada] {
            let page = diff::page(api, &asked).await.unwrap();
            assert_eq!(
                shown(&page),
                [
                    ("README".to_owned(), 1, None),
                    ("people/ada.txt".to_owned(), 1, None)
                ]
            );
        }
        // Through a door that passes the calls on, the region's contents are read in its
        // namespace all the same.
        let through = Counting::new(&ada);
        assert_eq!(
            shown(&diff::page(&through, &asked).await.unwrap()),
            [
                ("README".to_owned(), 1, None),
                ("people/ada.txt".to_owned(), 1, None)
            ]
        );

        // Anyone else: the public file's hunks, and the other named with its sides alone.
        let bob = owner.clone().checked_for("bob");
        let page = diff::page(&bob, &asked).await.unwrap();
        assert_eq!(
            shown(&page),
            [
                ("README".to_owned(), 1, None),
                ("people/ada.txt".to_owned(), 0, Some(Omitted::Restricted))
            ]
        );
        let restricted = &page.files[1];
        assert_eq!(restricted.kind, Kind::Modified);
        assert_eq!(
            restricted.after.map(|side| (side.content, side.size)),
            Some((ContentId::of(&made[1].1), made[1].1.len() as u64))
        );
        assert_eq!((restricted.added, restricted.removed), (0, 0));
    });
}

#[test]
fn a_page_marks_the_paths_conflicts_hold_and_skips_none() {
    use urd_store::ObjectBackendExt as _;
    use urd_types::conflict::{Conflict, Kind as Clash};
    use urd_types::object::Object as _;
    use urd_types::shard::Change;
    use urd_types::tree::{File, Leaf};
    run(async {
        let repo = Repo::new().await;
        let regular = |bytes: &[u8]| File {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind: FileKind::Regular,
        };
        let base: Files = [
            (path("f"), (b"1\n2\n3\n".to_vec(), FileKind::Regular)),
            (path("g"), (b"g\n".to_vec(), FileKind::Regular)),
        ]
        .into();
        let a = make(&repo.engine, &[], &BTreeMap::new(), &base).await;
        let (ours, theirs) = (b"1\nours\n3\n".to_vec(), b"1\ntheirs\n3\n".to_vec());
        let sides: Files = [
            (path("ours"), (ours.clone(), FileKind::Regular)),
            (path("theirs"), (theirs.clone(), FileKind::Regular)),
            (path("g"), (b"g2\n".to_vec(), FileKind::Regular)),
        ]
        .into();
        common::put(&repo.engine, &sides).await;
        let conflict = Conflict::new(
            Clash::BothChanged,
            Some(regular(b"1\n2\n3\n")),
            Some(regular(&ours)),
            Some(regular(&theirs)),
        );
        repo.objects.put_object(&conflict).await.unwrap();
        let held = FileChange::Conflict {
            conflict: conflict.id(),
        };
        let b = common::make_with(
            &repo.engine,
            &[a],
            vec![
                (path("f"), held),
                (path("g"), file(b"g2\n", FileKind::Regular, None)),
            ],
        )
        .await;
        let asked = Asked {
            old: Old::FirstParent,
            new: b,
            after: None,
            limit: 10,
            context: 3,
            limits: diff::LIMITS,
        };
        let page = diff::page(&*repo.engine, &asked).await.unwrap();
        // The file a conflict took the place of is named removed, the conflict beside it.
        let files: Vec<_> = page
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.kind))
            .collect();
        assert_eq!(files, [("f", Kind::Removed), ("g", Kind::Modified)]);
        assert_eq!(
            page.conflicted,
            [(
                path("f"),
                Change::Changed {
                    before: Leaf::File(regular(b"1\n2\n3\n")),
                    after: Leaf::Conflict(conflict.id()),
                }
            )]
        );
    });
}
