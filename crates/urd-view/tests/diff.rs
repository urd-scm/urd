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

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use common::{Files, Repo, file, make, path, run};
use proptest::prelude::*;
use urd_engine::RepoApi;
use urd_text::{Lines, is_text, unified};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::path::RepoPath;
use urd_view::diff::{self, Asked, Kind, Limits, LineKind, Old, Omitted};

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
        // Against another changeset than the first parent, no copy is known.
        repo.engine
            .put_contents(vec![b"new\n".to_vec()])
            .await
            .unwrap();
        let c = common::make_with(
            &repo.engine,
            &[b],
            vec![(path("new"), file(b"new\n", FileKind::Regular, None))],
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
