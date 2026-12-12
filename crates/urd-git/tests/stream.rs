//! Specification of `urd_git::stream`, by hand: every command and part read from frozen
//! bytes, every refusal with its line, the bytes the writer writes, and streams in the style
//! of other exporters.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::io::{self, Read as _};

use urd_git::oid::Oid;
use urd_git::stream::{
    Alias, Blob, Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Feature,
    HashAlgorithm, Ident, MAX_HELD, MAX_LINE, Mark, Modify, PartError, Path, ReadError,
    ReadErrorKind, Reader, RefName, Reset, Revision, Signature, SignatureFormat, Tag, Text,
    WriteError, Writer,
};
use urd_git::tree::EntryKind;

const ID: &str = "1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b";
const ID2: &str = "77c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8";
const C: &str = "committer C O Mitter <c@x> 1700000100 -0500\n";

/// What a stream gives: a command, or the data that follows one, with whether the optional
/// line feed followed it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Command(Command),
    Data(Vec<u8>, bool),
}

/// The error a reader of a data gave through `io::Error`.
fn data_error(error: io::Error) -> ReadError {
    *error.into_inner().unwrap().downcast::<ReadError>().unwrap()
}

/// Every command and data of `stream`, read to the end.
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

/// The stream of these items.
fn write(items: &[Item]) -> Result<Vec<u8>, WriteError> {
    let mut writer = Writer::new(Vec::new());
    for item in items {
        match item {
            Item::Command(command) => writer.command(command)?,
            Item::Data(bytes, line_feed) => {
                writer.data(bytes.len() as u64, &mut &bytes[..])?;
                if *line_feed {
                    writer.line_feed()?;
                }
            }
        }
    }
    writer.finish()
}

/// The line and the kind of the error reading `stream` gives.
fn refusal(stream: &[u8]) -> (u64, ReadErrorKind) {
    match read(stream) {
        Ok(items) => panic!("read {}: {items:?}", stream.escape_ascii()),
        Err(error) => {
            let line = error.line();
            let kind = match error.kind() {
                ReadErrorKind::Io(e) => panic!("{e}"),
                ReadErrorKind::End { expected } => ReadErrorKind::End { expected },
                ReadErrorKind::Expected { expected } => ReadErrorKind::Expected { expected },
                ReadErrorKind::Part(e) => ReadErrorKind::Part(*e),
                ReadErrorKind::Question { command } => ReadErrorKind::Question { command },
                ReadErrorKind::LongLine => ReadErrorKind::LongLine,
                ReadErrorKind::LongData => ReadErrorKind::LongData,
                ReadErrorKind::LateFeature => ReadErrorKind::LateFeature,
                ReadErrorKind::NoDone => ReadErrorKind::NoDone,
                other => panic!("{other:?}"),
            };
            (line, kind)
        }
    }
}

/// The line of the error reading `stream` gives, checking it is of the kind `is`.
fn refused_at(stream: &[u8], is: impl Fn(&ReadErrorKind) -> bool) -> u64 {
    let (line, kind) = refusal(stream);
    assert!(is(&kind), "{kind:?} for {}", stream.escape_ascii());
    line
}

/// A stream, the line where it is refused, and the kind of refusal.
type Refused = (String, u64, fn(&ReadErrorKind) -> bool);

fn end(kind: &ReadErrorKind) -> bool {
    matches!(kind, ReadErrorKind::End { .. })
}

fn expected(kind: &ReadErrorKind) -> bool {
    matches!(kind, ReadErrorKind::Expected { .. })
}

fn part(error: PartError) -> impl Fn(&ReadErrorKind) -> bool {
    move |kind| matches!(kind, ReadErrorKind::Part(e) if *e == error)
}

fn mark(n: u64) -> Mark {
    Mark::new(n).unwrap()
}

fn id(hex: &str) -> Oid {
    hex.parse().unwrap()
}

fn path(bytes: &[u8]) -> Path {
    Path::new(bytes).unwrap()
}

fn branch(name: &str) -> RefName {
    RefName::new(name).unwrap()
}

fn text(bytes: &[u8]) -> Text {
    Text::new(bytes).unwrap()
}

fn rev(name: &str) -> CommitIsh {
    CommitIsh::Revision(Revision::new(name).unwrap())
}

fn data(bytes: &[u8], line_feed: bool) -> Data {
    Data {
        bytes: bytes.to_vec(),
        line_feed,
    }
}

fn person(name: Option<&str>, email: &str, date: &str) -> Ident {
    Ident::new(
        name.map(str::as_bytes),
        email.as_bytes(),
        date.as_bytes(),
        DateFormat::Raw,
    )
    .unwrap()
}

fn committer() -> Ident {
    person(Some("C O Mitter"), "c@x", "1700000100 -0500")
}

fn modify(mode: EntryKind, data: DataRef, at: &[u8]) -> Item {
    Item::Command(Command::Change(Change::Modify(
        Modify::new(mode, data, path(at)).unwrap(),
    )))
}

/// A commit on `refs/heads/main` by the committer of [`C`], with this message and nothing
/// else.
fn commit(message: Data) -> Commit {
    Commit {
        branch: branch("refs/heads/main"),
        mark: None,
        original_oid: None,
        author: None,
        committer: committer(),
        signatures: vec![],
        encoding: None,
        message,
        from: None,
        merges: vec![],
    }
}

fn cmd(command: Command) -> Item {
    Item::Command(command)
}

fn change(change: Change) -> Item {
    Item::Command(Command::Change(change))
}

fn bytes(data: &[u8], line_feed: bool) -> Item {
    Item::Data(data.to_vec(), line_feed)
}

/// Every command, and every part of each, in one stream.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one stream, then every command it holds"
)]
fn every_command_and_part_is_read() {
    let stream = format!(
        "feature date-format=raw\n\
         feature done\n\
         option git quiet\n\
         blob\n\
         mark :1\n\
         original-oid 0123abc\n\
         data 6\n\
         hello\n\
         \n\
         blob\n\
         data <<EOF\n\
         line one\n\
         EOF\n\
         commit refs/heads/main\n\
         mark :2\n\
         original-oid deadbeef\n\
         author A U Thor <a@x> 1700000000 +0100\n\
         {C}\
         gpgsig sha1 openpgp\n\
         data 9\n\
         signature\n\
         gpgsig sha256\n\
         data 3\n\
         sigencoding ISO-8859-1\n\
         data 8\n\
         message\n\
         from :1\n\
         merge {ID}\n\
         merge refs/heads/other^0\n\
         M 100644 :1 a/file\n\
         M 755 {ID} with space\n\
         M 120000 inline link\n\
         data 6\n\
         targetM 160000 {ID} sub\n\
         M 040000 {ID2} dir\n\
         M 644 inline \"q\\\"uoted\"\n\
         data <<END\n\
         END\n\
         \n\
         D gone\n\
         C \"a b\" c\n\
         R c \"d\\te\"\n\
         deleteall\n\
         N :1 :2\n\
         N inline refs/heads/main\n\
         data 4\n\
         note\n\
         \n\
         tag v1.0\n\
         mark :3\n\
         from :2\n\
         original-oid 77c0\n\
         tagger T A Gger <t@x> 1700000200 +0000\n\
         data 7\n\
         release\
         reset refs/heads/topic\n\
         from refs/heads/main\n\
         \n\
         reset refs/tags/light\n\
         alias\n\
         mark :4\n\
         to :2\n\
         \n\
         checkpoint\n\
         \n\
         progress half way\n\
         done\n"
    );
    let main = Commit {
        branch: branch("refs/heads/main"),
        mark: Some(mark(2)),
        original_oid: Some(text(b"deadbeef")),
        author: Some(person(Some("A U Thor"), "a@x", "1700000000 +0100")),
        committer: committer(),
        signatures: vec![
            Signature {
                algorithm: HashAlgorithm::Sha1,
                format: Some(SignatureFormat::OpenPgp),
                data: data(b"signature", true),
            },
            Signature {
                algorithm: HashAlgorithm::Sha256,
                format: None,
                data: data(b"sig", false),
            },
        ],
        encoding: Some(text(b"ISO-8859-1")),
        message: data(b"message\n", false),
        from: Some(CommitIsh::Mark(mark(1))),
        merges: vec![CommitIsh::Id(id(ID)), rev("refs/heads/other^0")],
    };
    let expected = vec![
        cmd(Command::Feature(
            Feature::new(b"date-format", Some(b"raw")).unwrap(),
        )),
        cmd(Command::Feature(Feature::new(b"done", None).unwrap())),
        cmd(Command::Option(text(b"git quiet"))),
        cmd(Command::Blob(Blob {
            mark: Some(mark(1)),
            original_oid: Some(text(b"0123abc")),
        })),
        bytes(b"hello\n", true),
        cmd(Command::Blob(Blob::default())),
        bytes(b"line one\n", false),
        cmd(Command::Commit(Box::new(main))),
        modify(EntryKind::File, DataRef::Mark(mark(1)), b"a/file"),
        modify(EntryKind::Executable, DataRef::Id(id(ID)), b"with space"),
        modify(EntryKind::Symlink, DataRef::Inline, b"link"),
        bytes(b"target", false),
        modify(EntryKind::Gitlink, DataRef::Id(id(ID)), b"sub"),
        modify(EntryKind::Directory, DataRef::Id(id(ID2)), b"dir"),
        modify(EntryKind::File, DataRef::Inline, b"q\"uoted"),
        bytes(b"", true),
        change(Change::Delete(path(b"gone"))),
        change(Change::Copy {
            source: path(b"a b"),
            destination: path(b"c"),
        }),
        change(Change::Rename {
            source: path(b"c"),
            destination: path(b"d\te"),
        }),
        change(Change::DeleteAll),
        change(Change::Note {
            data: DataRef::Mark(mark(1)),
            commit: CommitIsh::Mark(mark(2)),
        }),
        change(Change::Note {
            data: DataRef::Inline,
            commit: rev("refs/heads/main"),
        }),
        bytes(b"note", true),
        cmd(Command::Tag(Box::new(Tag {
            name: branch("v1.0"),
            mark: Some(mark(3)),
            from: CommitIsh::Mark(mark(2)),
            original_oid: Some(text(b"77c0")),
            tagger: Some(person(Some("T A Gger"), "t@x", "1700000200 +0000")),
            message: data(b"release", false),
        }))),
        cmd(Command::Reset(Reset {
            branch: branch("refs/heads/topic"),
            from: Some(rev("refs/heads/main")),
        })),
        cmd(Command::Reset(Reset {
            branch: branch("refs/tags/light"),
            from: None,
        })),
        cmd(Command::Alias(Alias {
            mark: mark(4),
            to: CommitIsh::Mark(mark(2)),
        })),
        cmd(Command::Checkpoint),
        cmd(Command::Progress(text(b"half way"))),
        cmd(Command::Done),
    ];
    let items = read(stream.as_bytes()).unwrap();
    assert_eq!(items, expected);

    // Written, and read again: the same commands.
    let written = write(&items).unwrap();
    assert_eq!(
        read(&written).unwrap(),
        expected,
        "{}",
        written.escape_ascii()
    );
}

#[test]
fn the_reader_says_its_line_and_date_format() {
    let stream = b"feature date-format=rfc2822\nblob\ndata 5\na\nb\nc\ncommit refs/heads/x\n\
        committer C <c@x> Tue Feb 6 11:22:18 2007 -0500\ndata 0\n";
    let mut reader = Reader::new(&stream[..]);
    assert_eq!(reader.line(), 1);
    assert_eq!(reader.date_format(), DateFormat::Raw);
    reader.next_command().unwrap();
    assert_eq!(reader.date_format(), DateFormat::Rfc2822);
    assert_eq!(reader.line(), 2);
    reader.next_command().unwrap();
    // The data's bytes hold line feeds: they count as lines of the stream.
    reader.data().unwrap().finish().unwrap();
    assert_eq!(reader.line(), 7);
    let Some(Command::Commit(commit)) = reader.next_command().unwrap() else {
        panic!("not a commit");
    };
    assert_eq!(commit.committer.date(), b"Tue Feb 6 11:22:18 2007 -0500");
    assert_eq!(commit.committer.raw_date(), None);
    assert_eq!(reader.next_command().unwrap(), None);
    assert_eq!(reader.line(), 10);
}

/// The line each command starts at, whatever the reader had to read past it: the lines of a
/// commit's header and of its message, a comment, an empty line, the data that follows a
/// file given inline.
#[test]
fn the_reader_says_where_each_command_starts() {
    let stream = format!(
        "blob\nmark :1\ndata 4\na\nb\n\n# a comment\ncommit refs/heads/x\nmark :2\n{C}\
         data 3\nm\n\nfrom :1\nmerge :1\nM 100644 :1 f\nM 100644 inline g\ndata 2\ng\n\
         D f\n\nreset refs/heads/y\nfrom :2\n\ntag t\nfrom :2\n\
         tagger T <t@x> 1700000000 +0000\ndata 0\ndone\n"
    );
    let mut reader = Reader::new(stream.as_bytes());
    assert_eq!(reader.command_line(), None);
    let mut starts = Vec::new();
    while let Some(command) = reader.next_command().unwrap() {
        starts.push((command_name(&command), reader.command_line()));
    }
    assert_eq!(
        starts,
        [
            ("blob", Some(1)),
            ("commit", Some(8)),
            ("M", Some(16)),
            ("M", Some(17)),
            ("D", Some(20)),
            ("reset", Some(22)),
            ("tag", Some(25)),
            ("done", Some(29)),
        ]
    );
}

/// The name of a command, to tell them apart in a test.
fn command_name(command: &Command) -> &'static str {
    match command {
        Command::Blob(_) => "blob",
        Command::Commit(_) => "commit",
        Command::Change(Change::Modify(_)) => "M",
        Command::Change(Change::Delete(_)) => "D",
        Command::Change(_) => "another change",
        Command::Tag(_) => "tag",
        Command::Reset(_) => "reset",
        Command::Done => "done",
        _ => "another command",
    }
}

#[test]
fn data_comes_in_both_forms_with_or_without_a_line_feed_after() {
    let blob = || cmd(Command::Blob(Blob::default()));
    let cases: Vec<(&[u8], Vec<u8>, bool)> = vec![
        (b"data 0\n", vec![], false),
        (b"data 0\n\n", vec![], true),
        (b"data 3\nabc", b"abc".to_vec(), false),
        (b"data 3\nabc\n", b"abc".to_vec(), true),
        (b"data 4\nabc\n", b"abc\n".to_vec(), false),
        (b"data 4\nabc\n\n", b"abc\n".to_vec(), true),
        (b"data 006\nab\ncde", b"ab\ncde".to_vec(), false),
        // Bytes that look like commands are data.
        (
            b"data 13\ndone\n# not a\n\n",
            b"done\n# not a\n".to_vec(),
            true,
        ),
        (b"data <<EOF\nEOF\n", vec![], false),
        (b"data <<EOF\nEOF\n\n", vec![], true),
        (b"data <<EOF\nabc\nEOF\n", b"abc\n".to_vec(), false),
        (b"data <<EOF\n\nEOF\n\n", b"\n".to_vec(), true),
        // Only a line that is the delimiter alone ends the data.
        (
            b"data <<EOF\nEOFX\n EOF\nEOF \nEOF\r\nEO\nEOF\n",
            b"EOFX\n EOF\nEOF \nEOF\r\nEO\n".to_vec(),
            false,
        ),
        (b"data <<a b\na\na b\n", b"a\n".to_vec(), false),
        // An empty delimiter ends at the first empty line.
        (b"data <<\nabc\n\n", b"abc\n".to_vec(), false),
    ];
    for (form, bytes, line_feed) in cases {
        let stream = [b"blob\n", form, b"done\n"].concat();
        assert_eq!(
            read(&stream).unwrap(),
            [
                blob(),
                Item::Data(bytes.clone(), line_feed),
                cmd(Command::Done)
            ],
            "{}",
            stream.escape_ascii()
        );
        // The same, held whole as the message of a commit.
        let stream = [b"commit refs/heads/main\n", C.as_bytes(), form, b"done\n"].concat();
        assert_eq!(
            read(&stream).unwrap(),
            [
                cmd(Command::Commit(Box::new(commit(Data { bytes, line_feed })))),
                cmd(Command::Done)
            ],
            "{}",
            stream.escape_ascii()
        );
    }
}

#[test]
fn a_data_says_its_count_and_can_be_left_unread() {
    let stream = b"blob\ndata 5\nab\ncd\nblob\ndata <<X\nab\nX\nprogress p\n";
    let mut reader = Reader::new(&stream[..]);
    reader.next_command().unwrap();
    assert_eq!(reader.data().unwrap().count(), Some(5));
    reader.next_command().unwrap();
    {
        let mut data = reader.data().unwrap();
        assert_eq!(data.count(), None);
        let mut first = [0; 1];
        data.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"a");
    }
    // The rest of the data is skipped.
    assert_eq!(
        reader.next_command().unwrap(),
        Some(Command::Progress(text(b"p")))
    );
    assert!(reader.data().is_none());
    assert_eq!(reader.next_command().unwrap(), None);
}

#[test]
fn line_feeds_after_commands_are_optional() {
    let stream = format!(
        "reset refs/heads/a\n\nreset refs/heads/b\nfrom :1\n\ncheckpoint\n\nprogress p\n\n\
         alias\n\nmark :1\nto :2\n\ncommit refs/heads/main\n{C}data 0\n\n\n\
         commit refs/heads/main\n{C}data 0\nD f\n\nblob\ndata 0\n\ndone\n"
    );
    let main = |line_feed| cmd(Command::Commit(Box::new(commit(data(b"", line_feed)))));
    assert_eq!(
        read(stream.as_bytes()).unwrap(),
        [
            cmd(Command::Reset(Reset {
                branch: branch("refs/heads/a"),
                from: None
            })),
            cmd(Command::Reset(Reset {
                branch: branch("refs/heads/b"),
                from: Some(CommitIsh::Mark(mark(1)))
            })),
            cmd(Command::Checkpoint),
            cmd(Command::Progress(text(b"p"))),
            cmd(Command::Alias(Alias {
                mark: mark(1),
                to: CommitIsh::Mark(mark(2))
            })),
            // The line feed of the data, then the one that ends the commit.
            main(true),
            main(false),
            change(Change::Delete(path(b"f"))),
            cmd(Command::Blob(Blob::default())),
            bytes(b"", true),
            cmd(Command::Done),
        ]
    );
    // An empty line where a command should start is not one.
    let after = |extra: &str| format!("commit refs/heads/main\n{C}data 0\nD f\n\n{extra}");
    assert_eq!(refused_at(after("\n").as_bytes(), expected), 6);
    assert_eq!(
        refused_at(
            format!("commit refs/heads/main\n{C}data 0\n\n\n\n").as_bytes(),
            expected
        ),
        6
    );
    assert_eq!(refused_at(b"checkpoint\n\n\n", expected), 3);
}

#[test]
fn comments_are_skipped_wherever_git_skips_them() {
    let stream = format!(
        "# a comment\nblob\n#\nmark :1\n# in a blob\ndata 10\n# is data\n\
         commit refs/heads/main\n# x\n{C}# y\ndata 0\n# z\nfrom :1\n# w\nM 644 :1 f\n# v\n\
         M 644 inline g\n# u\ndata 0\n# t\n\
         reset refs/heads/b\n# s\n\ndone\n"
    );
    assert_eq!(
        read(stream.as_bytes()).unwrap(),
        [
            cmd(Command::Blob(Blob {
                mark: Some(mark(1)),
                original_oid: None
            })),
            bytes(b"# is data\n", false),
            cmd(Command::Commit(Box::new(Commit {
                from: Some(CommitIsh::Mark(mark(1))),
                ..commit(data(b"", false))
            }))),
            modify(EntryKind::File, DataRef::Mark(mark(1)), b"f"),
            modify(EntryKind::File, DataRef::Inline, b"g"),
            bytes(b"", false),
            cmd(Command::Reset(Reset {
                branch: branch("refs/heads/b"),
                from: None
            })),
            cmd(Command::Done),
        ]
    );
    // A comment is a command for git's rule that features and options come first.
    assert_eq!(
        refused_at(b"# hello\nfeature done\ndone\n", |k| matches!(
            k,
            ReadErrorKind::LateFeature
        )),
        2
    );
    assert_eq!(
        refused_at(b"option git quiet\n# c\noption git stats\n", |k| matches!(
            k,
            ReadErrorKind::LateFeature
        )),
        3
    );
}

#[test]
fn nothing_after_done_is_read() {
    assert_eq!(
        read(b"done\nnot a command\0\xff").unwrap(),
        [cmd(Command::Done)]
    );
    assert_eq!(
        read(b"feature done\ndone\n").unwrap(),
        [
            cmd(Command::Feature(Feature::new(b"done", None).unwrap())),
            cmd(Command::Done)
        ]
    );
    let line = refused_at(b"feature done\nblob\ndata 0\n", |k| {
        matches!(k, ReadErrorKind::NoDone)
    });
    assert_eq!(line, 4);
}

#[test]
fn quoted_paths_take_every_escape_git_writes() {
    // Each escape, and the byte it stands for.
    let escapes: [(&[u8], &[u8]); 15] = [
        (br"\a", b"\x07"),
        (br"\b", b"\x08"),
        (br"\t", b"\t"),
        (br"\n", b"\n"),
        (br"\v", b"\x0b"),
        (br"\f", b"\x0c"),
        (br"\r", b"\r"),
        (br#"\""#, b"\""),
        (br"\\", b"\\"),
        (br"\001", b"\x01"),
        (br"\037", b"\x1f"),
        (br"\177", b"\x7f"),
        (br"\303\251", "\u{e9}".as_bytes()),
        (br"\377", b"\xff"),
        (br"\101", b"A"),
    ];
    for (escape, byte) in escapes {
        let quoted = [&b"\"x"[..], escape, b"y\""].concat();
        let expected = [&b"x"[..], byte, b"y"].concat();
        let stream = [
            b"commit refs/heads/main\n",
            C.as_bytes(),
            b"data 0\nD ",
            &quoted,
            b"\nR ",
            &quoted,
            b" ",
            &quoted,
            b"\n",
        ]
        .concat();
        assert_eq!(
            read(&stream).unwrap()[1..],
            [
                change(Change::Delete(path(&expected))),
                change(Change::Rename {
                    source: path(&expected),
                    destination: path(&expected),
                }),
            ],
            "{}",
            escape.escape_ascii()
        );
    }

    // Bytes that need no escape are taken as they are inside quotes, and outside them a
    // path is bytes to the end of the line, or to a space for a source.
    let stream = format!(
        "commit refs/heads/main\n{C}data 0\nD \"a b\x01\x7f\u{e9}\"\nD a \"b\" c \nD a\\b\
         \nC a b c\nC \"a b\" c d\nR a\"b c\n"
    );
    assert_eq!(
        read(stream.as_bytes()).unwrap()[1..],
        [
            change(Change::Delete(path("a b\x01\x7f\u{e9}".as_bytes()))),
            change(Change::Delete(path(b"a \"b\" c "))),
            change(Change::Delete(path(b"a\\b"))),
            change(Change::Copy {
                source: path(b"a"),
                destination: path(b"b c")
            }),
            change(Change::Copy {
                source: path(b"a b"),
                destination: path(b"c d")
            }),
            change(Change::Rename {
                source: path(b"a\"b"),
                destination: path(b"c")
            }),
        ]
    );
}

#[test]
fn people_are_read_as_git_reads_them() {
    let cases: [(&str, Option<&str>, &str, &str); 7] = [
        (
            "A U Thor <a@x> 1700000000 +0100",
            Some("A U Thor"),
            "a@x",
            "1700000000 +0100",
        ),
        // No name, and an empty name: git makes the same commit of both.
        ("<a@x> 1700000000 +0100", None, "a@x", "1700000000 +0100"),
        (
            " <a@x> 1700000000 +0100",
            Some(""),
            "a@x",
            "1700000000 +0100",
        ),
        ("A  <a@x> 1 +0000", Some("A "), "a@x", "1 +0000"),
        ("Ab Cd <> -5 -0000", Some("Ab Cd"), "", "-5 -0000"),
        ("N <a b@x> 0017 +051", Some("N"), "a b@x", "0017 +051"),
        (
            "N <e> 18446744073709551615 +1400",
            Some("N"),
            "e",
            "18446744073709551615 +1400",
        ),
    ];
    for (line, name, email, date) in cases {
        let stream = format!("commit refs/heads/main\ncommitter {line}\ndata 0\n");
        let items = read(stream.as_bytes()).unwrap();
        let [Item::Command(Command::Commit(commit))] = &items[..] else {
            panic!("{items:?}");
        };
        let person = &commit.committer;
        assert_eq!(person.name(), name.map(str::as_bytes), "{line}");
        assert_eq!(person.email(), email.as_bytes());
        assert_eq!(person.date(), date.as_bytes());
        assert_eq!(read(&write(&items).unwrap()).unwrap(), items);
    }

    let person = person(Some("A"), "a@x", "-1700000000 -0130");
    assert_eq!(person.raw_date(), Some((-1_700_000_000, &b"-0130"[..])));
    let far = Ident::new(None, b"e", b"18446744073709551615 +0000", DateFormat::Raw).unwrap();
    assert_eq!(far.raw_date(), None);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the cases of each format, side by side"
)]
fn dates_are_checked_in_the_stream_s_format() {
    let raw_ok: [&[u8]; 7] = [
        b"0 +0000",
        b"1700000000 +0100",
        b"-1 -1400",
        b"1 +1400",
        b"1 +00001400",
        b"18446744073709551615 +0",
        b"1 -0",
    ];
    for date in raw_ok {
        assert_eq!(
            DateFormat::Raw.check(date),
            Ok(()),
            "{}",
            date.escape_ascii()
        );
        assert_eq!(DateFormat::RawPermissive.check(date), Ok(()));
    }
    // Where each goes wrong, in `raw`.
    let raw_bad: [(&[u8], usize); 15] = [
        (b"", 0),
        (b"1", 1),
        (b"1 ", 2),
        (b"1 +", 3),
        (b"1 +1401", 2),
        (b"1 +051800", 2),
        (b"1 0000", 2),
        (b"1  +0000", 2),
        (b" 1 +0000", 0),
        (b"+1 +0000", 0),
        (b"x +0000", 0),
        (b"1 +00a0", 5),
        (b"1 +0000 ", 7),
        (b"18446744073709551616 +0000", 0),
        (b"- +0000", 1),
    ];
    for (date, at) in raw_bad {
        let error = Err(PartError::Date { at });
        assert_eq!(
            DateFormat::Raw.check(date),
            error,
            "{}",
            date.escape_ascii()
        );
    }
    // Without the bound on the zone.
    assert_eq!(DateFormat::RawPermissive.check(b"1 +051800"), Ok(()));
    assert_eq!(
        DateFormat::RawPermissive.check(b"1 +0x10"),
        Err(PartError::Date { at: 4 })
    );
    assert_eq!(DateFormat::Now.check(b"now"), Ok(()));
    assert_eq!(
        DateFormat::Now.check(b"1 +0000"),
        Err(PartError::Date { at: 0 })
    );
    assert_eq!(DateFormat::Rfc2822.check(b"Tue Feb 6 2007"), Ok(()));
    assert_eq!(
        DateFormat::Rfc2822.check(b""),
        Err(PartError::Date { at: 0 })
    );
    assert_eq!(
        DateFormat::Rfc2822.check(b"a\0b"),
        Err(PartError::Date { at: 1 })
    );

    // Read in the format the stream declares.
    let stream = |format: &str, date: &str| {
        format!(
            "feature date-format={format}\ncommit refs/heads/x\ncommitter C <c@x> {date}\ndata 0\n"
        )
    };
    assert!(read(stream("raw-permissive", "1 +051800").as_bytes()).is_ok());
    assert!(read(stream("now", "now").as_bytes()).is_ok());
    assert!(read(stream("rfc2822", "6 Feb 2007 11:22:18 -0500").as_bytes()).is_ok());
    assert_eq!(
        refused_at(
            stream("raw", "1 +051800").as_bytes(),
            part(PartError::Date { at: 2 })
        ),
        3
    );
    assert_eq!(
        refused_at(
            stream("now", "1 +0000").as_bytes(),
            part(PartError::Date { at: 0 })
        ),
        3
    );
    assert_eq!(
        refused_at(
            b"feature date-format=iso\n",
            part(PartError::Feature { at: 0 })
        ),
        1
    );
    for (name, format) in [
        ("raw", DateFormat::Raw),
        ("raw-permissive", DateFormat::RawPermissive),
        ("rfc2822", DateFormat::Rfc2822),
        ("now", DateFormat::Now),
    ] {
        assert_eq!(DateFormat::from_name(name.as_bytes()), Some(format));
        assert_eq!(format.name(), name);
        let feature = Feature::new(b"date-format", Some(name.as_bytes())).unwrap();
        assert_eq!(feature.date_format(), Some(format));
    }
    assert_eq!(DateFormat::from_name(b"Raw"), None);
    assert_eq!(Feature::new(b"done", None).unwrap().date_format(), None);
}

#[test]
fn commit_ishes_keep_the_kind_of_name_they_were() {
    let upper = ID.to_ascii_uppercase();
    let stream = format!(
        "reset refs/heads/a\nfrom :12\nreset refs/heads/a\nfrom {ID}\nreset refs/heads/a\n\
         from {upper}\nreset refs/heads/a\nfrom 1f3a0e4\nreset refs/heads/a\nfrom refs/heads/b\
         \nreset refs/heads/a\nfrom main@{{1 day ago}}\nreset refs/heads/a\nfrom 0000000000000000000000000000000000000000\n"
    );
    let froms: Vec<CommitIsh> = read(stream.as_bytes())
        .unwrap()
        .into_iter()
        .map(|item| match item {
            Item::Command(Command::Reset(Reset {
                from: Some(from), ..
            })) => from,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        froms,
        [
            CommitIsh::Mark(mark(12)),
            CommitIsh::Id(id(ID)),
            CommitIsh::Id(id(ID)),
            rev("1f3a0e4"),
            rev("refs/heads/b"),
            rev("main@{1 day ago}"),
            CommitIsh::Id(Oid::from_sha1([0; 20])),
        ]
    );
}

#[test]
fn the_commands_that_ask_git_are_refused_with_their_line() {
    let question = |command: &'static str| move |kind: &ReadErrorKind| matches!(kind, ReadErrorKind::Question { command: c } if *c == command);
    assert_eq!(
        refused_at(b"blob\ndata 0\nget-mark :1\n", question("get-mark")),
        3
    );
    assert_eq!(refused_at(b"cat-blob :1\n", question("cat-blob")), 1);
    assert_eq!(refused_at(b"ls :1 a\n", question("ls")), 1);
    let in_commit = |line: &str| format!("commit refs/heads/main\n{C}data 2\na\n\nD a\n{line}\n");
    assert_eq!(
        refused_at(in_commit("ls \"a\"").as_bytes(), question("ls")),
        7
    );
    assert_eq!(
        refused_at(in_commit("cat-blob :1").as_bytes(), question("cat-blob")),
        7
    );
    // Before the data of a file given inline.
    assert_eq!(
        refused_at(
            in_commit("M 644 inline f\ncat-blob :1\ndata 0").as_bytes(),
            question("cat-blob")
        ),
        8
    );
}

#[test]
fn a_stream_cut_short_is_refused_where_it_ends() {
    let commit = format!("commit refs/heads/main\nmark :1\n{C}data 3\nabc");
    let cases: Vec<(String, u64)> = vec![
        ("commit refs/heads/main\nmark :1\n".to_owned(), 3),
        (format!("commit refs/heads/main\n{C}"), 3),
        (format!("commit refs/heads/main\n{C}data 3\nab"), 4),
        (format!("{commit}\nM 644 inline f\ndata 10\n0123\n56"), 9),
        (format!("{commit}\nM 644 inline f\n"), 7),
        (format!("{commit}\nM 644 :1 a/b"), 6),
        (
            format!("commit refs/heads/main\n{C}gpgsig sha1 openpgp\n"),
            4,
        ),
        ("blob\ndata <<EOF\nabc\n".to_owned(), 4),
        ("blob\ndata <<EOF\nabc\nEOF".to_owned(), 4),
        ("blob\ndata <<EOF\nabc\nEO".to_owned(), 4),
        ("blob\n".to_owned(), 2),
        ("blob\nmark :1\n".to_owned(), 3),
        ("tag v1\nfrom :1\n".to_owned(), 3),
        ("alias\nmark :1\n".to_owned(), 3),
        ("progress".to_owned(), 1),
        ("checkpoint".to_owned(), 1),
        ("done".to_owned(), 1),
    ];
    for (stream, line) in cases {
        assert_eq!(refused_at(stream.as_bytes(), end), line, "{stream:?}");
    }
    // A commit may end the stream, after its message or any file command.
    assert!(read(commit.as_bytes()).is_ok());
    assert!(read(format!("{commit}\nfrom :1\nmerge :2\n").as_bytes()).is_ok());
    assert!(read(format!("{commit}\nM 644 inline f\ndata 1\nx").as_bytes()).is_ok());
}

#[test]
fn every_refusal_says_its_line() {
    let commit = format!("commit refs/heads/main\nmark :1\n{C}data 0\n");
    // Line 5 is the first after `commit`.
    let after = |line: &str| format!("{commit}{line}\n");
    let cases: Vec<Refused> = vec![
        ("hello\n".to_owned(), 1, expected),
        ("blob\ndata 0\n\n\n".to_owned(), 4, expected),
        ("blob\ndata x\n".to_owned(), 2, expected),
        ("blob\ndata 12x\n".to_owned(), 2, expected),
        ("blob\ndata\n".to_owned(), 2, expected),
        ("blob\nmark :0\ndata 0\n".to_owned(), 2, expected),
        ("blob\nmark :x\ndata 0\n".to_owned(), 2, expected),
        ("blob\nmark :1x\ndata 0\n".to_owned(), 2, expected),
        ("blob\nmark 1\ndata 0\n".to_owned(), 2, expected),
        (
            "blob\nmark :18446744073709551616\ndata 0\n".to_owned(),
            2,
            expected,
        ),
        (
            "blob\noriginal-oid x\nmark :1\ndata 0\n".to_owned(),
            3,
            expected,
        ),
        ("commit refs/heads/main\ndata 0\n".to_owned(), 2, expected),
        (
            format!("commit refs/heads/main\n{C}author A <a> 1 +0000\ndata 0\n"),
            3,
            expected,
        ),
        (
            format!("commit refs/heads/main\n{C}encoding x\ngpgsig sha1 ssh\n"),
            4,
            expected,
        ),
        ("tag v1\ndata 0\n".to_owned(), 2, expected),
        ("tag v1\nfrom :1\nfrom :2\ndata 0\n".to_owned(), 3, expected),
        ("alias\nto :1\n".to_owned(), 2, expected),
        ("alias\nmark :1\nfrom :1\n".to_owned(), 3, expected),
        ("reset refs/heads/a\nfrom :0\n".to_owned(), 2, expected),
        ("reset refs/heads/a\nfrom :1 \n".to_owned(), 2, expected),
        ("M 644 :1 f\n".to_owned(), 1, expected),
        ("deleteall\n".to_owned(), 1, expected),
        ("progress\n".to_owned(), 1, expected),
        ("blob \n".to_owned(), 1, expected),
        ("done \n".to_owned(), 1, expected),
        (after("M 777 :1 f"), 5, expected),
        (after("M 100664 :1 f"), 5, expected),
        (after("M 1100644 :1 f"), 5, expected),
        (after("M 100644 :1"), 5, expected),
        (after("M 100644 1f3a f"), 5, expected),
        (after(&format!("M 100644 {ID}f")), 5, expected),
        (after("M 100644 inline"), 5, expected),
        (after("M  100644 :1 f"), 5, expected),
        (after("M 100644 :1 f\nM 100644 inline g\nD x"), 7, expected),
        (after("N :1"), 5, expected),
        (after("N :1 "), 5, |k| {
            matches!(k, ReadErrorKind::Part(PartError::Revision { at: 0 }))
        }),
        (after("C a"), 5, expected),
        (after("C \"a\"b c"), 5, expected),
        (after("D \"a\"b"), 5, expected),
        (after("D \"a"), 5, expected),
        (after("D \"a\\qb\""), 5, expected),
        (after("D \"a\\400\""), 5, expected),
        (after("D \"a\\08\""), 5, expected),
        (after("D \"a\\0\""), 5, expected),
        (after("deleteall x"), 5, expected),
        // Lines after a data count the data's lines.
        ("blob\ndata 5\na\nb\nc\nnope\n".to_owned(), 6, expected),
        ("blob\ndata <<E\na\nb\nE\n\nnope\n".to_owned(), 7, expected),
    ];
    for (stream, line, is) in cases {
        assert_eq!(refused_at(stream.as_bytes(), is), line, "{stream:?}");
    }
}

#[test]
fn parts_git_would_refuse_are_refused_with_their_line() {
    let commit = format!("commit refs/heads/main\nmark :1\n{C}data 0\n");
    let after = |line: &str| format!("{commit}{line}\n");
    let cases: Vec<(String, u64, PartError)> = vec![
        (
            "commit refs/heads/a..b\n".to_owned(),
            1,
            PartError::RefName { at: 12 },
        ),
        ("commit a b\n".to_owned(), 1, PartError::RefName { at: 1 }),
        ("commit \n".to_owned(), 1, PartError::RefName { at: 0 }),
        (
            "reset refs/heads/\n".to_owned(),
            1,
            PartError::RefName { at: 11 },
        ),
        (
            "tag x.lock\nfrom :1\ndata 0\n".to_owned(),
            1,
            PartError::RefName { at: 1 },
        ),
        (
            "commit refs/heads/main\ncommitter C <c> x\ndata 0\n".to_owned(),
            2,
            PartError::Date { at: 0 },
        ),
        (
            "commit refs/heads/main\ncommitter C<c> 1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Name { at: 1 },
        ),
        (
            "commit refs/heads/main\ncommitter C > <c> 1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Name { at: 2 },
        ),
        (
            "commit refs/heads/main\ncommitter C c 1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Email { at: 11 },
        ),
        (
            "commit refs/heads/main\ncommitter C <c<d> 1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Email { at: 1 },
        ),
        (
            "commit refs/heads/main\ncommitter C <c>1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Email { at: 1 },
        ),
        (
            "commit refs/heads/main\ncommitter C\0 <c> 1 +0000\ndata 0\n".to_owned(),
            2,
            PartError::Name { at: 1 },
        ),
        (after("D a//b"), 5, PartError::Path { at: 2 }),
        (after("D /a"), 5, PartError::Path { at: 0 }),
        (after("D a/"), 5, PartError::Path { at: 2 }),
        (after("D ./a"), 5, PartError::Path { at: 0 }),
        (after("D a/.."), 5, PartError::Path { at: 2 }),
        (after("D \"\""), 5, PartError::Path { at: 0 }),
        (after("D \"a\\000b\""), 5, PartError::Path { at: 1 }),
        (after("M 160000 inline g"), 5, PartError::Inline),
        (after("M 040000 inline d"), 5, PartError::Inline),
        ("feature =x\n".to_owned(), 1, PartError::Feature { at: 0 }),
        (
            "feature date-format\n".to_owned(),
            1,
            PartError::Feature { at: 0 },
        ),
        ("progress a\0b\n".to_owned(), 1, PartError::Text { at: 1 }),
    ];
    for (stream, line, error) in cases {
        assert_eq!(
            refused_at(stream.as_bytes(), part(error)),
            line,
            "{stream:?}"
        );
    }
}

#[test]
fn a_signature_is_read_in_both_forms_and_checked() {
    let stream =
        |header: &str| format!("commit refs/heads/main\n{C}{header}\ndata 3\nsig\ndata 0\n");
    for (header, algorithm, format) in [
        (
            "gpgsig sha1 openpgp",
            HashAlgorithm::Sha1,
            Some(SignatureFormat::OpenPgp),
        ),
        (
            "gpgsig sha256 x509",
            HashAlgorithm::Sha256,
            Some(SignatureFormat::X509),
        ),
        (
            "gpgsig sha1 ssh",
            HashAlgorithm::Sha1,
            Some(SignatureFormat::Ssh),
        ),
        (
            "gpgsig sha1 unknown",
            HashAlgorithm::Sha1,
            Some(SignatureFormat::Unknown),
        ),
        ("gpgsig sha1", HashAlgorithm::Sha1, None),
        ("gpgsig sha256", HashAlgorithm::Sha256, None),
    ] {
        let items = read(stream(header).as_bytes()).unwrap();
        let [Item::Command(Command::Commit(commit))] = &items[..] else {
            panic!("{items:?}");
        };
        assert_eq!(
            commit.signatures,
            [Signature {
                algorithm,
                format,
                data: data(b"sig", true)
            }],
            "{header}"
        );
        assert_eq!(read(&write(&items).unwrap()).unwrap(), items);
    }
    for header in [
        "gpgsig",
        "gpgsig ",
        "gpgsig sha1 ",
        "gpgsig SHA1 openpgp",
        "gpgsig sha1 pgp",
        "gpgsig sha1 openpgp x",
    ] {
        assert_eq!(
            refused_at(stream(header).as_bytes(), |k| expected(k)
                || matches!(k, ReadErrorKind::Part(_))),
            3,
            "{header}"
        );
    }
}

#[test]
fn lines_and_messages_are_bounded() {
    let long = vec![b'a'; MAX_LINE - 9];
    let stream = [&b"progress "[..], &long, b"\n"].concat();
    assert_eq!(read(&stream).unwrap().len(), 1);
    let stream = [&b"blob\nprogress "[..], &long, b"a\n"].concat();
    assert_eq!(
        refused_at(&stream, |k| matches!(k, ReadErrorKind::LongLine)),
        2
    );
    // A message said to be too large is refused before it is read.
    let stream = format!("commit refs/heads/main\n{C}data {}\nabc", MAX_HELD + 1);
    assert_eq!(
        refused_at(stream.as_bytes(), |k| matches!(k, ReadErrorKind::LongData)),
        3
    );
    // A blob is not held: any size is taken.
    let stream = format!("blob\ndata {}\nabc", u64::MAX);
    let mut reader = Reader::new(stream.as_bytes());
    reader.next_command().unwrap();
    assert_eq!(reader.data().unwrap().count(), Some(u64::MAX));
    let error = reader.next_command().unwrap_err();
    assert!(end(error.kind()));
    assert_eq!(error.line(), 3);
    assert!(reader.held() <= 1024);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "every command, then the bytes of each"
)]
fn the_writer_writes_what_git_writes() {
    let items = vec![
        cmd(Command::Feature(Feature::new(b"done", None).unwrap())),
        cmd(Command::Option(text(b"git quiet"))),
        cmd(Command::Blob(Blob {
            mark: Some(mark(1)),
            original_oid: Some(text(b"0123")),
        })),
        bytes(b"hello\n", true),
        cmd(Command::Commit(Box::new(Commit {
            branch: branch("refs/heads/main"),
            mark: Some(mark(2)),
            original_oid: Some(text(b"4567")),
            author: Some(person(None, "a@x", "1700000000 +0100")),
            committer: person(Some(""), "c@x", "1 -0000"),
            signatures: vec![
                Signature {
                    algorithm: HashAlgorithm::Sha1,
                    format: Some(SignatureFormat::OpenPgp),
                    data: data(b"sig\n", false),
                },
                Signature {
                    algorithm: HashAlgorithm::Sha256,
                    format: None,
                    data: data(b"", true),
                },
            ],
            encoding: Some(text(b"ISO-8859-1")),
            message: data(b"subject", false),
            from: Some(CommitIsh::Mark(mark(1))),
            merges: vec![CommitIsh::Id(id(&ID.to_ascii_uppercase())), rev("b^0")],
        }))),
        modify(EntryKind::File, DataRef::Mark(mark(1)), b"a"),
        modify(EntryKind::Executable, DataRef::Id(id(ID)), b"a b"),
        modify(EntryKind::Symlink, DataRef::Inline, b"l"),
        bytes(b"t", false),
        modify(EntryKind::Gitlink, DataRef::Id(id(ID)), b"g"),
        modify(EntryKind::Directory, DataRef::Id(id(ID)), b"d"),
        change(Change::Delete(path(
            "\u{e9}\x01\x7f\"\\\t\n\r\x07\x08\x0b\x0c".as_bytes(),
        ))),
        change(Change::Copy {
            source: path(b"s p"),
            destination: path(b"x"),
        }),
        change(Change::Rename {
            source: path(b"x"),
            destination: path(b"\"q"),
        }),
        change(Change::DeleteAll),
        change(Change::Note {
            data: DataRef::Inline,
            commit: CommitIsh::Mark(mark(2)),
        }),
        bytes(b"note", true),
        cmd(Command::Tag(Box::new(Tag {
            name: branch("v1"),
            mark: Some(mark(3)),
            from: CommitIsh::Mark(mark(2)),
            original_oid: Some(text(b"89")),
            tagger: Some(person(Some("T"), "t@x", "2 +0000")),
            message: data(b"m", true),
        }))),
        cmd(Command::Tag(Box::new(Tag {
            name: branch("old"),
            mark: None,
            from: rev("main"),
            original_oid: None,
            tagger: None,
            message: data(b"", false),
        }))),
        cmd(Command::Reset(Reset {
            branch: branch("refs/heads/b"),
            from: Some(CommitIsh::Mark(mark(2))),
        })),
        cmd(Command::Reset(Reset {
            branch: branch("refs/heads/c"),
            from: None,
        })),
        cmd(Command::Alias(Alias {
            mark: mark(4),
            to: rev("main"),
        })),
        cmd(Command::Checkpoint),
        cmd(Command::Progress(text(b"half"))),
        cmd(Command::Done),
    ];
    let expected = format!(
        "feature done\n\
         option git quiet\n\
         blob\n\
         mark :1\n\
         original-oid 0123\n\
         data 6\n\
         hello\n\
         \n\
         commit refs/heads/main\n\
         mark :2\n\
         original-oid 4567\n\
         author <a@x> 1700000000 +0100\n\
         committer  <c@x> 1 -0000\n\
         gpgsig sha1 openpgp\n\
         data 4\n\
         sig\n\
         gpgsig sha256\n\
         data 0\n\
         \n\
         encoding ISO-8859-1\n\
         data 7\n\
         subjectfrom :1\n\
         merge {ID}\n\
         merge b^0\n\
         M 100644 :1 a\n\
         M 100755 {ID} \"a b\"\n\
         M 120000 inline l\n\
         data 1\n\
         tM 160000 {ID} g\n\
         M 040000 {ID} d\n\
         D \"\\303\\251\\001\\177\\\"\\\\\\t\\n\\r\\a\\b\\v\\f\"\n\
         C \"s p\" x\n\
         R x \"\\\"q\"\n\
         deleteall\n\
         N inline :2\n\
         data 4\n\
         note\n\
         tag v1\n\
         mark :3\n\
         from :2\n\
         original-oid 89\n\
         tagger T <t@x> 2 +0000\n\
         data 1\n\
         m\n\
         tag old\n\
         from main\n\
         data 0\n\
         reset refs/heads/b\n\
         from :2\n\
         reset refs/heads/c\n\
         alias\n\
         mark :4\n\
         to main\n\
         \n\
         checkpoint\n\
         progress half\n\
         done\n"
    );
    let written = write(&items).unwrap();
    assert_eq!(
        written.escape_ascii().to_string(),
        expected.as_bytes().escape_ascii().to_string()
    );
    assert_eq!(read(&written).unwrap(), items);
}

#[test]
fn the_writer_refuses_what_git_would_refuse_in_context() {
    let blob = cmd(Command::Blob(Blob::default()));
    let main = cmd(Command::Commit(Box::new(commit(data(b"", true)))));
    let delete = change(Change::Delete(path(b"f")));
    let feature = cmd(Command::Feature(Feature::new(b"done", None).unwrap()));
    let option = cmd(Command::Option(text(b"git quiet")));
    let check = |items: Vec<Item>, is: fn(&WriteError) -> bool| {
        let error = write(&items).unwrap_err();
        assert!(is(&error), "{error:?} for {items:?}");
    };
    check(vec![delete.clone()], |e| matches!(e, WriteError::NoCommit));
    check(
        vec![main.clone(), blob.clone(), bytes(b"", true), delete.clone()],
        |e| matches!(e, WriteError::NoCommit),
    );
    check(vec![blob.clone(), bytes(b"", true), feature.clone()], |e| {
        matches!(e, WriteError::LateFeature)
    });
    check(vec![main.clone(), option.clone()], |e| {
        matches!(e, WriteError::LateFeature)
    });
    check(vec![cmd(Command::Done), blob.clone()], |e| {
        matches!(e, WriteError::AfterDone)
    });
    check(vec![blob.clone(), blob.clone()], |e| {
        matches!(e, WriteError::DataDue)
    });
    check(vec![blob.clone()], |e| matches!(e, WriteError::DataDue));
    check(vec![bytes(b"", true)], |e| matches!(e, WriteError::NoData));
    check(vec![main.clone(), bytes(b"", true)], |e| {
        matches!(e, WriteError::NoData)
    });
    check(
        vec![feature.clone(), blob.clone(), bytes(b"", false)],
        |e| matches!(e, WriteError::NoDone),
    );
    // Options and features may come in any order before other commands.
    assert!(
        write(&[
            option.clone(),
            feature.clone(),
            option,
            feature,
            cmd(Command::Done)
        ])
        .is_ok()
    );

    // A data shorter than said.
    let mut writer = Writer::new(Vec::new());
    writer.command(&Command::Blob(Blob::default())).unwrap();
    assert!(matches!(
        writer.data(5, &mut &b"abc"[..]),
        Err(WriteError::ShortData { said: 5, given: 3 })
    ));

    // The line feed after a data comes only right after one.
    let mut writer = Writer::new(Vec::new());
    assert!(matches!(writer.line_feed(), Err(WriteError::NoLineFeed)));
    writer.command(&Command::Blob(Blob::default())).unwrap();
    assert!(matches!(writer.line_feed(), Err(WriteError::NoLineFeed)));
    writer.data(0, &mut &b""[..]).unwrap();
    writer.line_feed().unwrap();
    assert!(matches!(writer.line_feed(), Err(WriteError::NoLineFeed)));
    writer.command(&main_command()).unwrap();
    assert!(matches!(writer.line_feed(), Err(WriteError::NoLineFeed)));
    // A command refused leaves the writer as it was: the line feed may still come.
    let mut other = Writer::new(Vec::new());
    other.command(&Command::Blob(Blob::default())).unwrap();
    other.data(1, &mut &b"x"[..]).unwrap();
    assert!(matches!(
        other.command(&Command::Change(Change::DeleteAll)),
        Err(WriteError::NoCommit)
    ));
    other.line_feed().unwrap();
    assert_eq!(other.finish().unwrap(), b"blob\ndata 1\nx\n");
    assert_eq!(
        writer.finish().unwrap(),
        format!("blob\ndata 0\n\ncommit refs/heads/main\n{C}data 0\n\n").as_bytes()
    );

    // A date not of the stream's format.
    let now = Ident::new(Some(b"N"), b"n", b"now", DateFormat::Now).unwrap();
    let mut writer = Writer::new(Vec::new());
    let made_now = Commit {
        committer: now,
        ..commit(data(b"", true))
    };
    assert!(matches!(
        writer.command(&Command::Commit(Box::new(made_now.clone()))),
        Err(WriteError::Date(PartError::Date { at: 0 }))
    ));
    let mut writer = Writer::new(Vec::new());
    let date_now = Feature::new(b"date-format", Some(b"now")).unwrap();
    writer.command(&Command::Feature(date_now)).unwrap();
    assert_eq!(writer.date_format(), DateFormat::Now);
    writer
        .command(&Command::Commit(Box::new(made_now)))
        .unwrap();

    // A line longer than the reader takes.
    let long = path(&vec![b'a'; MAX_LINE]);
    let mut writer = Writer::new(Vec::new());
    writer.command(&main_command()).unwrap();
    assert!(matches!(
        writer.command(&Command::Change(Change::Delete(long))),
        Err(WriteError::LongLine)
    ));
}

fn main_command() -> Command {
    Command::Commit(Box::new(commit(data(b"", true))))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the cases of each part, side by side"
)]
fn parts_refuse_what_the_stream_or_git_would_not_take() {
    assert_eq!(Mark::new(0), None);
    assert_eq!(mark(7).get(), 7);
    assert_eq!(mark(7).to_string(), ":7");

    assert_eq!(Text::new(&b"a\nb"[..]), Err(PartError::Text { at: 1 }));
    assert_eq!(Text::new(&b"ab\0"[..]), Err(PartError::Text { at: 2 }));
    assert_eq!(text(b"").as_bytes(), b"");

    // Names of references, as `git check-ref-format --allow-onelevel` takes them; the
    // tests against git compare more of them with git itself.
    for name in [
        "main",
        "refs/heads/main",
        "a/b.c",
        "a.b/c",
        "\u{e9}",
        "a@b",
        "a}b",
        "@x",
        "a./b",
    ] {
        assert!(RefName::new(name).is_ok(), "{name}");
    }
    let refused: [(&str, usize); 18] = [
        ("", 0),
        ("@", 0),
        ("a..b", 1),
        ("a/.b", 2),
        (".a", 0),
        ("a/", 2),
        ("/a", 0),
        ("a//b", 2),
        ("a.lock", 1),
        ("a.lock/b", 1),
        ("a.", 1),
        ("a@{b", 1),
        ("a b", 1),
        ("a~b", 1),
        ("a^b", 1),
        ("a:b", 1),
        ("a\\b", 1),
        ("a*b", 1),
    ];
    for (name, at) in refused {
        assert_eq!(RefName::new(name), Err(PartError::RefName { at }), "{name}");
    }
    for name in ["a?b", "a[b", "a\x7fb", "a\tb", "a\0b", "a\nb"] {
        assert_eq!(
            RefName::new(name),
            Err(PartError::RefName { at: 1 }),
            "{name:?}"
        );
    }

    for good in [
        &b"a"[..],
        b"a/b",
        b"a b/c\nd",
        b"\"",
        b"...",
        b".a/..b",
        b"\xff",
    ] {
        assert!(Path::new(good).is_ok(), "{}", good.escape_ascii());
    }
    let bad: [(&[u8], usize); 9] = [
        (b"", 0),
        (b"/", 0),
        (b"a//b", 2),
        (b"a/b/", 4),
        (b".", 0),
        (b"a/./b", 2),
        (b"..", 0),
        (b"a/..", 2),
        (b"a\0b", 1),
    ];
    for (bytes, at) in bad {
        assert_eq!(
            Path::new(bytes),
            Err(PartError::Path { at }),
            "{}",
            bytes.escape_ascii()
        );
    }

    for good in ["main", "a b", "1f3a0e4", &ID[1..], &format!("{ID}0"), "x:1"] {
        assert!(Revision::new(good).is_ok(), "{good}");
    }
    for (bad, at) in [("", 0), (":1", 0), (ID, 0), ("a\nb", 1), ("a\0", 1)] {
        assert_eq!(
            Revision::new(bad),
            Err(PartError::Revision { at }),
            "{bad:?}"
        );
    }
    assert_eq!(
        Revision::new(ID.to_ascii_uppercase()),
        Err(PartError::Revision { at: 0 })
    );

    let raw = DateFormat::Raw;
    assert_eq!(
        Ident::new(Some(b"a<b"), b"e", b"1 +0000", raw),
        Err(PartError::Name { at: 1 })
    );
    assert_eq!(
        Ident::new(Some(b"a>"), b"e", b"1 +0000", raw),
        Err(PartError::Name { at: 1 })
    );
    assert_eq!(
        Ident::new(Some(b"a\n"), b"e", b"1 +0000", raw),
        Err(PartError::Name { at: 1 })
    );
    assert_eq!(
        Ident::new(None, b"e>", b"1 +0000", raw),
        Err(PartError::Email { at: 1 })
    );
    assert_eq!(
        Ident::new(None, b"<e", b"1 +0000", raw),
        Err(PartError::Email { at: 0 })
    );
    assert_eq!(
        Ident::new(None, b"e\0", b"1 +0000", raw),
        Err(PartError::Email { at: 1 })
    );
    assert_eq!(
        Ident::new(None, b"e", b"1 +0000\n", raw),
        Err(PartError::Date { at: 7 })
    );
    assert_eq!(
        Ident::new(None, b"e", b"now", raw),
        Err(PartError::Date { at: 0 })
    );

    assert_eq!(Feature::new(b"", None), Err(PartError::Feature { at: 0 }));
    assert_eq!(
        Feature::new(b"a=b", None),
        Err(PartError::Feature { at: 1 })
    );
    assert_eq!(
        Feature::new(b"date-format", Some(b"iso")),
        Err(PartError::Feature { at: 0 })
    );
    assert_eq!(
        Feature::new(b"date-format", None),
        Err(PartError::Feature { at: 0 })
    );
    assert_eq!(
        Feature::new(b"x", Some(b"a\nb")),
        Err(PartError::Text { at: 1 })
    );
    let feature = Feature::new(b"export-marks", Some(b"a=b")).unwrap();
    assert_eq!(
        (feature.name(), feature.argument()),
        (&b"export-marks"[..], Some(&b"a=b"[..]))
    );

    for mode in [EntryKind::Gitlink, EntryKind::Directory] {
        assert_eq!(
            Modify::new(mode, DataRef::Inline, path(b"x")),
            Err(PartError::Inline)
        );
        assert!(Modify::new(mode, DataRef::Mark(mark(1)), path(b"x")).is_ok());
    }
    let made = Modify::new(EntryKind::Symlink, DataRef::Inline, path(b"x")).unwrap();
    assert_eq!(
        (made.mode(), made.data(), made.path()),
        (EntryKind::Symlink, DataRef::Inline, &path(b"x"))
    );
    assert_eq!(HashAlgorithm::Sha256.name(), "sha256");
    assert_eq!(SignatureFormat::X509.name(), "x509");
}

/// A stream in the style of `hg-fast-export` (the `fast-export` tool for Mercurial): every
/// file given inline with the short modes, a `reset` before each branch's first commit,
/// tags as light tags, and the Mercurial ids as notes given inline on `refs/notes/hg`.
#[test]
fn a_stream_in_the_style_of_hg_fast_export_is_read() {
    let stream = "reset refs/heads/master\n\
        commit refs/heads/master\n\
        mark :1\n\
        author Jane Doe <jane@example.com> 1300000000 +0100\n\
        committer Jane Doe <jane@example.com> 1300000000 +0100\n\
        data 15\n\
        Initial import\n\
        M 644 inline README\n\
        data 6\n\
        hello\n\
        M 755 inline bin/run.sh\n\
        data 10\n\
        #!/bin/sh\n\
        \n\
        commit refs/heads/master\n\
        mark :2\n\
        author devnull <devnull@localhost> 1300000100 -0700\n\
        committer devnull <devnull@localhost> 1300000100 -0700\n\
        data 5\n\
        link\n\
        \n\
        from :1\n\
        M 120000 inline current\n\
        data 6\n\
        README\n\
        D bin/run.sh\n\
        \n\
        reset refs/heads/stable\n\
        commit refs/heads/stable\n\
        mark :3\n\
        author Jane Doe <jane@example.com> 1300000200 +0100\n\
        committer Jane Doe <jane@example.com> 1300000200 +0100\n\
        data 6\n\
        merge\n\
        from :2\n\
        merge :1\n\
        \n\
        reset refs/tags/1.0\n\
        from :2\n\
        \n\
        commit refs/notes/hg\n\
        mark :4\n\
        committer  <hg@localhost> 1300000300 +0000\n\
        data 0\n\
        N inline :1\n\
        data 40\n\
        0123456789012345678901234567890123456789\n\
        N inline :2\n\
        data 40\n\
        abcdefabcdefabcdefabcdefabcdefabcdefabcd\n\
        \n";
    let items = read(stream.as_bytes()).unwrap();
    let commands: Vec<&Command> = items
        .iter()
        .filter_map(|item| match item {
            Item::Command(command) => Some(command),
            Item::Data(..) => None,
        })
        .collect();
    assert_eq!((commands.len(), items.len()), (13, 18));
    assert!(matches!(
        commands[4],
        Command::Commit(c) if c.message == data(b"link\n", true) && c.from == Some(CommitIsh::Mark(mark(1)))
    ));
    assert_eq!(
        items[4],
        modify(EntryKind::Executable, DataRef::Inline, b"bin/run.sh")
    );
    assert_eq!(items[5], bytes(b"#!/bin/sh\n", true));
    assert!(matches!(
        commands[10],
        Command::Commit(c) if c.committer.name() == Some(&b""[..])
    ));
    assert_eq!(read(&write(&items).unwrap()).unwrap(), items);
}

/// A stream in the style of `reposurgeon`: comments that carry what git does not keep,
/// data in the delimited form, progress lines, `feature` declarations and `done`.
#[test]
fn a_stream_in_the_style_of_reposurgeon_is_read() {
    let stream = "feature done\n\
        feature notes\n\
        #reposurgeon sourcetype svn\n\
        blob\n\
        mark :1\n\
        data <<EOF\n\
        Hello, world.\n\
        # not a comment: data\n\
        EOF\n\
        \n\
        reset refs/heads/master\n\
        commit refs/heads/master\n\
        #legacy-id 2\n\
        mark :2\n\
        committer esr <esr> 1322671432 +0000\n\
        data <<EOF\n\
        First commit.\n\
        EOF\n\
        M 100644 :1 README\n\
        \n\
        progress 1/2 commits\n\
        commit refs/heads/master\n\
        #legacy-id 3\n\
        mark :3\n\
        committer esr <esr> 1322671521 +0000\n\
        data <<EOF\n\
        Second commit.\n\
        EOF\n\
        from :2\n\
        D README\n\
        \n\
        reset refs/tags/v1-root\n\
        from :2\n\
        \n\
        tag v1\n\
        from :3\n\
        tagger esr <esr> 1322671600 +0000\n\
        data <<EOF\n\
        Tagged.\n\
        EOF\n\
        \n\
        progress 2/2 commits\n\
        done\n";
    let items = read(stream.as_bytes()).unwrap();
    assert_eq!(items.len(), 14);
    assert_eq!(
        items[3],
        bytes(b"Hello, world.\n# not a comment: data\n", true)
    );
    assert!(matches!(
        &items[5],
        Item::Command(Command::Commit(c)) if c.message == data(b"First commit.\n", false)
    ));
    assert!(matches!(
        &items[11],
        Item::Command(Command::Tag(t)) if t.message == data(b"Tagged.\n", true)
    ));
    assert_eq!(items[13], cmd(Command::Done));
    assert_eq!(read(&write(&items).unwrap()).unwrap(), items);
}

#[test]
fn the_reader_holds_one_line_and_no_more() {
    // Long data, held messages and long lines: the reader keeps at most a line.
    let message = vec![b'm'; 100_000];
    let mut stream = format!("commit refs/heads/main\n{C}data {}\n", message.len()).into_bytes();
    stream.extend(&message);
    stream.extend(format!("M 644 inline {}\ndata 300000\n", "p".repeat(5000)).bytes());
    stream.extend(vec![b'\n'; 300_000]);
    let mut reader = Reader::new(&stream[..]);
    while reader.next_command().unwrap().is_some() {
        if let Some(mut data) = reader.data() {
            let mut sink = Vec::new();
            data.read_to_end(&mut sink).unwrap();
        }
        assert!(reader.held() < 16 << 10, "{}", reader.held());
    }
    assert_eq!(reader.line(), 300_006);
}
