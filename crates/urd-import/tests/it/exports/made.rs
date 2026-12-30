//! A history made in Urd, with nothing of git in its `extra`, drawn from a seed: what the
//! tests of the export of changesets made in Urd share.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]

use std::collections::BTreeMap;

use urd_engine::{Annotation, RefName, RefRules, RepoApi, Tag, Tagger};
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, FileKind, Person, Provenance, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;

use crate::support::Rng;

/// The files of a tree: path, kind, content.
pub type Files = BTreeMap<String, (FileKind, ContentId)>;

/// Names, beyond ASCII and with spaces.
pub const NAMES: [&str; 7] = ["a", "b", "c d", "été", "x", "y", "日本"];

/// The encoded changeset and its id.
pub fn encoded(changeset: &Changeset) -> (Vec<u8>, ChangesetId) {
    let bytes = changeset.to_bytes();
    (
        bytes.clone(),
        ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)),
    )
}

/// The file changes from `old` to `new`, as a changeset says them: writing a path removes
/// what was below it.
pub fn diff(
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
pub fn put(files: &mut Files, path: &str, file: (FileKind, ContentId)) {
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
pub fn person(rng: &mut Rng) -> Person {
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
pub fn time(rng: &mut Rng) -> Timestamp {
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
pub async fn made_in_urd<A: RepoApi>(api: &A, seed: u64) -> Vec<(ChangesetId, Changeset)> {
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
