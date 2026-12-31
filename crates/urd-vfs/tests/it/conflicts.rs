//! A conflict a changeset holds, as a virtual working copy shows it: one file holding both
//! sides between markers where they are text, the sides beside the path where they are not;
//! taken for the base, so that a status finds no change there until one is made.

#![allow(clippy::unwrap_used, reason = "a test, which panics on a failure")]

use crate::support;

use std::collections::BTreeMap;

use support::{MemVfs, Place, runtime};
use urd_types::changeset::FileKind;
use urd_types::conflict::{Conflict, Kind as Clash};
use urd_types::object::Object as _;
use urd_types::path::Name;
use urd_types::tree::{Entry, File, Tree};
use urd_vfs::{MemSource, OpenFlags, Options, ROOT, RequestFs};

/// The file of `bytes`, regular, put in `source`.
fn put(source: &MemSource, bytes: &[u8]) -> File {
    File {
        content: source.put_content(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// What the file `name` at the top holds.
async fn read(vfs: &MemVfs, name: &str) -> Vec<u8> {
    let ino = vfs.lookup(ROOT, name.as_bytes()).await.unwrap().attr.ino;
    let opened = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
    let bytes = vfs.read(ino, opened.fh, 0, 4096).await.unwrap();
    vfs.release(ino, opened.fh).await.unwrap();
    bytes
}

#[test]
fn a_conflict_shows_as_markers_or_as_its_sides_and_is_no_change() {
    let source = MemSource::new();
    let (base, ours, theirs) = (
        &b"1\n2\n3\n"[..],
        &b"1\nours\n3\n"[..],
        &b"1\ntheirs\n3\n"[..],
    );
    let text = Conflict::new(
        Clash::BothChanged,
        Some(put(&source, base)),
        Some(put(&source, ours)),
        Some(put(&source, theirs)),
    );
    let binary = Conflict::new(
        Clash::Binary,
        None,
        Some(put(&source, b"\0ours")),
        Some(put(&source, b"\0theirs")),
    );
    source.put_conflict(&text);
    source.put_conflict(&binary);
    let kept = put(&source, b"kept\n");
    let entries: BTreeMap<Name, Entry> = [
        (
            "a",
            Entry::Conflict {
                conflict: text.id(),
            },
        ),
        (
            "bin",
            Entry::Conflict {
                conflict: binary.id(),
            },
        ),
        (
            "kept",
            Entry::File {
                content: kept.content,
                size: kept.size,
                kind: kept.kind,
            },
        ),
    ]
    .into_iter()
    .map(|(name, entry)| (Name::new(name).unwrap(), entry))
    .collect();
    let tree = Tree { entries }.build(|object| source.put_node(object));
    let place = Place::new("conflicts", source, tree, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let fh = vfs.opendir(ROOT).await.unwrap();
        let mut names = Vec::new();
        vfs.readdir(ROOT, fh, 0, false, &mut |entry| {
            names.push(entry.name.to_owned());
            true
        })
        .await
        .unwrap();
        vfs.releasedir(ROOT, fh).await.unwrap();
        let names: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !name.starts_with('.'))
            .collect();
        assert_eq!(names, ["a", "bin.~ours", "bin.~theirs", "kept"]);
        let markers = urd_text::held_markers(base, ours, theirs).unwrap();
        assert_eq!(read(&vfs, "a").await, markers);
        assert_eq!(read(&vfs, "bin.~ours").await, b"\0ours");
        assert_eq!(read(&vfs, "bin.~theirs").await, b"\0theirs");
        assert_eq!(vfs.status().await.unwrap().changes, []);
        let ino = vfs.lookup(ROOT, b"a").await.unwrap().attr.ino;
        assert_eq!(vfs.getattr(ino).await.unwrap().size, markers.len() as u64);
        assert!(vfs.lookup(ROOT, b"bin").await.is_err());
    });
    place.remove();
}
