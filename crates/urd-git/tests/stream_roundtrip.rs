//! Specification of `urd_git::stream`, by property: commands written then read are the same
//! commands, and any stream the reader takes is written and read back to the same commands.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::io::{self, Read as _};

use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use urd_git::oid::Oid;
use urd_git::stream::{
    Alias, Blob, Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Feature,
    HashAlgorithm, Ident, Mark, Modify, Path, ReadError, Reader, RefName, Reset, Revision,
    Signature, SignatureFormat, Tag, Text, Writer,
};
use urd_git::tree::EntryKind;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Command(Command),
    Data(Vec<u8>, bool),
}

fn data_error(error: io::Error) -> ReadError {
    *error.into_inner().unwrap().downcast::<ReadError>().unwrap()
}

fn read(stream: &[u8]) -> Result<Vec<Item>, ReadError> {
    let mut reader = Reader::new(stream);
    let mut items = Vec::new();
    while let Some(command) = reader.next_command()? {
        items.push(Item::Command(command));
        if let Some(mut data) = reader.data() {
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes).map_err(data_error)?;
            items.push(Item::Data(bytes, data.finish()?));
        }
    }
    Ok(items)
}

fn write(items: &[Item]) -> Vec<u8> {
    let mut writer = Writer::new(Vec::new());
    for item in items {
        match item {
            Item::Command(command) => writer.command(command).unwrap(),
            Item::Data(bytes, line_feed) => {
                writer.data(bytes.len() as u64, &mut &bytes[..]).unwrap();
                if *line_feed {
                    writer.line_feed().unwrap();
                }
            }
        }
    }
    writer.finish().unwrap()
}

/// Bytes rich in what the format gives a meaning to: line feeds, `#`, spaces, the letters
/// of `data` and of a delimiter, NUL and bytes above 127.
fn data_bytes() -> impl Strategy<Value = Vec<u8>> {
    let byte = prop_oneof![
        3 => prop::sample::select(b"\n#  datEOF<>\"\\\0\xff".to_vec()),
        2 => any::<u8>(),
    ];
    prop_oneof![
        4 => vec(byte.clone(), 0..40),
        1 => vec(byte, 0..2000),
    ]
}

fn data() -> impl Strategy<Value = Data> {
    (data_bytes(), any::<bool>()).prop_map(|(bytes, line_feed)| Data { bytes, line_feed })
}

/// Bytes of a line: anything but a line feed or a NUL.
fn line_bytes() -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop_oneof![
            3 => prop::sample::select(b" #:<>\"\\=ab\t\x01\x7f\xc3\xa9\xff".to_vec()),
            1 => any::<u8>().prop_filter("a line's byte", |b| *b != b'\n' && *b != 0),
        ],
        0..20,
    )
}

fn text() -> impl Strategy<Value = Text> {
    line_bytes().prop_map(|bytes| Text::new(bytes).unwrap())
}

fn mark() -> impl Strategy<Value = Mark> {
    prop_oneof![
        5 => 1u64..100,
        1 => 1u64..=u64::MAX,
    ]
    .prop_map(|n| Mark::new(n).unwrap())
}

fn oid() -> impl Strategy<Value = Oid> {
    any::<[u8; 20]>().prop_map(Oid::from_sha1)
}

/// Paths with spaces, quotes, backslashes, control bytes and bytes above 127.
fn path() -> impl Strategy<Value = Path> {
    let component = vec(
        prop::sample::select(b"ab .#\"\\\t\n\r\x01\x07\x1b\x7f\x80\xc3\xa9\xff:".to_vec()),
        1..6,
    )
    .prop_filter("not `.` or `..`", |c| c != b"." && c != b"..");
    vec(component, 1..4).prop_map(|components| Path::new(components.join(&b'/')).unwrap())
}

fn ref_name() -> impl Strategy<Value = RefName> {
    prop_oneof![
        prop::sample::select(vec![
            "refs/heads/main",
            "refs/tags/v1.0",
            "refs/notes/commits",
            "main",
            "a/b.c",
            "\u{e9}t\u{e9}",
            "x@y",
        ])
        .prop_map(str::to_owned),
        vec("[a-z0-9_-]{1,6}", 1..4).prop_map(|parts| parts.join("/")),
    ]
    .prop_map(|name| RefName::new(name).unwrap())
}

fn commit_ish() -> impl Strategy<Value = CommitIsh> {
    prop_oneof![
        mark().prop_map(CommitIsh::Mark),
        oid().prop_map(CommitIsh::Id),
        prop_oneof![
            prop::sample::select(vec![
                "refs/heads/main^0",
                "HEAD~2",
                "1f3a0e4",
                "main@{1 day ago}",
                "a b",
                "x:1",
                "inline",
            ])
            .prop_map(|name| name.as_bytes().to_vec()),
            line_bytes().prop_filter("a revision", |bytes| Revision::new(bytes.clone()).is_ok()),
        ]
        .prop_map(|name| CommitIsh::Revision(Revision::new(name).unwrap())),
    ]
}

fn data_ref(inline: bool) -> impl Strategy<Value = DataRef> {
    let reference = prop_oneof![mark().prop_map(DataRef::Mark), oid().prop_map(DataRef::Id)];
    if inline {
        prop_oneof![1 => reference, 1 => Just(DataRef::Inline)].boxed()
    } else {
        reference.boxed()
    }
}

/// A date of the format: in `raw`, seconds with a sign or not and a zone of at most 1400
/// with any number of digits; any zone in `raw-permissive`; any text in `rfc2822`.
fn date(format: DateFormat) -> BoxedStrategy<Vec<u8>> {
    let seconds = prop_oneof![
        any::<i64>().prop_map(|s| s.to_string()),
        (0u64..1 << 34).prop_map(|s| s.to_string()),
        Just(u64::MAX.to_string()),
        Just("0017".to_owned()),
    ];
    let zone = |bound: u64| {
        (any::<bool>(), 0..=bound, 0usize..3).prop_map(|(minus, n, zeros)| {
            format!(
                "{}{}{n:04}",
                if minus { '-' } else { '+' },
                "0".repeat(zeros)
            )
        })
    };
    match format {
        DateFormat::Raw => (seconds, zone(1400))
            .prop_map(|(s, z)| format!("{s} {z}").into_bytes())
            .boxed(),
        DateFormat::RawPermissive => (seconds, zone(u64::from(u32::MAX)))
            .prop_map(|(s, z)| format!("{s} {z}").into_bytes())
            .boxed(),
        DateFormat::Rfc2822 => line_bytes()
            .prop_filter("a date", |d| !d.is_empty())
            .boxed(),
        DateFormat::Now => Just(b"now".to_vec()).boxed(),
    }
}

/// People with a name, an empty name, or none, with spaces in names and emails.
fn ident(format: DateFormat) -> impl Strategy<Value = Ident> {
    let part = vec(
        prop::sample::select(b"abXY .,'-@\xc3\xa9\t\x01\xff".to_vec()),
        0..8,
    );
    (option::of(part.clone()), part, date(format)).prop_map(move |(name, email, date)| {
        Ident::new(name.as_deref(), &email, &date, format).unwrap()
    })
}

fn signature() -> impl Strategy<Value = Signature> {
    (
        prop_oneof![Just(HashAlgorithm::Sha1), Just(HashAlgorithm::Sha256)],
        option::of(prop_oneof![
            Just(SignatureFormat::OpenPgp),
            Just(SignatureFormat::X509),
            Just(SignatureFormat::Ssh),
            Just(SignatureFormat::Unknown),
        ]),
        data(),
    )
        .prop_map(|(algorithm, format, data)| Signature {
            algorithm,
            format,
            data,
        })
}

fn commit(format: DateFormat) -> impl Strategy<Value = Commit> {
    (
        (ref_name(), option::of(mark()), option::of(text())),
        (option::of(ident(format)), ident(format)),
        (vec(signature(), 0..3), option::of(text()), data()),
        (option::of(commit_ish()), vec(commit_ish(), 0..3)),
    )
        .prop_map(
            |(
                (branch, mark, original_oid),
                (author, committer),
                (signatures, encoding, message),
                (from, merges),
            )| Commit {
                branch,
                mark,
                original_oid,
                author,
                committer,
                signatures,
                encoding,
                message,
                from,
                merges,
            },
        )
}

/// A file command, and its data if it is given inline.
fn change() -> impl Strategy<Value = Vec<Item>> {
    let mode = prop_oneof![
        Just(EntryKind::File),
        Just(EntryKind::Executable),
        Just(EntryKind::Symlink),
        Just(EntryKind::Gitlink),
        Just(EntryKind::Directory),
    ];
    let with_data = |change: Change, data: Data| {
        let inline = matches!(
            &change,
            Change::Modify(m) if m.data() == DataRef::Inline
        ) || matches!(
            &change,
            Change::Note {
                data: DataRef::Inline,
                ..
            }
        );
        let mut items = vec![Item::Command(Command::Change(change))];
        if inline {
            items.push(Item::Data(data.bytes, data.line_feed));
        }
        items
    };
    let modify = (mode, data_ref(true), path())
        .prop_filter_map("a gitlink or a directory inline", |(mode, data, path)| {
            Modify::new(mode, data, path).ok().map(Change::Modify)
        });
    let change = prop_oneof![
        4 => modify,
        2 => path().prop_map(Change::Delete),
        1 => (path(), path()).prop_map(|(source, destination)| Change::Copy { source, destination }),
        1 => (path(), path()).prop_map(|(source, destination)| Change::Rename { source, destination }),
        1 => Just(Change::DeleteAll),
        1 => (data_ref(true), commit_ish()).prop_map(|(data, commit)| Change::Note { data, commit }),
    ];
    (change, data()).prop_map(move |(change, data)| with_data(change, data))
}

/// A command that is not a feature, an option or `done`, with the commands and data that go
/// with it.
fn unit(format: DateFormat) -> impl Strategy<Value = Vec<Item>> {
    let blob =
        (option::of(mark()), option::of(text()), data()).prop_map(|(mark, original_oid, data)| {
            vec![
                Item::Command(Command::Blob(Blob { mark, original_oid })),
                Item::Data(data.bytes, data.line_feed),
            ]
        });
    let commit = (commit(format), vec(change(), 0..6)).prop_map(|(commit, changes)| {
        let mut items = vec![Item::Command(Command::Commit(Box::new(commit)))];
        items.extend(changes.into_iter().flatten());
        items
    });
    let tag = (
        ref_name(),
        option::of(mark()),
        commit_ish(),
        option::of(text()),
        option::of(ident(format)),
        data(),
    )
        .prop_map(|(name, mark, from, original_oid, tagger, message)| {
            vec![Item::Command(Command::Tag(Box::new(Tag {
                name,
                mark,
                from,
                original_oid,
                tagger,
                message,
            })))]
        });
    let reset = (ref_name(), option::of(commit_ish()))
        .prop_map(|(branch, from)| vec![Item::Command(Command::Reset(Reset { branch, from }))]);
    let alias = (mark(), commit_ish())
        .prop_map(|(mark, to)| vec![Item::Command(Command::Alias(Alias { mark, to }))]);
    prop_oneof![
        3 => blob,
        4 => commit,
        1 => tag,
        1 => reset,
        1 => alias,
        1 => Just(vec![Item::Command(Command::Checkpoint)]),
        1 => text().prop_map(|t| vec![Item::Command(Command::Progress(t))]),
    ]
}

/// A whole stream: features and options first (the date format among them), then commands,
/// then `done` if a feature asks for it, or sometimes anyway.
fn stream() -> impl Strategy<Value = Vec<Item>> {
    let format = prop_oneof![
        3 => Just(DateFormat::Raw),
        1 => Just(DateFormat::RawPermissive),
        1 => Just(DateFormat::Rfc2822),
        1 => Just(DateFormat::Now),
    ];
    format.prop_flat_map(|format| {
        let declared = if format == DateFormat::Raw {
            option::of(Just(format)).boxed()
        } else {
            Just(Some(format)).boxed()
        };
        let other = vec(
            prop_oneof![
                prop::sample::select(vec!["done", "notes", "force", "relative-marks"])
                    .prop_map(|name| Command::Feature(Feature::new(name.as_bytes(), None).unwrap())),
                Just(Command::Feature(Feature::new(b"export-marks", Some(b"marks=1")).unwrap())),
                text().prop_map(Command::Option),
            ],
            0..3,
        );
        (declared, other, vec(unit(format), 0..10), any::<bool>()).prop_map(
            |(declared, other, units, done)| {
                let mut items: Vec<Item> = declared
                    .map(|format| {
                        Command::Feature(
                            Feature::new(b"date-format", Some(format.name().as_bytes())).unwrap(),
                        )
                    })
                    .into_iter()
                    .chain(other)
                    .map(Item::Command)
                    .collect();
                let done_required = items.iter().any(|item| {
                    matches!(item, Item::Command(Command::Feature(f)) if f.name() == b"done" && f.argument().is_none())
                });
                items.extend(units.into_iter().flatten());
                if done || done_required {
                    items.push(Item::Command(Command::Done));
                }
                items
            },
        )
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The law of the writer: what it writes is read back as the same commands.
    #[test]
    fn commands_written_are_read_back(items in stream()) {
        let written = write(&items);
        let read = read(&written).map_err(|e| TestCaseError::fail(format!("{e}: {}", written.escape_ascii())))?;
        prop_assert_eq!(read, items);
    }
}

/// Pieces of streams: commands, their parts, data, line feeds and comments, which glued at
/// random make streams that are often read, and often refused at an interesting place.
fn stream_bytes() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        prop::sample::select(vec![
            &b"blob\n"[..],
            b"mark :1\n",
            b"mark :2\n",
            b"original-oid x y\n",
            b"data 0\n",
            b"data 3\n",
            b"data 5\n",
            b"data <<EOF\n",
            b"EOF\n",
            b"\n",
            b"# comment\n",
            b"commit refs/heads/main\n",
            b"author A <a> 1 +0000\n",
            b"committer <c> -2 -0100\n",
            b"committer C  <c> 3 +1400\n",
            b"gpgsig sha1 openpgp\n",
            b"gpgsig sha256\n",
            b"encoding latin1\n",
            b"from :1\n",
            b"merge 1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b\n",
            b"merge HEAD~1\n",
            b"M 100644 :1 a b\n",
            b"M 644 inline \"q\\\"\\303\\251\"\n",
            b"M 120000 1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b l\n",
            b"D \"a\\tb\"\n",
            b"C a \"b c\"\n",
            b"R \"a b\" c\n",
            b"deleteall\n",
            b"N inline :1\n",
            b"N :2 main\n",
            b"tag v1\n",
            b"tagger T <t> 4 +0000\n",
            b"reset refs/tags/t\n",
            b"alias\n",
            b"to :1\n",
            b"checkpoint\n",
            b"progress 50%\n",
            b"feature done\n",
            b"feature date-format=rfc2822\n",
            b"option git quiet\n",
            b"done\n",
            b"abc",
            b"\xff\0",
        ])
        .prop_map(<[u8]>::to_vec),
        vec(any::<u8>(), 0..8),
    ];
    vec(piece, 0..30).prop_map(|pieces| pieces.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// The law of the reader, as the fuzz target checks it: whatever it reads is written and
    /// read back to the same commands.
    #[test]
    fn what_is_read_is_written_and_read_back(stream in stream_bytes()) {
        if let Ok(items) = read(&stream) {
            let written = write(&items);
            let again = read(&written).map_err(|e| TestCaseError::fail(format!("{e}: {}", written.escape_ascii())))?;
            prop_assert_eq!(again, items);
        }
    }
}
