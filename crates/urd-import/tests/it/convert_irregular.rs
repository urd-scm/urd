//! Commits and trees that git reads and would not write, written by hand: each is
//! converted by default and with the configuration that keeps going, and gives back its
//! commit's id wherever the changeset can say all of it.
//!
//! They are put straight into a repository in memory; the last test writes every one of
//! them into a repository of git with `hash-object --literally` and checks that the reader
//! over git converts each to the same changeset.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "one test writes the objects with git, on a real disk"
)]

use crate::support;

use std::fmt::Write as _;

use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{self, Entry, Irregularity};
use urd_import::changes::{Breakage, ChangesError, Trees, Unholdable};
use urd_import::config::Config;
use urd_import::convert::{
    self, AUTHOR, COMMITTER, ConvertError, ConvertErrorKind, Converted, HEADERS, MESSAGE, MODES,
    OUTSIDE, Parent, RAW, Role, SHA1,
};
use urd_import::git::GitRepository;
use urd_import::memory::MemoryRepository;
use urd_import::source::ObjectReader;
use urd_types::changeset::{FileChange, FileKind, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;
use urd_types::path::RepoPath;

use support::Scratch;
use support::model::{Model, Put, Store, puts};

/// A repository in memory, and every object put in it, in order.
#[derive(Default)]
struct Repo {
    memory: MemoryRepository,
    objects: Vec<(Kind, Vec<u8>)>,
}

/// A person's line at the time `1600000000`, one hour east.
const LINE: &str = "A U Thor <author@example.com> 1600000000 +0100";

impl Repo {
    fn put(&mut self, kind: Kind, bytes: Vec<u8>) -> Oid {
        self.objects.push((kind, bytes.clone()));
        self.memory.insert(kind, bytes).unwrap()
    }

    fn blob(&mut self, text: &str) -> Oid {
        self.put(Kind::Blob, text.as_bytes().to_vec())
    }

    /// A tree of these entries, in this order, whatever git's order is.
    fn tree(&mut self, entries: &[(&str, &[u8], Oid)]) -> Oid {
        let entries: Vec<Entry<'_>> = entries
            .iter()
            .map(|(mode, name, id)| Entry::new(mode.as_bytes(), name, *id).unwrap())
            .collect();
        self.put(Kind::Tree, tree::write(&entries))
    }

    /// A regular commit of `tree` and `parents`, by `LINE` for both, with `message`.
    fn commit(tree: Oid, parents: &[Oid], message: &str) -> Vec<u8> {
        let mut bytes = format!("tree {tree}\n");
        for parent in parents {
            writeln!(bytes, "parent {parent}").unwrap();
        }
        write!(bytes, "author {LINE}\ncommitter {LINE}\n\n{message}").unwrap();
        bytes.into_bytes()
    }
}

/// Converts the commit `bytes` of `repo`, whose parents became `parents` and whose first
/// parent's tree is `first`.
fn convert_in(
    repo: &impl urd_import::source::Repository,
    store: &Store,
    bytes: &[u8],
    parents: &[Parent],
    config: Config,
) -> Result<Converted, ConvertError> {
    let commit = Commit::parse(bytes).unwrap();
    let id = oid(Kind::Commit, bytes).unwrap();
    let mut reader = repo.reader().unwrap();
    let mut sizes = repo.reader().unwrap();
    convert::convert(
        &mut reader,
        &mut Trees::none(),
        &commit,
        id,
        parents,
        |blob| {
            let size = sizes.read(blob, 0)?.map_or(0, |object| object.size);
            Ok::<_, urd_import::error::Error>(store.content(blob, size))
        },
        |node| store.sink(node),
        config,
    )
}

/// Converts the commit `bytes` of `repo` in memory, a root.
fn convert_root(repo: &Repo, bytes: &[u8], config: Config) -> Result<Converted, ConvertError> {
    convert_in(&repo.memory, &Store::default(), bytes, &[], config)
}

/// Checks that the way back of `converted`, a conversion of `bytes`, gives `bytes`.
fn comes_back(converted: &Converted, bytes: &[u8], parents: &[Oid]) {
    let commit = Commit::parse(bytes).unwrap();
    let back = convert::git_commit(&converted.changeset, commit.tree().unwrap(), parents).unwrap();
    assert_eq!(
        back.escape_ascii().to_string(),
        bytes.escape_ascii().to_string()
    );
    assert_eq!(
        convert::git_id(&converted.changeset).unwrap(),
        Some(oid(Kind::Commit, bytes).unwrap())
    );
}

/// The keys of `extra`, in order.
fn keys(converted: &Converted) -> Vec<&str> {
    converted
        .changeset
        .extra
        .keys()
        .map(String::as_str)
        .collect()
}

/// The bytes the key `key` holds: a CBOR byte string.
fn bytes_of(converted: &Converted, key: &str) -> Vec<u8> {
    let value = &converted.changeset.extra[key];
    match urd_types::cbor::decode(value).unwrap() {
        urd_types::cbor::Value::Bytes(bytes) => bytes,
        other => panic!("{key} holds {other:?}"),
    }
}

/// A root commit of one file, `f`, whose commit is `bytes`.
fn one_file(repo: &mut Repo) -> Oid {
    let blob = repo.blob("hello\n");
    repo.tree(&[("100644", b"f", blob)])
}

#[test]
fn a_regular_commit_keeps_its_id_and_nothing_else() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let bytes = Repo::commit(tree, &[], "a message\n");
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [SHA1]);
    assert_eq!(
        bytes_of(&converted, SHA1),
        oid(Kind::Commit, &bytes).unwrap().as_bytes()
    );
    let changeset = &converted.changeset;
    assert_eq!(
        changeset.author,
        Person {
            name: "A U Thor".to_owned(),
            email: "author@example.com".to_owned()
        }
    );
    // Seconds times 1,000, and the zone's minutes.
    assert_eq!(
        changeset.author_time,
        Timestamp {
            millis: 1_600_000_000_000,
            offset_minutes: 60
        }
    );
    assert_eq!(changeset.committer, None);
    assert_eq!(changeset.commit_time, None);
    assert_eq!(changeset.message, "a message\n");
    assert_eq!(changeset.parents, []);
    assert_eq!(changeset.change_id, None);
    assert_eq!(converted.broken, []);
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_zone_written_minus_zero_keeps_the_line() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let line = "A U Thor <author@example.com> 1600000000 -0000";
    let bytes = format!("tree {tree}\nauthor {line}\ncommitter {line}\n\nm\n").into_bytes();
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [AUTHOR, SHA1]);
    assert_eq!(bytes_of(&converted, AUTHOR), line.as_bytes());
    assert_eq!(converted.changeset.author_time.offset_minutes, 0);
    // The committer's line is the author's, byte for byte.
    assert_eq!(converted.changeset.committer, None);
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_committer_that_differs_only_by_its_zone_is_set() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let committer = "A U Thor <author@example.com> 1600000000 -0200";
    let bytes = format!("tree {tree}\nauthor {LINE}\ncommitter {committer}\n\nm\n").into_bytes();
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [SHA1]);
    let changeset = &converted.changeset;
    assert_eq!(changeset.committer.as_ref(), Some(&changeset.author));
    assert_eq!(
        changeset.commit_time,
        Some(Timestamp {
            millis: 1_600_000_000_000,
            offset_minutes: -120
        })
    );
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_person_that_is_not_utf8_keeps_the_line() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let author = b"Caf\xe9 <caf\xe9@example.com> 1600000000 +0100";
    let mut bytes = format!("tree {tree}\nauthor ").into_bytes();
    bytes.extend_from_slice(author);
    bytes.extend_from_slice(format!("\ncommitter {LINE}\n\nm\n").as_bytes());
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [AUTHOR, SHA1]);
    assert_eq!(bytes_of(&converted, AUTHOR), author);
    assert_eq!(converted.changeset.author.name, "Caf\u{fffd}");
    assert_eq!(converted.changeset.author.email, "caf\u{fffd}@example.com");
    // The committer differs from the author, and is written from its fields.
    assert!(converted.changeset.committer.is_some());
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_line_git_reads_and_urd_git_does_not_keeps_the_line() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    // Two spaces before the email, and no time at all.
    for (author, name, millis) in [
        (
            "A U Thor  <author@example.com> 1600000000 +0100",
            "A U Thor",
            1_600_000_000_000,
        ),
        ("A U Thor <author@example.com>", "A U Thor", 0),
    ] {
        let bytes = format!("tree {tree}\nauthor {author}\ncommitter {LINE}\n\nm\n").into_bytes();
        let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
        assert_eq!(keys(&converted), [AUTHOR, SHA1]);
        assert_eq!(bytes_of(&converted, AUTHOR), author.as_bytes());
        assert_eq!(converted.changeset.author.name, name);
        assert_eq!(converted.changeset.author.email, "author@example.com");
        assert_eq!(converted.changeset.author_time.millis, millis);
        comes_back(&converted, &bytes, &[]);
    }
}

#[test]
fn the_zone_of_a_line_urd_git_does_not_read_keeps_its_sign() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    // Two spaces before the email: git reads the line, `urd-git` does not.
    for (zone, minutes) in [("-0130", -90), ("+0130", 90), ("-0000", 0)] {
        let line = format!("A U Thor  <author@example.com> 1600000000 {zone}");
        // As the author, then as the committer.
        let by_author = format!("tree {tree}\nauthor {line}\ncommitter {LINE}\n\nm\n");
        let by_committer = format!("tree {tree}\nauthor {LINE}\ncommitter {line}\n\nm\n");
        for (bytes, key) in [(by_author, AUTHOR), (by_committer, COMMITTER)] {
            let bytes = bytes.into_bytes();
            let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
            let changeset = &converted.changeset;
            let time = if key == AUTHOR {
                changeset.author_time
            } else {
                changeset.commit_time.unwrap()
            };
            assert_eq!(time.offset_minutes, minutes, "{zone} as the {key}");
            assert_eq!(time.millis, 1_600_000_000_000);
            assert_eq!(bytes_of(&converted, key), line.as_bytes());
            comes_back(&converted, &bytes, &[]);
        }
    }
}

#[test]
fn a_message_that_is_not_utf8_keeps_its_bytes() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let mut bytes = Repo::commit(tree, &[], "");
    bytes.extend_from_slice(b"caf\xe9\n");
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [MESSAGE, SHA1]);
    assert_eq!(bytes_of(&converted, MESSAGE), b"caf\xe9\n");
    assert_eq!(converted.changeset.message, "caf\u{fffd}\n");
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn headers_after_the_committer_are_kept_with_their_continuation_lines() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let headers = "encoding ISO-8859-1\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\nx-unknown a value\n";
    let mut bytes =
        format!("tree {tree}\nauthor {LINE}\ncommitter {LINE}\n{headers}\n").into_bytes();
    bytes.extend_from_slice(b"caf\xe9\n");
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [HEADERS, MESSAGE, SHA1]);
    assert_eq!(bytes_of(&converted, HEADERS), headers.as_bytes());
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_repeated_encoding_is_kept_in_the_headers() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let headers = "encoding ISO-8859-1\nencoding UTF-8\n";
    let bytes =
        format!("tree {tree}\nauthor {LINE}\ncommitter {LINE}\n{headers}\nm\n").into_bytes();
    assert!(!Commit::parse(&bytes).unwrap().is_regular());
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(keys(&converted), [HEADERS, SHA1]);
    assert_eq!(bytes_of(&converted, HEADERS), headers.as_bytes());
    comes_back(&converted, &bytes, &[]);
}

/// Checks that `bytes` converts with the whole commit kept, and nothing the commit makes
/// needless, and comes back.
fn kept_whole(repo: &Repo, bytes: &[u8], parents: &[Parent], commits: &[Oid]) -> Converted {
    let converted = convert_in(
        &repo.memory,
        &Store::default(),
        bytes,
        parents,
        Config::default(),
    )
    .unwrap();
    assert_eq!(keys(&converted), [RAW, SHA1]);
    assert_eq!(bytes_of(&converted, RAW), bytes);
    let commit = Commit::parse(bytes).unwrap();
    // The tree and the parents given back do not matter: the bytes are kept.
    let tree = commit.tree().unwrap_or(Oid::from_sha1([0; 20]));
    let back = convert::git_commit(&converted.changeset, tree, commits).unwrap();
    assert_eq!(back, bytes);
    converted
}

#[test]
fn headers_out_of_order_keep_the_whole_commit() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    // The committer before the author.
    let bytes = format!("tree {tree}\ncommitter {LINE}\nauthor {LINE}\n\nm\n").into_bytes();
    kept_whole(&repo, &bytes, &[], &[]);
    // The author twice before the committer.
    let other = "B <b@example.com> 1600000000 +0100";
    let bytes =
        format!("tree {tree}\nauthor {LINE}\nauthor {other}\ncommitter {LINE}\n\nm\n").into_bytes();
    kept_whole(&repo, &bytes, &[], &[]);
    // A tree after the parents' place.
    let bytes =
        format!("tree {tree}\ntree {tree}\nauthor {LINE}\ncommitter {LINE}\n\nm\n").into_bytes();
    kept_whole(&repo, &bytes, &[], &[]);
}

#[test]
fn a_header_of_the_first_block_after_the_committer_is_kept_in_the_headers() {
    // After the committer, a header named as one of the first block is a header like any
    // other for git, and the headers give it back where it was: the whole commit is not
    // needed.
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let parent = repo.put(Kind::Commit, Repo::commit(tree, &[], "p\n"));
    for header in [
        format!("parent {parent}\n"),
        format!("author {LINE}\n"),
        format!("tree {tree}\ncommitter {LINE}\n"),
    ] {
        let bytes =
            format!("tree {tree}\nauthor {LINE}\ncommitter {LINE}\n{header}\nm\n").into_bytes();
        let commit = Commit::parse(&bytes).unwrap();
        assert!(!commit.is_regular());
        // Git takes only the parents right after the tree: this commit has none.
        assert_eq!(commit.parents(), []);
        let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
        assert_eq!(keys(&converted), [HEADERS, SHA1]);
        assert_eq!(bytes_of(&converted, HEADERS), header.as_bytes());
        assert_eq!(converted.changeset.parents, []);
        comes_back(&converted, &bytes, &[]);
    }
}

#[test]
fn an_id_in_upper_case_keeps_the_whole_commit() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let upper = tree.to_string().to_ascii_uppercase();
    let bytes = format!("tree {upper}\nauthor {LINE}\ncommitter {LINE}\n\nm\n").into_bytes();
    let converted = kept_whole(&repo, &bytes, &[], &[]);
    // The tree is read all the same.
    assert_eq!(
        Store::default().file_changes(&converted.changeset).len(),
        1,
        "the file of the tree"
    );

    // Kept whole, a commit needs none of the keys it would need else: a person's line, a
    // message that is not UTF-8, headers.
    let line = "A U Thor <author@example.com> 1600000000 -0000";
    let mut bytes =
        format!("tree {upper}\nauthor {line}\ncommitter {LINE}\nencoding ISO-8859-1\n\n")
            .into_bytes();
    bytes.extend_from_slice(b"caf\xe9\n");
    let converted = kept_whole(&repo, &bytes, &[], &[]);
    assert_eq!(converted.changeset.message, "caf\u{fffd}\n");
}

#[test]
fn a_commit_with_no_message_keeps_the_whole_commit() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let bytes = format!("tree {tree}\nauthor {LINE}\ncommitter {LINE}\n").into_bytes();
    let converted = kept_whole(&repo, &bytes, &[], &[]);
    assert_eq!(converted.changeset.message, "");
}

#[test]
fn a_parent_named_twice_is_kept_once() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let parent_bytes = Repo::commit(tree, &[], "p\n");
    let parent = repo.put(Kind::Commit, parent_bytes.clone());
    let other_bytes = Repo::commit(tree, &[], "o\n");
    let other = repo.put(Kind::Commit, other_bytes.clone());
    let a = ChangesetId::of(b"a");
    let b = ChangesetId::of(b"b");
    let bytes = Repo::commit(tree, &[parent, other, parent], "m\n");
    let parents = [a, b, a].map(|changeset| Parent { changeset, tree });
    let converted = convert_in(
        &repo.memory,
        &Store::default(),
        &bytes,
        &parents,
        Config::default(),
    )
    .unwrap();
    assert_eq!(converted.changeset.parents, [a, b]);
    assert_eq!(keys(&converted), [RAW, SHA1]);
    let back = convert::git_commit(&converted.changeset, tree, &[parent, other]).unwrap();
    assert_eq!(back, bytes);
}

#[test]
fn one_changeset_is_needed_per_parent() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let parent = repo.put(Kind::Commit, Repo::commit(tree, &[], "p\n"));
    let bytes = Repo::commit(tree, &[parent], "m\n");
    let error = convert_in(
        &repo.memory,
        &Store::default(),
        &bytes,
        &[],
        Config::default(),
    )
    .unwrap_err();
    assert_eq!(error.commit, oid(Kind::Commit, &bytes).unwrap());
    assert!(matches!(
        error.kind,
        ConvertErrorKind::Parents {
            given: 0,
            needed: 1
        }
    ));
}

/// A root commit of `tree`, by `author` and `LINE`.
fn by(tree: Oid, author: &str) -> Vec<u8> {
    format!("tree {tree}\nauthor {author}\ncommitter {LINE}\n\nm\n").into_bytes()
}

#[test]
fn a_time_that_does_not_fit_fails_by_default_and_takes_the_nearest_value_kept_going() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    // Times 1,000 does not fit 64 bits, either way; and a time that does not fit 64 bits
    // as seconds.
    for (time, millis) in [
        ("9300000000000000", i64::MAX),
        ("-9300000000000000", i64::MIN),
        ("99999999999999999999999", i64::MAX),
    ] {
        let line = format!("A U Thor <author@example.com> {time} +0100");
        let bytes = by(tree, &line);
        let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
        assert_eq!(error.commit, oid(Kind::Commit, &bytes).unwrap());
        assert!(
            matches!(&error.kind, ConvertErrorKind::Time { role: Role::Author, line: l } if *l == line.as_bytes()),
            "{error}"
        );
        let converted = convert_root(&repo, &bytes, Config::keep_going()).unwrap();
        assert_eq!(converted.changeset.author_time.millis, millis);
        assert_eq!(converted.changeset.author_time.offset_minutes, 60);
        assert_eq!(bytes_of(&converted, AUTHOR), line.as_bytes());
        comes_back(&converted, &bytes, &[]);
    }
}

#[test]
fn a_zone_that_does_not_fit_fails_by_default_and_takes_the_nearest_value_kept_going() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    // 9,999 hours and 99 minutes, either way; then the most that fits.
    for (zone, minutes, fits) in [
        ("+999999", i16::MAX, false),
        ("-999999", i16::MIN, false),
        ("+54607", 32_767, true),
    ] {
        let line = format!("A U Thor <author@example.com> 1600000000 {zone}");
        let bytes = format!("tree {tree}\nauthor {LINE}\ncommitter {line}\n\nm\n").into_bytes();
        let by_default = convert_root(&repo, &bytes, Config::default());
        if fits {
            let converted = by_default.unwrap();
            assert_eq!(
                converted.changeset.commit_time.unwrap().offset_minutes,
                minutes
            );
            comes_back(&converted, &bytes, &[]);
            continue;
        }
        let error = by_default.unwrap_err();
        assert!(
            matches!(
                &error.kind,
                ConvertErrorKind::Time {
                    role: Role::Committer,
                    ..
                }
            ),
            "{error}"
        );
        let converted = convert_root(&repo, &bytes, Config::keep_going()).unwrap();
        assert_eq!(
            converted.changeset.commit_time.unwrap().offset_minutes,
            minutes
        );
        assert_eq!(bytes_of(&converted, COMMITTER), line.as_bytes());
        comes_back(&converted, &bytes, &[]);
    }
}

#[test]
fn a_time_before_1970_is_a_negative_time() {
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let line = "A U Thor <author@example.com> -1234 -0130";
    let bytes = by(tree, line);
    let converted = convert_root(&repo, &bytes, Config::default()).unwrap();
    assert_eq!(
        converted.changeset.author_time,
        Timestamp {
            millis: -1_234_000,
            offset_minutes: -90
        }
    );
    assert_eq!(keys(&converted), [SHA1]);
    comes_back(&converted, &bytes, &[]);
}

/// The changes of `outside` or `modes` of `converted`.
fn changes_of(converted: &Converted, key: &str) -> Vec<Put> {
    puts(&converted.changeset, key)
}

/// A mode put, as [`puts`] gives it.
fn mode(path: &str, mode: &str) -> Put {
    (path.as_bytes().to_vec(), Some((mode.to_owned(), None)))
}

/// An entry put outside, as [`puts`] gives it.
fn outside(path: &[u8], mode: &str, id: Oid) -> Put {
    (path.to_vec(), Some((mode.to_owned(), Some(id))))
}

#[test]
fn a_mode_git_does_not_write_is_kept_and_its_return_said() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let odd = repo.tree(&[("100664", b"f", blob), ("100744", b"g", blob)]);
    let bytes = Repo::commit(odd, &[], "m\n");
    let store = Store::default();
    let first = convert_in(&repo.memory, &store, &bytes, &[], Config::default()).unwrap();
    assert_eq!(
        changes_of(&first, MODES),
        [mode("f", "100664"), mode("g", "100744")]
    );
    let files = store.file_changes(&first.changeset);
    let kinds: Vec<FileKind> = files
        .values()
        .map(|change| match change {
            FileChange::Change { kind, .. } => *kind,
            FileChange::Delete => panic!("a file removed"),
            FileChange::Conflict { .. } => panic!("a conflict"),
        })
        .collect();
    assert_eq!(kinds, [FileKind::Regular, FileKind::Executable]);
    comes_back(&first, &bytes, &[]);

    // Back to the canonical modes: the files are as they were, the modes go.
    let canonical = repo.tree(&[("100644", b"f", blob), ("100755", b"g", blob)]);
    let parent = oid(Kind::Commit, &bytes).unwrap();
    let child = Repo::commit(canonical, &[parent], "n\n");
    let second = convert_in(
        &repo.memory,
        &store,
        &child,
        &[Parent {
            changeset: first.changeset.id(),
            tree: odd,
        }],
        Config::default(),
    )
    .unwrap();
    assert_eq!(
        changes_of(&second, MODES),
        [(b"f".to_vec(), None), (b"g".to_vec(), None)]
    );
    assert!(store.file_changes(&second.changeset).is_empty());
    comes_back(&second, &child, &[parent]);
    let model = Model::default()
        .apply(&first.changeset, &store)
        .apply(&second.changeset, &store);
    assert_eq!(model.git_tree().0, canonical);
}

#[test]
fn a_directory_written_with_a_leading_zero_is_kept_in_the_modes() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let inner = repo.tree(&[("100644", b"f", blob)]);
    let root = repo.tree(&[("040000", b"d", inner)]);
    let bytes = Repo::commit(root, &[], "m\n");
    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::default()).unwrap();
    assert_eq!(changes_of(&converted, MODES), [mode("d", "040000")]);
    assert_eq!(
        Model::default()
            .apply(&converted.changeset, &store)
            .git_tree()
            .0,
        root
    );
}

#[test]
fn a_gitlink_an_empty_directory_and_a_mode_git_does_not_know_are_kept_outside() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let empty = repo.tree(&[]);
    let commit = Oid::from_sha1([7; 20]);
    let root = repo.tree(&[
        ("40000", b"e", empty),
        ("100644", b"f", blob),
        ("160000", b"m", commit),
        ("170000", b"o", blob),
    ]);
    let bytes = Repo::commit(root, &[], "m\n");
    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::default()).unwrap();
    assert_eq!(
        changes_of(&converted, OUTSIDE),
        [
            outside(b"e", "40000", empty),
            outside(b"m", "160000", commit),
            outside(b"o", "170000", blob)
        ]
    );
    assert_eq!(store.file_changes(&converted.changeset).len(), 1);
    assert_eq!(
        Model::default()
            .apply(&converted.changeset, &store)
            .git_tree()
            .0,
        root
    );
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_tree_out_of_order_fails_by_default_and_is_said_kept_going() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let root = repo.tree(&[("100644", b"b", blob), ("100644", b"a", blob)]);
    let bytes = Repo::commit(root, &[], "m\n");
    let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
    assert_eq!(error.commit, oid(Kind::Commit, &bytes).unwrap());
    let ConvertErrorKind::Changes(ChangesError::Broken(broken)) = &error.kind else {
        panic!("{error}")
    };
    assert_eq!(broken.tree, root);
    assert_eq!(broken.path, b"");
    assert_eq!(
        broken.what,
        Breakage::Entry {
            name: b"a".to_vec(),
            irregularity: Irregularity::Unordered { index: 1 }
        }
    );

    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::keep_going()).unwrap();
    assert_eq!(converted.broken.len(), 1);
    assert_eq!(converted.broken[0], *broken);
    let paths: Vec<String> = store
        .file_changes(&converted.changeset)
        .keys()
        .map(ToString::to_string)
        .collect();
    assert_eq!(paths, ["a", "b"]);
    // The way back of the commit is exact: only its tree can't be verified.
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_name_twice_fails_by_default_and_keeps_the_first_kept_going() {
    let mut repo = Repo::default();
    let first = repo.blob("first\n");
    let second = repo.blob("second\n");
    let inner = repo.tree(&[("100644", b"x", first), ("100644", b"x", second)]);
    let root = repo.tree(&[("40000", b"d", inner)]);
    let bytes = Repo::commit(root, &[], "m\n");
    let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
    let ConvertErrorKind::Changes(ChangesError::Broken(broken)) = &error.kind else {
        panic!("{error}")
    };
    assert_eq!(broken.path, b"d");
    assert_eq!(broken.tree, inner);
    assert_eq!(
        broken.what,
        Breakage::Entry {
            name: b"x".to_vec(),
            irregularity: Irregularity::Duplicate { index: 1 }
        }
    );

    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::keep_going()).unwrap();
    assert_eq!(converted.broken, std::slice::from_ref(broken));
    let files = store.file_changes(&converted.changeset);
    let blobs = store.blobs.borrow();
    let FileChange::Change { content, .. } = &files[&RepoPath::new("d/x").unwrap()] else {
        panic!("x removed")
    };
    assert_eq!(blobs[content], first);
}

#[test]
fn a_broken_tree_of_the_first_parent_is_read_as_it_was_kept_and_not_said_again() {
    let mut repo = Repo::default();
    let first = repo.blob("first\n");
    let second = repo.blob("second\n");
    let other = repo.blob("other\n");
    // The parent: `x` twice, which keeping going kept as the first.
    let broken = repo.tree(&[("100644", b"x", first), ("100644", b"x", second)]);
    let parent_bytes = Repo::commit(broken, &[], "p\n");
    let parent = repo.put(Kind::Commit, parent_bytes.clone());
    let store = Store::default();
    let converted = convert_in(
        &repo.memory,
        &store,
        &parent_bytes,
        &[],
        Config::keep_going(),
    )
    .unwrap();
    assert_eq!(converted.broken.len(), 1);
    let parents = [Parent {
        changeset: converted.changeset.id(),
        tree: broken,
    }];
    let model = Model::default().apply(&converted.changeset, &store);

    // A child as git would write it: `x` once, the second. Its own tree is regular: it
    // converts by default, and says nothing broken.
    let fixed = repo.tree(&[("100644", b"x", second)]);
    let child = Repo::commit(fixed, &[parent], "c\n");
    for config in [Config::default(), Config::keep_going()] {
        let converted = convert_in(&repo.memory, &store, &child, &parents, config).unwrap();
        assert_eq!(converted.broken, []);
        let files = store.file_changes(&converted.changeset);
        assert_eq!(files.len(), 1, "x changed from the first to the second");
        assert_eq!(
            model.apply(&converted.changeset, &store).git_tree().0,
            fixed
        );
    }

    // A child that keeps the broken tree and changes another file says its own tree is
    // broken, once: the first parent's is not said again.
    let still = repo.tree(&[
        ("100644", b"x", first),
        ("100644", b"x", second),
        ("100644", b"y", other),
    ]);
    let child = Repo::commit(still, &[parent], "c\n");
    let converted =
        convert_in(&repo.memory, &store, &child, &parents, Config::keep_going()).unwrap();
    assert_eq!(converted.broken.len(), 1);
    assert_eq!(converted.broken[0].tree, still);
}

#[test]
fn an_empty_name_and_a_name_with_a_slash_fail_by_default_and_are_left_out_kept_going() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    for name in [&b""[..], b"a/b"] {
        let root = repo.tree(&[("100644", name, blob), ("100644", b"z", blob)]);
        let bytes = Repo::commit(root, &[], "m\n");
        let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                ConvertErrorKind::Changes(ChangesError::Broken(_))
            ),
            "{error}"
        );
        let store = Store::default();
        let converted =
            convert_in(&repo.memory, &store, &bytes, &[], Config::keep_going()).unwrap();
        assert_eq!(converted.broken.len(), 1, "{:?}", converted.broken);
        let paths: Vec<String> = store
            .file_changes(&converted.changeset)
            .keys()
            .map(ToString::to_string)
            .collect();
        assert_eq!(paths, ["z"]);
        assert!(!converted.changeset.extra.contains_key(OUTSIDE));
    }
}

#[test]
fn a_tree_that_does_not_read_to_its_end_fails_by_default_and_keeps_what_reads_kept_going() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let mut bytes = tree::write(&[Entry::new(b"100644", b"a", blob).unwrap()]);
    bytes.extend_from_slice(b"100644 b\0short");
    let root = repo.put(Kind::Tree, bytes);
    let commit = Repo::commit(root, &[], "m\n");
    let error = convert_root(&repo, &commit, Config::default()).unwrap_err();
    let ConvertErrorKind::Changes(ChangesError::Broken(broken)) = &error.kind else {
        panic!("{error}")
    };
    assert!(matches!(broken.what, Breakage::Unreadable(_)));
    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &commit, &[], Config::keep_going()).unwrap();
    assert_eq!(converted.broken, std::slice::from_ref(broken));
    assert_eq!(store.file_changes(&converted.changeset).len(), 1);
}

#[test]
fn a_name_that_is_not_utf8_fails_by_default_and_is_kept_outside_kept_going() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let inner = repo.tree(&[("100644", b"x", blob)]);
    let dir = repo.tree(&[("100644", b"caf\xe9", blob), ("100755", b"ok", blob)]);
    let root = repo.tree(&[("40000", b"d", dir), ("40000", b"\xff", inner)]);
    let bytes = Repo::commit(root, &[], "m\n");
    let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
    assert_eq!(error.commit, oid(Kind::Commit, &bytes).unwrap());
    let ConvertErrorKind::Changes(ChangesError::Name { path, why }) = &error.kind else {
        panic!("{error}")
    };
    assert_eq!(*why, Unholdable::NotUtf8);
    assert_eq!(path, b"d/caf\xe9");

    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::keep_going()).unwrap();
    // The directory whole, as one entry; the file alone.
    assert_eq!(
        changes_of(&converted, OUTSIDE),
        [
            outside(b"d/caf\xe9", "100644", blob),
            outside(b"\xff", "40000", inner)
        ]
    );
    assert_eq!(converted.broken, []);
    assert_eq!(
        Model::default()
            .apply(&converted.changeset, &store)
            .git_tree()
            .0,
        root
    );
    comes_back(&converted, &bytes, &[]);
}

#[test]
fn a_name_or_a_path_too_long_fails_by_default_and_is_kept_outside_kept_going() {
    let mut repo = Repo::default();
    let blob = repo.blob("hello\n");
    let long = vec![b'n'; 256];
    // A path of more than 4,096 bytes, of names of 250.
    let name = vec![b'm'; 250];
    let mut deep = repo.tree(&[("100644", b"f", blob)]);
    for _ in 0..17 {
        deep = repo.tree(&[("40000", &name, deep)]);
    }
    let root = repo.tree(&[("40000", b"d", deep), ("100644", &long, blob)]);
    let bytes = Repo::commit(root, &[], "m\n");
    let error = convert_root(&repo, &bytes, Config::default()).unwrap_err();
    let ConvertErrorKind::Changes(ChangesError::Name { why, .. }) = &error.kind else {
        panic!("{error}")
    };
    assert!(matches!(why, Unholdable::Path(_)), "{error}");

    let store = Store::default();
    let converted = convert_in(&repo.memory, &store, &bytes, &[], Config::keep_going()).unwrap();
    let kept = changes_of(&converted, OUTSIDE);
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert_eq!(kept[1].0, long);
    assert!(kept[0].0.len() > 4096 - 260 && kept[0].0.starts_with(b"d/"));
    assert_eq!(
        Model::default()
            .apply(&converted.changeset, &store)
            .git_tree()
            .0,
        root
    );
}

#[test]
fn every_object_here_converts_the_same_through_git() {
    // The objects of the tests above that convert, made again into one repository.
    let mut repo = Repo::default();
    let tree = one_file(&mut repo);
    let blob = repo.blob("hello\n");
    let mut commits: Vec<Vec<u8>> = Vec::new();
    commits.push(Repo::commit(tree, &[], "a message\n"));
    let line = "A U Thor <author@example.com> 1600000000 -0000";
    commits.push(format!("tree {tree}\nauthor {line}\ncommitter {line}\n\nm\n").into_bytes());
    let mut latin = format!(
        "tree {tree}\nauthor {LINE}\ncommitter {LINE}\nencoding ISO-8859-1\nencoding UTF-8\n\n"
    )
    .into_bytes();
    latin.extend_from_slice(b"caf\xe9\n");
    commits.push(latin);
    commits.push(format!("tree {tree}\ncommitter {LINE}\nauthor {LINE}\n\nm\n").into_bytes());
    let upper = tree.to_string().to_ascii_uppercase();
    commits.push(format!("tree {upper}\nauthor {LINE}\ncommitter {LINE}\n\nm\n").into_bytes());
    commits.push(format!("tree {tree}\nauthor {LINE}\ncommitter {LINE}\n").into_bytes());
    let odd = repo.tree(&[("100664", b"f", blob), ("160000", b"m", blob)]);
    commits.push(Repo::commit(odd, &[], "m\n"));
    let unordered = repo.tree(&[("100644", b"b", blob), ("100644", b"a", blob)]);
    commits.push(Repo::commit(unordered, &[], "m\n"));
    let latin_name = repo.tree(&[("100644", b"caf\xe9", blob)]);
    commits.push(Repo::commit(latin_name, &[], "m\n"));
    for bytes in &commits {
        repo.put(Kind::Commit, bytes.clone());
    }

    let Some(scratch) = Scratch::new() else {
        return;
    };
    let path = scratch.init_bare("irregular.git", support::RefFormat::Files);
    scratch.write_objects(&path, &repo.objects);
    let git = GitRepository::open(&path).unwrap();
    for bytes in &commits {
        let mut by_default = None;
        for config in [Config::default(), Config::keep_going()] {
            let (in_memory, store) = (Store::default(), Store::default());
            let memory = convert_in(&repo.memory, &in_memory, bytes, &[], config);
            let through_git = convert_in(&git, &store, bytes, &[], config);
            match (memory, through_git) {
                (Ok(memory), Ok(through_git)) => {
                    assert_eq!(memory, through_git);
                    assert_eq!(*in_memory.nodes.borrow(), *store.nodes.borrow());
                    // What converts by default converts the same kept going: keeping going
                    // changes only what would fail.
                    match &by_default {
                        None => by_default = Some(memory),
                        Some(first) => assert_eq!(*first, memory),
                    }
                }
                (Err(memory), Err(through_git)) => {
                    assert_eq!(memory.to_string(), through_git.to_string());
                }
                (memory, through_git) => panic!("{memory:?} and {through_git:?}"),
            }
        }
    }
}
