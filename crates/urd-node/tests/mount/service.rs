//! The calls of a daemon's own service, as its client makes them: what a working copy says
//! it is, what its base was asked, its status and its status since a token; a move that
//! merges its changes and says what conflicts; a commit that a server records, even when its
//! answer is lost on the way; an unmount while a program holds a file open. A call without
//! the daemon's secret is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use axum::response::IntoResponse as _;
use urd_engine::{RepoApi as _, WorkspaceName};
use urd_env::RealEnv;
use urd_proto::node::v1 as pn;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

use crate::daemon::Upstream;
use crate::rpc::{Repo, Server, Stores, changeset, encoded, write};
use crate::support::{BaseItem, Daemon, Scratch, can_mount, mounted_at, one_at_a_time, runtime};

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

/// The state of a file of `kind` that holds `bytes`, as the daemon says it.
fn state(kind: pn::FileKind, bytes: &[u8]) -> pn::FileState {
    pn::FileState {
        kind: kind.into(),
        content: ContentId::of(bytes).hash().as_bytes().to_vec(),
        size: bytes.len() as u64,
        ..Default::default()
    }
}

const REGULAR: pn::FileKind = pn::FileKind::FILE_KIND_REGULAR;

#[test]
fn a_working_copy_says_what_it_is_what_its_base_was_asked_and_what_changed_since_when() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("service");
    let rt = runtime();
    let base = BTreeMap::from([
        ("notes".to_owned(), BaseItem::Dir),
        ("notes/a.txt".to_owned(), file(b"a\n")),
        ("private".to_owned(), BaseItem::Dir),
        ("private/key".to_owned(), file(b"key\n")),
        (
            "run.sh".to_owned(),
            BaseItem::File {
                exec: true,
                data: b"#!/bin/sh\n".to_vec(),
            },
        ),
        ("latest".to_owned(), BaseItem::Link(b"notes".to_vec())),
    ]);
    let up = rt.block_on(Upstream::start(&base));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let top = scratch.path("top");
    let request = pn::MountRequest {
        hidden: vec!["private".to_owned()],
        version: 3,
        follows: "workspace ada".to_owned(),
        ..up.mount(&top)
    };
    let mounted = rt.block_on(control.mount(request.clone())).unwrap();
    let id = mounted.id.clone();
    assert_eq!(mounted.top, request.top);
    assert_eq!(mounted.url, request.url);
    assert_eq!(mounted.changeset, request.changeset);
    assert_eq!(mounted.root_tree, request.root_tree);
    assert_eq!(mounted.follows, "workspace ada");
    assert_eq!(mounted.hidden, ["private"]);
    assert_eq!(mounted.version, 3);
    assert!(mounted.mounted && mounted.error.is_empty(), "{mounted:?}");
    assert_eq!(
        rt.block_on(control.list()).unwrap(),
        std::slice::from_ref(&mounted)
    );
    assert!(!top.join("private").exists(), "a hidden folder is left out");

    // What its base was asked: nodes of trees to list it, a content once a file is read.
    assert_eq!(fs::read_dir(top.join("notes")).unwrap().count(), 1);
    let asked = rt.block_on(daemon.view.workspace_stats(&id)).unwrap();
    assert!(asked.nodes.load(Ordering::Relaxed) > 0);
    assert_eq!(asked.contents.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read(top.join("notes/a.txt")).unwrap(), b"a\n");
    assert_eq!(asked.contents.load(Ordering::Relaxed), 1);

    // What changed: each side of each file, its kind, content and size.
    fs::write(top.join("run.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(top.join("new.txt"), b"new\n").unwrap();
    fs::remove_file(top.join("latest")).unwrap();
    let status = rt.block_on(control.status(&id, None)).unwrap();
    let sides = |changes: &[pn::Change]| -> BTreeMap<String, (Option<pn::FileState>, Option<pn::FileState>)> {
        changes
            .iter()
            .map(|change| {
                (
                    change.path.clone(),
                    (
                        change.before.as_option().cloned(),
                        change.after.as_option().cloned(),
                    ),
                )
            })
            .collect()
    };
    let exec = pn::FileKind::FILE_KIND_EXECUTABLE;
    let link = pn::FileKind::FILE_KIND_SYMLINK;
    assert_eq!(
        sides(&status.changes),
        BTreeMap::from([
            ("latest".to_owned(), (Some(state(link, b"notes")), None)),
            ("new.txt".to_owned(), (None, Some(state(REGULAR, b"new\n")))),
            (
                "run.sh".to_owned(),
                (
                    Some(state(exec, b"#!/bin/sh\n")),
                    Some(state(exec, b"#!/bin/sh\nexit 0\n"))
                )
            ),
        ])
    );
    assert!(status.complete, "{status:?}");
    assert!(!status.token.is_empty(), "{status:?}");
    assert_eq!(status.workspace.as_option(), Some(&mounted));

    // Since that status: what changed after it alone.
    fs::write(top.join("notes/b.txt"), b"b\n").unwrap();
    let since = rt
        .block_on(control.status(&id, Some(&status.token)))
        .unwrap();
    let paths: Vec<&str> = since.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["notes/b.txt"]);
    assert!(since.complete, "{since:?}");
    assert_ne!(since.token, status.token);

    // Written just before the daemon stops: kept, as its stop makes the changes durable.
    fs::write(top.join("notes/c.txt"), b"c\n").unwrap();
    rt.block_on(daemon.stop());
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    // Its calls wait until it mounted again what it keeps.
    assert!(rt.block_on(control.list()).unwrap()[0].mounted);
    assert_eq!(fs::read(top.join("notes/c.txt")).unwrap(), b"c\n");

    // A call that doesn't carry the daemon's secret is refused.
    let without_secret = urd_rpc::RemoteClient::new(
        &RealEnv::new(),
        &format!(
            "http://127.0.0.1:{}/{}",
            daemon.found.port,
            urd_node::CONTROL_PATH
        ),
    )
    .unwrap();
    let listed = rt.block_on(
        without_secret.call_with(|connection, config, options| async move {
            pn::WorkspacesClient::new(connection, config)
                .list_with_options(pn::ListRequest::default(), options)
                .await
        }),
    );
    let Err(refused) = listed else {
        panic!("a call without the secret is answered");
    };
    assert!(refused.to_string().contains("secret"), "{refused}");

    // Unmounted while a program holds a file open: lazily, and said so.
    let held = fs::File::open(top.join("notes/a.txt")).unwrap();
    let lazily = rt
        .block_on(control.unmount(pn::UnmountRequest {
            workspace: id.clone(),
            discard: true,
            ..Default::default()
        }))
        .unwrap();
    assert!(lazily);
    drop(held);
    assert!(!mounted_at(&top));
    rt.block_on(daemon.stop());
}

#[test]
fn a_move_merges_the_changes_into_the_new_base_says_what_conflicts_and_tells_the_kernel() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("service-move");
    let rt = runtime();
    let base = BTreeMap::from([
        ("m.txt".to_owned(), file(b"one\ntwo\nthree\nfour\nfive\n")),
        ("c.txt".to_owned(), file(b"base\n")),
        ("k.txt".to_owned(), file(b"kept\n")),
        ("gone.txt".to_owned(), file(b"soon gone\n")),
    ]);
    let up = rt.block_on(Upstream::start(&base));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let top = scratch.path("top");
    let request = pn::MountRequest {
        version: 3,
        ..up.mount(&top)
    };
    let id = rt.block_on(control.mount(request)).unwrap().id;
    // The kernel keeps what it read of the base, names and attributes long.
    assert_eq!(fs::read(top.join("k.txt")).unwrap(), b"kept\n");
    assert_eq!(fs::metadata(top.join("k.txt")).unwrap().len(), 5);
    assert!(fs::metadata(top.join("gone.txt")).unwrap().is_file());
    fs::write(top.join("m.txt"), b"ONE\ntwo\nthree\nfour\nfive\n").unwrap();
    fs::write(top.join("c.txt"), b"local\n").unwrap();
    let mut other = base.clone();
    other.insert("m.txt".to_owned(), file(b"one\ntwo\nthree\nfour\nFIVE\n"));
    other.insert("c.txt".to_owned(), file(b"other\n"));
    other.insert(
        "k.txt".to_owned(),
        file(b"kept, and changed on the server\n"),
    );
    other.remove("gone.txt");
    let root = rt.block_on(up.put_tree(&other));
    let request = |from: u8| pn::MoveRequest {
        workspace: id.clone(),
        from: vec![from; 32],
        changeset: vec![8; 32],
        root_tree: root.as_bytes().to_vec(),
        version: 4,
        ..Default::default()
    };

    // From a changeset it is not on: refused, the working copy as it is.
    let refused = rt.block_on(control.move_to(request(9))).unwrap();
    let why = refused.refused.as_option().unwrap();
    assert_eq!(why.refusal, pn::Refusal::REFUSAL_MOVED);
    assert!(why.message.contains("moved"), "{why:?}");
    let workspace = refused.workspace.as_option().unwrap();
    assert_eq!(
        (workspace.changeset.clone(), workspace.version),
        (vec![7; 32], 3)
    );

    // From the one it is on: moved, its changes merged, what conflicts said.
    let moved = rt.block_on(control.move_to(request(7))).unwrap();
    assert!(moved.refused.as_option().is_none(), "{moved:?}");
    let workspace = moved.workspace.as_option().unwrap();
    assert_eq!(workspace.changeset, [8; 32]);
    assert_eq!(workspace.root_tree, root.as_bytes());
    assert_eq!(workspace.version, 4);
    assert_eq!(moved.merged, ["m.txt"]);
    let [conflict] = moved.conflicts.as_slice() else {
        panic!("one conflict: {moved:?}");
    };
    assert_eq!(conflict.path, "c.txt");
    assert_eq!(conflict.kind, pn::ConflictKind::CONFLICT_KIND_MARKERS);
    assert_eq!(conflict.base.as_option(), Some(&state(REGULAR, b"base\n")));
    assert_eq!(
        conflict.local.as_option(),
        Some(&state(REGULAR, b"local\n"))
    );
    assert_eq!(
        conflict.other.as_option(),
        Some(&state(REGULAR, b"other\n"))
    );
    assert_eq!(
        fs::read(top.join("m.txt")).unwrap(),
        b"ONE\ntwo\nthree\nfour\nFIVE\n"
    );
    // What the kernel kept of the base is stale: it was told.
    assert_eq!(fs::metadata(top.join("k.txt")).unwrap().len(), 32);
    assert_eq!(
        fs::metadata(top.join("gone.txt")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read(top.join("k.txt")).unwrap(),
        b"kept, and changed on the server\n"
    );

    // Unmounted behind its back, it is not unmounted lazily.
    let out = Command::new("fusermount3")
        .args(["-u", "--"])
        .arg(&top)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let lazily = rt
        .block_on(control.unmount(pn::UnmountRequest {
            workspace: id,
            discard: true,
            ..Default::default()
        }))
        .unwrap();
    assert!(!lazily);
    rt.block_on(daemon.stop());
}

/// A server whose repository `mono` records commits, its objects in the store of its
/// engine; the answers of the methods named in `lost` are lost on the way back.
struct Recording {
    server: Server,
    repo: Repo<RealEnv>,
    lost: Arc<Mutex<BTreeSet<&'static str>>>,
}

impl Recording {
    async fn start() -> Self {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let lost: Arc<Mutex<BTreeSet<&'static str>>> = Arc::default();
        let losing = Arc::clone(&lost);
        let router = urd_rpc::router(Stores::new(vec![(
            "mono",
            Arc::clone(&repo.engine),
            repo.objects.clone(),
        )]))
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let losing = Arc::clone(&losing);
                async move {
                    let method = request.uri().path().rsplit('/').next().map(str::to_owned);
                    let answer = next.run(request).await;
                    let lost = losing.lock().unwrap_or_else(PoisonError::into_inner);
                    if method.is_some_and(|method| lost.contains(method.as_str())) {
                        return (http::StatusCode::SERVICE_UNAVAILABLE, "lost").into_response();
                    }
                    answer
                }
            },
        ));
        let server = Server::with_router(&env, router).await;
        Self { server, repo, lost }
    }

    fn lose(&self, methods: &[&'static str]) {
        *self.lost.lock().unwrap_or_else(PoisonError::into_inner) =
            methods.iter().copied().collect();
    }
}

/// A request to commit the changes of the working copy `id`.
fn commit(id: &str) -> pn::CommitRequest {
    pn::CommitRequest {
        workspace: id.to_owned(),
        message: "a commit".to_owned(),
        author_name: "Ada".to_owned(),
        author_email: "ada@example.com".to_owned(),
        millis: 1_000,
        change_id: vec![9; 16],
        ..Default::default()
    }
}

#[test]
fn a_commit_is_recorded_on_the_server_and_the_working_copy_moves_onto_it_even_when_its_answer_is_lost()
 {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("service-commit");
    let rt = runtime();
    let up = rt.block_on(Recording::start());
    let engine = Arc::clone(&up.repo.engine);
    let ada = WorkspaceName::new("ada").unwrap();
    let path = |text: &str| RepoPath::new(text).unwrap();
    let (c0, root, version) = rt.block_on(async {
        engine
            .put_contents(vec![b"one\n".to_vec(), b"gone\n".to_vec()])
            .await
            .unwrap();
        let first = changeset(
            &[],
            BTreeMap::from([(path("a"), write(b"one\n")), (path("c"), write(b"gone\n"))]),
            1,
        );
        let (bytes, c0) = encoded(&first);
        let made = engine
            .create_changesets(&ada, vec![bytes], 0)
            .await
            .unwrap();
        (c0, engine.root_tree(c0).await.unwrap(), made.version)
    });
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let top = scratch.path("top");
    let mount = |top: &Path, follows: &str, at: ChangesetId, version: u64| pn::MountRequest {
        url: up.server.url("mono"),
        top: top.to_str().unwrap().to_owned(),
        changeset: at.hash().as_bytes().to_vec(),
        root_tree: rt
            .block_on(engine.root_tree(at))
            .unwrap()
            .hash()
            .as_bytes()
            .to_vec(),
        follows: follows.to_owned(),
        version,
        ..Default::default()
    };
    let id = rt
        .block_on(control.mount(mount(&top, "workspace ada", c0, version)))
        .unwrap()
        .id;
    assert_eq!(fs::read(top.join("a")).unwrap(), b"one\n");
    let _ = root;

    // Its changes, recorded on the server, which moves the workspace it follows.
    fs::write(top.join("a"), b"ONE\n").unwrap();
    fs::write(top.join("b"), b"new\n").unwrap();
    fs::remove_file(top.join("c")).unwrap();
    let made = rt.block_on(control.commit(commit(&id))).unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let now = rt.block_on(engine.workspace(&ada)).unwrap().unwrap();
    let head = now.head.unwrap();
    assert_eq!(made.changeset, head.hash().as_bytes());
    assert_eq!(made.parents, [c0.hash().as_bytes().to_vec()]);
    assert_eq!((made.added, made.modified, made.removed), (1, 1, 1));
    assert!(made.warnings.is_empty(), "{made:?}");
    let workspace = made.workspace.as_option().unwrap();
    assert_eq!(workspace.changeset, made.changeset);
    assert_eq!(workspace.version, now.version);
    assert_eq!(
        workspace.root_tree,
        rt.block_on(engine.root_tree(head))
            .unwrap()
            .hash()
            .as_bytes()
    );
    assert_eq!(rt.block_on(control.status(&id, None)).unwrap().changes, []);
    // Nothing more: refused, the working copy as it is.
    let nothing = rt.block_on(control.commit(commit(&id))).unwrap();
    let why = nothing.refused.as_option().unwrap();
    assert_eq!(why.refusal, pn::Refusal::REFUSAL_NOTHING_TO_COMMIT);
    assert!(why.message.starts_with("nothing to commit"), "{why:?}");
    assert_eq!(nothing.workspace.as_option(), Some(workspace));

    // Its answer lost, and whether the server took it not known: the next call asks the
    // server, which took it, and finishes the move onto it first.
    fs::write(top.join("a"), b"lost\n").unwrap();
    up.lose(&["CreateChangesets", "Workspace"]);
    assert!(rt.block_on(control.commit(commit(&id))).is_err());
    up.lose(&[]);
    let now = rt.block_on(engine.workspace(&ada)).unwrap().unwrap();
    let taken = now.head.unwrap();
    assert_ne!(taken, head);
    let after = rt.block_on(control.commit(commit(&id))).unwrap();
    let why = after.refused.as_option().unwrap();
    assert_eq!(why.refusal, pn::Refusal::REFUSAL_NOTHING_TO_COMMIT);
    let workspace = after.workspace.as_option().unwrap();
    assert_eq!(workspace.changeset, taken.hash().as_bytes());
    assert_eq!(workspace.version, now.version);
    assert_eq!(fs::read(top.join("a")).unwrap(), b"lost\n");

    // One that follows a ref: the ref is made at its commit, its version the next.
    let other = scratch.path("other");
    let second = rt
        .block_on(control.mount(mount(&other, "ref main", taken, 1)))
        .unwrap()
        .id;
    fs::write(other.join("b"), b"changed\n").unwrap();
    let made = rt.block_on(control.commit(commit(&second))).unwrap();
    assert!(made.warnings.is_empty(), "{made:?}");
    assert_eq!(made.workspace.as_option().unwrap().version, 2);
    let main = urd_engine::RefName::new("main").unwrap();
    let moved = rt.block_on(engine.reference(&main)).unwrap().unwrap();
    assert_eq!(made.changeset, moved.head.hash().as_bytes());
    for id in [id, second] {
        rt.block_on(control.unmount(pn::UnmountRequest {
            workspace: id,
            discard: true,
            ..Default::default()
        }))
        .unwrap();
    }
    rt.block_on(daemon.stop());
}
