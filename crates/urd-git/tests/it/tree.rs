//! Specification of `urd_git::tree`: trees read from their bytes and written back the same,
//! the meaning of modes, git's order, what git refuses or warns of, and trees built as git
//! builds them.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cmp::Ordering;

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{
    self, BuildError, Entry, EntryError, EntryKind, Irregularity, MAX_NAME_LEN, TreeError, build,
    check, compare, entries, order,
};

const BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const COMMIT: &str = "1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b";

fn id(hex: &str) -> Oid {
    hex.parse().unwrap()
}

/// The bytes of one entry.
fn raw(mode: &[u8], name: &[u8], oid: &str) -> Vec<u8> {
    [mode, b" ", name, b"\0", id(oid).as_bytes()].concat()
}

/// Reads a tree, checks it is written back the same with the id git gives, and gives its
/// entries as text.
fn read(bytes: &[u8], git_id: &str) -> Vec<(Vec<u8>, Vec<u8>, Oid)> {
    let entries = tree::parse(bytes).unwrap();
    assert_eq!(tree::write(&entries), bytes);
    assert_eq!(oid(Kind::Tree, bytes), Ok(id(git_id)));
    entries
        .iter()
        .map(|e| (e.mode().as_bytes().to_vec(), e.name().to_vec(), e.oid()))
        .collect()
}

fn text(mode: &[u8], name: &[u8], oid: &str) -> (Vec<u8>, Vec<u8>, Oid) {
    (mode.to_vec(), name.to_vec(), id(oid))
}

// Each id below was computed once with `git hash-object --literally -t tree --no-filters`
// from the same bytes, git 2.56.

#[test]
fn entries_in_the_order_of_the_bytes() {
    assert_eq!(read(b"", TREE), []);
    assert_eq!(
        read(
            &raw(b"100644", b"hello", BLOB),
            "b4d01e9b0c4a9356736dfddf8830ba9a54f5271c"
        ),
        [text(b"100644", b"hello", BLOB)]
    );

    // Every kind, in git's order: the directory `a` after `a-b` and `a.b`, before `a0`.
    let bytes = [
        raw(b"100644", b"a-b", BLOB),
        raw(b"100755", b"a.b", BLOB),
        raw(b"40000", b"a", TREE),
        raw(b"120000", b"a0", BLOB),
        raw(b"160000", b"sub", COMMIT),
    ]
    .concat();
    let entries = tree::parse(&bytes).unwrap();
    assert_eq!(
        read(&bytes, "74e36c9c17229cc5db838a04838c448a1eb0f710"),
        [
            text(b"100644", b"a-b", BLOB),
            text(b"100755", b"a.b", BLOB),
            text(b"40000", b"a", TREE),
            text(b"120000", b"a0", BLOB),
            text(b"160000", b"sub", COMMIT),
        ]
    );
    let kinds: Vec<_> = entries.iter().map(|e| e.mode().kind()).collect();
    assert_eq!(
        kinds,
        [
            Some(EntryKind::File),
            Some(EntryKind::Executable),
            Some(EntryKind::Directory),
            Some(EntryKind::Symlink),
            Some(EntryKind::Gitlink),
        ]
    );
    assert_eq!(check(&entries), []);

    // The file `a` comes before `a-b` and `a.b`.
    let bytes = [
        raw(b"100644", b"a", BLOB),
        raw(b"100644", b"a-b", BLOB),
        raw(b"100644", b"a.b", BLOB),
    ]
    .concat();
    read(&bytes, "52abc2841e3a756e1c36dca9f5118033b00808b5");
    assert_eq!(check(&tree::parse(&bytes).unwrap()), []);

    // Names are bytes.
    let bytes = [
        raw(b"100644", b"caf\xc3\xa9", BLOB),
        raw(b"100644", b"\xff", BLOB),
    ]
    .concat();
    read(&bytes, "834f13e3b0ae6ed330cb3031741a8a60fddbd8bc");
    assert_eq!(check(&tree::parse(&bytes).unwrap()), []);
}

#[test]
fn old_modes_are_kept_as_written() {
    let bytes = [
        raw(b"100664", b"group-writable", BLOB),
        raw(b"040000", b"padded", TREE),
    ]
    .concat();
    assert_eq!(
        read(&bytes, "35624ff877b8eec0d444881ad03be4c1cccf01ee"),
        [
            text(b"100664", b"group-writable", BLOB),
            text(b"040000", b"padded", TREE),
        ]
    );
    let entries = tree::parse(&bytes).unwrap();
    assert_eq!(entries[0].mode().kind(), Some(EntryKind::File));
    assert_eq!(entries[1].mode().kind(), Some(EntryKind::Directory));
    assert_eq!(
        check(&entries),
        [
            Irregularity::NonCanonicalMode { index: 0 },
            Irregularity::NonCanonicalMode { index: 1 },
        ]
    );
}

#[test]
fn what_modes_mean() {
    use EntryKind::{Directory, Executable, File, Gitlink, Symlink};
    let cases: [(&[u8], Option<EntryKind>, bool); 22] = [
        (b"40000", Some(Directory), true),
        (b"100644", Some(File), true),
        (b"100755", Some(Executable), true),
        (b"120000", Some(Symlink), true),
        (b"160000", Some(Gitlink), true),
        // Files of old histories: executable when the owner may run them, as git reads them.
        (b"100664", Some(File), false),
        (b"100600", Some(File), false),
        (b"100744", Some(Executable), false),
        (b"100700", Some(Executable), false),
        (b"100711", Some(Executable), false),
        (b"100611", Some(File), false),
        (b"100000", Some(File), false),
        // Zeros in front, and permission bits on what has none.
        (b"040000", Some(Directory), false),
        (b"0100644", Some(File), false),
        (b"40755", Some(Directory), false),
        (b"120777", Some(Symlink), false),
        (b"160644", Some(Gitlink), false),
        // Git reads the digits into a number that wraps: its type bits are the last ones.
        (b"1040000", Some(Directory), false),
        // Type bits git does not know.
        (b"0", None, false),
        (b"644", None, false),
        (b"140000", None, false),
        (b"777777", None, false),
    ];
    for (mode, kind, canonical) in cases {
        let entry = Entry::new(mode, b"x", id(BLOB)).unwrap();
        assert_eq!(
            (entry.mode().kind(), entry.mode().is_canonical()),
            (kind, canonical),
            "{}",
            mode.escape_ascii()
        );
        let found = check(&[entry]);
        let expected = match (kind, canonical) {
            (None, _) => vec![Irregularity::UnknownMode { index: 0 }],
            (Some(_), false) => vec![Irregularity::NonCanonicalMode { index: 0 }],
            (Some(_), true) => vec![],
        };
        assert_eq!(found, expected, "{}", mode.escape_ascii());
    }
    for kind in [Directory, File, Executable, Symlink, Gitlink] {
        let entry = Entry::new(kind.mode(), b"x", id(BLOB)).unwrap();
        assert_eq!(entry.mode().kind(), Some(kind));
        assert!(entry.mode().is_canonical());
    }
    assert_eq!(Directory.object_kind(), Kind::Tree);
    assert_eq!(Symlink.object_kind(), Kind::Blob);
    assert_eq!(Gitlink.object_kind(), Kind::Commit);
}

#[test]
fn gits_order_puts_a_slash_after_a_directory() {
    // A directory `a` compares as `a/`.
    assert_eq!(compare(b"a.b", false, b"a", true), Ordering::Less);
    assert_eq!(compare(b"a-b", false, b"a", true), Ordering::Less);
    assert_eq!(compare(b"a0", false, b"a", true), Ordering::Greater);
    // A file `a` compares as `a`, before any longer name.
    assert_eq!(compare(b"a", false, b"a.b", false), Ordering::Less);
    assert_eq!(compare(b"a", false, b"a.b", true), Ordering::Less);
    // A file and a directory of one name: the file first.
    assert_eq!(compare(b"a", false, b"a", true), Ordering::Less);
    assert_eq!(compare(b"a", true, b"a", false), Ordering::Greater);
    assert_eq!(compare(b"a", true, b"a", true), Ordering::Equal);
    assert_eq!(compare(b"", false, b"a", false), Ordering::Less);
    assert_eq!(compare(b"b", false, b"ab", true), Ordering::Greater);
    assert_eq!(compare(b"\xff", false, b"z", true), Ordering::Greater);
    // Only the byte after the shorter name meets the slash, as in git.
    assert_eq!(compare(b"a", true, b"a/b", false), Ordering::Equal);

    let dir = Entry::new(b"40000", b"a", id(TREE)).unwrap();
    let file = Entry::new(b"100644", b"a.b", id(BLOB)).unwrap();
    assert_eq!(order(&file, &dir), Ordering::Less);
    assert!(dir.is_dir());
    assert!(!file.is_dir());
    // A gitlink is not a directory.
    let gitlink = Entry::new(b"160000", b"a", id(COMMIT)).unwrap();
    assert_eq!(order(&file, &gitlink), Ordering::Greater);
}

#[test]
fn refusals_say_why_and_where() {
    let good = raw(b"100644", b"hello", BLOB);
    let cases: Vec<(Vec<u8>, TreeError)> = vec![
        (b"10a644 x\0".to_vec(), TreeError::Mode { at: 2 }),
        (b"100648 x\0".to_vec(), TreeError::Mode { at: 5 }),
        (b" x\0".to_vec(), TreeError::Mode { at: 0 }),
        (b"-1 x\0".to_vec(), TreeError::Mode { at: 0 }),
        (
            [&good[..], b"100644\0x"].concat(),
            TreeError::Mode { at: 39 },
        ),
        // The last entry cut short, anywhere.
        (
            good[..good.len() - 1].to_vec(),
            TreeError::Truncated { at: 0 },
        ),
        (good[..13].to_vec(), TreeError::Truncated { at: 0 }),
        (good[..6].to_vec(), TreeError::Truncated { at: 0 }),
        (good[..1].to_vec(), TreeError::Truncated { at: 0 }),
        (
            [&good[..], &good[..good.len() - 1]].concat(),
            TreeError::Truncated { at: 33 },
        ),
        (
            [&good[..], b"100644 x"].concat(),
            TreeError::Truncated { at: 33 },
        ),
    ];
    for (bytes, error) in cases {
        assert_eq!(tree::parse(&bytes), Err(error), "{}", bytes.escape_ascii());
    }
    // The entries before the error are read, and nothing after it.
    let bytes = [&good[..], b"x", &good].concat();
    let read: Vec<_> = entries(&bytes).collect();
    assert_eq!(read.len(), 2);
    assert!(read[0].is_ok());
    assert_eq!(read[1], Err(TreeError::Mode { at: 33 }));
}

#[test]
fn an_entry_is_made_of_octal_digits_and_a_name_with_no_nul() {
    for mode in [&b""[..], b"10064a", b"8", b" ", b"100644 "] {
        assert_eq!(Entry::new(mode, b"x", id(BLOB)), Err(EntryError::Mode));
    }
    assert_eq!(
        Entry::new(b"100644", b"a\0b", id(BLOB)),
        Err(EntryError::Name)
    );
    // An empty name reads back, so it makes an entry, which check reports.
    let empty = Entry::new(b"100644", b"", id(BLOB)).unwrap();
    assert_eq!(tree::parse(&tree::write(&[empty])).unwrap(), [empty]);
}

#[test]
fn check_says_what_git_refuses_or_warns_of() {
    let file = |name: &'static [u8]| Entry::new(b"100644", name, id(BLOB)).unwrap();
    let dir = |name: &'static [u8]| Entry::new(b"40000", name, id(TREE)).unwrap();
    let cases: Vec<(Vec<Entry<'_>>, Vec<Irregularity>)> = vec![
        (
            vec![file(b"b"), file(b"a")],
            vec![Irregularity::Unordered { index: 1 }],
        ),
        // In bytewise order, not in git's.
        (
            vec![dir(b"a"), file(b"a.b")],
            vec![Irregularity::Unordered { index: 1 }],
        ),
        (
            vec![file(b"a"), file(b"a")],
            vec![Irregularity::Duplicate { index: 1 }],
        ),
        // A file and a directory of one name, in git's order, and apart.
        (
            vec![file(b"a"), file(b"a.b"), dir(b"a")],
            vec![Irregularity::Duplicate { index: 2 }],
        ),
        (vec![file(b"")], vec![Irregularity::EmptyName { index: 0 }]),
        (vec![file(b"a/b")], vec![Irregularity::Slash { index: 0 }]),
        (vec![dir(b".")], vec![Irregularity::Dot { index: 0 }]),
        (vec![dir(b"..")], vec![Irregularity::DotDot { index: 0 }]),
        (
            vec![Entry::new(b"100644", b"x", Oid::from_sha1([0; 20])).unwrap()],
            vec![Irregularity::NullId { index: 0 }],
        ),
        (
            vec![dir(b"a"), file(b"a/b")],
            vec![
                Irregularity::Unordered { index: 1 },
                Irregularity::Slash { index: 1 },
            ],
        ),
    ];
    for (entries, expected) in cases {
        assert_eq!(check(&entries), expected, "{entries:?}");
    }

    // A name of more than 4096 bytes.
    let longest = vec![b'x'; MAX_NAME_LEN];
    let long = vec![b'x'; MAX_NAME_LEN + 1];
    let entry = |name| Entry::new(b"100644", name, id(BLOB)).unwrap();
    assert_eq!(check(&[entry(&longest)]), []);
    assert_eq!(
        check(&[entry(&long)]),
        [Irregularity::LongName { index: 0 }]
    );
}

#[test]
fn links_where_git_reads_a_file_of_its_own() {
    let special: [&[u8]; 14] = [
        b".gitmodules",
        b".GitModules",
        b".gitmodules. .",
        b".gitmodules:x",
        b".g\xe2\x80\x8citmodules",
        // Short names that Windows may give `.gitmodules`.
        b"gitmod~1",
        b"GITMOD~4",
        b"gi7eba~9",
        b"gi7eb~12",
        b"~1234567",
        // After a `\`, a part of the name on Windows.
        b"x\\.gitmodules",
        b".gitattributes",
        b".gitignore",
        b".mailmap",
    ];
    for name in special {
        let link = Entry::new(b"120000", name, id(BLOB)).unwrap();
        assert_eq!(
            check(&[link]),
            [Irregularity::SpecialSymlink { index: 0 }],
            "{}",
            name.escape_ascii()
        );
        // A file of that name is what git reads.
        let file = Entry::new(b"100644", name, id(BLOB)).unwrap();
        assert_eq!(check(&[file]), [], "{}", name.escape_ascii());
    }
    let not_special: [&[u8]; 9] = [
        b".gitmodulesx",
        b"gitmodules",
        b"gitmod~5",
        b"gitmod~1x",
        b"gi7eba~0",
        b"gi7ebb~1",
        b"gi7eb~1x",
        b".gitattribute",
        // Only `.gitmodules` is looked for after a `\`.
        b"x\\.gitignore",
    ];
    for name in not_special {
        let link = Entry::new(b"120000", name, id(BLOB)).unwrap();
        assert_eq!(check(&[link]), [], "{}", name.escape_ascii());
    }
}

#[test]
fn names_that_some_file_system_takes_for_dot_git() {
    let dot_git: [&[u8]; 18] = [
        b".git",
        b".GIT",
        b".Git",
        b".gIt",
        // Windows drops dots and spaces at the end of a name, and stops at a `:`.
        b".git.",
        b".git ",
        b".git. . ",
        b".git:stream",
        b".git\\x",
        // The short name Windows gives `.git`.
        b"git~1",
        b"GIT~1",
        b"git~1.",
        // macOS ignores some characters, and folds case.
        b".g\xe2\x80\x8cit",
        b"\xef\xbb\xbf.git",
        b".GI\xe2\x80\x8fT\xe2\x80\xaa",
        // A name that is not UTF-8 after `.git`, which git counts.
        b".git\xff",
        // A part of the name after a `\`, which Windows takes for a separator.
        b"x\\.git",
        b"a\\b\\GIT~1\\c",
    ];
    for name in dot_git {
        let entry = Entry::new(b"40000", name, id(TREE)).unwrap();
        assert_eq!(
            check(&[entry]),
            [Irregularity::DotGit { index: 0 }],
            "{}",
            name.escape_ascii()
        );
    }
    let not_dot_git: [&[u8]; 11] = [
        b".gitignore",
        b".gitmodules",
        b"git",
        b".gi",
        b"..git",
        b"git~2",
        b"git~10",
        b".git-x",
        b"x.git",
        b".g\xe2\x80\x8bit",
        b".gi\xfft",
    ];
    for name in not_dot_git {
        let entry = Entry::new(b"40000", name, id(TREE)).unwrap();
        assert_eq!(check(&[entry]), [], "{}", name.escape_ascii());
    }
}

#[test]
fn build_writes_the_tree_git_writes() {
    let entries = [
        (EntryKind::Gitlink, &b"sub"[..], id(COMMIT)),
        (EntryKind::Symlink, b"a0", id(BLOB)),
        (EntryKind::Directory, b"a", id(TREE)),
        (EntryKind::Executable, b"a.b", id(BLOB)),
        (EntryKind::File, b"a-b", id(BLOB)),
    ];
    let bytes = build(entries).unwrap();
    assert_eq!(
        oid(Kind::Tree, &bytes),
        Ok(id("74e36c9c17229cc5db838a04838c448a1eb0f710"))
    );
    assert_eq!(build(Vec::<(EntryKind, &[u8], Oid)>::new()).unwrap(), b"");
    // Owned names do as well.
    let owned = vec![(EntryKind::File, b"hello".to_vec(), id(BLOB))];
    assert_eq!(
        oid(Kind::Tree, &build(owned).unwrap()),
        Ok(id("b4d01e9b0c4a9356736dfddf8830ba9a54f5271c"))
    );
}

#[test]
fn build_refuses_what_check_would_report() {
    let blob = id(BLOB);
    let refused = |entries: Vec<(EntryKind, &'static [u8], Oid)>| build(entries).unwrap_err();
    let irregular = |name: &[u8], irregularity| BuildError::Irregular {
        name: name.to_vec(),
        irregularity,
    };
    assert_eq!(
        refused(vec![
            (EntryKind::File, b"a", blob),
            (EntryKind::File, b"a", blob)
        ]),
        irregular(b"a", Irregularity::Duplicate { index: 1 })
    );
    assert_eq!(
        refused(vec![
            (EntryKind::Directory, b"a", id(TREE)),
            (EntryKind::File, b"a.b", blob),
            (EntryKind::Executable, b"a", blob),
        ]),
        irregular(b"a", Irregularity::Duplicate { index: 2 })
    );
    assert_eq!(
        refused(vec![(EntryKind::File, b"", blob)]),
        irregular(b"", Irregularity::EmptyName { index: 0 })
    );
    assert_eq!(
        refused(vec![(EntryKind::File, b"a/b", blob)]),
        irregular(b"a/b", Irregularity::Slash { index: 0 })
    );
    // To git's order, `a/b` and the directory `a` are equal: they are refused, and sorted
    // without a panic.
    assert_eq!(
        refused(vec![
            (EntryKind::File, b"a/c", blob),
            (EntryKind::Directory, b"a", id(TREE)),
            (EntryKind::File, b"a/b", blob),
        ]),
        irregular(b"a/b", Irregularity::Unordered { index: 1 })
    );
    assert_eq!(
        refused(vec![(EntryKind::Directory, b"..", id(TREE))]),
        irregular(b"..", Irregularity::DotDot { index: 0 })
    );
    assert_eq!(
        refused(vec![
            (EntryKind::File, b"x", blob),
            (EntryKind::Directory, b".GIT", id(TREE))
        ]),
        irregular(b".GIT", Irregularity::DotGit { index: 0 })
    );
    assert_eq!(
        refused(vec![(EntryKind::File, b"x", Oid::from_sha1([0; 20]))]),
        irregular(b"x", Irregularity::NullId { index: 0 })
    );
    assert_eq!(
        refused(vec![(EntryKind::File, b"a\0b", blob)]),
        BuildError::Nul {
            name: b"a\0b".to_vec()
        }
    );
}

/// Names that meet often, a name beside the same name and a byte on either side of `/`
/// (`a`, `a.b`, `a-b`, `a0`), so that a directory and a file of a name sort apart; else
/// names from a small alphabet, with bytes above 127.
fn name() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        1 => prop::sample::select(vec![
            &b"a"[..], b"a.b", b"a-b", b"a0", b"a.", b"a-", b"ab", b"a b", b"a\xff", b"b",
        ])
        .prop_map(<[u8]>::to_vec),
        1 => vec(
            prop_oneof![
                6 => prop::sample::select(b"ab.-0".to_vec()),
                1 => prop::sample::select(vec![b'\xff', b'\xc3', b'\x2e', b'\x30', b'\x01', b' ']),
            ],
            1..4,
        ),
    ]
    .prop_filter("a name git refuses", |name| {
        !matches!(&name[..], b"." | b"..") && !name.eq_ignore_ascii_case(b".git")
    })
}

fn kind() -> impl Strategy<Value = EntryKind> {
    prop_oneof![
        3 => Just(EntryKind::Directory),
        3 => Just(EntryKind::File),
        1 => Just(EntryKind::Executable),
        1 => Just(EntryKind::Symlink),
        1 => Just(EntryKind::Gitlink),
    ]
}

fn oid_strategy() -> impl Strategy<Value = Oid> {
    any::<[u8; 20]>()
        .prop_filter("not the null id", |b| *b != [0; 20])
        .prop_map(Oid::from_sha1)
}

/// The text of a mode: canonical, or odd octal digits.
fn mode() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => kind().prop_map(|k| k.mode().to_vec()),
        1 => vec(b'0'..=b'7', 1..8),
    ]
}

/// Entries of distinct names, in no order. Half the time they hold a directory and a name
/// that starts with its name then a byte that comes before `/`: git sorts the two otherwise
/// than their bytes.
fn named_entries() -> impl Strategy<Value = Vec<(EntryKind, Vec<u8>, Oid)>> {
    let pair = (
        name(),
        prop::sample::select(vec![&b"."[..], b"-", b" ", b".b", b"-0", b"\x01"]),
        kind(),
        oid_strategy(),
        oid_strategy(),
    );
    (
        btree_map(name(), (kind(), oid_strategy()), 0..12),
        proptest::option::of(pair),
    )
        .prop_map(|(mut map, pair)| {
            if let Some((dir, after, kind, dir_oid, oid)) = pair {
                map.insert([&dir[..], after].concat(), (kind, oid));
                map.insert(dir, (EntryKind::Directory, dir_oid));
            }
            map.into_iter().map(|(n, (k, o))| (k, n, o)).collect()
        })
}

/// Whether git's order of these entries differs from the order of their names' bytes.
fn orders_differ(entries: &[(EntryKind, Vec<u8>, Oid)]) -> bool {
    let mut by_git: Vec<_> = entries.iter().collect();
    by_git.sort_by(|a, b| {
        compare(
            &a.1,
            a.0 == EntryKind::Directory,
            &b.1,
            b.0 == EntryKind::Directory,
        )
    });
    let mut by_bytes = by_git.clone();
    by_bytes.sort_by(|a, b| a.1.cmp(&b.1));
    by_git != by_bytes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Entries are written, then read back the same.
    #[test]
    fn written_then_read_is_the_entries(
        list in vec((mode(), vec(any::<u8>().prop_filter("no NUL", |b| *b != 0), 0..6), oid_strategy()), 0..8),
    ) {
        let entries: Vec<Entry<'_>> = list
            .iter()
            .map(|(mode, name, oid)| Entry::new(mode, name, *oid).unwrap())
            .collect();
        let bytes = tree::write(&entries);
        prop_assert_eq!(tree::parse(&bytes).unwrap(), entries);
    }

    /// Any bytes: read, or refused, never anything else.
    #[test]
    fn read_then_written_is_the_input(bytes in tree_like_bytes()) {
        if let Ok(entries) = tree::parse(&bytes) {
            prop_assert_eq!(tree::write(&entries), bytes);
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in vec(any::<u8>(), 0..80)) {
        if let Ok(entries) = tree::parse(&bytes) {
            prop_assert_eq!(tree::write(&entries), bytes);
        }
    }

    /// A built tree reads back as a regular tree of the same entries, in git's order.
    #[test]
    fn built_trees_are_regular_and_sorted(entries in named_entries()) {
        let bytes = build(entries.clone()).unwrap();
        let read = tree::parse(&bytes).unwrap();
        prop_assert_eq!(check(&read), []);
        prop_assert_eq!(read.len(), entries.len());
        for pair in read.windows(2) {
            prop_assert_eq!(order(&pair[0], &pair[1]), Ordering::Less);
        }
        let mut given: Vec<_> = entries.iter().map(|(k, n, o)| (k.mode().to_vec(), n.clone(), *o)).collect();
        let mut got: Vec<_> = read.iter().map(|e| (e.mode().as_bytes().to_vec(), e.name().to_vec(), e.oid())).collect();
        given.sort();
        got.sort();
        prop_assert_eq!(got, given);
    }

    /// Names with a `/`, where git's order is no order, are refused, and never make the
    /// sort of `build` panic.
    #[test]
    fn names_with_a_slash_are_refused(
        entries in vec((kind(), vec(prop::sample::select(b"a/.".to_vec()), 1..5), oid_strategy()), 2..60),
    ) {
        let has_slash = entries.iter().any(|(_, name, _)| name.contains(&b'/'));
        match build(entries) {
            Ok(bytes) => {
                prop_assert!(!has_slash);
                prop_assert_eq!(check(&tree::parse(&bytes).unwrap()), []);
            }
            Err(error) => {
                let irregular = matches!(error, BuildError::Irregular { .. });
                prop_assert!(irregular, "{:?}", error);
            }
        }
    }

    /// Git's order is a total order on entries of distinct names.
    #[test]
    fn gits_order_is_an_order(a in (name(), any::<bool>()), b in (name(), any::<bool>()), c in (name(), any::<bool>())) {
        let cmp = |x: &(Vec<u8>, bool), y: &(Vec<u8>, bool)| compare(&x.0, x.1, &y.0, y.1);
        prop_assert_eq!(cmp(&a, &b), cmp(&b, &a).reverse());
        if cmp(&a, &b) != Ordering::Greater && cmp(&b, &c) != Ordering::Greater {
            prop_assert_ne!(cmp(&a, &c), Ordering::Greater);
        }
        prop_assert_eq!(cmp(&a, &b) == Ordering::Equal, a == b);
    }
}

/// Bytes rich in the pieces of a tree: whole entries often, else pieces of entries.
fn tree_like_bytes() -> impl Strategy<Value = Vec<u8>> {
    let entry = (
        mode(),
        vec(any::<u8>().prop_filter("no NUL", |b| *b != 0), 0..4),
        any::<[u8; 20]>(),
    )
        .prop_map(|(mode, name, id)| [&mode[..], b" ", &name, b"\0", &id].concat());
    vec(
        prop_oneof![
            6 => entry,
            1 => Just(b"100644 ".to_vec()),
            1 => Just(b"40000 a".to_vec()),
            1 => Just(b"\0".to_vec()),
            1 => Just(vec![7u8; 19]),
            1 => vec(any::<u8>(), 1..3),
        ],
        0..6,
    )
    .prop_map(|pieces| pieces.concat())
}

/// The generators above make what they must: trees whose order is not that of the bytes,
/// and bytes that read as trees.
#[test]
fn the_generators_bite() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let strategy = named_entries();
    let differ = (0..1000)
        .filter(|_| orders_differ(&strategy.new_tree(&mut runner).unwrap().current()))
        .count();
    assert!(
        differ >= 400,
        "git's order differs from the bytes' in {differ} of 1000"
    );

    let strategy = tree_like_bytes();
    let (mut read, mut refused) = (0, 0);
    for _ in 0..1000 {
        let bytes = strategy.new_tree(&mut runner).unwrap().current();
        match tree::parse(&bytes) {
            Ok(entries) if !entries.is_empty() => read += 1,
            Ok(_) => {}
            Err(_) => refused += 1,
        }
    }
    assert!(read >= 200, "{read} of 1000 read as trees");
    assert!(refused >= 200, "{refused} of 1000 refused");
}
