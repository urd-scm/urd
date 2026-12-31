//! The conflicts a head holds, as every working copy writes them: one file between markers
//! where the sides are text, the sides beside the path where they are not; and how a
//! conflicted path stands once the working copy changed it.

#![allow(clippy::unwrap_used, reason = "a test, which panics on a failure")]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;

use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::conflict::{Conflict, Kind};
use urd_types::id::{ConflictId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::File;
use urd_wc::conflict::{self, Form, Record, Shown, State, Why};
use urd_wc::{Change, FileState};

/// The contents of the files of a test, by id.
#[derive(Default)]
struct Contents(BTreeMap<ContentId, Vec<u8>>);

impl Contents {
    /// The file of `bytes`, of `kind`, kept.
    fn put(&mut self, bytes: &[u8], kind: FileKind) -> File {
        let content = ContentId::of(bytes);
        self.0.insert(content, bytes.to_vec());
        File {
            content,
            size: bytes.len() as u64,
            kind,
        }
    }

    /// What `conflict` renders as, every content read counted.
    fn render(&self, conflict: &Conflict) -> (conflict::Rendered, usize) {
        let mut reads = 0;
        let rendered = run(conflict::render(conflict, |file: File| {
            reads += 1;
            let bytes = self.0[&file.content].clone();
            std::future::ready(Ok::<_, Infallible>(bytes))
        }))
        .unwrap();
        (rendered, reads)
    }
}

/// Runs `future` to its end.
fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

#[test]
fn text_renders_between_markers_of_our_side_s_kind_and_the_rest_as_its_sides() {
    let mut files = Contents::default();
    let base = files.put(b"1\n2\n3\n", FileKind::Regular);
    let ours = files.put(b"1\nours\n3\n", FileKind::Executable);
    let theirs = files.put(b"1\ntheirs\n3\n", FileKind::Regular);
    let markers = urd_text::held_markers(b"1\n2\n3\n", b"1\nours\n3\n", b"1\ntheirs\n3\n").unwrap();
    let marked = |kind| File {
        content: ContentId::of(&markers),
        size: markers.len() as u64,
        kind,
    };

    // Text both changed: one file, of our side's kind, the base read too.
    let text = Conflict::new(Kind::BothChanged, Some(base), Some(ours), Some(theirs));
    let (rendered, reads) = files.render(&text);
    assert_eq!(rendered.form, Form::Markers(marked(FileKind::Executable)));
    assert_eq!(rendered.bytes.as_deref(), Some(markers.as_slice()));
    assert_eq!(reads, 3);

    // Changed on one side, removed on the other: their kind where ours holds none.
    let removed = Conflict::new(Kind::ChangedAndRemoved, Some(base), None, Some(theirs));
    let (rendered, _) = files.render(&removed);
    let expected = urd_text::held_markers(b"1\n2\n3\n", b"", b"1\ntheirs\n3\n").unwrap();
    assert_eq!(rendered.bytes.as_deref(), Some(expected.as_slice()));
    assert!(matches!(rendered.form, Form::Markers(file) if file.kind == FileKind::Regular));

    // Added twice: from an empty base.
    let twice = Conflict::new(Kind::AddedTwice, None, Some(ours), Some(theirs));
    let (rendered, _) = files.render(&twice);
    let expected = urd_text::held_markers(b"", b"1\nours\n3\n", b"1\ntheirs\n3\n").unwrap();
    assert_eq!(rendered.bytes.as_deref(), Some(expected.as_slice()));

    // Shown whole, by kind: no content read, each side beside the path.
    for kind in [
        Kind::KindChanged,
        Kind::Binary,
        Kind::TooLarge,
        Kind::TimeLimit,
    ] {
        let whole = Conflict::new(kind, Some(base), Some(ours), Some(theirs));
        let (rendered, reads) = files.render(&whole);
        assert_eq!(
            rendered.form,
            Form::Sides {
                ours: Some(ours),
                theirs: Some(theirs)
            },
            "{kind}"
        );
        assert_eq!(rendered.bytes, None, "{kind}");
        assert_eq!(reads, 0, "{kind}");
    }

    // A link on a side: its sides beside it, whatever the kind.
    let link = files.put(b"target", FileKind::Symlink);
    let linked = Conflict::new(Kind::BothChanged, Some(base), Some(link), Some(theirs));
    let (rendered, reads) = files.render(&linked);
    assert_eq!(
        rendered.form,
        Form::Sides {
            ours: Some(link),
            theirs: Some(theirs)
        }
    );
    assert_eq!(reads, 0);

    // Files that don't merge as text, of a kind that merges: their sides beside it.
    let zero = files.put(b"\0zero\n", FileKind::Regular);
    let command = Conflict::new(Kind::NeedsCommand, Some(base), Some(zero), Some(theirs));
    let (rendered, _) = files.render(&command);
    assert_eq!(
        rendered.form,
        Form::Sides {
            ours: Some(zero),
            theirs: Some(theirs)
        }
    );
    assert_eq!(rendered.bytes, None);
}

#[test]
fn the_files_written_for_a_conflict_are_named_by_its_path_and_the_sides_suffixes() {
    let file = |byte: u8| File {
        content: ContentId::from_hash(Hash::from_bytes([byte; Hash::LEN])),
        size: u64::from(byte),
        kind: FileKind::Regular,
    };
    let sides = Form::Sides {
        ours: Some(file(1)),
        theirs: None,
    };
    assert_eq!(sides.files(&path("d/a")), [(path("d/a.~ours"), file(1))]);
    assert_eq!(sides.named("a"), [("a.~ours".to_owned(), file(1))]);
    assert_eq!(sides.word(), "sides");
    let markers = Form::Markers(file(2));
    assert_eq!(markers.files(&path("d/a")), [(path("d/a"), file(2))]);
    assert_eq!(markers.word(), "markers");
    // A name grown too long for a path writes no side file.
    let long = "x".repeat(250);
    assert_eq!(sides.named(&long), Vec::new());
}

/// A record of two conflicts: text at `notes.txt` written between markers, binary at
/// `data.bin` written as its sides.
fn record() -> (Record, Vec<u8>) {
    let id = |byte: u8| ConflictId::from_hash(Hash::from_bytes([byte; Hash::LEN]));
    let markers = b"<<<<<<< ours\nuno\n||||||| base\n1\n=======\nONE\n>>>>>>> theirs\n".to_vec();
    let file = |bytes: &[u8]| File {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    };
    let held = [
        (
            path("data.bin"),
            Shown {
                conflict: id(1),
                kind: Kind::Binary,
                form: Form::Sides {
                    ours: Some(file(b"\0ours")),
                    theirs: Some(file(b"\0theirs")),
                },
                why: Vec::new(),
            },
        ),
        (
            path("notes.txt"),
            Shown {
                conflict: id(2),
                kind: Kind::BothChanged,
                form: Form::Markers(file(&markers)),
                why: vec![Why {
                    changeset: "c".repeat(64),
                    change: None,
                    message: "theirs".to_owned(),
                    author: "Ada <ada@example.com>".to_owned(),
                    plans: Vec::new(),
                }],
            },
        ),
    ];
    (
        Record {
            held: held.into_iter().collect(),
        },
        markers,
    )
}

/// How each conflict of `record` stands with `changes`, the file at a path read from
/// `files`.
fn states(record: &Record, changes: &[Change], files: &BTreeMap<RepoPath, Vec<u8>>) -> Vec<State> {
    let held = run(conflict::states(record, changes, |at: &RepoPath, _| {
        std::future::ready(Ok::<_, Infallible>(files[at].clone()))
    }))
    .unwrap();
    held.iter().map(|held| held.state).collect()
}

#[test]
fn a_conflicted_path_is_resolved_once_its_markers_or_its_side_files_are_gone() {
    let (record, markers) = record();
    let regular = |bytes: &[u8]| FileState::of(bytes, FileKind::Regular);
    let unchanged = states(&record, &[], &BTreeMap::new());
    assert_eq!(unchanged, [State::Unresolved, State::Unresolved]);

    // Edited, the markers still there; then without them.
    let mut kept = markers.clone();
    kept.extend_from_slice(b"more\n");
    let edited = |bytes: &[u8]| Change::Modified {
        path: path("notes.txt"),
        was: regular(&markers),
        now: regular(bytes),
    };
    let files = |bytes: &[u8]| [(path("notes.txt"), bytes.to_vec())].into_iter().collect();
    let still = states(&record, &[edited(&kept)], &files(&kept));
    assert_eq!(still, [State::Unresolved, State::Unresolved]);
    let settled = b"uno ONE\n".as_slice();
    let done = states(&record, &[edited(settled)], &files(settled));
    assert_eq!(done, [State::Unresolved, State::Resolved]);

    // Removed, or turned into a link: resolved, nothing read.
    let removed = Change::Removed {
        path: path("notes.txt"),
        was: regular(&markers),
    };
    assert_eq!(
        states(&record, &[removed], &BTreeMap::new()),
        [State::Unresolved, State::Resolved]
    );
    let linked = Change::Modified {
        path: path("notes.txt"),
        was: regular(&markers),
        now: FileState::of(b"elsewhere", FileKind::Symlink),
    };
    assert_eq!(
        states(&record, &[linked], &BTreeMap::new()),
        [State::Unresolved, State::Resolved]
    );

    // The sides: unresolved while one is there, even rewritten.
    let gone = |side: &str| Change::Removed {
        path: path(side),
        was: regular(b"\0side"),
    };
    let rewritten = Change::Modified {
        path: path("data.bin.~theirs"),
        was: regular(b"\0theirs"),
        now: regular(b"\0mine"),
    };
    let one = [gone("data.bin.~ours"), rewritten];
    assert_eq!(
        states(&record, &one, &BTreeMap::new()),
        [State::Unresolved, State::Unresolved]
    );
    let both = [gone("data.bin.~ours"), gone("data.bin.~theirs")];
    let held = run(conflict::states(&record, &both, |_: &RepoPath, _| {
        std::future::ready(Ok::<Vec<u8>, Infallible>(Vec::new()))
    }))
    .unwrap();
    assert_eq!(held[0].state, State::Resolved);
    assert_eq!(held[0].now, None, "nothing at the path");
    assert_eq!(held[1].now, Some(regular(&markers)), "the file as written");
}

#[test]
fn how_each_conflict_stands_asks_only_of_a_file_between_markers_that_changed() {
    let (record, markers) = record();
    let regular = |bytes: &[u8]| FileState::of(bytes, FileKind::Regular);
    let settled = b"uno ONE\n".as_slice();
    let changes = [
        Change::Removed {
            path: path("data.bin.~ours"),
            was: regular(b"\0ours"),
        },
        Change::Modified {
            path: path("notes.txt"),
            was: regular(&markers),
            now: regular(settled),
        },
    ];
    let now_at = |at: &RepoPath| {
        let change = changes.iter().find(|change| change.path() == at)?;
        Some(change.now().copied())
    };
    let mut asked = Vec::new();
    let stands = run(conflict::stands(&record, now_at, |at: &RepoPath, now| {
        asked.push((at.clone(), now));
        std::future::ready(Ok::<_, Infallible>(false))
    }))
    .unwrap();
    assert_eq!(
        stands,
        [
            (State::Unresolved, None),
            (State::Resolved, Some(regular(settled)))
        ]
    );
    assert_eq!(asked, [(path("notes.txt"), regular(settled))]);

    // As the rule of a status says, which reads the file.
    let files = [(path("notes.txt"), settled.to_vec())]
        .into_iter()
        .collect();
    assert_eq!(
        states(&record, &changes, &files),
        stands.iter().map(|(state, _)| *state).collect::<Vec<_>>()
    );

    // Nothing changed: nothing asked; the file between markers as shown.
    let mut asked = 0;
    let stands = run(conflict::stands(
        &record,
        |_: &RepoPath| None,
        |_: &RepoPath, _| {
            asked += 1;
            std::future::ready(Ok::<_, Infallible>(true))
        },
    ))
    .unwrap();
    assert_eq!(asked, 0);
    assert_eq!(
        stands,
        [
            (State::Unresolved, None),
            (State::Unresolved, Some(regular(&markers)))
        ]
    );
}

#[test]
fn a_record_names_its_conflicted_paths_side_files_and_the_changes_that_touch_them() {
    let (record, markers) = record();
    assert_eq!(
        record.holds(&path("data.bin.~ours")),
        Some(&path("data.bin"))
    );
    assert_eq!(
        record.holds(&path("data.bin.~theirs")),
        Some(&path("data.bin"))
    );
    assert_eq!(record.holds(&path("notes.txt")), Some(&path("notes.txt")));
    assert_eq!(record.holds(&path("notes.txt.~ours")), None);
    assert_eq!(record.holds(&path("other")), None);
    assert_eq!(
        record.files().into_keys().collect::<Vec<_>>(),
        [
            path("data.bin.~ours"),
            path("data.bin.~theirs"),
            path("notes.txt")
        ]
    );
    let regular = |bytes: &[u8]| FileState::of(bytes, FileKind::Regular);
    let changes = [
        Change::Removed {
            path: path("data.bin.~ours"),
            was: regular(b"\0ours"),
        },
        Change::Added {
            path: path("new"),
            now: regular(b"n"),
        },
        Change::Modified {
            path: path("notes.txt"),
            was: regular(&markers),
            now: regular(b"x"),
        },
        Change::Removed {
            path: path("data.bin.~theirs"),
            was: regular(b"\0theirs"),
        },
    ];
    assert_eq!(
        record.touched(&changes),
        [path("data.bin"), path("notes.txt")]
    );
    assert_eq!(record.touched(&changes[1..2]), Vec::<RepoPath>::new());
}

#[test]
fn the_words_of_kinds_read_back() {
    for code in 0..8 {
        let kind = Kind::from_code(code).unwrap();
        assert_eq!(conflict::kind_named(kind.word()), Some(kind));
    }
    assert_eq!(conflict::kind_named("both"), None);
    for kind in [FileKind::Regular, FileKind::Executable, FileKind::Symlink] {
        assert_eq!(
            conflict::file_kind_named(conflict::file_kind_word(kind)),
            Some(kind)
        );
    }
    assert_eq!(conflict::file_kind_named("dir"), None);
}
