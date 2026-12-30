//! Objects read through git: every object git lists, in every layout git keeps them in,
//! comes back with the kind, the size and the bytes git gives, and hashes to its id.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::support;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use support::{RefFormat, Rng, Scratch, absent_id, history};
use urd_git::oid::{Kind, Oid, oid};
use urd_import::git::GitRepository;
use urd_import::source::{Object, ObjectReader, Repository};

/// Objects that the histories of the tests do not have: large, empty, a line feed alone,
/// bytes that end without one.
fn unusual_objects(rng: &mut Rng) -> Vec<(Kind, Vec<u8>)> {
    vec![
        (Kind::Blob, Vec::new()),
        (Kind::Blob, b"\n".to_vec()),
        (Kind::Blob, b"no line feed at the end".to_vec()),
        (Kind::Blob, rng.bytes(70_000)),
        (Kind::Blob, rng.bytes(1 << 20)),
        (Kind::Blob, rng.bytes(3 << 20)),
    ]
}

/// Makes every object of `repo` reachable, so that `git gc` packs it.
fn reference_everything(scratch: &Scratch, repo: &Path) {
    let mut updates = String::new();
    for (id, _, _) in scratch.all_objects(repo) {
        writeln!(updates, "update refs/all/{id} {id}").unwrap();
    }
    scratch.ok_in(repo, &["update-ref", "--stdin"], updates.as_bytes());
}

/// Reads every object git lists in `repo` through one reader, all at once, and checks it
/// against what `git cat-file` gives. Returns how many objects were read.
fn check_every_object(scratch: &Scratch, repo: &Path) -> usize {
    let listed = scratch.all_objects(repo);
    let source = GitRepository::open(repo).unwrap();
    let mut reader = source.reader().unwrap();
    let ids: Vec<Oid> = listed.iter().map(|(id, _, _)| *id).collect();
    let answers: Vec<(Oid, Option<Object>)> = reader
        .read_many(ids.clone(), u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(answers.len(), listed.len());
    for ((id, kind, size), (answered, object)) in listed.iter().zip(answers) {
        assert_eq!(answered, *id);
        let object = object.unwrap_or_else(|| panic!("{id} is listed but was not read"));
        assert_eq!((object.kind, object.size), (*kind, *size), "{id}");
        let bytes = object.bytes.unwrap();
        assert_eq!(bytes, scratch.cat(repo, *kind, *id), "the bytes of {id}");
        assert_eq!(oid(*kind, &bytes).unwrap(), *id);
    }
    listed.len()
}

#[test]
fn every_object_loose_packed_mixed_and_through_an_alternate() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let mut rng = Rng::new(1);
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let mut objects = history(11, false).objects;
    objects.extend(unusual_objects(&mut rng));
    scratch.write_objects(&repo, &objects);

    // Loose.
    let loose = check_every_object(&scratch, &repo);
    let distinct: BTreeSet<Oid> = objects
        .iter()
        .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
        .collect();
    assert_eq!(loose, distinct.len());

    // Packed by git gc: every object is reachable, so none is left loose.
    reference_everything(&scratch, &repo);
    scratch.ok_in(&repo, &["gc", "-q"], b"");
    let count = scratch.ok_in(&repo, &["count-objects", "-v"], b"");
    assert!(
        String::from_utf8_lossy(&count).contains("\ncount: 0\n")
            || String::from_utf8_lossy(&count).starts_with("count: 0\n"),
        "objects left loose after gc: {}",
        String::from_utf8_lossy(&count)
    );
    assert_eq!(check_every_object(&scratch, &repo), loose);

    // A mix: more objects, loose, beside the pack.
    let more = history(12, false).objects;
    scratch.write_objects(&repo, &more);
    let mixed = check_every_object(&scratch, &repo);
    assert!(mixed > loose);

    // Another repository that borrows the objects of the first.
    let borrower = scratch.init_bare("borrower.git", RefFormat::Files);
    fs::write(
        borrower.join("objects").join("info").join("alternates"),
        format!("{}\n", repo.join("objects").to_str().unwrap()),
    )
    .unwrap();
    scratch.write_objects(&borrower, &history(13, false).objects);
    let with_alternate = check_every_object(&scratch, &borrower);
    assert!(with_alternate > mixed);
}

#[test]
fn a_missing_object_is_none() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let objects = history(21, false).objects;
    scratch.write_objects(&repo, &objects);
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    let mut rng = Rng::new(2);
    let absent = absent_id(&mut rng);
    assert_eq!(reader.read(absent, u64::MAX).unwrap(), None);
    // Among present ones, in a batch, and the reader goes on.
    let present = oid(objects[0].0, &objects[0].1).unwrap();
    let answers: Vec<_> = reader
        .read_many([present, absent, present], u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(answers[0].1.is_some());
    assert_eq!(answers[1], (absent, None));
    assert_eq!(answers[2], answers[0]);
    // The null id, which no object has.
    assert_eq!(reader.read(Oid::from_sha1([0; 20]), 0).unwrap(), None);
}

#[test]
fn an_object_over_the_limit_comes_back_without_its_bytes() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let mut rng = Rng::new(3);
    let objects = unusual_objects(&mut rng);
    scratch.write_objects(&repo, &objects);
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    for limit in [0, 1, 69_999, 70_000, 1 << 20, u64::MAX] {
        // In a batch, so that a skip that reads one byte too many or too few shows in the
        // answer after it.
        let ids: Vec<Oid> = objects
            .iter()
            .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
            .collect();
        let answers: Vec<_> = reader
            .read_many(ids.clone(), limit)
            .collect::<Result<_, _>>()
            .unwrap();
        for ((kind, bytes), (id, object)) in objects.iter().zip(answers) {
            let object = object.unwrap();
            let size = bytes.len() as u64;
            assert_eq!((object.kind, object.size), (*kind, size), "{id}");
            if size <= limit {
                assert_eq!(object.bytes.as_ref(), Some(bytes), "{id}, limit {limit}");
            } else {
                assert_eq!(object.bytes, None, "{id}, limit {limit}");
            }
        }
    }
}

#[test]
fn many_objects_through_the_window_of_requests() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let mut objects = Vec::new();
    for seed in 100..140 {
        objects.extend(history(seed, false).objects);
    }
    scratch.write_objects(&repo, &objects);
    let ids: Vec<Oid> = scratch
        .all_objects(&repo)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    assert!(ids.len() > 1000, "{} objects", ids.len());
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    // Each id twice in a row, then the whole list again: the answers stay in order.
    let doubled: Vec<Oid> = ids.iter().flat_map(|&id| [id, id]).collect();
    let answers: Vec<_> = reader
        .read_many(doubled.clone(), u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        answers.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        doubled
    );
    for (id, object) in &answers {
        let object = object.as_ref().unwrap();
        assert_eq!(
            oid(object.kind, object.bytes.as_ref().unwrap()).unwrap(),
            *id
        );
    }
}

#[test]
fn a_reading_left_halfway_does_not_disturb_the_next() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let mut objects = Vec::new();
    for seed in 200..210 {
        objects.extend(history(seed, false).objects);
    }
    scratch.write_objects(&repo, &objects);
    let ids: Vec<Oid> = scratch
        .all_objects(&repo)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    for taken in [0, 1, 2, 7, 50] {
        let first: Vec<_> = reader
            .read_many(ids.clone(), u64::MAX)
            .take(taken)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(first.len(), taken.min(ids.len()));
        // The next reading starts with its own first id, whatever was asked before.
        let last = *ids.last().unwrap();
        let (id, object) = reader.read_many([last], u64::MAX).next().unwrap().unwrap();
        assert_eq!(id, last);
        let object = object.unwrap();
        assert_eq!(
            oid(object.kind, object.bytes.as_ref().unwrap()).unwrap(),
            last
        );
        assert!(reader.read(ids[0], u64::MAX).unwrap().is_some());
    }
}

#[test]
fn bytes_that_do_not_hash_to_their_id_are_an_error_that_names_it() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let good = b"the bytes git has\n".to_vec();
    let other = b"the bytes the id was made from\n".to_vec();
    scratch.write_objects(&repo, &[(Kind::Blob, good.clone())]);
    let good_id = oid(Kind::Blob, &good).unwrap();
    let wrong_id = oid(Kind::Blob, &other).unwrap();
    // The loose file of one object, under the name of another: git reads it without
    // checking.
    let to = support::loose(&repo, wrong_id);
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(support::loose(&repo, good_id), &to).unwrap();

    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    match reader.read(wrong_id, u64::MAX) {
        Err(urd_import::error::Error::HashMismatch { id, found }) => {
            assert_eq!((id, found), (wrong_id, good_id));
        }
        other => panic!("{other:?}"),
    }
    // The reader goes on, in a batch as alone.
    assert!(reader.read(good_id, u64::MAX).unwrap().is_some());
    let answers: Vec<_> = reader.read_many([wrong_id, good_id], u64::MAX).collect();
    assert!(matches!(
        answers[0],
        Err(urd_import::error::Error::HashMismatch { .. })
    ));
    assert!(answers[1].as_ref().unwrap().1.is_some());
    // An object over the limit is not read, so not checked.
    let object = reader.read(wrong_id, 0).unwrap().unwrap();
    assert_eq!(object.bytes, None);
}

#[test]
fn only_a_reader_opened_unchecked_gives_bytes_that_do_not_hash_to_their_id() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let good = b"the bytes git has\n".to_vec();
    let other = b"the bytes the id was made from\n".to_vec();
    scratch.write_objects(&repo, &[(Kind::Blob, good.clone())]);
    let good_id = oid(Kind::Blob, &good).unwrap();
    let wrong_id = oid(Kind::Blob, &other).unwrap();
    let to = support::loose(&repo, wrong_id);
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(support::loose(&repo, good_id), &to).unwrap();

    let source = GitRepository::open(&repo).unwrap();
    // Unchecked: the bytes git gives, as git gives them, for a caller that checks them in
    // its own way.
    let mut unchecked = source.unchecked_reader().unwrap();
    let object = unchecked.read(wrong_id, u64::MAX).unwrap().unwrap();
    assert_eq!(
        (object.kind, object.bytes),
        (Kind::Blob, Some(good.clone()))
    );
    let answers: Vec<_> = unchecked
        .read_many([wrong_id, good_id], u64::MAX)
        .map(|answer| answer.unwrap().1.unwrap().bytes.unwrap())
        .collect();
    assert_eq!(answers, [good.clone(), good.clone()]);
    // Every reader opened otherwise checks, before and after one was opened unchecked.
    for _ in 0..2 {
        let mut checked = source.reader().unwrap();
        assert!(matches!(
            checked.read(wrong_id, u64::MAX),
            Err(urd_import::error::Error::HashMismatch { .. })
        ));
        let _ = source.unchecked_reader().unwrap();
    }
    // The references and the walk peel tags through readers that check.
    let clone = source.clone();
    assert!(matches!(
        clone.reader().unwrap().read(wrong_id, u64::MAX),
        Err(urd_import::error::Error::HashMismatch { .. })
    ));
}

/// The URL of the repository at `path`, read through the protocol `file://`.
fn file_url(path: &Path) -> String {
    let text = path.to_str().unwrap().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        // A path with a drive, on Windows.
        format!("file:///{text}")
    }
}

#[test]
fn a_partial_clone_does_not_fetch_what_it_lacks() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let history = history(51, false);
    let source = scratch.init_bare("source.git", RefFormat::Files);
    scratch.write_objects(&source, &history.objects);
    scratch.set_references(&source, &history);
    // The source serves a clone without its blobs, and any object a clone asks for later:
    // a fetch of what the clone lacks would succeed.
    for (key, value) in [
        ("uploadpack.allowFilter", "true"),
        ("uploadpack.allowAnySHA1InWant", "true"),
    ] {
        scratch.ok_in(&source, &["config", key, value], b"");
    }
    let clone = scratch.path("clone.git");
    let output = scratch
        .git()
        .args(["clone", "-q", "--bare", "--filter=blob:none"])
        .arg(file_url(&source))
        .arg(&clone)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let before = scratch.all_objects(&clone);
    let present: BTreeSet<Oid> = before.iter().map(|(id, _, _)| *id).collect();
    let lacking: Vec<Oid> = scratch
        .all_objects(&source)
        .into_iter()
        .filter(|(id, kind, _)| *kind == Kind::Blob && !present.contains(id))
        .map(|(id, _, _)| id)
        .collect();
    assert!(!lacking.is_empty(), "the clone has every blob");

    let git = GitRepository::open(&clone).unwrap();
    let mut reader = git.reader().unwrap();
    for &id in &lacking {
        assert_eq!(reader.read(id, u64::MAX).unwrap(), None, "{id}");
    }
    // What the clone has is read, and nothing was fetched.
    let id = before[0].0;
    assert!(reader.read(id, u64::MAX).unwrap().is_some());
    drop(reader);
    assert_eq!(scratch.all_objects(&clone), before);
}
