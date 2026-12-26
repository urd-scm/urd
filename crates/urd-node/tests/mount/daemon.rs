//! Working copies mounted by a daemon: their base read from its cache, fetched upstream as
//! it is read and once; their changes kept across its restarts; unmounted and forgotten
//! when asked.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    // Its calls wait until it mounted again what it keeps.
    let again = rt.block_on(control.list()).unwrap();
    assert!(again.iter().all(|w| w.mounted), "{again:?}");
    assert!(
        mounted_at(&one) && mounted_at(&two),
        "and mounts again at its start"
    );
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
    assert_eq!(rt.block_on(control.list()).unwrap(), []);
    rt.block_on(daemon.stop());
    let daemon = rt.block_on(Daemon::start(&node));
    assert_eq!(rt.block_on(daemon.control().list()).unwrap(), []);
    assert!(!mounted_at(&one));
    rt.block_on(daemon.stop());
}
