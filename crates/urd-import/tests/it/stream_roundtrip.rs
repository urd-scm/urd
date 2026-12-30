//! Our own round trip: a history made in Urd, written by the export and read back by the
//! import of a stream into an empty repository.
//!
//! - Where every field of a changeset is one the stream carries (times in whole seconds,
//!   people whose lines read back as they are, no change id, provenance, signature, source
//!   of a copy or `extra`), the same changeset comes back, at the same id; and so do the
//!   refs and the tags.
//! - Otherwise the trees, the messages, the people as the stream carries them, the parents,
//!   the refs and the tags come back. What the stream can't carry is listed in
//!   [`carried`].

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::streams;
use crate::support;

use std::collections::BTreeMap;

use urd_engine::{Annotation, RefName, RefRules, RepoApi, Tag, Tagger};
use urd_import::export::{Export, export};
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, FileKind, Person, Provenance, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::Object as _;
use urd_types::path::RepoPath;

use imports::{MemoryApi, memory_api};
use streams::imported;
use support::Rng;

/// The files of a tree: path, kind, content.
type Files = BTreeMap<String, (FileKind, ContentId)>;

/// Names, beyond ASCII and with spaces.
const NAMES: [&str; 7] = ["a", "b", "c d", "été", "x", "y", "日本"];

/// What a history drawn here may hold besides what the stream carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fields {
    /// Only what the stream carries: the history comes back at the same ids.
    Carried,
    /// Anything a changeset may hold.
    Any,
}

/// The file changes from `old` to `new`, as a changeset says them: writing a path removes
/// what was below it.
fn diff(
    old: &Files,
    new: &Files,
    sizes: &BTreeMap<ContentId, u64>,
    copy: Option<&(RepoPath, ChangesetId)>,
) -> BTreeMap<RepoPath, FileChange> {
    let mut changes = BTreeMap::new();
    for (path, &(kind, content)) in new {
        if old.get(path) != Some(&(kind, content)) {
            changes.insert(
                RepoPath::new(path.as_str()).unwrap(),
                FileChange::Change {
                    content,
                    size: sizes[&content],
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

/// A person; with `Any`, now and then with bytes no line holds, or a name that ends with a
/// space, which a line can't give back.
fn person(rng: &mut Rng, fields: Fields) -> Person {
    let odd = fields == Fields::Any && rng.percent(25);
    match rng.below(4) {
        0 if odd => Person {
            name: "Odd <Name>".to_owned(),
            email: "odd\n@example.com".to_owned(),
        },
        1 if odd => Person {
            name: "Trailing ".to_owned(),
            email: "t@example.com".to_owned(),
        },
        0 | 1 => Person {
            name: String::new(),
            email: "no-name@example.com".to_owned(),
        },
        2 => Person {
            name: "Ève Été".to_owned(),
            email: "eve@example.com".to_owned(),
        },
        _ => Person {
            name: "A U Thor".to_owned(),
            email: "a@example.com".to_owned(),
        },
    }
}

/// A time in whole seconds, or with milliseconds with `Any`; before 1970 now and then; a
/// zone of up to 20 hours either way.
fn time(rng: &mut Rng, fields: Fields) -> Timestamp {
    let seconds = i64::try_from(rng.below(1 << 31)).unwrap() - (1 << 28);
    let millis = if fields == Fields::Any && rng.percent(50) {
        i64::try_from(rng.below(1000)).unwrap()
    } else {
        0
    };
    Timestamp {
        millis: seconds * 1000 + millis,
        offset_minutes: i16::try_from(rng.below(40 * 60 + 1)).unwrap() - 20 * 60,
    }
}

/// A history drawn from `seed` and put in `api`, with refs and tags. Gives every changeset.
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn made_in_urd<A: RepoApi>(api: &A, seed: u64, fields: Fields) -> Vec<ChangesetId> {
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
    let sizes: BTreeMap<ContentId, u64> = ids
        .iter()
        .zip(&bytes)
        .map(|(&id, bytes)| (id, bytes.len() as u64))
        .collect();
    let mut made: Vec<(ChangesetId, Files)> = Vec::new();
    for i in 0..30 {
        let mut parents = Vec::new();
        if !made.is_empty() && !rng.percent(6) {
            parents.push(made[made.len() - 1 - rng.below(made.len().min(3))].0);
            for _ in 0..if rng.percent(25) { 1 + rng.below(2) } else { 0 } {
                let other = made[rng.below(made.len())].0;
                if !parents.contains(&other) {
                    parents.push(other);
                }
            }
        }
        let old = parents
            .first()
            .and_then(|first| made.iter().find(|(id, _)| id == first))
            .map_or_else(Files::new, |(_, files)| files.clone());
        let mut files = old.clone();
        if rng.percent(5) {
            // Many files at once: the changes are sharded.
            for f in 0..1200 {
                put(
                    &mut files,
                    &format!("many/f{f:04}"),
                    (FileKind::Regular, rng.pick(&ids)),
                );
            }
        }
        for _ in 0..rng.below(4) {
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
            (Some(&first), Some(path)) if fields == Fields::Any && rng.percent(20) => {
                Some((RepoPath::new(path.as_str()).unwrap(), first))
            }
            _ => None,
        };
        let author = person(&mut rng, fields);
        let author_time = time(&mut rng, fields);
        let mut changeset = Changeset::new(author.clone(), author_time);
        match rng.below(3) {
            0 => {}
            // The author again: a line the stream can't tell from no committer.
            1 if fields == Fields::Any => {
                changeset.committer = Some(author);
                changeset.commit_time = Some(author_time);
            }
            _ => {
                let committer = person(&mut rng, fields);
                let commit_time = time(&mut rng, fields);
                if committer != author || commit_time != author_time {
                    changeset.committer = Some(committer);
                    changeset.commit_time = Some(commit_time);
                }
            }
        }
        changeset.message = match rng.below(4) {
            0 => String::new(),
            1 => format!("changeset {i}"),
            _ => format!("changeset {i}\n\nwith a body, été\n"),
        };
        if fields == Fields::Any {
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
        }
        changeset.parents.clone_from(&parents);
        let changes = diff(&old, &files, &sizes, copy.as_ref());
        let mut nodes = Vec::new();
        let built = FileChanges::build(&parents, &changes, |node| nodes.push(node.bytes)).unwrap();
        if !nodes.is_empty() {
            api.put_change_lists(nodes).await.unwrap();
        }
        changeset.file_changes = built.file_changes;
        let bytes = changeset.to_bytes();
        let id = ChangesetId::of(&bytes);
        assert_eq!(api.put_changesets(vec![bytes]).await.unwrap(), vec![id]);
        made.push((id, files));
    }
    let pick = |rng: &mut Rng| made[rng.below(made.len())].0;
    let last = made.last().unwrap().0;
    api.make_ref(&RefName::new("main").unwrap(), last, RefRules::default())
        .await
        .unwrap();
    let topic = pick(&mut rng);
    api.make_ref(
        &RefName::new("topic/x").unwrap(),
        topic,
        RefRules::default(),
    )
    .await
    .unwrap();
    let tagger = if rng.percent(80) {
        Some(Tagger {
            person: person(&mut rng, fields),
            time: time(&mut rng, fields),
        })
    } else {
        None
    };
    let annotated = pick(&mut rng);
    api.make_tag(
        &RefName::new("v1").unwrap(),
        Tag {
            changeset: annotated,
            annotation: Some(Annotation {
                tagger,
                message: "a tag made in Urd\n".to_owned(),
                extra: BTreeMap::new(),
            }),
        },
    )
    .await
    .unwrap();
    let light = pick(&mut rng);
    api.make_tag(
        &RefName::new("light").unwrap(),
        Tag {
            changeset: light,
            annotation: None,
        },
    )
    .await
    .unwrap();
    made.into_iter().map(|(id, _)| id).collect()
}

/// The stream of every ref and tag of `api`.
async fn stream_of(api: &MemoryApi) -> Vec<u8> {
    let everything = Export::everything(api).await.unwrap();
    let (_, stream) = export(api, &everything, Vec::new(), |_| {})
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    stream
}

/// Every ref of `api`, with its changeset.
async fn refs_of<A: RepoApi>(api: &A) -> Vec<(String, ChangesetId)> {
    let page = api.refs(None, 1000).await.unwrap();
    page.refs
        .into_iter()
        .map(|(name, reference)| (name.as_str().to_owned(), reference.head))
        .collect()
}

/// Every tag of `api`.
async fn tags_of<A: RepoApi>(api: &A) -> Vec<(String, Tag)> {
    let page = api.tags(None, 1000).await.unwrap();
    page.tags
        .into_iter()
        .map(|(name, tag)| (name.as_str().to_owned(), tag))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_of_fields_the_stream_carries_comes_back_at_the_same_ids() {
    let mut compared = 0;
    for seed in 0..12 {
        let api = memory_api().await;
        let made = made_in_urd(&api, seed, Fields::Carried).await;
        let stream = stream_of(&api).await;
        let back = memory_api().await;
        imported(&back, &stream).await;
        assert_eq!(
            refs_of(&back).await,
            refs_of(&api).await,
            "seed {seed}: refs"
        );
        assert_eq!(
            tags_of(&back).await,
            tags_of(&api).await,
            "seed {seed}: tags"
        );
        // Every changeset the refs and tags reach is there, at its id, as it was.
        let reached: Vec<ChangesetId> = {
            let mut heads: Vec<ChangesetId> =
                refs_of(&api).await.into_iter().map(|(_, id)| id).collect();
            heads.extend(
                tags_of(&api)
                    .await
                    .into_iter()
                    .map(|(_, tag)| tag.changeset),
            );
            let page = api.history(&heads, &[], 1000).await.unwrap();
            assert!(page.rest.is_none());
            page.changesets.into_iter().map(|(id, _)| id).collect()
        };
        compared += reached.len();
        for id in &reached {
            assert!(made.contains(id));
            let here = api.changesets(&[*id]).await.unwrap()[0].clone();
            let there = back.changesets(&[*id]).await.unwrap()[0].clone();
            assert_eq!(there, here, "seed {seed}: the changeset {id}");
        }
        // And the stream of what came back is the stream that went.
        assert_eq!(
            stream_of(&back).await,
            stream,
            "seed {seed}: the stream again"
        );
    }
    assert!(compared > 150, "{compared} changesets compared");
}

/// What the stream carries of `person`: a line holds no `<`, `>`, line feed or NUL, and its
/// name loses the white space it ends with.
fn carried_person(person: &Person) -> Person {
    let clean = |text: &str| text.replace(['<', '>', '\n', '\0'], "");
    Person {
        name: clean(&person.name).trim_end().to_owned(),
        email: clean(&person.email),
    }
}

/// A time as the stream carries it: in seconds.
fn carried_time(time: Timestamp) -> Timestamp {
    Timestamp {
        millis: time.millis.div_euclid(1000) * 1000,
        offset_minutes: time.offset_minutes,
    }
}

/// What the stream carries of a changeset made in Urd: its parents (as the ids of the other
/// side give them), its people and times as above, a committer only if it is not the
/// author's line, its message, its file changes without the sources of copies; not its
/// change id, provenance, signature or `extra`.
fn carried(changeset: &Changeset) -> (Person, Timestamp, Option<(Person, Timestamp)>, String) {
    let author = (
        carried_person(&changeset.author),
        carried_time(changeset.author_time),
    );
    let committer = changeset
        .committer
        .as_ref()
        .map(|committer| {
            (
                carried_person(committer),
                carried_time(changeset.commit_time.unwrap_or(changeset.author_time)),
            )
        })
        .filter(|committer| *committer != author);
    (author.0, author.1, committer, changeset.message.clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_of_any_fields_comes_back_but_for_what_the_stream_cant_carry() {
    let mut compared = 0;
    for seed in 100..110 {
        let api = memory_api().await;
        made_in_urd(&api, seed, Fields::Any).await;
        let stream = stream_of(&api).await;
        let back = memory_api().await;
        imported(&back, &stream).await;
        // Each changeset reached from a ref or a tag, with its counterpart, parents first
        // compared as their counterparts.
        let mut pairs: Vec<(ChangesetId, ChangesetId)> = Vec::new();
        for ((name, here), (name_back, there)) in
            refs_of(&api).await.into_iter().zip(refs_of(&back).await)
        {
            assert_eq!(name, name_back);
            pairs.push((here, there));
        }
        for ((name, here), (name_back, there)) in
            tags_of(&api).await.into_iter().zip(tags_of(&back).await)
        {
            assert_eq!(name, name_back);
            assert_eq!(here.annotation.is_some(), there.annotation.is_some());
            if let (Some(a), Some(b)) = (&here.annotation, &there.annotation) {
                assert_eq!(a.message, b.message);
                assert_eq!(
                    a.tagger
                        .as_ref()
                        .map(|t| (carried_person(&t.person), carried_time(t.time))),
                    b.tagger.as_ref().map(|t| (t.person.clone(), t.time))
                );
            }
            pairs.push((here.changeset, there.changeset));
        }
        let mut seen: BTreeMap<ChangesetId, ChangesetId> = BTreeMap::new();
        while let Some((here, there)) = pairs.pop() {
            if let Some(&known) = seen.get(&here) {
                assert_eq!(known, there, "seed {seed}: {here} came back twice");
                continue;
            }
            seen.insert(here, there);
            let a = api.changesets(&[here]).await.unwrap()[0].clone().unwrap();
            let b = back.changesets(&[there]).await.unwrap()[0].clone().unwrap();
            let (author, author_time, committer, message) = carried(&a);
            assert_eq!(b.author, author, "seed {seed}: {here}");
            assert_eq!(b.author_time, author_time);
            assert_eq!(
                b.committer.clone().zip(b.commit_time),
                committer,
                "seed {seed}: {here}"
            );
            assert_eq!(b.message, message);
            assert_eq!(b.change_id, None);
            assert_eq!(b.provenance, None);
            assert_eq!(b.signature, None);
            assert_eq!(a.parents.len(), b.parents.len());
            assert_eq!(
                api.root_tree(here).await.unwrap(),
                back.root_tree(there).await.unwrap(),
                "seed {seed}: the tree of {here}"
            );
            pairs.extend(a.parents.iter().copied().zip(b.parents.iter().copied()));
        }
        compared += seen.len();
    }
    assert!(compared > 120, "{compared} changesets compared");
}
