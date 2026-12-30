//! The behaviour every [`Env`] must have, written once and run against each implementation.
//!
//! Each check takes the environment, a directory it may fill, and what it needs to reach its
//! own host on the network.

#![allow(
    dead_code,
    reason = "each test binary runs the checks of its own implementation"
)]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_env::{
    Boot, DirEntry, EntryKind, Env, File, FileId, Fs, Listener, LockKind, LockOf, Metadata, Net,
    OpenOptions,
};

/// Runs every check of the file system, in a fresh directory `dir` that already exists.
///
/// Where systems differ (the executable bit, links on Windows), a check takes what the
/// implementation shows it supports, checks the rest accordingly, and prints the branch it
/// didn't run.
pub(crate) async fn file_system<E: Env>(env: &E, dir: &Path) {
    let fs = env.fs().clone();
    let dir = dir.to_path_buf();
    let inside = dir.clone();
    env.blocking(move || {
        let dir = inside;
        files_round_trip(&fs, &dir);
        lengths(&fs, &dir);
        open_options(&fs, &dir);
        directories(&fs, &dir);
        renames_and_removals(&fs, &dir);
        open_handles_outlive_names(&fs, &dir);
        metadata_of_entries(&fs, &dir);
        open_files_describe_themselves(&fs, &dir);
        executable_bit(&fs, &dir);
        private_directories(&fs, &dir);
        symbolic_links(&fs, &dir);
        listings_with_metadata(&fs, &dir);
        copies(&fs, &dir);
    })
    .await;
    modification_times(env, &dir).await;
}

fn copies<F: Fs>(fs: &F, dir: &Path) {
    let from = dir.join("copy-from");
    let to = dir.join("copy-to");
    let data: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
    let file = fs.open(&from, &OpenOptions::create()).unwrap();
    file.write_all_at(&data, 0).unwrap();
    drop(file);

    // A longer file at `to` is replaced.
    let old = fs.open(&to, &OpenOptions::create()).unwrap();
    old.write_all_at(&vec![9; 400_000], 0).unwrap();
    drop(old);
    assert_eq!(fs.copy_file(&from, &to).unwrap(), data.len() as u64);
    let copy = fs.open(&to, &OpenOptions::read_write()).unwrap();
    assert_eq!(copy.len().unwrap(), data.len() as u64);
    let mut back = vec![0; data.len()];
    copy.read_exact_at(&mut back, 0).unwrap();
    assert_eq!(back, data);

    // The copy is a file of its own: writing it leaves the original as it was, whether
    // their blocks were shared or not.
    copy.write_all_at(b"changed", 0).unwrap();
    copy.set_len(10).unwrap();
    let original = fs.open(&from, &OpenOptions::read_only()).unwrap();
    assert_eq!(original.len().unwrap(), data.len() as u64);
    let mut head = [0; 7];
    original.read_exact_at(&mut head, 0).unwrap();
    assert_eq!(head, data[..7]);

    // An empty file copies to an empty file.
    let empty = dir.join("copy-empty");
    drop(fs.open(&empty, &OpenOptions::create()).unwrap());
    let empty_copy = dir.join("copy-empty-copy");
    assert_eq!(fs.copy_file(&empty, &empty_copy).unwrap(), 0);
    assert_eq!(fs.metadata(&empty_copy).unwrap().len, 0);

    // Nothing at `from`: nothing is made at `to`.
    let nowhere = dir.join("copy-of-nothing");
    let err = fs
        .copy_file(&dir.join("copy-missing"), &nowhere)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert_eq!(
        fs.metadata(&nowhere).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

fn files_round_trip<F: Fs>(fs: &F, dir: &Path) {
    let path = dir.join("round-trip");
    let file = fs.open(&path, &OpenOptions::create()).unwrap();
    assert_eq!(file.len().unwrap(), 0);
    assert!(file.is_empty().unwrap());

    file.write_all_at(b"hello world", 0).unwrap();
    file.write_all_at(b"W", 6).unwrap();
    assert_eq!(file.len().unwrap(), 11);

    let mut buf = [0; 11];
    assert_eq!(file.read_at(&mut buf, 0).unwrap(), 11);
    assert_eq!(&buf, b"hello World");

    // A read at the end returns what is left, and nothing past it.
    let mut buf = [0; 8];
    assert_eq!(file.read_at(&mut buf, 6).unwrap(), 5);
    assert_eq!(&buf[..5], b"World");
    assert_eq!(file.read_at(&mut buf, 11).unwrap(), 0);
    assert_eq!(file.read_at(&mut buf, 100).unwrap(), 0);

    let mut buf = [0; 5];
    file.read_exact_at(&mut buf, 6).unwrap();
    assert_eq!(&buf, b"World");
    let mut buf = [0; 6];
    let err = file.read_exact_at(&mut buf, 6).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    // Writing past the end fills the gap with zeros.
    file.write_all_at(b"!", 14).unwrap();
    assert_eq!(file.len().unwrap(), 15);
    let mut buf = [0xff; 4];
    file.read_exact_at(&mut buf, 11).unwrap();
    assert_eq!(buf, [0, 0, 0, b'!']);

    file.sync_data().unwrap();
    drop(file);

    // A second handle sees the same bytes.
    let again = fs.open(&path, &OpenOptions::read_only()).unwrap();
    let mut buf = [0; 15];
    again.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"hello World\0\0\0!");
    let err = again.write_all_at(b"x", 0).unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
}

fn lengths<F: Fs>(fs: &F, dir: &Path) {
    let file = fs
        .open(&dir.join("lengths"), &OpenOptions::create())
        .unwrap();
    file.write_all_at(b"abcdef", 0).unwrap();

    file.set_len(3).unwrap();
    assert_eq!(file.len().unwrap(), 3);
    file.set_len(5).unwrap();
    let mut buf = [0xff; 5];
    file.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"abc\0\0", "set_len extends with zeros");

    file.set_len(0).unwrap();
    assert!(file.is_empty().unwrap());
    file.sync_data().unwrap();
}

fn open_options<F: Fs>(fs: &F, dir: &Path) {
    let path = dir.join("options");

    let err = fs.open(&path, &OpenOptions::read_only()).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    let err = fs.open(&path, &OpenOptions::read_write()).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    let file = fs.open(&path, &OpenOptions::create_new()).unwrap();
    file.write_all_at(b"content", 0).unwrap();
    drop(file);
    let err = fs.open(&path, &OpenOptions::create_new()).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

    // `create` keeps what is there; `truncate` empties it.
    let file = fs.open(&path, &OpenOptions::create()).unwrap();
    assert_eq!(file.len().unwrap(), 7);
    let truncate = OpenOptions {
        truncate: true,
        ..OpenOptions::read_write()
    };
    let file = fs.open(&path, &truncate).unwrap();
    assert_eq!(file.len().unwrap(), 0);

    for options in [
        OpenOptions::default(),
        OpenOptions {
            create: true,
            ..OpenOptions::read_only()
        },
        OpenOptions {
            truncate: true,
            ..OpenOptions::read_only()
        },
    ] {
        let err = fs.open(&path, &options).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{options:?}");
    }

    // A directory is not a file.
    fs.create_dir_all(&dir.join("not-a-file")).unwrap();
    for options in [OpenOptions::read_only(), OpenOptions::read_write()] {
        assert!(fs.open(&dir.join("not-a-file"), &options).is_err());
    }
}

fn directories<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("tree");
    fs.create_dir_all(&root.join("b/deep/er")).unwrap();
    fs.create_dir_all(&root.join("b/deep")).unwrap();
    // No two names differ only by case: on macOS and Windows they would be one name.
    // `Z` comes first bytewise, and last in an order that ignores case.
    for name in ["c", "a", "Z", "d.txt"] {
        fs.open(&root.join(name), &OpenOptions::create_new())
            .unwrap();
    }

    let entries = fs.read_dir(&root).unwrap();
    let expected = [
        ("Z", EntryKind::File),
        ("a", EntryKind::File),
        ("b", EntryKind::Dir),
        ("c", EntryKind::File),
        ("d.txt", EntryKind::File),
    ]
    .map(|(name, kind)| DirEntry {
        name: name.into(),
        kind,
    });
    assert_eq!(entries, expected, "sorted by name, bytewise");

    assert_eq!(
        fs.read_dir(&root.join("b")).unwrap(),
        [DirEntry {
            name: "deep".into(),
            kind: EntryKind::Dir,
        }]
    );
    let err = fs.read_dir(&root.join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(fs.read_dir(&root.join("a")).is_err());
    assert!(fs.create_dir_all(&root.join("a/below-a-file")).is_err());

    fs.sync_dir(&root).unwrap();
    fs.sync_dir(&root.join("b/deep")).unwrap();
    assert!(fs.sync_dir(&root.join("missing")).is_err());

    // Only empty directories can be removed.
    assert!(fs.remove_dir(&root.join("b")).is_err());
    fs.remove_dir(&root.join("b/deep/er")).unwrap();
    fs.remove_dir(&root.join("b/deep")).unwrap();
    fs.remove_dir(&root.join("b")).unwrap();
    assert!(fs.remove_dir(&root.join("a")).is_err(), "a file");
    assert!(fs.remove_dir(&root.join("b")).is_err(), "gone");
    assert_eq!(fs.read_dir(&root).unwrap().len(), 4);
}

fn renames_and_removals<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("renames");
    fs.create_dir_all(&root.join("sub")).unwrap();
    write_new(fs, &root.join("old"), b"old content");
    write_new(fs, &root.join("new"), b"new content");

    // Replacing a file: the classic atomic update.
    fs.rename(&root.join("new"), &root.join("old")).unwrap();
    assert_eq!(read_all(fs, &root.join("old")), b"new content");
    let err = fs
        .open(&root.join("new"), &OpenOptions::read_only())
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // Moving to another directory.
    fs.rename(&root.join("old"), &root.join("sub/moved"))
        .unwrap();
    assert_eq!(read_all(fs, &root.join("sub/moved")), b"new content");
    assert_eq!(names(fs, &root), ["sub"]);
    fs.sync_dir(&root).unwrap();
    fs.sync_dir(&root.join("sub")).unwrap();

    let err = fs
        .rename(&root.join("missing"), &root.join("x"))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    fs.remove_file(&root.join("sub/moved")).unwrap();
    assert_eq!(names(fs, &root.join("sub")), Vec::<String>::new());
    let err = fs.remove_file(&root.join("sub/moved")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(fs.remove_file(&root.join("sub")).is_err(), "a directory");
}

fn open_handles_outlive_names<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("handles");
    fs.create_dir_all(&root).unwrap();
    write_new(fs, &root.join("kept"), b"still here");
    write_new(fs, &root.join("replaced"), b"first");
    write_new(fs, &root.join("replacement"), b"second");

    let kept = fs
        .open(&root.join("kept"), &OpenOptions::read_only())
        .unwrap();
    fs.remove_file(&root.join("kept")).unwrap();
    let mut buf = [0; 10];
    kept.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"still here");

    let replaced = fs
        .open(&root.join("replaced"), &OpenOptions::read_only())
        .unwrap();
    fs.rename(&root.join("replacement"), &root.join("replaced"))
        .unwrap();
    let mut buf = [0; 5];
    replaced.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"first", "the open handle keeps the old file");
    assert_eq!(read_all(fs, &root.join("replaced")), b"second");
}

fn metadata_of_entries<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("metadata");
    fs.create_dir_all(&root.join("sub")).unwrap();
    write_new(fs, &root.join("file"), b"12345");

    let file = fs.metadata(&root.join("file")).unwrap();
    assert_eq!((file.kind, file.len), (EntryKind::File, 5));
    assert_ne!(file.executable, Some(true), "a new file is not executable");
    let sub = fs.metadata(&root.join("sub")).unwrap();
    assert_eq!((sub.kind, sub.executable), (EntryKind::Dir, None));
    assert_eq!(fs.metadata(&root).unwrap().kind, EntryKind::Dir);

    let err = fs.metadata(&root.join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(fs.metadata(&root.join("file").join("below")).is_err());

    // An open file says the same as its name.
    let handle = fs
        .open(&root.join("file"), &OpenOptions::read_only())
        .unwrap();
    assert_eq!(handle.metadata().unwrap(), file);
}

fn open_files_describe_themselves<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("measured");
    fs.create_dir_all(&root).unwrap();

    // Its name given to another file.
    write_new(fs, &root.join("replaced"), b"12345");
    write_new(fs, &root.join("replacement"), b"1234567");
    let handle = fs
        .open(&root.join("replaced"), &OpenOptions::read_only())
        .unwrap();
    fs.rename(&root.join("replacement"), &root.join("replaced"))
        .unwrap();
    assert_eq!(fs.metadata(&root.join("replaced")).unwrap().len, 7);
    let open = handle.metadata().unwrap();
    assert_eq!(
        (open.kind, open.len),
        (EntryKind::File, 5),
        "the handle's own file"
    );

    // Its name gone.
    write_new(fs, &root.join("removed"), b"123");
    let handle = fs
        .open(&root.join("removed"), &OpenOptions::read_only())
        .unwrap();
    fs.remove_file(&root.join("removed")).unwrap();
    let open = handle.metadata().unwrap();
    assert_eq!(
        (open.kind, open.len),
        (EntryKind::File, 3),
        "it outlives its name"
    );
}

fn executable_bit<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("modes");
    fs.create_dir_all(&root.join("sub")).unwrap();
    let (script, other) = (root.join("script"), root.join("other"));
    write_new(fs, &script, b"#!/bin/sh\n");
    write_new(fs, &other, b"data");
    let bit = |path: &Path| fs.metadata(path).unwrap().executable;

    if bit(&script).is_some() {
        assert_eq!(bit(&script), Some(false), "a new file is not executable");
        let handle = fs.open(&script, &OpenOptions::read_only()).unwrap();
        fs.set_executable(&script, true).unwrap();
        assert_eq!(bit(&script), Some(true));
        assert_eq!(
            handle.metadata().unwrap().executable,
            Some(true),
            "the open file"
        );
        assert_eq!(bit(&other), Some(false), "only that file");
        fs.set_executable(&script, true).unwrap();
        assert_eq!(bit(&script), Some(true), "twice is once");

        // The bit belongs to the file: a new name or new content keeps it.
        let moved = root.join("moved");
        fs.rename(&script, &moved).unwrap();
        assert_eq!(bit(&moved), Some(true));
        let truncate = OpenOptions {
            truncate: true,
            ..OpenOptions::read_write()
        };
        fs.open(&moved, &truncate).unwrap();
        assert_eq!(bit(&moved), Some(true));

        fs.set_executable(&moved, false).unwrap();
        assert_eq!(bit(&moved), Some(false));
        assert_eq!(handle.metadata().unwrap().executable, Some(false));
    } else {
        println!("the executable bit: none here, so only checked that setting it changes nothing");
        fs.set_executable(&script, true).unwrap();
        assert_eq!(bit(&script), None);
        assert_eq!(bit(&other), None);
        fs.set_executable(&script, false).unwrap();
        assert_eq!(bit(&script), None);
    }

    // Only a file has the bit.
    let err = fs.set_executable(&root.join("sub"), true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(bit(&root.join("sub")), None);
    let err = fs.set_executable(&root.join("missing"), true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

fn private_directories<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("private");
    let (made, inner, other) = (
        root.join("made"),
        root.join("made").join("inner"),
        root.join("other"),
    );
    fs.create_dir_all(&inner).unwrap();
    fs.create_dir_all(&other).unwrap();
    write_new(fs, &root.join("file"), b"data");
    let private = |path: &Path| fs.metadata(path).unwrap().private;
    let (inner_before, other_before) = (private(&inner), private(&other));

    fs.make_dir_private(&made).unwrap();
    if private(&made).is_some() {
        assert_eq!(private(&made), Some(true));
        fs.make_dir_private(&made).unwrap();
        assert_eq!(private(&made), Some(true), "twice is once");
        // Listed, it says the same.
        let listed = fs.read_dir_with_metadata(&root).unwrap();
        let (_, found) = listed.iter().find(|(name, _)| name == "made").unwrap();
        assert_eq!(found.private, Some(true));
    } else {
        println!("private directories: no modes here, so only checked that it changes nothing");
        assert_eq!(private(&made), None);
    }
    // Only that directory: neither what it holds nor its neighbour.
    assert_eq!(
        (private(&inner), private(&other)),
        (inner_before, other_before)
    );
    assert_eq!(private(&root.join("file")), None, "a file says nothing");

    // Only a directory is made private.
    let err = fs.make_dir_private(&root.join("file")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let err = fs.make_dir_private(&root.join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

/// Checks that the link `link` to the directory `target` is not made private, and leaves
/// its target alone.
fn no_private_link<F: Fs>(fs: &F, link: &Path, target: &Path) {
    let before = fs.metadata(target).unwrap();
    let err = fs.make_dir_private(link).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs.metadata(target).unwrap(), before);
    assert_eq!(
        fs.metadata(link).unwrap().private,
        None,
        "a link says nothing"
    );
}

/// Whether `err` is Windows refusing to make a link, for want of the privilege
/// (`ERROR_PRIVILEGE_NOT_HELD`).
fn links_refused(err: &io::Error) -> bool {
    cfg!(windows) && err.raw_os_error() == Some(1314)
}

fn symbolic_links<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("links");
    fs.create_dir_all(&root.join("real-dir")).unwrap();
    write_new(fs, &root.join("target"), b"through the link");
    write_new(fs, &root.join("real-dir").join("inside"), b"inside");

    // A relative link to a file.
    let link = root.join("to-file");
    if let Err(err) = fs.symlink(Path::new("target"), &link) {
        assert!(links_refused(&err), "{err}");
        println!("symbolic links: refused ({err}), so only checked that a caller can fall back");
        let err = fs.metadata(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "nothing was made");
        write_new(fs, &link, b"target");
        assert_eq!(fs.metadata(&link).unwrap().kind, EntryKind::File);
        return;
    }
    let found = fs.metadata(&link).unwrap();
    assert_eq!((found.kind, found.executable), (EntryKind::Symlink, None));
    assert_eq!(fs.read_link(&link).unwrap(), Path::new("target"));
    assert_eq!(read_all(fs, &link), b"through the link", "open follows it");
    let handle = fs.open(&link, &OpenOptions::read_only()).unwrap();
    let through = handle.metadata().unwrap();
    assert_eq!((through.kind, through.len), (EntryKind::File, 16));

    // A link to a directory: followed in the middle of a path, not at its end.
    let to_dir = root.join("to-dir");
    fs.symlink(Path::new("real-dir"), &to_dir).unwrap();
    assert_eq!(fs.metadata(&to_dir).unwrap().kind, EntryKind::Symlink);
    assert_eq!(read_all(fs, &to_dir.join("inside")), b"inside");
    let inside = fs.metadata(&to_dir.join("inside")).unwrap();
    assert_eq!(inside.kind, EntryKind::File);
    assert_eq!(names(fs, &to_dir), ["inside"]);

    // The target is kept as given: relative or absolute, existing or not.
    let up = root.join("real-dir").join("up");
    let climbing = Path::new("..").join("target");
    fs.symlink(&climbing, &up).unwrap();
    assert_eq!(fs.read_link(&up).unwrap(), climbing);
    assert_eq!(read_all(fs, &up), b"through the link");
    let absolute = root.join("absolute");
    fs.symlink(&root.join("target"), &absolute).unwrap();
    assert_eq!(fs.read_link(&absolute).unwrap(), root.join("target"));
    assert_eq!(read_all(fs, &absolute), b"through the link");
    let dangling = root.join("dangling");
    fs.symlink(Path::new("missing"), &dangling).unwrap();
    assert_eq!(fs.metadata(&dangling).unwrap().kind, EntryKind::Symlink);
    assert_eq!(fs.read_link(&dangling).unwrap(), Path::new("missing"));
    let err = fs.open(&dangling, &OpenOptions::read_only()).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    // A new file needs a free name: a link has it, even a link to nothing, and nothing is
    // made through it.
    let err = fs
        .open(&dangling, &OpenOptions::create_new())
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    let err = fs.metadata(&root.join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "made through the link");

    let expected = [
        ("absolute", EntryKind::Symlink),
        ("dangling", EntryKind::Symlink),
        ("real-dir", EntryKind::Dir),
        ("target", EntryKind::File),
        ("to-dir", EntryKind::Symlink),
        ("to-file", EntryKind::Symlink),
    ]
    .map(|(name, kind)| DirEntry {
        name: name.into(),
        kind,
    });
    assert_eq!(
        fs.read_dir(&root).unwrap(),
        expected,
        "links are listed as links"
    );

    // A name that is taken can't become a link; only a link has a target.
    for taken in ["to-file", "target", "real-dir", "dangling"] {
        let err = fs.symlink(Path::new("x"), &root.join(taken)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{taken}");
    }
    for not_a_link in ["target", "real-dir"] {
        let err = fs.read_link(&root.join(not_a_link)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{not_a_link}");
    }
    let err = fs.read_link(&root.join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // set_executable, make_dir_private and remove_dir refuse a link, and leave its target
    // alone.
    let before = fs.metadata(&root.join("target")).unwrap();
    let err = fs.set_executable(&link, true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs.metadata(&root.join("target")).unwrap(), before);
    no_private_link(fs, &to_dir, &root.join("real-dir"));
    assert!(fs.remove_dir(&to_dir).is_err());
    assert_eq!(fs.metadata(&to_dir).unwrap().kind, EntryKind::Symlink);

    // rename and remove_file act on the link, not on its target.
    let renamed = root.join("renamed");
    fs.rename(&link, &renamed).unwrap();
    assert_eq!(fs.read_link(&renamed).unwrap(), Path::new("target"));
    let err = fs.metadata(&link).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    fs.remove_file(&renamed).unwrap();
    fs.remove_file(&to_dir).unwrap();
    assert_eq!(read_all(fs, &root.join("target")), b"through the link");
    assert_eq!(names(fs, &root.join("real-dir")), ["inside", "up"]);
    assert_eq!(
        names(fs, &root),
        ["absolute", "dangling", "real-dir", "target"]
    );
}

/// What `read_dir` and `metadata` say of the directory `dir`: each entry, sorted by name,
/// with what is at its path, links not followed.
fn listed_one_by_one<F: Fs>(fs: &F, dir: &Path) -> Vec<(std::ffi::OsString, Metadata)> {
    fs.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|entry| {
            let found = fs.metadata(&dir.join(&entry.name)).unwrap();
            assert_eq!(found.kind, entry.kind, "{entry:?}");
            (entry.name, found)
        })
        .collect()
}

fn listings_with_metadata<F: Fs>(fs: &F, dir: &Path) {
    let root = dir.join("listed");
    fs.create_dir_all(&root.join("sub").join("deeper")).unwrap();
    write_new(fs, &root.join("sub").join("inside"), b"inside");
    // Bytewise: `Z` first, then the others; no two names differ only by case.
    for (name, content) in [
        ("b", &b"bb"[..]),
        ("Z", b"z"),
        ("a.txt", b"a text"),
        ("e", b""),
    ] {
        write_new(fs, &root.join(name), content);
    }
    if fs.metadata(&root.join("b")).unwrap().executable.is_some() {
        fs.set_executable(&root.join("b"), true).unwrap();
    }
    let links = fs.symlink(Path::new("sub"), &root.join("to-sub")).is_ok()
        && fs
            .symlink(Path::new("nowhere"), &root.join("dangling"))
            .is_ok();
    if !links {
        println!("listings with metadata: links refused here, so listed without them");
    }

    // The same as one call per entry, whatever each entry is.
    let listed = fs.read_dir_with_metadata(&root).unwrap();
    assert_eq!(listed, listed_one_by_one(fs, &root));
    let names: Vec<&str> = listed
        .iter()
        .map(|(name, _)| name.to_str().unwrap())
        .collect();
    let mut expected = vec!["Z", "a.txt", "b", "e", "sub"];
    if links {
        expected.extend(["dangling", "to-sub"]);
        expected.sort_unstable();
    }
    assert_eq!(names, expected, "sorted by name, bytewise");
    for (name, found) in &listed {
        let kind = match name.to_str().unwrap() {
            "sub" => EntryKind::Dir,
            "dangling" | "to-sub" => EntryKind::Symlink,
            _ => EntryKind::File,
        };
        assert_eq!(
            found.kind,
            kind,
            "{}: links are not followed",
            name.display()
        );
    }
    let b = &listed[2].1;
    assert_eq!(b.len, 2);
    assert_ne!(b.executable, Some(false), "the bit, where there is one");

    // A directory below, and through a link at the end of the path, which is followed as
    // `read_dir` follows it.
    let sub = fs.read_dir_with_metadata(&root.join("sub")).unwrap();
    assert_eq!(sub, listed_one_by_one(fs, &root.join("sub")));
    assert_eq!(sub.len(), 2);
    if links {
        let through = fs.read_dir_with_metadata(&root.join("to-sub")).unwrap();
        assert_eq!(through.len(), 2);
        for ((name, found), (via, seen)) in sub.iter().zip(&through) {
            assert_eq!((name, found.kind, found.len), (via, seen.kind, seen.len));
        }
    }

    // An empty directory, and what is no directory.
    assert_eq!(
        fs.read_dir_with_metadata(&root.join("sub").join("deeper"))
            .unwrap(),
        []
    );
    let err = fs
        .read_dir_with_metadata(&root.join("missing"))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(
        fs.read_dir_with_metadata(&root.join("b")).is_err(),
        "a file"
    );
}

/// Checks the ids of files, in a fresh directory `dir` that already exists, and returns
/// whether the implementation gives them.
pub(crate) async fn file_ids<E: Env>(env: &E, dir: &Path) -> bool {
    let fs = env.fs().clone();
    let root = dir.join("ids");
    env.blocking(move || ids_in(&fs, &root)).await
}

fn ids_in<F: Fs>(fs: &F, root: &Path) -> bool {
    fs.create_dir_all(&root.join("sub")).unwrap();
    let (a, b) = (root.join("a"), root.join("b"));
    write_new(fs, &a, b"same size");
    write_new(fs, &b, b"same size");
    let id = |path: &Path| fs.metadata(path).unwrap().id;
    let handle = fs.open(&a, &OpenOptions::read_write()).unwrap();
    let Some(first) = id(&a) else {
        println!("file ids: none here, so only checked that none is given");
        for path in [&b, root, &root.join("sub")] {
            assert_eq!(id(path), None, "{}", path.display());
        }
        assert_eq!(handle.metadata().unwrap().id, None, "an open file");
        return false;
    };

    // The same file, read twice and through an open handle.
    assert_eq!(id(&a), Some(first), "read twice");
    assert_eq!(handle.metadata().unwrap().id, Some(first), "an open file");
    assert_eq!(FileId::from_bytes(first.to_bytes()), first, "stored");

    // Written, cut, its bit changed, renamed: the same file.
    handle.write_all_at(b", longer", 9).unwrap();
    assert_eq!(id(&a), Some(first), "written");
    handle.set_len(4).unwrap();
    assert_eq!(id(&a), Some(first), "cut");
    fs.set_executable(&a, true).unwrap();
    assert_eq!(id(&a), Some(first), "made executable");
    let moved = root.join("sub").join("moved");
    fs.rename(&a, &moved).unwrap();
    assert_eq!(id(&moved), Some(first), "renamed");
    assert_eq!(handle.metadata().unwrap().id, Some(first), "renamed, open");

    // Renamed over another: the name has the id of the file that moved, and the file it
    // replaced, still open, keeps its own.
    let other = id(&b).unwrap();
    assert_ne!(other, first, "two files");
    let replaced = fs.open(&b, &OpenOptions::read_only()).unwrap();
    fs.rename(&moved, &b).unwrap();
    assert_eq!(id(&b), Some(first), "the file that moved");
    assert_eq!(
        replaced.metadata().unwrap().id,
        Some(other),
        "the file replaced"
    );

    // Directories have ids of their own.
    let mut seen = vec![
        first,
        other,
        id(root).unwrap(),
        id(&root.join("sub")).unwrap(),
    ];

    let link = root.join("link");
    if let Err(err) = fs.symlink(Path::new("b"), &link) {
        assert!(links_refused(&err), "{err}");
        println!("file ids: links refused ({err}), so not checked for links");
    } else {
        // A link has its own id; what is opened through it is its target.
        let own = id(&link).unwrap();
        assert_ne!(own, first, "a link has its own id, not its target's");
        let through = fs.open(&link, &OpenOptions::read_only()).unwrap();
        assert_eq!(
            through.metadata().unwrap().id,
            Some(first),
            "opened through it"
        );
        // Two names of one file, through a link to a directory: one id.
        write_new(fs, &root.join("sub").join("inside"), b"inside");
        fs.symlink(Path::new("sub"), &root.join("to-sub")).unwrap();
        let inside = id(&root.join("sub").join("inside")).unwrap();
        let via = id(&root.join("to-sub").join("inside")).unwrap();
        assert_eq!(via, inside, "two names of one file");
        seen.extend([own, inside, id(&root.join("to-sub")).unwrap()]);
    }

    // Every entry that exists now is another file, with another id.
    let distinct: std::collections::BTreeSet<FileId> = seen.iter().copied().collect();
    assert_eq!(distinct.len(), seen.len(), "{seen:?}");
    true
}

/// Checks which file system entries are on, in a fresh directory `dir` that already exists,
/// and returns whether the implementation tells it.
pub(crate) async fn file_systems<E: Env>(env: &E, dir: &Path) -> bool {
    let fs = env.fs().clone();
    let root = dir.join("file-systems");
    env.blocking(move || file_systems_in(&fs, &root)).await
}

fn file_systems_in<F: Fs>(fs: &F, root: &Path) -> bool {
    fs.create_dir_all(&root.join("sub")).unwrap();
    let (a, b) = (root.join("a"), root.join("sub").join("b"));
    write_new(fs, &a, b"a");
    write_new(fs, &b, b"b");
    let on = |path: &Path| fs.metadata(path).unwrap().file_system;
    let handle = fs.open(&a, &OpenOptions::read_only()).unwrap();
    let Some(first) = on(&a) else {
        println!("file systems: none told here, so only checked that none is told");
        for path in [&b, root, &root.join("sub")] {
            assert_eq!(on(path), None, "{}", path.display());
        }
        assert_eq!(handle.metadata().unwrap().file_system, None, "an open file");
        return false;
    };
    // Two files of one directory and of another, the directories, an open file: one file
    // system, as one disk holds them all.
    for path in [&a, &b, root, &root.join("sub")] {
        assert_eq!(on(path), Some(first), "{}", path.display());
    }
    assert_eq!(
        handle.metadata().unwrap().file_system,
        Some(first),
        "an open file"
    );
    // Renamed within it, a file stays on it.
    let moved = root.join("moved");
    fs.rename(&b, &moved).unwrap();
    assert_eq!(on(&moved), Some(first), "renamed");
    true
}

/// Checks [`Fs::sync_fs`], in a fresh directory `dir` that already exists: it syncs the
/// file system of a file or of a directory, and fails for a path that names nothing; or it
/// is unsupported, whatever the path. Returns whether it is supported.
pub(crate) async fn sync_fs<E: Env>(env: &E, dir: &Path) -> bool {
    let fs = env.fs().clone();
    let root = dir.join("sync-fs");
    env.blocking(move || {
        fs.create_dir_all(&root).unwrap();
        let file = root.join("file");
        write_new(&fs, &file, b"content");
        let missing = root.join("missing");
        let found: Vec<io::Result<()>> = [&file, &root, &missing]
            .into_iter()
            .map(|path| fs.sync_fs(path))
            .collect();
        if let Err(err) = &found[0]
            && err.kind() == io::ErrorKind::Unsupported
        {
            println!("sync_fs: unsupported here ({err}), whatever the path");
            for (what, found) in ["a directory", "a missing path"].iter().zip(&found[1..]) {
                let err = found.as_ref().unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{what}: {err}");
            }
            return false;
        }
        assert!(found[0].is_ok(), "a file: {:?}", found[0]);
        assert!(found[1].is_ok(), "a directory: {:?}", found[1]);
        let err = found[2].as_ref().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "a missing path: {err}");
        // What was written stays as it was.
        assert_eq!(read_all(&fs, &file), b"content");
        true
    })
    .await
}

/// Checks that writing never moves a file's time back. Time passes between the changes, so
/// that an implementation with fine times shows a time that goes back; the contract only
/// asks for times that don't.
async fn modification_times<E: Env>(env: &E, dir: &Path) {
    let path = dir.join("times");
    let (fs, at) = (env.fs().clone(), path.clone());
    let file = env
        .blocking(move || fs.open(&at, &OpenOptions::create_new()).unwrap())
        .await;
    let file = Arc::new(file);
    let mut seen: Vec<(SystemTime, SystemTime)> = Vec::new();
    for change in 0..4 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (fs, at, file) = (env.fs().clone(), path.clone(), file.clone());
        let times = env
            .blocking(move || {
                match change {
                    0 => file.write_all_at(b"one", 0),
                    1 => file.write_all_at(b"two", 3),
                    2 => file.set_len(4),
                    _ => file.write_all_at(b"x", 0),
                }
                .unwrap();
                let by_handle = file.metadata().unwrap().modified;
                (by_handle, fs.metadata(&at).unwrap().modified)
            })
            .await;
        seen.push(times);
    }
    for pair in seen.windows(2) {
        let ((handle_before, name_before), (handle_after, name_after)) = (pair[0], pair[1]);
        assert!(
            handle_before <= handle_after && name_before <= name_after,
            "a time went back: {seen:?}"
        );
    }
}

fn write_new<F: Fs>(fs: &F, path: &Path, content: &[u8]) {
    let file = fs.open(path, &OpenOptions::create_new()).unwrap();
    file.write_all_at(content, 0).unwrap();
    file.sync_data().unwrap();
}

fn read_all<F: Fs>(fs: &F, path: &Path) -> Vec<u8> {
    let file = fs.open(path, &OpenOptions::read_only()).unwrap();
    let mut buf = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
    file.read_exact_at(&mut buf, 0).unwrap();
    buf
}

fn names<F: Fs>(fs: &F, dir: &Path) -> Vec<String> {
    fs.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name.into_string().unwrap())
        .collect()
}

/// Checks file locks, in a fresh directory `dir` that already exists.
pub(crate) async fn locks<E: Env>(env: &E, dir: &Path) {
    use LockKind::{Exclusive, Shared};

    let root = dir.join("locks");
    let (a, b) = (root.join("a"), root.join("b"));
    in_blocking(env, {
        let root = root.clone();
        move |fs| fs.create_dir_all(&root).unwrap()
    })
    .await;

    // A missing file is created, and left empty.
    let first = try_lock(env, &a, Exclusive).await.unwrap().unwrap();
    let made = metadata(env, &a).await;
    assert_eq!((made.kind, made.len), (EntryKind::File, 0));

    // A second lock is refused, from the same task and from another.
    assert!(try_lock(env, &a, Exclusive).await.unwrap().is_none());
    assert!(try_lock(env, &a, Shared).await.unwrap().is_none());
    let (other, at) = (env.clone(), a.clone());
    let refused = tokio::spawn(async move {
        let exclusive = try_lock(&other, &at, Exclusive).await.unwrap();
        let shared = try_lock(&other, &at, Shared).await.unwrap();
        exclusive.is_none() && shared.is_none()
    });
    assert!(refused.await.unwrap(), "refused to another task");

    // Two paths don't touch each other.
    let beside = try_lock(env, &b, Exclusive).await.unwrap();
    assert!(beside.is_some(), "another file is free");
    drop(beside);

    // Held until dropped, however long that is.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(try_lock(env, &a, Exclusive).await.unwrap().is_none());
    drop(first);

    // Shared twice is fine, and then refuses an exclusive lock until the last holder goes.
    let shared = try_lock(env, &a, Shared).await.unwrap().unwrap();
    let again = try_lock(env, &a, Shared).await.unwrap().unwrap();
    assert!(try_lock(env, &a, Exclusive).await.unwrap().is_none());
    drop(shared);
    assert!(
        try_lock(env, &a, Exclusive).await.unwrap().is_none(),
        "one shared holder is left"
    );
    // A lock moves to another task, and is dropped there.
    tokio::spawn(async move { drop(again) }).await.unwrap();
    let last = try_lock(env, &a, Exclusive).await.unwrap();
    assert!(last.is_some(), "the last holder went");
    drop(last);

    // The content is never read or written.
    let kept = root.join("kept");
    in_blocking(env, {
        let kept = kept.clone();
        move |fs| write_new(&fs, &kept, b"content")
    })
    .await;
    for kind in [Exclusive, Shared] {
        let lock = try_lock(env, &kept, kind).await.unwrap().unwrap();
        drop(lock);
    }
    let content = in_blocking(env, move |fs| read_all(&fs, &kept)).await;
    assert_eq!(content, b"content");

    // A directory is not a lock file; nor is a path under a missing directory.
    assert!(
        try_lock(env, &root, Exclusive).await.is_err(),
        "a directory"
    );
    let err = try_lock(env, &root.join("missing").join("lock"), Exclusive)
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // A link at the end of the path is followed: its target is what is locked.
    let link = root.join("link");
    let made = in_blocking(env, {
        let link = link.clone();
        move |fs| fs.symlink(Path::new("a"), &link)
    })
    .await;
    if let Err(err) = made {
        assert!(links_refused(&err), "{err}");
        println!("file locks: links refused ({err}), so not checked through a link");
        return;
    }
    let held = try_lock(env, &a, Exclusive).await.unwrap().unwrap();
    assert!(try_lock(env, &link, Shared).await.unwrap().is_none());
    drop(held);
    let through = try_lock(env, &link, Exclusive).await.unwrap().unwrap();
    assert!(try_lock(env, &a, Shared).await.unwrap().is_none());
    drop(through);
    assert_eq!(metadata(env, &link).await.kind, EntryKind::Symlink);
}

/// [`Fs::try_lock`], in blocking work.
async fn try_lock<E: Env>(env: &E, path: &Path, kind: LockKind) -> io::Result<Option<LockOf<E>>> {
    let path = path.to_path_buf();
    in_blocking(env, move |fs| fs.try_lock(&path, kind)).await
}

/// [`Fs::metadata`], in blocking work.
async fn metadata<E: Env>(env: &E, path: &Path) -> Metadata {
    let path = path.to_path_buf();
    in_blocking(env, move |fs| fs.metadata(&path).unwrap()).await
}

/// Runs `work` on the file system of `env`, in blocking work.
async fn in_blocking<E: Env, T: Send + 'static>(
    env: &E,
    work: impl FnOnce(E::Fs) -> T + Send + 'static,
) -> T {
    let fs = env.fs().clone();
    env.blocking(move || work(fs)).await
}

/// Checks the network: a host connects to itself, named `me`, and they echo bytes.
pub(crate) async fn network<E: Env>(env: &E, me: &str) {
    let listener = env.net().bind(0).await.unwrap();
    let port = listener.local_port().unwrap();
    assert_ne!(port, 0);

    let server = async {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let mut buf = [0; 5];
        stream.read_exact(&mut buf).await.unwrap();
        stream.write_all(&buf).await.unwrap();
        stream.write_all(b" back").await.unwrap();
        stream.shutdown().await.unwrap();
    };
    let client = async {
        let mut stream = env.net().connect(me, port).await.unwrap();
        stream.write_all(b"hello").await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"hello back");
    };
    tokio::join!(server, client);

    // A second listener on a taken port fails.
    assert!(env.net().bind(port).await.is_err());
    drop(listener);

    // Nothing listens any more.
    let err = env.net().connect(me, port).await.err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused, "{err}");
}

/// Checks the boot, as far as one process sees it: every reading is the same, or none
/// is given. Returns it, if given.
pub(crate) async fn boot<E: Env>(env: &E) -> Option<Boot> {
    let first = match env.boot() {
        Ok(first) => first,
        Err(err) => {
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
            let again = env.boot().unwrap_err();
            assert_eq!(again.kind(), io::ErrorKind::Unsupported, "{again}");
            println!("the boot: none here ({err}), so only checked that none is given");
            return None;
        }
    };
    assert_eq!(env.boot().unwrap(), first, "read twice");
    assert_eq!(env.clone().boot().unwrap(), first, "through a clone");
    let other = env.clone();
    let in_blocking = env.blocking(move || other.boot().unwrap()).await;
    assert_eq!(in_blocking, first, "in blocking work");
    let other = env.clone();
    let in_a_task = tokio::spawn(async move { other.boot().unwrap() });
    assert_eq!(in_a_task.await.unwrap(), first, "in another task");
    assert_eq!(
        Boot::from_bytes(first.to_bytes()),
        first,
        "stored and read back"
    );
    Some(first)
}

/// Checks the clock, randomness and blocking work.
pub(crate) async fn the_rest<E: Env>(env: &E) {
    let year_2020 = std::time::UNIX_EPOCH + std::time::Duration::from_hours(438_288);
    assert!(env.now() > year_2020);

    let mut a = [0; 32];
    let mut b = [0; 32];
    env.fill_random(&mut a).unwrap();
    env.fill_random(&mut b).unwrap();
    assert_ne!(a, b);
    assert_ne!(a, [0; 32]);
    assert_ne!(env.random_u64().unwrap(), env.random_u64().unwrap());

    let answer = env.blocking(|| 6 * 7).await;
    assert_eq!(answer, 42);
}
