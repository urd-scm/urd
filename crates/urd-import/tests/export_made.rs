//! Changesets made in Urd, with nothing of git in their `extra`: exported, imported by git,
//! then imported back into Urd. They come back the same, but for what git can't hold:
//!
//! - the milliseconds of a time (git keeps seconds);
//! - a committer whose line is the author's (Urd keeps none then);
//! - a change id, a provenance, a signature, the source of a copy, `extra`;
//! - in a name or an email, the bytes `<`, `>`, a line feed and a NUL, which no line of
//!   git can hold: they are left out.
//!
//! And the stream of a small history is checked byte for byte.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

mod exports;
mod imports;
mod support;

use std::collections::BTreeMap;

use urd_engine::{Annotation, RefName, RefRules, RepoApi, SourceId, Tag, Tagger};
use urd_import::config::Config;
use urd_import::export::{Export, ExportError, export};
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, FileKind, Person, Provenance, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;

use exports::{check_law, fast_import, import_into, stream_of};
use imports::{memory_api, source};
use support::{Rng, Scratch};

/// The files of a tree: path, kind, content.
type Files = BTreeMap<String, (FileKind, ContentId)>;

/// Names, beyond ASCII and with spaces.
const NAMES: [&str; 7] = ["a", "b", "c d", "été", "x", "y", "日本"];

/// The encoded changeset and its id.
fn encoded(changeset: &Changeset) -> (Vec<u8>, ChangesetId) {
    let bytes = changeset.to_bytes();
    (
        bytes.clone(),
        ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
    )
}

/// The file changes from `old` to `new`, as a changeset says them: writing a path removes
/// what was below it.
fn diff(
    old: &Files,
    new: &Files,
    contents: &BTreeMap<ContentId, u64>,
    copy: Option<&(RepoPath, ChangesetId)>,
) -> BTreeMap<RepoPath, FileChange> {
    let mut changes = BTreeMap::new();
    for (path, &(kind, content)) in new {
        if old.get(path) != Some(&(kind, content)) {
            changes.insert(
                RepoPath::new(path.as_str()).unwrap(),
                FileChange::Change {
                    content,
                    size: contents[&content],
                    kind,
                    copy_from: copy.cloned(),
                },
            );
        }
    }
    for path in old.keys() {
        if new.contains_key(path) {
            continue;
        }
        let written_above = new
            .keys()
            .any(|above| path.starts_with(&format!("{above}/")));
        if !written_above {
            changes.insert(RepoPath::new(path.as_str()).unwrap(), FileChange::Delete);
        }
    }
    changes
}

/// Puts `path` in `files` as a file, removing what was above and below it.
fn put(files: &mut Files, path: &str, file: (FileKind, ContentId)) {
    let mut at = 0;
    while let Some(slash) = path[at..].find('/') {
        files.remove(&path[..at + slash]);
        at += slash + 1;
    }
    let below = format!("{path}/");
    files.retain(|p, _| !p.starts_with(&below));
    files.insert(path.to_owned(), file);
}

/// A person, now and then with bytes git can't hold.
fn person(rng: &mut Rng) -> Person {
    match rng.below(6) {
        0 => Person {
            name: "Odd <Name>".to_owned(),
            email: "odd\n@example.com".to_owned(),
        },
        1 => Person {
            name: "Ève Été".to_owned(),
            email: "eve@example.com".to_owned(),
        },
        _ => Person {
            name: "A U Thor".to_owned(),
            email: "a@example.com".to_owned(),
        },
    }
}

/// A time with milliseconds, and a zone of up to 14 hours either way; now and then of up
/// to 20, which git takes only in a stream that says its dates are `raw-permissive`.
fn time(rng: &mut Rng) -> Timestamp {
    Timestamp {
        millis: 1_000_000_000_000 + i64::try_from(rng.below(1 << 40)).unwrap(),
        offset_minutes: if rng.percent(5) {
            i16::try_from(rng.below(40 * 60 + 1)).unwrap() - 20 * 60
        } else {
            i16::try_from(rng.below(28 * 60 + 1)).unwrap() - 14 * 60
        },
    }
}

/// A history made in Urd, drawn from `seed`, put in `api`; with the ref `main` at its last
/// changeset, an annotated tag and a lightweight one. Gives the changesets, in order.
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn made_in_urd<A: RepoApi>(api: &A, seed: u64) -> Vec<(ChangesetId, Changeset)> {
    let mut rng = Rng::new(seed);
    let bytes: Vec<Vec<u8>> = (0..6)
        .map(|i| {
            let mut bytes = format!("content {i} of {seed}\n").into_bytes();
            let len = rng.below(100);
            bytes.extend(rng.bytes(len));
            bytes
        })
        .collect();
    let ids = api.put_contents(bytes.clone()).await.unwrap();
    let contents: BTreeMap<ContentId, u64> = ids
        .iter()
        .zip(&bytes)
        .map(|(&id, bytes)| (id, bytes.len() as u64))
        .collect();
    let mut made: Vec<(ChangesetId, Changeset, Files)> = Vec::new();
    for i in 0..25 {
        let mut parents = Vec::new();
        if !made.is_empty() && !rng.percent(5) {
            parents.push(made[made.len() - 1 - rng.below(made.len().min(3))].0);
            if rng.percent(25) {
                let other = made[rng.below(made.len())].0;
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let old = parents
            .first()
            .and_then(|first| made.iter().find(|(id, _, _)| id == first))
            .map_or_else(Files::new, |(_, _, files)| files.clone());
        let mut files = old.clone();
        for _ in 0..=rng.below(3) {
            let depth = 1 + rng.below(3);
            let path = (0..depth)
                .map(|_| rng.pick(&NAMES))
                .collect::<Vec<_>>()
                .join("/");
            if rng.percent(20) && !files.is_empty() {
                let paths: Vec<String> = files.keys().cloned().collect();
                files.remove(&paths[rng.below(paths.len())]);
            } else {
                let kind = match rng.below(6) {
                    0 => FileKind::Executable,
                    1 => FileKind::Symlink,
                    _ => FileKind::Regular,
                };
                put(&mut files, &path, (kind, rng.pick(&ids)));
            }
        }
        let copy = match (parents.first(), old.keys().next()) {
            (Some(&first), Some(path)) if rng.percent(20) => {
                Some((RepoPath::new(path.as_str()).unwrap(), first))
            }
            _ => None,
        };
        let author = person(&mut rng);
        let author_time = time(&mut rng);
        let mut changeset = Changeset::new(author.clone(), author_time);
        match rng.below(3) {
            0 => {}
            1 => {
                changeset.committer = Some(author);
                changeset.commit_time = Some(author_time);
            }
            _ => {
                changeset.committer = Some(person(&mut rng));
                changeset.commit_time = Some(time(&mut rng));
            }
        }
        changeset.message = match rng.below(4) {
            0 => String::new(),
            1 => format!("changeset {i}"),
            _ => format!("changeset {i}\n\nwith a body, été\n"),
        };
        if rng.percent(30) {
            changeset.change_id = Some(ChangeId::from_bytes([u8::try_from(i).unwrap(); 16]));
        }
        if rng.percent(20) {
            changeset.provenance = Some(Provenance {
                agent: "an-agent/1".to_owned(),
                model: None,
                session: None,
                on_behalf_of: None,
                transcript: None,
                extra: BTreeMap::new(),
            });
        }
        if rng.percent(20) {
            changeset
                .extra
                .insert("test.note".to_owned(), b"kept in Urd only".to_vec());
        }
        changeset.parents.clone_from(&parents);
        changeset.file_changes = FileChanges::Inline(diff(&old, &files, &contents, copy.as_ref()));
        let (bytes, id) = encoded(&changeset);
        let put = api.put_changesets(vec![bytes]).await.unwrap();
        assert_eq!(put, vec![id]);
        made.push((id, changeset, files));
    }
    let last = made.last().unwrap().0;
    api.make_ref(&RefName::new("main").unwrap(), last, RefRules::default())
        .await
        .unwrap();
    let tagged = made[rng.below(made.len())].0;
    api.make_tag(
        &RefName::new("v1").unwrap(),
        Tag {
            changeset: tagged,
            annotation: Some(Annotation {
                tagger: Some(Tagger {
                    person: Person {
                        name: "T Agger".to_owned(),
                        email: "t@example.com".to_owned(),
                    },
                    time: time(&mut rng),
                }),
                message: "a tag made in Urd\n".to_owned(),
                extra: BTreeMap::new(),
            }),
        },
    )
    .await
    .unwrap();
    api.make_tag(
        &RefName::new("light").unwrap(),
        Tag {
            changeset: made[rng.below(made.len())].0,
            annotation: None,
        },
    )
    .await
    .unwrap();
    made.into_iter()
        .map(|(id, changeset, _)| (id, changeset))
        .collect()
}

/// A person as git holds it: without `<`, `>`, a line feed or a NUL.
fn held(person: &Person) -> Person {
    let clean = |text: &str| text.replace(['<', '>', '\n', '\0'], "");
    Person {
        name: clean(&person.name),
        email: clean(&person.email),
    }
}

/// A time as git holds it: in seconds.
fn seconds(time: Timestamp) -> Timestamp {
    Timestamp {
        millis: time.millis.div_euclid(1000) * 1000,
        offset_minutes: time.offset_minutes,
    }
}

/// The file changes, without the sources of copies.
fn without_copies(changes: &FileChanges) -> BTreeMap<RepoPath, FileChange> {
    let FileChanges::Inline(changes) = changes else {
        panic!("sharded changes")
    };
    changes
        .iter()
        .map(|(path, change)| {
            let change = match change {
                FileChange::Change {
                    content,
                    size,
                    kind,
                    ..
                } => FileChange::Change {
                    content: *content,
                    size: *size,
                    kind: *kind,
                    copy_from: None,
                },
                FileChange::Delete => FileChange::Delete,
            };
            (path.clone(), change)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changesets_made_in_urd_come_back_but_for_what_git_cant_hold() {
    let mut permissive = 0;
    for seed in 0..6 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let api = memory_api().await;
        let made = made_in_urd(&api, seed).await;
        let export = Export::everything(&api).await.unwrap();
        let (stream, report, each) = stream_of(&api, &export).await;
        // Every changeset the ref and the tags reach, and only those.
        assert_eq!(report.commits.made, report.commits.exported);
        permissive += usize::from(report.date_format == urd_git::stream::DateFormat::RawPermissive);
        let made: Vec<(ChangesetId, Changeset)> = made
            .into_iter()
            .filter(|(id, _)| each.iter().any(|commit| commit.changeset == *id))
            .collect();
        assert_eq!(made.len(), each.len());
        let target = scratch.path("target.git");
        fast_import(&scratch, &target, &stream);
        check_law(&scratch, &target, &report, &each);

        // Imported back.
        let back = memory_api().await;
        import_into(&back, &target, Config::default()).await;
        let ids: BTreeMap<ChangesetId, SourceId> = each
            .iter()
            .map(|commit| {
                (
                    commit.changeset,
                    SourceId::new(commit.id.as_bytes().to_vec()).unwrap(),
                )
            })
            .collect();
        let mut same = BTreeMap::new();
        for (id, _) in &made {
            let mapped = back
                .mapped_ids(&source(), &[ids[id].clone()])
                .await
                .unwrap()[0]
                .unwrap();
            same.insert(*id, mapped);
        }
        for (id, original) in &made {
            let again = back.changesets(&[same[id]]).await.unwrap()[0]
                .clone()
                .unwrap();
            let parents: Vec<ChangesetId> = original.parents.iter().map(|p| same[p]).collect();
            assert_eq!(again.parents, parents);
            assert_eq!(again.author, held(&original.author));
            assert_eq!(again.author_time, seconds(original.author_time));
            let committer = original
                .committer
                .as_ref()
                .map(|committer| (held(committer), seconds(original.commit_time.unwrap())));
            let author = (held(&original.author), seconds(original.author_time));
            let expected = committer.filter(|committer| *committer != author);
            assert_eq!(
                again.committer.clone().zip(again.commit_time),
                expected,
                "the committer of {id}"
            );
            assert_eq!(again.message, original.message);
            assert_eq!(
                without_copies(&again.file_changes),
                without_copies(&original.file_changes),
                "the file changes of {id}"
            );
            assert_eq!(
                back.root_tree(same[id]).await.unwrap(),
                api.root_tree(*id).await.unwrap()
            );
            assert_eq!(again.change_id, None);
            assert_eq!(again.provenance, None);
            assert_eq!(again.signature, None);
            assert_eq!(
                again.extra.keys().collect::<Vec<_>>(),
                vec![urd_import::convert::SHA1]
            );
        }
    }
    assert!(permissive > 0, "no zone needed raw-permissive");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn the_stream_of_a_small_history_byte_for_byte() {
    let api = memory_api().await;
    let ids = api
        .put_contents(vec![b"hello\n".to_vec(), b"x".to_vec()])
        .await
        .unwrap();
    let ada = Person {
        name: "Ada".to_owned(),
        email: "ada@example.com".to_owned(),
    };
    let mut first = Changeset::new(
        ada.clone(),
        Timestamp {
            millis: 1_700_000_000_999,
            offset_minutes: 90,
        },
    );
    first.message = "first\n".to_owned();
    first.file_changes = FileChanges::Inline(
        [
            (
                RepoPath::new("a b/f").unwrap(),
                FileChange::Change {
                    content: ids[0],
                    size: 6,
                    kind: FileKind::Regular,
                    copy_from: None,
                },
            ),
            (
                RepoPath::new("run").unwrap(),
                FileChange::Change {
                    content: ids[0],
                    size: 6,
                    kind: FileKind::Executable,
                    copy_from: None,
                },
            ),
        ]
        .into(),
    );
    let (bytes, first_id) = encoded(&first);
    let mut second = Changeset::new(
        ada.clone(),
        Timestamp {
            millis: -1_500,
            offset_minutes: -300,
        },
    );
    second.committer = Some(Person {
        name: "Bob".to_owned(),
        email: "bob@example.com".to_owned(),
    });
    second.commit_time = Some(Timestamp {
        millis: 0,
        offset_minutes: 0,
    });
    second.message = "second".to_owned();
    second.parents = vec![first_id];
    second.file_changes = FileChanges::Inline(
        [
            (RepoPath::new("a b/f").unwrap(), FileChange::Delete),
            (
                RepoPath::new("link").unwrap(),
                FileChange::Change {
                    content: ids[1],
                    size: 1,
                    kind: FileKind::Symlink,
                    copy_from: None,
                },
            ),
        ]
        .into(),
    );
    let (bytes2, second_id) = encoded(&second);
    api.put_changesets(vec![bytes, bytes2]).await.unwrap();
    api.make_ref(
        &RefName::new("main").unwrap(),
        second_id,
        RefRules::default(),
    )
    .await
    .unwrap();
    api.make_tag(
        &RefName::new("v1").unwrap(),
        Tag {
            changeset: first_id,
            annotation: Some(Annotation {
                tagger: None,
                message: "one\n".to_owned(),
                extra: BTreeMap::new(),
            }),
        },
    )
    .await
    .unwrap();
    let export = Export::new()
        .with_ref_as(
            RefName::new("main").unwrap(),
            urd_git::stream::RefName::new("master").unwrap(),
        )
        .with_tag(RefName::new("v1").unwrap());
    let (_, stream) = export_bytes(&api, &export).await;
    // Each data is followed by the line feed that is not part of it; the second use of a
    // content names it by its git id.
    let expected = [
        "feature done",
        "reset refs/heads/master",
        "commit refs/heads/master",
        "mark :1",
        "author Ada <ada@example.com> 1700000000 +0130",
        "committer Ada <ada@example.com> 1700000000 +0130",
        "data 6",
        "first",
        "",
        "M 100644 inline \"a b/f\"",
        "data 6",
        "hello",
        "",
        "M 100755 ce013625030ba8dba906f756967f9e9ca394464a run",
        "commit refs/heads/master",
        "mark :2",
        "author Ada <ada@example.com> -2 -0500",
        "committer Bob <bob@example.com> 0 +0000",
        "data 6",
        "second",
        "from :1",
        "D \"a b/f\"",
        "M 120000 inline link",
        "data 1",
        "x",
        "reset refs/heads/master",
        "from :2",
        "tag v1",
        "from :1",
        "data 4",
        "one",
        "",
        "done",
        "",
    ]
    .join("\n");
    assert_eq!(String::from_utf8(stream).unwrap(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tagger_made_in_urd_is_written_in_whole_seconds_with_the_sign_of_its_zone() {
    // A tag's tagger is written from its fields: its time in the second that holds it,
    // before 1970 too, and a zone of 0 as `+0000`, as git writes UTC.
    let api = memory_api().await;
    let ada = Person {
        name: "Ada".to_owned(),
        email: "ada@example.com".to_owned(),
    };
    let mut first = Changeset::new(
        ada.clone(),
        Timestamp {
            millis: 1_000,
            offset_minutes: 0,
        },
    );
    first.message = "first\n".to_owned();
    let (bytes, first_id) = encoded(&first);
    api.put_changesets(vec![bytes]).await.unwrap();
    api.make_ref(
        &RefName::new("main").unwrap(),
        first_id,
        RefRules::default(),
    )
    .await
    .unwrap();
    for (name, millis, offset_minutes) in [("utc", -1_500, 0), ("west", 1_999, -90)] {
        api.make_tag(
            &RefName::new(name).unwrap(),
            Tag {
                changeset: first_id,
                annotation: Some(Annotation {
                    tagger: Some(Tagger {
                        person: ada.clone(),
                        time: Timestamp {
                            millis,
                            offset_minutes,
                        },
                    }),
                    message: format!("{name}\n"),
                    extra: BTreeMap::new(),
                }),
            },
        )
        .await
        .unwrap();
    }
    let export = Export::new()
        .with_ref(RefName::new("main").unwrap())
        .with_tag(RefName::new("utc").unwrap())
        .with_tag(RefName::new("west").unwrap());
    let (_, stream) = export_bytes(&api, &export).await;
    let stream = String::from_utf8(stream).unwrap();
    let taggers: Vec<&str> = stream
        .lines()
        .filter(|line| line.starts_with("tagger "))
        .collect();
    assert_eq!(
        taggers,
        [
            "tagger Ada <ada@example.com> -2 +0000",
            "tagger Ada <ada@example.com> 1 -0130",
        ]
    );
}

/// The report and the stream of `export_` of `api`.
async fn export_bytes<A: RepoApi>(
    api: &A,
    export_: &Export,
) -> (urd_import::export::Report, Vec<u8>) {
    export(api, export_, Vec::new(), |_| {}).await.unwrap()
}

/// A changeset of `parents` writing the file `path` with `content`, of `size` bytes, at
/// `seconds`: put in `api`.
async fn put_one<A: RepoApi>(
    api: &A,
    parents: &[ChangesetId],
    path: &str,
    content: ContentId,
    size: u64,
    seconds: i64,
) -> ChangesetId {
    let mut changeset = Changeset::new(
        Person {
            name: "A".to_owned(),
            email: "a@example.com".to_owned(),
        },
        Timestamp {
            millis: seconds * 1000,
            offset_minutes: 0,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.message = format!("{path}\n");
    changeset.file_changes = FileChanges::Inline(
        [(
            RepoPath::new(path).unwrap(),
            FileChange::Change {
                content,
                size,
                kind: FileKind::Regular,
                copy_from: None,
            },
        )]
        .into(),
    );
    let (bytes, id) = encoded(&changeset);
    api.put_changesets(vec![bytes]).await.unwrap();
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::many_single_char_names,
    reason = "the changesets of a drawing, by letter"
)]
async fn tags_no_ref_reaches_are_written_after_what_the_refs_reach() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let api = memory_api().await;
    let content = api.put_contents(vec![b"x\n".to_vec()]).await.unwrap()[0];
    // main: a, b, c. A side line from a, d then e, tagged; a root of its own, f, tagged;
    // and g, a merge of e and b, tagged.
    let a = put_one(&api, &[], "a", content, 2, 1).await;
    let b = put_one(&api, &[a], "b", content, 2, 2).await;
    let c = put_one(&api, &[b], "c", content, 2, 3).await;
    let d = put_one(&api, &[a], "d", content, 2, 4).await;
    let e = put_one(&api, &[d], "e", content, 2, 5).await;
    let f = put_one(&api, &[], "f", content, 2, 6).await;
    let g = put_one(&api, &[e, b], "g", content, 2, 7).await;
    api.make_ref(&RefName::new("main").unwrap(), c, RefRules::default())
        .await
        .unwrap();
    for (name, changeset) in [("side", e), ("alone", f), ("merged", g), ("on-main", b)] {
        api.make_tag(
            &RefName::new(name).unwrap(),
            Tag {
                changeset,
                annotation: None,
            },
        )
        .await
        .unwrap();
    }
    let export_ = Export::everything(&api).await.unwrap();
    let (stream, report, each) = stream_of(&api, &export_).await;
    assert_eq!(each.len(), 7);
    let target = scratch.path("target.git");
    fast_import(&scratch, &target, &stream);
    check_law(&scratch, &target, &report, &each);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_can_t_be_exported_is_refused_before_anything_is_written() {
    let api = memory_api().await;
    let content = api.put_contents(vec![b"x\n".to_vec()]).await.unwrap()[0];
    let first = put_one(&api, &[], "a", content, 2, 1).await;
    let second = put_one(&api, &[first], "b", content, 2, 2).await;
    for (name, at) in [("main", second), ("old", first), ("other", first)] {
        api.make_ref(&RefName::new(name).unwrap(), at, RefRules::default())
            .await
            .unwrap();
    }
    let refused = |export_: Export| {
        let api = &api;
        async move {
            let mut out = Vec::new();
            let error = export(api, &export_, &mut out, |_| {}).await.err();
            assert!(out.is_empty(), "nothing is written: {error:?}");
            error
        }
    };
    let name = |text: &str| RefName::new(text).unwrap();
    let branch = |text: &str| urd_git::stream::RefName::new(text).unwrap();
    // A ref or a tag that is not there.
    let error = refused(Export::new().with_ref(name("nowhere"))).await;
    assert!(matches!(error, Some(ExportError::NoRef(_))), "{error:?}");
    let error = refused(Export::new().with_tag(name("nowhere"))).await;
    assert!(matches!(error, Some(ExportError::NoTag(_))), "{error:?}");
    // Two refs as one branch, and a branch that is a directory of another.
    let error = refused(
        Export::new()
            .with_ref(name("main"))
            .with_ref_as(name("old"), branch("main")),
    )
    .await;
    assert!(
        matches!(error, Some(ExportError::Branches { .. })),
        "{error:?}"
    );
    let error = refused(
        Export::new()
            .with_ref(name("main"))
            // A branch between the two in the order of names hides nothing.
            .with_ref_as(name("old"), branch("main-x"))
            .with_ref_as(name("other"), branch("main/old")),
    )
    .await;
    assert!(
        matches!(error, Some(ExportError::Branches { .. })),
        "{error:?}"
    );
    // A parent the target has, below a changeset given at an id that is not the one it
    // had (it had none: made in Urd), whose own id is not given.
    let third = put_one(&api, &[first], "c", content, 2, 3).await;
    api.make_ref(&name("side"), third, RefRules::default())
        .await
        .unwrap();
    let error = refused(
        Export::new()
            .with_ref(name("side"))
            .with_has(second, urd_git::oid::Oid::from_sha1([4; 20])),
    )
    .await;
    assert!(
        matches!(error, Some(ExportError::Unknown { changeset, parent }) if changeset == third && parent == first),
        "{error:?}"
    );
}
