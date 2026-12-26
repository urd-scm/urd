//! The layers checked at the protocol level, through a small client, where no mount can be
//! made: each test runs on every layer, prints what each answered, and checks what each is
//! expected to answer, differences included.

#![allow(
    clippy::pedantic,
    clippy::style,
    clippy::complexity,
    clippy::panic,
    missing_docs,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::too_many_lines,
    reason = "a throwaway comparison"
)]

use std::path::PathBuf;
use std::sync::Arc;

use urd_nfs_spike::base::{self, Item, Items};
use urd_nfs_spike::client::{Client, How};
use urd_nfs_spike::run::{Layer, Running};
use urd_types::id::TreeId;
use urd_vfs::{MemSource, MoveLabels};

/// A folder for a test's state, under the build's folder for tests, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str, layer: Layer) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "nfs-spike-{what}-{}-{}",
            layer.name(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file(data: &[u8], exec: bool) -> Item {
    Item::File {
        exec,
        data: Arc::from(data),
    }
}

fn small_base() -> Items {
    let mut items = Items::new();
    items.insert("src".into(), Item::Dir);
    items.insert("src/main.rs".into(), file(b"fn main() {}\n", false));
    items.insert("src/lib.rs".into(), file(b"pub fn f() {}\n", false));
    items.insert("run.sh".into(), file(&vec![7; 70_000], true));
    items.insert("link".into(), Item::Link(b"run.sh".to_vec()));
    items.insert("empty".into(), Item::Dir);
    items.insert("full".into(), Item::Dir);
    items.insert("full/x".into(), file(b"x", false));
    items.insert("victim".into(), file(b"v", false));
    items.insert("empty2".into(), Item::Dir);
    items
}

fn start(layer: Layer, scratch: &Scratch, items: &Items) -> (Running, MemSource, TreeId) {
    let source = MemSource::new();
    let tree = base::build(&source, items);
    let running = Running::start(layer, &scratch.0, source.clone(), tree).unwrap();
    (running, source, tree)
}

/// The checks of one layer: name, what it answered, whether that is what a POSIX file
/// system would give.
type Row = (&'static str, String, bool);

fn basics(layer: Layer) -> Vec<Row> {
    let scratch = Scratch::new("basics", layer);
    let (running, _, _) = start(layer, &scratch, &small_base());
    let mut c = Client::connect(&running.addr()).unwrap();
    let top = c.mount().unwrap();
    let mut rows: Vec<Row> = Vec::new();
    let mut row = |name, got: String, ok| rows.push((name, got, ok));

    let (status, found) = c.lookup(&top, b"src").unwrap();
    let src = found.unwrap().0;
    row("lookup a folder", format!("{status}"), status == 0);
    let (status, _) = c.lookup(&top, b"missing").unwrap();
    row(
        "lookup a missing name: NOENT (2)",
        format!("{status}"),
        status == 2,
    );

    let (_, main) = c.walk(&top, "src/main.rs").unwrap();
    let main = main.unwrap();
    let (status, data, eof) = c.read(&main, 0, 100).unwrap();
    row(
        "read a file whole, eof",
        format!("{status} {} {eof}", data.len()),
        status == 0 && data == b"fn main() {}\n" && eof,
    );

    let link = c.walk(&top, "link").unwrap().1.unwrap();
    let (status, target) = c.readlink(&link).unwrap();
    row(
        "readlink",
        format!("{status} {}", String::from_utf8_lossy(&target)),
        target == b"run.sh",
    );

    // Writes: unstable, then COMMIT.
    let (status, count, committed, verf) = c.write(&main, 0, b"FN", 0).unwrap();
    row(
        "write unstable: committed 0 (UNSTABLE) or 2 (FILE_SYNC)",
        format!("{status} {count} committed={committed}"),
        status == 0 && count == 2,
    );
    let commit = c.commit(&main);
    row(
        "commit after an unstable write, same verifier",
        format!(
            "{:?}",
            commit
                .as_ref()
                .map(|(s, v)| (*s, *v == verf))
                .map_err(ToString::to_string)
        ),
        matches!(commit, Ok((0, v)) if v == verf),
    );
    let (_, data, _) = c.read(&main, 0, 100).unwrap();
    row(
        "read what was written",
        String::from_utf8_lossy(&data).into_owned(),
        data == b"FN main() {}\n",
    );

    // CREATE, the three ways.
    let (status, fh, attr) = c
        .create(
            &src,
            b"new.rs",
            How::Unchecked {
                mode: 0o640,
                truncate: false,
            },
        )
        .unwrap();
    row(
        "create unchecked, mode 0640",
        format!("{status} {:o}", attr.map_or(0, |a| a.mode)),
        status == 0 && fh.is_some() && attr.is_some_and(|a| a.mode == 0o640),
    );
    let (status, _, _) = c
        .create(&src, b"new.rs", How::Guarded { mode: 0o644 })
        .unwrap();
    row(
        "create guarded over a file: EXIST (17)",
        format!("{status}"),
        status == 17,
    );
    let (status, fh, _) = c
        .create(
            &src,
            b"excl.rs",
            How::Exclusive {
                verf: 0x1234_5678_9abc_def0,
            },
        )
        .unwrap();
    row(
        "create exclusive",
        format!("{status}"),
        status == 0 && fh.is_some(),
    );
    let (status, again, _) = c
        .create(
            &src,
            b"excl.rs",
            How::Exclusive {
                verf: 0x1234_5678_9abc_def0,
            },
        )
        .unwrap();
    row(
        "create exclusive sent again, same verifier: OK, same file",
        format!("{status}"),
        status == 0 && again == fh,
    );
    let (status, _, _) = c
        .create(&src, b"excl.rs", How::Exclusive { verf: 1 })
        .unwrap();
    row(
        "create exclusive, another verifier: EXIST (17)",
        format!("{status}"),
        status == 17,
    );

    // MKDIR keeps its mode.
    let (status, dir, attr) = c.mkdir(&top, b"private", 0o700).unwrap();
    row(
        "mkdir 0700 shows 0700",
        format!("{status} {:o}", attr.map_or(0, |a| a.mode)),
        status == 0 && dir.is_some() && attr.is_some_and(|a| a.mode == 0o700),
    );

    let (status, _, attr) = c.symlink(&top, b"ln2", b"src/main.rs").unwrap();
    row(
        "symlink",
        format!("{status} kind={}", attr.map_or(0, |a| a.kind)),
        status == 0 && attr.is_some_and(|a| a.kind == 5),
    );

    // Removals.
    let status = c.rmdir(&top, b"full").unwrap();
    row(
        "rmdir a folder that is not empty: NOTEMPTY (66)",
        format!("{status}"),
        status == 66,
    );
    let status = c.rmdir(&top, b"victim").unwrap();
    row(
        "rmdir a file: NOTDIR (20)",
        format!("{status}"),
        status == 20,
    );
    let status = c.remove(&top, b"empty").unwrap();
    row(
        "remove a folder: ISDIR (21) or PERM (1)",
        format!("{status}"),
        status == 21 || status == 1,
    );
    let status = c.rmdir(&top, b"empty2").unwrap();
    row("rmdir an empty folder", format!("{status}"), status == 0);
    let status = c.rename(&top, b"run.sh", &src, b"run2.sh").unwrap();
    row(
        "rename into another folder",
        format!("{status}"),
        status == 0,
    );
    let status = c.remove(&src, b"run2.sh").unwrap();
    row("remove a file", format!("{status}"), status == 0);

    // SETATTR.
    let (status, attr) = c
        .setattr(&main, Some(0o444), Some(3), Some((1_000_000_000, 5)))
        .unwrap();
    row(
        "setattr mode, size and time",
        format!(
            "{status} {:o} {} {:?}",
            attr.map_or(0, |a| a.mode),
            attr.map_or(0, |a| a.size),
            attr.map(|a| a.mtime)
        ),
        status == 0
            && attr
                .is_some_and(|a| a.mode == 0o444 && a.size == 3 && a.mtime == (1_000_000_000, 5)),
    );
    // ACCESS of a read-only file, asked by its owner: no MODIFY (0x4) nor EXTEND (0x8).
    let (status, granted) = c.access(&main, 0x3f).unwrap();
    row(
        "access of a 0444 file: read only",
        format!("{status} {granted:#x}"),
        status == 0 && granted & 0xc == 0 && granted & 1 == 1,
    );
    let (status, granted) = c.access(&src, 0x3f).unwrap();
    row(
        "access of a 0755 folder: all but execute",
        format!("{status} {granted:#x}"),
        status == 0 && granted == 0x1f,
    );

    // Handles of another workspace, or malformed.
    let mut other = main.clone();
    other[0] ^= 0xff;
    let (status, _) = c.getattr(&other).unwrap();
    row(
        "getattr of a handle of another run or workspace: STALE (70) or BADHANDLE (10001)",
        format!("{status}"),
        status == 70 || status == 10_001,
    );
    let (status, _) = c.getattr(&main[..8]).unwrap();
    row(
        "getattr of a short handle: BADHANDLE (10001)",
        format!("{status}"),
        status == 10_001,
    );

    let (status, info) = c.fsinfo(&top).unwrap();
    row(
        "fsinfo rtmax/rtpref/wtmax/dtpref",
        format!("{status} {info:?}"),
        status == 0,
    );

    // LINK, which a repository can't keep.
    let link = c.call(100_003, 15, &{
        let mut e = urd_nfs_spike::xdr::Enc::new();
        e.opaque(&main).opaque(&top).opaque(b"hard");
        e.buf
    });
    let link = link.map(|reply| u32::from_be_bytes(reply[..4].try_into().unwrap()));
    row(
        "link: NOTSUPP (10004)",
        format!("{:?}", link.as_ref().map_err(ToString::to_string)),
        matches!(link, Ok(10_004)),
    );

    running.stop().unwrap();
    rows
}

fn print(title: &str, results: &[(Layer, Vec<Row>)]) {
    println!("\n== {title}");
    for (index, (name, _, _)) in results[0].1.iter().enumerate() {
        let cells: Vec<String> = results
            .iter()
            .map(|(layer, rows)| {
                let (_, got, ok) = &rows[index];
                format!(
                    "{}: {} {got}",
                    layer.name(),
                    if *ok { "ok" } else { "DIFFERS" }
                )
            })
            .collect();
        println!("- {name}\n    {}", cells.join("\n    "));
    }
}

#[test]
fn the_procedures_answer_as_a_file_system_would() {
    let results: Vec<(Layer, Vec<Row>)> = Layer::ALL
        .iter()
        .map(|layer| (*layer, basics(*layer)))
        .collect();
    print("procedures", &results);
    let failing = |layer: Layer| -> Vec<&'static str> {
        results
            .iter()
            .find(|(l, _)| *l == layer)
            .unwrap()
            .1
            .iter()
            .filter(|(_, _, ok)| !ok)
            .map(|(name, _, _)| *name)
            .collect()
    };
    assert!(
        failing(Layer::Ours).is_empty(),
        "ours: {:?}",
        failing(Layer::Ours)
    );
    // What nfsserve 0.11 is known to answer otherwise.
    let theirs = failing(Layer::Nfsserve);
    for known in [
        "commit after an unstable write, same verifier",
        "create exclusive sent again, same verifier: OK, same file",
        "mkdir 0700 shows 0700",
        "rmdir a file: NOTDIR (20)",
        "remove a folder: ISDIR (21) or PERM (1)",
        "access of a 0444 file: read only",
        "access of a 0755 folder: all but execute",
        "link: NOTSUPP (10004)",
    ] {
        assert!(
            theirs.contains(&known),
            "nfsserve now answers as expected: {known}"
        );
    }
}

/// A folder of 3,000 entries, listed page after page.
#[test]
fn a_large_folder_lists_whole() {
    let mut items = Items::new();
    items.insert("big".into(), Item::Dir);
    for k in 0..3000 {
        items.insert(format!("big/entry-{k:05}"), file(b"x", false));
    }
    println!("\n== a folder of 3,000 entries, paged");
    for layer in Layer::ALL {
        let scratch = Scratch::new("large", layer);
        let (running, _, _) = start(layer, &scratch, &items);
        let mut c = Client::connect(&running.addr()).unwrap();
        let top = c.mount().unwrap();
        let dir = c.walk(&top, "big").unwrap().1.unwrap();
        for (plus, size) in [(false, 8192), (true, 8192), (true, 65_536)] {
            let listed = c.list(&dir, plus, size);
            let names = listed.as_ref().map(|entries| {
                let mut names: Vec<&[u8]> = entries
                    .iter()
                    .map(|e| &e.name[..])
                    .filter(|n| *n != b"." && *n != b"..")
                    .collect();
                names.sort_unstable();
                names.dedup();
                names.len()
            });
            println!(
                "- {}: {} pages of {size}: {:?}",
                layer.name(),
                if plus { "READDIRPLUS" } else { "READDIR" },
                names.as_ref().map_err(ToString::to_string)
            );
            match (layer, plus) {
                // nfsserve passes no cookie to plain READDIR: every page is the first again.
                (Layer::Nfsserve | Layer::NfsserveStable, false) => assert!(listed.is_err()),
                _ => assert_eq!(names.unwrap(), 3000),
            }
        }
        running.stop().unwrap();
    }
}

/// A folder emptied while it is listed, as a recursive removal does it: a page read, its
/// names removed, the next page asked from the last cookie. Every name must come once.
#[test]
fn a_folder_emptied_while_listed() {
    let mut items = Items::new();
    items.insert("big".into(), Item::Dir);
    for k in 0..3000 {
        items.insert(format!("big/entry-{k:05}"), file(b"x", false));
    }
    println!("\n== a folder emptied while it is listed");
    for layer in Layer::ALL {
        let scratch = Scratch::new("emptied", layer);
        let (running, _, _) = start(layer, &scratch, &items);
        let mut c = Client::connect(&running.addr()).unwrap();
        let top = c.mount().unwrap();
        let dir = c.walk(&top, "big").unwrap().1.unwrap();
        let (mut cookie, mut verf) = (0u64, 0u64);
        let mut seen = std::collections::BTreeSet::new();
        let mut pages = 0;
        let mut error = None;
        loop {
            pages += 1;
            let page = match c.readdirplus(&dir, cookie, verf, 8192, 8192) {
                Ok(page) if page.status == 0 => page,
                Ok(page) => {
                    error = Some(format!("status {}", page.status));
                    break;
                }
                Err(e) => {
                    error = Some(e.to_string());
                    break;
                }
            };
            for entry in &page.entries {
                cookie = entry.cookie;
                if entry.name == b"." || entry.name == b".." {
                    continue;
                }
                seen.insert(entry.name.clone());
                c.remove(&dir, &entry.name).unwrap();
            }
            verf = page.verf;
            if page.eof || pages > 1000 {
                break;
            }
        }
        let left = c
            .list(&dir, false, 65_536)
            .map(|entries| entries.len().saturating_sub(2));
        println!(
            "- {}: {pages} pages, {} names seen, left after: {left:?}, error: {error:?}",
            layer.name(),
            seen.len()
        );
        assert_eq!(seen.len(), 3000);
        assert_eq!(left.unwrap(), 0);
        running.stop().unwrap();
    }
}

/// A handle taken before the server restarts, used after.
#[test]
fn handles_across_a_restart() {
    println!("\n== a restart of the server");
    for layer in Layer::ALL {
        let scratch = Scratch::new("restart", layer);
        let (running, source, tree) = start(layer, &scratch, &small_base());
        let mut c = Client::connect(&running.addr()).unwrap();
        let top = c.mount().unwrap();
        let main = c.walk(&top, "src/main.rs").unwrap().1.unwrap();
        let made = c
            .create(
                &top,
                b"made.txt",
                How::Unchecked {
                    mode: 0o644,
                    truncate: false,
                },
            )
            .unwrap()
            .1
            .unwrap();
        let (_, _, committed, verf) = c.write(&made, 0, b"hello", 0).unwrap();
        running.stop().unwrap();
        let running = Running::start(layer, &scratch.0, source, tree).unwrap();
        let mut c = Client::connect(&running.addr()).unwrap();
        let (base_status, _) = c.getattr(&main).unwrap();
        let (made_status, attr) = c.getattr(&made).unwrap();
        let commit = c.commit(&made).map(|(s, v)| (s, v == verf));
        println!(
            "- {}: base file {base_status}, file made {made_status} (size {:?}), write committed={committed}, commit after: {:?}",
            layer.name(),
            attr.map(|a| a.size),
            commit.as_ref().map_err(ToString::to_string)
        );
        match layer {
            Layer::Ours => {
                assert_eq!((base_status, made_status), (0, 0));
                // Another run: another verifier, so the client sends its writes again.
                assert!(matches!(commit, Ok((0, false))));
            }
            Layer::Nfsserve => assert_eq!((base_status, made_status), (70, 70)),
            Layer::NfsserveStable => assert_eq!((base_status, made_status), (0, 0)),
        }
        running.stop().unwrap();
    }
}

/// The base moves under the server: what a client asking again sees.
#[test]
fn a_move_of_the_base_shows_in_the_attributes() {
    println!("\n== a move of the base");
    let before = small_base();
    let mut after = before.clone();
    after.insert("src/main.rs".into(), file(b"fn main() {1}\n", false));
    after.insert("src/lib.rs".into(), file(b"pub fn g() {}\n", false));
    after.remove("full/x");
    after.insert("full/y".into(), file(b"y", false));
    for layer in Layer::ALL {
        let scratch = Scratch::new("move", layer);
        let source = MemSource::new();
        let tree = base::build(&source, &before);
        let next = base::build(&source, &after);
        let running = Running::start(layer, &scratch.0, source, tree).unwrap();
        let mut c = Client::connect(&running.addr()).unwrap();
        let top = c.mount().unwrap();
        let lib = c.walk(&top, "src/lib.rs").unwrap().1.unwrap();
        let x = c.walk(&top, "full/x").unwrap().1.unwrap();
        let (_, old) = c.getattr(&lib).unwrap();
        let (_, old_data, _) = c.read(&lib, 0, 100).unwrap();
        running
            .block_on(running.vfs.move_base(next, &MoveLabels::default()))
            .unwrap();
        let (_, new) = c.getattr(&lib).unwrap();
        let (_, data, _) = c.read(&lib, 0, 100).unwrap();
        let (gone, _) = c.getattr(&x).unwrap();
        let full = c.walk(&top, "full").unwrap().1.unwrap();
        let names: Vec<Vec<u8>> = c
            .list(&full, true, 8192)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        let (old, new) = (old.unwrap(), new.unwrap());
        println!(
            "- {}: same size {}, same inode {}, mtime changed {}, ctime changed {}, new bytes {}, removed file's handle {gone}, listing {:?}",
            layer.name(),
            old.size == new.size,
            old.fileid == new.fileid,
            old.mtime != new.mtime,
            old.ctime != new.ctime,
            data != old_data,
            names
                .iter()
                .map(|n| String::from_utf8_lossy(n).into_owned())
                .collect::<Vec<_>>()
        );
        assert_eq!(old.fileid, new.fileid);
        assert_ne!(old.mtime, new.mtime);
        assert_eq!(data, b"pub fn g() {}\n");
        assert_eq!(gone, 70);
        running.stop().unwrap();
    }
}
