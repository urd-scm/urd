use super::*;

fn at(secs: u64, nanos: u32) -> SystemTime {
    UNIX_EPOCH + Duration::new(secs, nanos)
}

fn entry(n: u8) -> Entry {
    Entry {
        link: n % 2 == 1,
        len: u64::from(n) * 1000,
        modified: at(1_700_000_000 + u64::from(n), 123_456_789),
        id: (!n.is_multiple_of(3)).then(|| FileId::from_bytes([n; 16])),
        content: ContentId::of(&[n]),
        size: u64::from(n) * 1000 + 1,
        checked: at(1_700_000_200, u32::from(n)),
        clock: (n % 2 == 1).then(|| at(1_700_000_100, u32::from(n) * 100)),
    }
}

fn boot(n: u8) -> Boot {
    Boot::from_bytes([n; 16])
}

fn token(n: u8) -> Token {
    Token::from_bytes([n; 32])
}

fn p(path: &str) -> RepoPath {
    RepoPath::new(path).unwrap()
}

/// The kind in the base of the file of `entry`, as a level block records it.
fn kind(entry: &Entry) -> FileKind {
    if entry.link {
        FileKind::Symlink
    } else {
        FileKind::Regular
    }
}

/// A block to write: its directory, its token, and its entries, files and directories.
struct Written<'a> {
    dir: Option<&'a str>,
    token: Option<Token>,
    items: Vec<Item<'a>>,
}

fn files<'a>(entries: &[(&'a str, Entry)]) -> Vec<Item<'a>> {
    entries
        .iter()
        .map(|&(name, entry)| Item::File {
            name,
            entry,
            base: None,
        })
        .collect()
}

/// The cache of `blocks`, read in `boot`, written in their order.
fn cache(boot: Option<Boot>, blocks: &[Written<'_>]) -> StatCache {
    let mut writer = Writer::with_capacity(0);
    for block in blocks {
        writer.write(block.dir.map(p).as_ref(), block.token, &block.items);
    }
    writer.finish(boot)
}

/// A cache of the files `entries` at the root, without a token, read in the boot `n`.
fn flat(n: u8, entries: &[(&str, Entry)]) -> StatCache {
    cache(
        Some(boot(n)),
        &[Written {
            dir: None,
            token: None,
            items: files(entries),
        }],
    )
}

fn sample() -> StatCache {
    let level = [("a", entry(1)), ("b", entry(2))];
    cache(
        Some(boot(3)),
        &[
            Written {
                dir: Some("z/y"),
                token: None,
                items: files(&[("x", entry(4))]),
            },
            Written {
                dir: None,
                token: Some(token(1)),
                items: vec![
                    Item::File {
                        name: "a",
                        entry: level[0].1,
                        base: Some(kind(&level[0].1)),
                    },
                    Item::File {
                        name: "a.b",
                        entry: entry(3),
                        base: Some(kind(&entry(3))),
                    },
                    Item::Dir {
                        name: "z",
                        token: token(2),
                    },
                ],
            },
            Written {
                dir: Some("a.b"),
                token: None,
                items: Vec::new(),
            },
            Written {
                dir: Some("d"),
                token: None,
                items: files(&level),
            },
        ],
    )
}

/// A block as a test reads it: its path, its token, and its entries by name.
type Read = (String, Option<Token>, Vec<(String, Record)>);

/// What `cache` records, block by block, in the order of paths.
fn records(cache: &StatCache) -> Vec<Read> {
    cache
        .blocks
        .iter()
        .map(|block| {
            let path = String::from_utf8(cache.path(block).to_vec()).unwrap();
            let entries = cache
                .entries(block)
                .map(|(name, record)| (String::from_utf8(name.to_vec()).unwrap(), record))
                .collect();
            (path, block.token, entries)
        })
        .collect()
}

#[test]
fn a_cache_reads_back_as_written() {
    for boot in [None, Some(boot(0)), Some(boot(u8::MAX))] {
        let mut written = sample();
        written.boot = boot;
        let read = decode(written.encode(), NO_BUG).unwrap();
        assert_eq!(read, written);
        assert_eq!(records(&read), records(&written));
        assert_eq!(read.boot(), boot);
        assert_eq!(read.len(), 5);
        let empty = StatCache {
            boot,
            ..StatCache::new()
        };
        assert_eq!(decode(empty.encode(), NO_BUG).unwrap(), empty);
    }
}

#[test]
fn blocks_are_kept_in_the_order_of_paths_whatever_the_order_written() {
    let cache = sample();
    let paths: Vec<String> = records(&cache).into_iter().map(|(path, ..)| path).collect();
    // The block of `a.b` holds nothing and has no token: it is not written.
    assert_eq!(paths, ["", "d", "z/y"]);
    assert!(cache.contains(&p("a")));
    assert!(cache.contains(&p("a.b")));
    assert!(cache.contains(&p("d/b")));
    assert!(cache.contains(&p("z/y/x")));
    assert!(!cache.contains(&p("z")), "a directory");
    assert!(!cache.contains(&p("b")));
    assert!(!cache.contains(&p("z/x")));
    assert_eq!(cache.block(Some(&p("z"))), None);
    let root = cache.block(None).unwrap();
    assert_eq!(StatCache::token(&root), Some(token(1)));
    let mut entries = cache.entries(&root);
    assert_eq!(
        entries
            .seek(b"a.b")
            .map(|record| matches!(record, Record::File { .. })),
        Some(true)
    );
    assert_eq!(entries.seek(b"y"), None);
    assert_eq!(entries.seek(b"z"), Some(Record::Dir(token(2))));
}

#[test]
fn a_cache_vouches_only_in_the_boot_it_was_read_in() {
    let none = NO_BUG;
    let cache = flat(7, &[("a", entry(1))]);
    assert!(cache.read_in(Some(boot(7)), none));
    assert!(!cache.read_in(Some(boot(8)), none));
    // A system that can't tell its boot trusts nothing.
    assert!(!cache.read_in(None, none));
    // Nor does a cache read where the boot could not be told.
    let unknown = StatCache {
        boot: None,
        ..cache.clone()
    };
    assert!(!unknown.read_in(None, none));
    assert!(!unknown.read_in(Some(boot(7)), none));
    assert!(!StatCache::new().read_in(Some(boot(7)), none));
}

/// The entries that [`frozen`] keeps: at the root, level with the base of token 5, the
/// directory `a` of token 3 and the link `f`; in `d`, the file `g`.
fn frozen_cache() -> StatCache {
    let link = Entry {
        link: true,
        len: 2,
        modified: at(3, 400),
        id: Some(FileId::from_bytes([9; 16])),
        content: ContentId::from_hash(Hash::from_bytes([7; 32])),
        size: 5,
        checked: UNIX_EPOCH - Duration::new(1, 100),
        clock: Some(at(4, 500)),
    };
    let file = Entry {
        link: false,
        len: 256,
        modified: UNIX_EPOCH,
        id: None,
        content: ContentId::from_hash(Hash::from_bytes([8; 32])),
        size: 256,
        checked: at(10, 0),
        clock: None,
    };
    cache(
        Some(boot(6)),
        &[
            Written {
                dir: Some("d"),
                token: None,
                items: files(&[("g", file)]),
            },
            Written {
                dir: None,
                token: Some(token(5)),
                items: vec![
                    Item::Dir {
                        name: "a",
                        token: token(3),
                    },
                    Item::File {
                        name: "f",
                        entry: link,
                        base: Some(FileKind::Symlink),
                    },
                ],
            },
        ],
    )
}

/// The bytes of the file that keeps [`frozen_cache`]. Its times are in steps of 100 ns, the
/// finest that Windows keeps.
fn frozen() -> Vec<u8> {
    let mut expected = b"urd-stat".to_vec();
    expected.extend_from_slice(&[4, 0, 0, 0]);
    // The boot, and two blocks.
    expected.push(1);
    expected.extend_from_slice(&[6; 16]);
    expected.extend_from_slice(&[2, 0, 0, 0]);
    // The root: no path, the token 5, two entries.
    expected.extend_from_slice(&[0, 0]);
    expected.push(1);
    expected.extend_from_slice(&[5; 32]);
    expected.extend_from_slice(&[2, 0, 0, 0]);
    // `a`: a directory of the base, of token 3.
    expected.extend_from_slice(&[1, b'a', 2]);
    expected.extend_from_slice(&[3; 32]);
    // `f`: a link of 2 bytes, modified 3 s 400 ns after 1970, with an id.
    expected.extend_from_slice(&[1, b'f', 1]);
    expected.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
    expected.extend_from_slice(&3_u64.to_le_bytes());
    expected.extend_from_slice(&400_u32.to_le_bytes());
    expected.push(1);
    expected.extend_from_slice(&[9; 16]);
    expected.extend_from_slice(&[5, 0, 0, 0, 0, 0, 0, 0]);
    expected.extend_from_slice(&[7; 32]);
    // One second and 100 ns before 1970: -2 s, then 999 999 900 ns.
    expected.extend_from_slice(&(-2_i64).to_le_bytes());
    expected.extend_from_slice(&999_999_900_u32.to_le_bytes());
    // The file system's clock at 4 s 500 ns.
    expected.push(1);
    expected.extend_from_slice(&4_i64.to_le_bytes());
    expected.extend_from_slice(&500_u32.to_le_bytes());
    // A link in the base.
    expected.push(3);
    // `d`: no token, one entry.
    expected.extend_from_slice(&[1, 0, b'd']);
    expected.extend_from_slice(&[0; 33]);
    expected.extend_from_slice(&[1, 0, 0, 0]);
    // `g`: a file of 256 bytes, modified at 1970, with no id, no clock, no kind of the base.
    expected.extend_from_slice(&[1, b'g', 0]);
    expected.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    expected.extend_from_slice(&[0; 12]);
    expected.extend_from_slice(&[0; 17]);
    expected.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    expected.extend_from_slice(&[8; 32]);
    expected.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    expected.extend_from_slice(&[0; 13]);
    expected.push(0);
    let checksum = Hash::of(Domain::Content, &expected);
    expected.extend_from_slice(checksum.as_bytes());
    expected
}

#[test]
fn the_layout_is_the_documented_one() {
    let cache = frozen_cache();
    assert_eq!(cache.encode(), frozen());
    let read = decode(frozen(), NO_BUG).unwrap();
    assert_eq!(read, cache);
    assert_eq!(records(&read), records(&cache));
    assert_eq!(read.len(), 2);
}

#[test]
fn a_file_of_version_3_2_or_1_is_no_cache() {
    // Version 3: one list of entries by whole path, here a link `f`.
    let mut three = b"urd-stat".to_vec();
    three.extend_from_slice(&[3, 0, 0, 0]);
    three.push(1);
    three.extend_from_slice(&[6; 16]);
    three.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
    three.extend_from_slice(&[1, 0, b'f', 1]);
    three.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
    three.extend_from_slice(&3_u64.to_le_bytes());
    three.extend_from_slice(&400_u32.to_le_bytes());
    three.push(1);
    three.extend_from_slice(&[9; 16]);
    three.extend_from_slice(&[5, 0, 0, 0, 0, 0, 0, 0]);
    three.extend_from_slice(&[7; 32]);
    three.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    three.extend_from_slice(&[0; 13]);
    // Version 2: the same, without the clock.
    let mut two = three.clone();
    two[8] = 2;
    two.truncate(two.len() - 13);
    // Version 1: no boot, no id.
    let mut one = b"urd-stat".to_vec();
    one.extend_from_slice(&[1, 0, 0, 0]);
    one.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
    one.extend_from_slice(&[1, 0, b'f', 0]);
    one.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
    one.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0]);
    one.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
    one.extend_from_slice(&[7; 32]);
    one.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    for (version, mut old) in [(3, three), (2, two), (1, one)] {
        let checksum = Hash::of(Domain::Content, &old);
        old.extend_from_slice(checksum.as_bytes());
        assert!(decode(old, NO_BUG).is_none(), "version {version}");
    }
}

#[test]
fn times_before_and_after_1970_read_back() {
    for time in [
        UNIX_EPOCH,
        at(0, 1),
        at(1_700_000_000, 999_999_999),
        UNIX_EPOCH - Duration::new(0, 1),
        UNIX_EPOCH - Duration::new(5, 0),
        UNIX_EPOCH - Duration::new(5, 500),
    ] {
        assert_eq!(time_from(time_parts(time).unwrap()), Some(time), "{time:?}");
    }
    assert_eq!(time_from((0, 1_000_000_000)), None);
}

#[test]
fn a_file_cut_short_anywhere_is_no_cache() {
    let bytes = sample().encode();
    for len in 0..bytes.len() {
        assert!(
            decode(bytes[..len].to_vec(), NO_BUG).is_none(),
            "cut at {len}"
        );
    }
}

#[test]
fn a_file_with_any_byte_changed_is_no_cache() {
    let bytes = sample().encode();
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x10;
        assert!(decode(damaged, NO_BUG).is_none(), "byte {at}");
    }
}

/// The bytes of a file of version 4 that holds `blocks`, as given, with a checksum that
/// matches.
fn file_of(blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = b"urd-stat".to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&[0; 17]);
    bytes.extend_from_slice(&u32::try_from(blocks.len()).unwrap().to_le_bytes());
    for block in blocks {
        bytes.extend_from_slice(block);
    }
    let checksum = Hash::of(Domain::Content, &bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    bytes
}

/// The bytes of a block of `path`, with `token`, holding `entries` as given.
fn block_of(path: &str, token: Option<Token>, entries: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = u16::try_from(path.len()).unwrap().to_le_bytes().to_vec();
    bytes.extend_from_slice(path.as_bytes());
    push_maybe(&mut bytes, token.map(Token::to_bytes));
    bytes.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_le_bytes());
    for entry in entries {
        bytes.extend_from_slice(entry);
    }
    bytes
}

/// The bytes of the entry of the file `name`, with its kind in the base.
fn file_entry(name: &str, base: Option<FileKind>) -> Vec<u8> {
    let mut bytes = Vec::new();
    assert!(push_file(&mut bytes, name, &entry(2), base));
    bytes
}

/// The bytes of the entry of the link `name`, with its kind in the base.
fn link_entry(name: &str, base: Option<FileKind>) -> Vec<u8> {
    let mut bytes = Vec::new();
    let link = Entry {
        link: true,
        ..entry(2)
    };
    assert!(push_file(&mut bytes, name, &link, base));
    bytes
}

/// The bytes of the entry of the subdirectory `name`.
fn dir_entry(name: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    assert!(push_dir(&mut bytes, name, token(4)));
    bytes
}

#[test]
fn blocks_or_names_out_of_order_or_twice_are_no_cache() {
    let block = |path: &str| block_of(path, None, &[file_entry("f", None)]);
    let good = file_of(&[block(""), block("a"), block("a/b"), block("a.b")]);
    assert_eq!(decode(good, NO_BUG).unwrap().len(), 4);
    for blocks in [
        vec![block("a"), block("")],
        vec![block("a.b"), block("a/b")],
        vec![block("a"), block("a")],
    ] {
        assert!(decode(file_of(&blocks), NO_BUG).is_none());
    }
    let names = |names: &[&str]| -> Vec<Vec<u8>> {
        names.iter().map(|name| file_entry(name, None)).collect()
    };
    assert!(decode(file_of(&[block_of("", None, &names(&["a", "b"]))]), NO_BUG).is_some());
    for out_of_order in [&["b", "a"][..], &["a", "a"]] {
        let blocks = [block_of("", None, &names(out_of_order))];
        assert!(
            decode(file_of(&blocks), NO_BUG).is_none(),
            "{out_of_order:?}"
        );
    }
}

#[test]
fn a_block_records_directories_and_kinds_of_the_base_only_with_a_token() {
    let accepted = |blocks: &[Vec<u8>]| decode(file_of(blocks), NO_BUG).is_some();
    let regular = Some(FileKind::Regular);
    assert!(accepted(&[block_of(
        "",
        Some(token(1)),
        &[dir_entry("d"), file_entry("f", regular)]
    )]));
    assert!(accepted(&[block_of("", None, &[file_entry("f", None)])]));
    // A directory, or a kind of the base, without a token.
    assert!(!accepted(&[block_of("", None, &[dir_entry("d")])]));
    assert!(!accepted(&[block_of(
        "",
        None,
        &[file_entry("f", regular)]
    )]));
    // A file of a level block with no kind of the base.
    assert!(!accepted(&[block_of(
        "",
        Some(token(1)),
        &[file_entry("f", None)]
    )]));
    // The kind of a link for a file, where the system makes no links; but a link has the
    // kind of a link.
    let link = Some(FileKind::Symlink);
    assert!(accepted(&[block_of(
        "",
        Some(token(1)),
        &[file_entry("f", link)]
    )]));
    for kind in [regular, Some(FileKind::Executable)] {
        assert!(!accepted(&[block_of(
            "",
            Some(token(1)),
            &[link_entry("l", kind)]
        )]));
    }
    assert!(accepted(&[block_of(
        "",
        Some(token(1)),
        &[link_entry("l", link)]
    )]));
    // Names a repository can't hold, and a path that is none.
    for name in [".", "..", "a/b"] {
        assert!(
            !accepted(&[block_of("", None, &[file_entry(name, None)])]),
            "{name}"
        );
    }
    for path in ["/", "a//b", "..", "a/"] {
        let blocks = [block_of(path, None, &[file_entry("f", None)])];
        assert!(!accepted(&blocks), "{path}");
    }
}

#[test]
fn a_file_of_another_version_or_with_odd_tags_is_no_cache() {
    let block = block_of(
        "",
        Some(token(1)),
        &[file_entry("f", Some(FileKind::Regular))],
    );
    let good = file_of(std::slice::from_ref(&block));
    assert!(decode(good.clone(), NO_BUG).is_some());
    let changed = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] = value;
        let body = bytes.len() - Hash::LEN;
        let checksum = Hash::of(Domain::Content, &bytes[..body]);
        bytes[body..].copy_from_slice(checksum.as_bytes());
        bytes
    };
    for version in [0, 1, 2, 3, 5] {
        assert!(
            decode(changed(8, version), NO_BUG).is_none(),
            "version {version}"
        );
    }
    // The boot: none with bytes, or a tag that is neither.
    assert!(decode(changed(12, 2), NO_BUG).is_none());
    assert!(decode(changed(13, 1), NO_BUG).is_none());
    // The token's tag.
    let token_tag = HEADER_LEN + 2;
    assert_eq!(good[token_tag], 1);
    assert!(decode(changed(token_tag, 2), NO_BUG).is_none());
    assert!(decode(changed(token_tag, 0), NO_BUG).is_none());
    // The kind of the entry.
    let kind = HEADER_LEN + 2 + 33 + 4 + 2;
    assert_eq!(good[kind], FILE);
    assert!(decode(changed(kind, 3), NO_BUG).is_none());
    // Bytes after the last block, or a block too many.
    let mut longer = good[..good.len() - Hash::LEN].to_vec();
    longer.push(0);
    let checksum = Hash::of(Domain::Content, &longer);
    longer.extend_from_slice(checksum.as_bytes());
    assert!(decode(longer, NO_BUG).is_none());
    assert!(decode(changed(HEADER_LEN - 4, 2), NO_BUG).is_none());
    assert!(decode(Vec::new(), NO_BUG).is_none());
    assert!(decode(vec![0; 100], NO_BUG).is_none());
}

/// What the system says of a file that `entry` describes, `shift` later.
fn seen(entry: &Entry, shift: Duration) -> Stat {
    Stat {
        kind: if entry.link {
            EntryKind::Symlink
        } else {
            EntryKind::File
        },
        len: entry.len,
        modified: entry.modified + shift,
        id: entry.id,
    }
}

const SETTLE: Duration = Duration::from_secs(120);

/// An entry of a file without an id, modified at second 1000, checked at second `checked`.
fn checked_at(checked: u64) -> Entry {
    Entry {
        modified: at(1000, 0),
        checked: at(checked, 0),
        ..entry(0)
    }
}

#[test]
fn an_entry_vouches_only_for_its_kind_length_and_time() {
    let entry = checked_at(2000);
    let dir = Some(at(500, 0));
    let none = NO_BUG;
    assert!(entry.vouches_for(&seen(&entry, Duration::ZERO), dir, SETTLE, none));
    // 100 ns: the finest step of a file's time that Windows keeps.
    let later = seen(&entry, Duration::from_nanos(100));
    assert!(!entry.vouches_for(&later, dir, SETTLE, none));
    let longer = Stat {
        len: entry.len + 1,
        ..seen(&entry, Duration::ZERO)
    };
    assert!(!entry.vouches_for(&longer, dir, SETTLE, none));
    let link = Stat {
        kind: EntryKind::Symlink,
        ..seen(&entry, Duration::ZERO)
    };
    assert!(!entry.vouches_for(&link, dir, SETTLE, none));
}

#[test]
fn an_entry_vouches_once_settled_after_its_file_and_its_directory() {
    let none = NO_BUG;
    let dir = Some(at(1000, 0));
    // The file's time is second 1000: settled from second 1120 on.
    let unsettled = checked_at(1119);
    let now = seen(&unsettled, Duration::ZERO);
    assert!(!unsettled.vouches_for(&now, dir, SETTLE, none));
    let settled = checked_at(1120);
    assert!(settled.vouches_for(&now, dir, SETTLE, none));
    // The directory changed later than the file: settled from its time on.
    assert!(!settled.vouches_for(&now, Some(at(1001, 0)), SETTLE, none));
    assert!(checked_at(1121).vouches_for(&now, Some(at(1001, 0)), SETTLE, none));
    // A directory whose time is unknown vouches for nothing.
    assert!(!checked_at(5000).vouches_for(&now, None, SETTLE, none));
    // A time so far that it can't be settled is never settled.
    // About the year 19,400: far, and still a time that Windows can hold (it stops near the
    // year 30,800).
    let far = UNIX_EPOCH + Duration::from_secs(1 << 39);
    let mut odd = checked_at(5000);
    odd.modified = far;
    let now = seen(&odd, Duration::ZERO);
    assert!(!odd.vouches_for(&now, dir, Duration::MAX, none));
}

#[test]
fn a_cache_gains_by_a_settled_entry_a_path_gone_or_another_boot() {
    let gains = |new: &StatCache, old: &StatCache| gains_over(new, old, SETTLE);
    let (old, settled, unsettled) = (checked_at(2000), checked_at(3000), checked_at(1100));
    let before = flat(1, &[("a", old), ("b", old)]);
    // The same: nothing gained.
    assert!(!gains(&before, &before));
    // An entry read again, or a new one, whose file has not settled: the next status reads
    // that file again anyway.
    assert!(!gains(&flat(1, &[("a", unsettled), ("b", old)]), &before));
    assert!(!gains(
        &flat(1, &[("a", old), ("ab", unsettled), ("b", old)]),
        &before
    ));
    // An entry whose file has settled since it was last checked, new or read again.
    assert!(gains(&flat(1, &[("a", settled), ("b", old)]), &before));
    assert!(gains(
        &flat(1, &[("a", old), ("b", old), ("c", settled)]),
        &before
    ));
    // A path gone.
    assert!(gains(&flat(1, &[("b", old)]), &before));
    assert!(gains(&flat(1, &[("a", old)]), &before));
    // Another boot, or one that can't be told.
    assert!(gains(&flat(2, &[("a", old), ("b", old)]), &before));
    let unknown = StatCache {
        boot: None,
        ..before.clone()
    };
    assert!(gains(&unknown, &before));
    // From an empty cache, in the same boot: only settled entries gain.
    let empty = flat(1, &[]);
    assert!(!gains(&flat(1, &[("a", unsettled)]), &empty));
    assert!(gains(&flat(1, &[("a", settled)]), &empty));
}

#[test]
fn a_cache_gains_by_a_block_gone_whole_or_new() {
    let gains = |new: &StatCache, old: &StatCache| gains_over(new, old, SETTLE);
    let (old, unsettled) = (checked_at(2000), checked_at(1100));
    let block = |dir, entries: &[(&'static str, Entry)]| Written {
        dir,
        token: None,
        items: files(entries),
    };
    let before = cache(
        Some(boot(1)),
        &[block(None, &[("a", old)]), block(Some("d"), &[("b", old)])],
    );
    let root_only = cache(Some(boot(1)), &[block(None, &[("a", old)])]);
    assert!(gains(&root_only, &before), "the files of `d` gone");
    let more = cache(
        Some(boot(1)),
        &[
            block(None, &[("a", old)]),
            block(Some("d"), &[("b", old)]),
            block(Some("e"), &[("c", unsettled)]),
        ],
    );
    assert!(!gains(&more, &before), "a new block of files not settled");
    let settled = cache(
        Some(boot(1)),
        &[
            block(None, &[("a", old)]),
            block(Some("d"), &[("b", old)]),
            block(Some("e"), &[("c", old)]),
        ],
    );
    assert!(gains(&settled, &before), "a new block of a settled file");
}

#[test]
fn a_cache_gains_by_a_token_new_or_changed_and_not_by_one_lost() {
    let gains = |new: &StatCache, old: &StatCache| gains_over(new, old, SETTLE);
    let old = checked_at(2000);
    let level = |token: Option<Token>| {
        cache(
            Some(boot(1)),
            &[Written {
                dir: None,
                token,
                items: vec![Item::File {
                    name: "a",
                    entry: old,
                    base: Some(FileKind::Regular),
                }],
            }],
        )
    };
    let (none, one, two) = (level(None), level(Some(token(1))), level(Some(token(2))));
    assert!(gains(&one, &none), "gained");
    assert!(gains(&two, &one), "changed");
    assert!(!gains(&one, &one), "the same");
    assert!(!gains(&none, &one), "lost: the old one is still true");
    // A level directory of no file at all, new.
    let empty = cache(
        Some(boot(1)),
        &[Written {
            dir: None,
            token: Some(token(1)),
            items: Vec::new(),
        }],
    );
    assert!(gains(&empty, &flat(1, &[])));
    assert!(!gains(&empty, &empty));
}

/// An entry of a file without an id, modified at second 1000, checked at second 1001,
/// long before it settles, that recorded the file system's clock at second `clock`.
fn clocked_at(clock: u64) -> Entry {
    Entry {
        clock: Some(at(clock, 0)),
        ..checked_at(1001)
    }
}

#[test]
fn an_entry_vouches_before_it_settles_once_the_clock_had_passed_its_time() {
    let none = NO_BUG;
    let dir = Some(at(900, 0));
    let now = seen(&checked_at(1001), Duration::ZERO);
    assert!(
        !checked_at(1001).vouches_for(&now, dir, SETTLE, none),
        "no clock"
    );
    // The clock strictly after the file's time.
    assert!(clocked_at(1001).vouches_for(&now, dir, SETTLE, none));
    // At the same time: the tick of a change after the reading.
    let tie = clocked_at(1000);
    assert!(!tie.vouches_for(&now, dir, SETTLE, none));
    #[cfg(feature = "bugs")]
    assert!(tie.vouches_for(&now, dir, SETTLE, crate::Bug::TrustClockTie));
    // Before it, a clock that lags: nothing.
    assert!(!clocked_at(999).vouches_for(&now, dir, SETTLE, none));
    // The rest of the rule holds as before: a later time, another length.
    let later = seen(&clocked_at(1001), Duration::from_secs(1));
    assert!(!clocked_at(2000).vouches_for(&later, dir, SETTLE, none));
    let longer = Stat {
        len: now.len + 1,
        ..now
    };
    assert!(!clocked_at(2000).vouches_for(&longer, dir, SETTLE, none));
}

#[test]
fn without_ids_the_directory_must_be_older_than_the_clock_or_settled() {
    let none = NO_BUG;
    let now = seen(&checked_at(1001), Duration::ZERO);
    let entry = clocked_at(1005);
    // The directory's entries changed before the clock was read: none since.
    assert!(entry.vouches_for(&now, Some(at(1004, 0)), SETTLE, none));
    // In the clock's tick or after: maybe after the reading.
    for dir in [at(1005, 0), at(1006, 0)] {
        assert!(!entry.vouches_for(&now, Some(dir), SETTLE, none), "{dir:?}");
    }
    #[cfg(feature = "bugs")]
    {
        use crate::Bug::{IgnoreDirectoryClock, TrustClockTie};
        assert!(entry.vouches_for(&now, Some(at(1005, 0)), SETTLE, TrustClockTie));
        assert!(entry.vouches_for(&now, Some(at(1006, 0)), SETTLE, IgnoreDirectoryClock));
    }
    // A directory whose time is unknown vouches for nothing.
    assert!(!entry.vouches_for(&now, None, SETTLE, none));
    // A file that settled in a directory that did not, as before: the directory's time
    // against the clock.
    let settled = Entry {
        clock: Some(at(5000, 0)),
        ..checked_at(2000)
    };
    let now = seen(&settled, Duration::ZERO);
    assert!(settled.vouches_for(&now, Some(at(4999, 0)), SETTLE, none));
    assert!(!settled.vouches_for(&now, Some(at(5000, 0)), SETTLE, none));
    // With ids, the directory is not looked at.
    let id = Some(FileId::from_bytes([1; 16]));
    let with_id = Entry { id, ..entry };
    let now = Stat { id, ..now };
    let now = Stat {
        modified: with_id.modified,
        ..now
    };
    assert!(with_id.vouches_for(&now, Some(at(9000, 0)), SETTLE, none));
}

#[test]
fn a_cache_gains_by_an_entry_that_the_clock_vouches_for() {
    let gains = |new: &StatCache, old: &StatCache| gains_over(new, old, SETTLE);
    let old = checked_at(2000);
    let before = flat(1, &[("a", old)]);
    // Read again before it settled: the clock vouches for it, or not.
    assert!(gains(&flat(1, &[("a", clocked_at(1001))]), &before));
    assert!(!gains(&flat(1, &[("a", clocked_at(1000))]), &before));
    assert!(!gains(&flat(1, &[("a", checked_at(1001))]), &before));
    // New.
    assert!(gains(
        &flat(1, &[("a", old), ("b", clocked_at(1001))]),
        &before
    ));
    // The same entry, the clock and all: nothing gained.
    let kept = flat(1, &[("a", clocked_at(1001))]);
    assert!(!gains(&kept, &kept));
}

#[test]
fn a_clock_whose_sync_failed_is_taken_from_every_entry_that_recorded_it() {
    let (taken, other) = (clocked_at(1001), clocked_at(1002));
    let mut cache = cache(
        Some(boot(1)),
        &[
            Written {
                dir: None,
                token: Some(token(1)),
                items: vec![
                    Item::Dir {
                        name: "d",
                        token: token(2),
                    },
                    Item::File {
                        name: "e",
                        entry: taken,
                        base: Some(FileKind::Regular),
                    },
                ],
            },
            Written {
                dir: Some("d"),
                token: None,
                items: files(&[("a", taken), ("b", other), ("c", checked_at(2000))]),
            },
        ],
    );
    cache.drop_clock(at(1001, 0));
    let without = Entry {
        clock: None,
        ..taken
    };
    let found = records(&cache);
    assert_eq!(
        found[0].2,
        [
            ("d".to_owned(), Record::Dir(token(2))),
            (
                "e".to_owned(),
                Record::File {
                    entry: without,
                    base: Some(FileKind::Regular)
                }
            ),
        ]
    );
    let entries: Vec<Entry> = found[1]
        .2
        .iter()
        .map(|(_, record)| match record {
            Record::File { entry, .. } => *entry,
            Record::Dir(_) | Record::Unreadable => panic!("only files in `d`"),
        })
        .collect();
    assert_eq!(entries, [without, other, checked_at(2000)]);
    // Still a whole cache.
    assert_eq!(decode(cache.encode(), NO_BUG).unwrap(), cache);
}

#[test]
fn an_entry_with_an_id_vouches_only_for_that_file_whatever_its_directory() {
    let none = NO_BUG;
    let id = |n| Some(FileId::from_bytes([n; 16]));
    let entry = Entry {
        id: id(1),
        ..checked_at(1120)
    };
    let now = seen(&entry, Duration::ZERO);
    // The same file: the directory's time is not looked at.
    assert!(entry.vouches_for(&now, Some(at(5000, 0)), SETTLE, none));
    assert!(entry.vouches_for(&now, None, SETTLE, none));
    // Still settled after its own time only.
    let unsettled = Entry {
        id: id(1),
        ..checked_at(1119)
    };
    assert!(!unsettled.vouches_for(&now, Some(at(0, 0)), SETTLE, none));
    // Another file, or one whose id can't be told now, is read.
    let dir = Some(at(0, 0));
    for other in [id(2), None] {
        let found = Stat { id: other, ..now };
        assert!(!entry.vouches_for(&found, dir, SETTLE, none), "{other:?}");
    }
    // An entry without an id never vouches for a file that has one.
    let found = Stat { id: id(1), ..now };
    assert!(!checked_at(1120).vouches_for(&found, dir, SETTLE, none));
}

#[test]
fn an_entry_of_a_time_this_system_cannot_hold_is_unreadable_and_the_block_whole() {
    // The farthest time the layout holds: Linux holds it, Windows does not.
    let mut far = file_entry("b", None);
    let modified = 1 + 1 + 1 + 8;
    far[modified..modified + 8].copy_from_slice(&i64::MAX.to_le_bytes());
    let entries = [file_entry("a", None), far, file_entry("c", None)];
    let cache = decode(file_of(&[block_of("", None, &entries)]), NO_BUG).unwrap();
    assert_eq!(cache.len(), 3);
    let root = cache.block(None).unwrap();
    let found: Vec<(String, bool)> = cache
        .entries(&root)
        .map(|(name, record)| {
            let name = String::from_utf8(name.to_vec()).unwrap();
            (name, matches!(record, Record::File { .. }))
        })
        .collect();
    let held = time_from((i64::MAX, 0)).is_some();
    let expected = [("a", true), ("b", held), ("c", true)].map(|(n, f)| (n.to_owned(), f));
    assert_eq!(found, expected);
    if !held {
        assert_eq!(cache.entries(&root).nth(1).unwrap().1, Record::Unreadable);
    }
}
