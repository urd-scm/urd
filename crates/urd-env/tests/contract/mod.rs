//! The behaviour every [`Env`] must have, written once and run against each implementation.
//!
//! Each check takes the environment, a directory it may fill, and what it needs to reach its
//! own host on the network.

#![allow(
    dead_code,
    reason = "each test binary runs the checks of its own implementation"
)]

use std::io;
use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_env::{DirEntry, EntryKind, Env, File, Fs, Listener, Net, OpenOptions};

/// Runs every check of the file system, in a fresh directory `dir` that already exists.
pub(crate) async fn file_system<E: Env>(env: &E, dir: &Path) {
    let fs = env.fs().clone();
    let dir = dir.to_path_buf();
    env.blocking(move || {
        files_round_trip(&fs, &dir);
        lengths(&fs, &dir);
        open_options(&fs, &dir);
        directories(&fs, &dir);
        renames_and_removals(&fs, &dir);
        open_handles_outlive_names(&fs, &dir);
    })
    .await;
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
