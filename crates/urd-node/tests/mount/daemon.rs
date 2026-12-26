//! Working copies mounted by a daemon: their base read from its cache, fetched upstream as
//! it is read and once; their changes kept across its restarts; a marker under each mount
//! that names it while it is not mounted; unmounted and forgotten when asked, their folders
//! left empty. One the daemon could not mount at its start is tried again until it mounts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use urd_env::RealEnv;
use urd_proto::node::v1 as pn;
use urd_store::{MemObjects, ObjectBackend};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::rpc::trees::Counting;
use crate::rpc::{Repo, Server};
use crate::support::{
    BaseItem, Daemon, Scratch, can_mount, mounted_at, objects, one_at_a_time, runtime,
};

/// A server upstream, whose repository `mono` holds a tree.
struct Upstream {
    server: Server,
    store: Counting<MemObjects>,
    root: Hash,
    contents: BTreeSet<Hash>,
    _repo: Repo<RealEnv>,
}

impl Upstream {
    async fn start(kept: &BTreeMap<String, BaseItem>) -> Self {
        let env = RealEnv::new();
        let store = Counting::new(MemObjects::new());
        let (root, all) = objects(kept);
        let mut contents = BTreeSet::new();
        for object in all {
            if object.ty == ObjectType::Content {
                contents.insert(object.hash);
            }
            store
                .put(object.ty, object.hash, object.bytes)
                .await
                .unwrap();
        }
        let repo = Repo::new(env.clone()).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), store.clone())],
        )
        .await;
        Self {
            server,
            store,
            root: root.hash(),
            contents,
            _repo: repo,
        }
    }

    /// How many contents were read upstream since the last call.
    fn contents_read(&self) -> usize {
        self.store
            .take()
            .iter()
            .filter(|id| self.contents.contains(id))
            .count()
    }

    fn mount(&self, top: &Path) -> pn::MountRequest {
        pn::MountRequest {
            url: self.server.url("mono"),
            top: top.to_str().unwrap().to_owned(),
            changeset: vec![7; 32],
            root_tree: self.root.as_bytes().to_vec(),
            follows: "main".to_owned(),
            ..Default::default()
        }
    }
}

fn tree() -> BTreeMap<String, BaseItem> {
    let mut kept = BTreeMap::new();
    for dir in 0..12 {
        kept.insert(format!("folder{dir:02}"), BaseItem::Dir);
        for file in 0..8 {
            kept.insert(
                format!("folder{dir:02}/f{file}.txt"),
                BaseItem::File {
                    exec: false,
                    data: format!("file {file} of folder {dir}\n").into_bytes(),
                },
            );
        }
    }
    kept.insert(
        "run.sh".to_owned(),
        BaseItem::File {
            exec: true,
            data: b"#!/bin/sh\n".to_vec(),
        },
    );
    kept.insert("latest".to_owned(), BaseItem::Link(b"folder11".to_vec()));
    kept
}

/// Every path below `top` with its kind and size, as `ls -lR` reads it: no content.
fn listed(top: &Path) -> BTreeMap<String, (bool, u64)> {
    let mut all = BTreeMap::new();
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(top).unwrap().to_str().unwrap().to_owned();
            if name == ".urd" {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            }
            all.insert(name, (meta.is_dir(), meta.len()));
        }
    }
    all
}

/// The names in the folder `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The document of the marker in the folder `dir`, the `.urd` of a folder under its mount.
fn marker_in(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(dir.join("unmounted")).unwrap()).unwrap()
}

/// The marker of the working copy `id` of the daemon whose folder is `node`.
fn marked(id: &str, node: &Path) -> serde_json::Value {
    serde_json::json!({
        "schema": "urd.unmounted.v1",
        "workspace": id,
        "node": node,
    })
}

#[test]
fn a_daemon_mounts_working_copies_that_fetch_each_content_once_and_outlive_its_restart() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("daemon");
    let rt = runtime();
    let kept = tree();
    let up = rt.block_on(Upstream::start(&kept));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let (one, two) = (scratch.path("one"), scratch.path("two"));
    let first = rt.block_on(control.mount(up.mount(&one))).unwrap();
    assert!(first.mounted, "{first:?}");
    assert!(mounted_at(&one));

    // A listing with every entry's attributes reads no content.
    let seen = listed(&one);
    assert_eq!(seen.len(), kept.len());
    assert_eq!(seen["folder03/f5.txt"], (false, 19));
    assert_eq!(up.contents_read(), 0, "a listing reads no content");
    let asked = rt.block_on(daemon.view.workspace_stats(&first.id)).unwrap();
    assert_eq!(asked.contents.load(Ordering::Relaxed), 0);

    // A file read is fetched once.
    let path = "folder03/f5.txt";
    assert_eq!(fs::read(one.join(path)).unwrap(), b"file 5 of folder 3\n");
    assert_eq!(up.contents_read(), 1);
    assert_eq!(fs::read(one.join(path)).unwrap(), b"file 5 of folder 3\n");
    assert_eq!(up.contents_read(), 0, "read again from the cache");

    // A second working copy of the repository reads what the first fetched from the
    // daemon's cache, and what it fetches, the first reads from there too.
    let second = rt.block_on(control.mount(up.mount(&two))).unwrap();
    assert_eq!(fs::read(two.join(path)).unwrap(), b"file 5 of folder 3\n");
    assert_eq!(fs::read(two.join("run.sh")).unwrap(), b"#!/bin/sh\n");
    assert_eq!(up.contents_read(), 1);
    assert_eq!(fs::read(one.join("run.sh")).unwrap(), b"#!/bin/sh\n");
    assert_eq!(up.contents_read(), 0);

    // A change, in the status, kept across a restart of the daemon.
    fs::write(one.join(path), b"changed\n").unwrap();
    let status = rt.block_on(control.status(&first.id, None)).unwrap();
    let paths: Vec<&str> = status.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, [path]);
    let token = status.token.clone();
    rt.block_on(daemon.stop());
    assert!(
        !mounted_at(&one) && !mounted_at(&two),
        "the daemon unmounts at its stop"
    );
    // Under each mount, a marker names the working copy and the daemon: a command run in
    // the folder while it is not mounted finds it there, not a working copy above.
    for (top, id) in [(&one, &first.id), (&two, &second.id)] {
        assert_eq!(names_in(&top.join(".urd")), ["unmounted"]);
        assert_eq!(marker_in(&top.join(".urd")), marked(id, &node));
    }
    // One made before markers is marked at the next start: looked at under the mount, by
    // the folder opened before it.
    fs::remove_dir_all(two.join(".urd")).unwrap();
    let under = fs::File::open(&two).unwrap();
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    // Its calls wait until it mounted again what it keeps.
    let again = rt.block_on(control.list()).unwrap();
    assert!(again.iter().all(|w| w.mounted), "{again:?}");
    assert!(
        mounted_at(&one) && mounted_at(&two),
        "and mounts again at its start"
    );
    // The mount hides the marker.
    assert_eq!(names_in(&one.join(".urd")), ["mount"]);
    let urd = rustix::fs::openat(
        &under,
        ".urd",
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    );
    let urd = fs::File::from(urd.unwrap());
    let marker = rustix::fs::openat(&urd, "unmounted", OFlags::RDONLY, Mode::empty()).unwrap();
    let marker: serde_json::Value = serde_json::from_reader(fs::File::from(marker)).unwrap();
    assert_eq!(marker, marked(&second.id, &node));
    drop((urd, under));
    assert_eq!(fs::read(one.join(path)).unwrap(), b"changed\n");
    let status = rt.block_on(control.status(&first.id, None)).unwrap();
    assert_eq!(status.changes.len(), 1);
    let since = rt
        .block_on(control.status(&first.id, Some(&token)))
        .unwrap();
    assert!(since.changes.len() <= 1, "{since:?}");
    let listed_ids: BTreeSet<String> = rt
        .block_on(control.list())
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(
        listed_ids,
        BTreeSet::from([first.id.clone(), second.id.clone()])
    );

    // Unmounted and forgotten: a working copy with changes only once they are discarded.
    let refused = rt
        .block_on(control.unmount(pn::UnmountRequest {
            workspace: first.id.clone(),
            ..Default::default()
        }))
        .unwrap_err();
    assert!(refused.to_string().contains("changed"), "{refused}");
    assert!(mounted_at(&one));
    let lazily = rt
        .block_on(control.unmount(pn::UnmountRequest {
            top: two.to_str().unwrap().to_owned(),
            ..Default::default()
        }))
        .unwrap();
    assert!(!lazily);
    assert!(!mounted_at(&two));
    assert_eq!(fs::read_dir(&two).unwrap().count(), 0);
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: first.id.clone(),
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&one));
    // Forgotten, a working copy leaves its folder empty, the marker gone with it.
    assert_eq!(fs::read_dir(&one).unwrap().count(), 0);
    assert_eq!(rt.block_on(control.list()).unwrap(), []);
    rt.block_on(daemon.stop());
    let daemon = rt.block_on(Daemon::start(&node));
    assert_eq!(rt.block_on(daemon.control().list()).unwrap(), []);
    assert!(!mounted_at(&one));
    rt.block_on(daemon.stop());
}

#[test]
fn a_working_copy_the_daemon_could_not_mount_at_its_start_is_tried_again_until_it_mounts() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("remount");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&tree()));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let one = scratch.path("one");
    let first = rt.block_on(daemon.control().mount(up.mount(&one))).unwrap();
    assert!(first.mounted, "{first:?}");
    rt.block_on(daemon.stop());

    // Its folder is gone, as one on a disk that is not there yet: the daemon's start can't
    // mount it, and keeps it, saying why.
    fs::remove_dir_all(&one).unwrap();
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let kept = rt.block_on(control.list()).unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(!kept[0].mounted, "{kept:?}");
    assert!(kept[0].error.contains(one.to_str().unwrap()), "{kept:?}");
    assert!(kept[0].next_try > 0, "{kept:?}");
    assert!(!mounted_at(&one));

    // Once the folder is back, a try mounts it, and the error is gone.
    fs::create_dir(&one).unwrap();
    let again = rt.block_on(async {
        for _ in 0..200 {
            let kept = control.list().await.unwrap();
            if kept[0].mounted {
                return kept;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the working copy was never mounted again");
    });
    assert!(again[0].error.is_empty(), "{again:?}");
    assert_eq!(again[0].next_try, 0, "{again:?}");
    assert!(mounted_at(&one));
    assert_eq!(
        fs::read(one.join("folder03/f5.txt")).unwrap(),
        b"file 5 of folder 3\n"
    );
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: first.id.clone(),
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&one));
    rt.block_on(daemon.stop());
}
