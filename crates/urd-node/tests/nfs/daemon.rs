//! A daemon's working copy served over NFS: mounted, written, kept across the daemon's
//! restart on the same port, moved with what the move changed shown at once, unmounted;
//! its paths not redirected. And a folder of thousands of names, listed and removed.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use urd_node::mount::ServeOptions;
use urd_proto::node::v1 as pn;
use urd_vfs::MemSource;

use crate::support::{
    BaseItem, Daemon, Place, Scratch, Upstream, build, can_mount, file, mounted_at, names_in,
    nfs_port_at, one_at_a_time, runtime, with_folders,
};

fn tree() -> BTreeMap<String, BaseItem> {
    let mut kept = BTreeMap::new();
    kept.insert("README.md".to_owned(), file(b"# mono\n"));
    kept.insert("src".to_owned(), BaseItem::Dir);
    kept.insert("src/main.rs".to_owned(), file(b"fn main() {}\n"));
    kept.insert("src/lib.rs".to_owned(), file(b"pub fn one() {}\n"));
    kept.insert("deep/a/b".to_owned(), BaseItem::Dir);
    kept.insert("deep/a/b/c.txt".to_owned(), file(b"deep\n"));
    kept.insert(
        "run.sh".to_owned(),
        BaseItem::File {
            exec: true,
            data: b"#!/bin/sh\n".to_vec(),
        },
    );
    kept.insert("link".to_owned(), BaseItem::Link(b"run.sh".to_vec()));
    with_folders(kept)
}

/// The paths of the changes of the status of the working copy `id`, sorted.
fn changes(rt: &tokio::runtime::Runtime, control: &urd_node::Control, id: &str) -> Vec<String> {
    let status = rt.block_on(control.status(id, None)).unwrap();
    let mut paths: Vec<String> = status
        .changes
        .iter()
        .map(|change| change.path.clone())
        .collect();
    paths.sort_unstable();
    paths
}

#[test]
fn a_daemon_serves_a_working_copy_over_nfs_across_its_restart_and_shows_a_move_at_once() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("daemon");
    let rt = runtime();
    let first = tree();
    let up = rt.block_on(Upstream::start(&first));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let top = scratch.path("wc");
    let mounted = rt.block_on(control.mount(up.mount(&top))).unwrap();
    let id = mounted.id.clone();
    assert_eq!(mounted.backend, "nfs");
    let port = nfs_port_at(&top).expect("an NFS mount of the loopback at the working copy");

    // The base, read through the mount, `.urd/mount` naming the working copy.
    assert_eq!(
        fs::read(top.join("src/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
    assert_eq!(
        fs::read_link(top.join("link")).unwrap(),
        Path::new("run.sh")
    );
    assert_eq!(
        fs::metadata(top.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    let urd: serde_json::Value =
        serde_json::from_slice(&fs::read(top.join(".urd/mount")).unwrap()).unwrap();
    assert_eq!(urd["workspace"], id.as_str());
    assert!(names_in(&top).contains(".urd"), "{:?}", names_in(&top));

    // Writes, as programs make them.
    fs::write(top.join("notes.txt"), b"kept").unwrap();
    fs::create_dir(top.join("made")).unwrap();
    fs::rename(top.join("src/lib.rs"), top.join("made/lib.rs")).unwrap();
    fs::set_permissions(top.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        changes(&rt, &control, &id),
        ["made/lib.rs", "notes.txt", "src/lib.rs"]
    );

    // A redirection is refused: an NFS mount shows none yet.
    let refused = rt.block_on(control.redirect(pn::RedirectRequest {
        workspace: id.clone(),
        path: "target".to_owned(),
        ..Default::default()
    }));
    assert!(refused.is_err(), "{refused:?}");

    // The daemon stops: the working copy is unmounted, its marker under it. It starts
    // again: mounted on the same port, with its changes.
    rt.block_on(daemon.stop());
    assert!(!mounted_at(&top));
    assert!(top.join(".urd/unmounted").is_file());
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    // Its calls wait until it mounted again what it keeps.
    let listed = rt.block_on(control.list()).unwrap();
    assert!(listed[0].mounted, "{listed:?}");
    assert_eq!(listed[0].backend, "nfs");
    assert!(mounted_at(&top));
    assert_eq!(nfs_port_at(&top), Some(port), "the port is kept");
    assert_eq!(fs::read(top.join("notes.txt")).unwrap(), b"kept");
    assert_eq!(
        fs::read(top.join("made/lib.rs")).unwrap(),
        b"pub fn one() {}\n"
    );

    // What the client holds of the paths a move changes: their attributes, their names,
    // their bytes.
    let main = top.join("src/main.rs");
    assert_eq!(fs::metadata(&main).unwrap().len(), 13);
    assert!(top.join("README.md").exists());
    assert!(!top.join("src/new.rs").exists());
    assert_eq!(fs::read(top.join("deep/a/b/c.txt")).unwrap(), b"deep\n");
    let mut second = first.clone();
    second.insert(
        "src/main.rs".to_owned(),
        file(b"fn main() { println!(\"two\"); }\n"),
    );
    second.insert("src/new.rs".to_owned(), file(b"pub fn two() {}\n"));
    second.remove("README.md");
    second.insert("deep/a/b/c.txt".to_owned(), file(b"deeper\n"));
    let root = rt.block_on(up.put_tree(&second));
    let moved = rt
        .block_on(control.move_to(pn::MoveRequest {
            workspace: id.clone(),
            from: vec![7; 32],
            changeset: vec![8; 32],
            root_tree: root.as_bytes().to_vec(),
            ..Default::default()
        }))
        .unwrap();
    assert!(moved.refused.as_option().is_none(), "{moved:?}");
    // At once, though the client keeps what it read for up to a minute.
    assert_eq!(fs::metadata(&main).unwrap().len(), 31);
    assert_eq!(
        fs::read(&main).unwrap(),
        b"fn main() { println!(\"two\"); }\n"
    );
    assert!(!top.join("README.md").exists());
    assert!(top.join("src/new.rs").exists());
    assert!(names_in(&top.join("src")).contains("new.rs"));
    assert_eq!(fs::read(top.join("deep/a/b/c.txt")).unwrap(), b"deeper\n");
    assert_eq!(fs::read(top.join("notes.txt")).unwrap(), b"kept");

    // Unmounted and forgotten: its folder left empty.
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id,
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&top));
    assert_eq!(fs::read_dir(&top).unwrap().count(), 0);
    rt.block_on(daemon.stop());
}

#[test]
fn a_backend_the_daemon_has_not_is_refused() {
    let scratch = Scratch::new("backend");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&tree()));
    let daemon = rt.block_on(Daemon::start(&scratch.path("node")));
    let control = daemon.control();
    let mut request = up.mount(&scratch.path("wc"));
    request.backend = "zfs".to_owned();
    let error = rt.block_on(control.mount(request)).unwrap_err();
    assert!(error.to_string().contains("no backend"), "{error}");
    assert_eq!(rt.block_on(control.list()).unwrap().len(), 0);
    rt.block_on(daemon.stop());
}

#[test]
fn a_folder_of_five_thousand_names_is_listed_and_removed_over_nfs() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("big");
    let source = MemSource::new();
    let mut kept = BTreeMap::new();
    for n in 0..5000 {
        kept.insert(format!("big/file-{n:05}"), file(b"x"));
    }
    let kept = with_folders(kept);
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let served = rt.block_on(place.serve(&top, ServeOptions::default()));
    let big = top.join("big");
    let names = names_in(&big);
    assert_eq!(names.len(), 5000);
    assert!(names.contains("file-04999"));
    let mut sizes = 0;
    for entry in fs::read_dir(&big).unwrap() {
        sizes += entry.unwrap().metadata().unwrap().len();
    }
    assert_eq!(sizes, 5000);
    fs::remove_dir_all(&big).unwrap();
    assert!(!big.exists());
    let status = rt.block_on(served.vfs().status()).unwrap();
    assert_eq!(status.changes.len(), 5000);
    rt.block_on(served.unmount()).unwrap();
}
