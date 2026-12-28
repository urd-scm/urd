//! Redirections: a path of a working copy that its mount shows as a symbolic link to a folder
//! of the daemon's on the local disk, so that a build's writes under it never go through the
//! mount. They land in the folder, the working copy's changes don't grow, and its status stays
//! clean; nothing else can be made there; the link outlives a restart of the daemon and a
//! move of the base, whatever the base holds there; a path the working copy holds anything at
//! is refused; a removal of the link empties the folder; and an unmount takes the folders.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_node::mount::{Redirections, ServeOptions, Served};
use urd_proto::node::v1 as pn;
use urd_types::path::RepoPath;
use urd_vfs::{MemSource, StoreOverlay};

use crate::daemon::Upstream;
use crate::support::{
    BaseItem, Daemon, Place, Scratch, build, can_mount, mounted_at, one_at_a_time, runtime,
};

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

/// A repository of a crate: sources, a manifest, a crate below, and notes.
fn project() -> BTreeMap<String, BaseItem> {
    BTreeMap::from([
        ("Cargo.toml".to_owned(), file(b"[package]\nname = \"p\"\n")),
        ("README.md".to_owned(), file(b"a project\n")),
        ("src".to_owned(), BaseItem::Dir),
        ("src/lib.rs".to_owned(), file(b"pub fn one() {}\n")),
        ("crates".to_owned(), BaseItem::Dir),
        ("crates/a".to_owned(), BaseItem::Dir),
        ("crates/a/src".to_owned(), BaseItem::Dir),
        ("crates/a/src/lib.rs".to_owned(), file(b"pub fn a() {}\n")),
    ])
}

/// The bytes of the files under `dir`, and in its folders; none if it is gone.
fn bytes_under(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                bytes_under(&entry.path())
            } else {
                meta.len()
            }
        })
        .sum()
}

/// The names in the folder `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The names in the folder `dir` that are symbolic links, as its listing says.
fn links_in(dir: &Path) -> Vec<String> {
    let mut links: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_symlink())
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect();
    links.sort();
    links
}

/// What a build writes in its folder of output `out`, as cargo does: folders, a large file
/// written in pieces then renamed into place, a hard link, a link, files written over and
/// one removed. The bytes written.
fn build_into(out: &Path) -> u64 {
    let deps = out.join("debug").join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::create_dir_all(out.join("debug").join(".fingerprint").join("p-1")).unwrap();
    let mut written = 0;
    let draft = deps.join("libp-1.rlib.tmp");
    let mut rlib = fs::File::create(&draft).unwrap();
    let piece = vec![0x5a_u8; 256 << 10];
    for _ in 0..32 {
        rlib.write_all(&piece).unwrap();
        written += piece.len() as u64;
    }
    rlib.sync_all().unwrap();
    drop(rlib);
    fs::rename(&draft, deps.join("libp-1.rlib")).unwrap();
    fs::hard_link(
        deps.join("libp-1.rlib"),
        out.join("debug").join("libp.rlib"),
    )
    .unwrap();
    symlink("deps/libp-1.rlib", out.join("debug").join("latest")).unwrap();
    for n in 0..20 {
        let path = out
            .join("debug")
            .join(".fingerprint")
            .join("p-1")
            .join(format!("f{n}"));
        fs::write(&path, format!("fingerprint {n}\n")).unwrap();
        fs::write(&path, format!("fingerprint {n}, again\n")).unwrap();
        written += 2 * 20;
    }
    fs::write(out.join("debug").join("gone"), b"soon gone").unwrap();
    fs::remove_file(out.join("debug").join("gone")).unwrap();
    written
}

/// The refusal of a call the daemon refused.
fn refusal(refused: Option<&pn::Refused>) -> (pn::Refusal, String) {
    let refused = refused.expect("refused");
    match refused.refusal {
        buffa::EnumValue::Known(known) => (known, refused.path.clone()),
        buffa::EnumValue::Unknown(other) => panic!("a refusal of no kind: {other}"),
    }
}

fn redirect(id: &str, path: &str) -> pn::RedirectRequest {
    pn::RedirectRequest {
        workspace: id.to_owned(),
        path: path.to_owned(),
        ..Default::default()
    }
}

fn unredirect(id: &str, path: &str, discard: bool) -> pn::UnredirectRequest {
    pn::UnredirectRequest {
        workspace: id.to_owned(),
        path: path.to_owned(),
        discard,
        ..Default::default()
    }
}

/// The paths the working copy `id` redirects, as the daemon lists them, with their folders.
fn redirections_of(
    rt: &tokio::runtime::Runtime,
    daemon: &Daemon,
    id: &str,
) -> Vec<(String, String)> {
    let listed = rt.block_on(daemon.control().list()).unwrap();
    let workspace = listed.iter().find(|w| w.id == id).unwrap();
    workspace
        .redirections
        .iter()
        .map(|r| (r.path.clone(), r.folder.clone()))
        .collect()
}

#[test]
fn a_build_s_writes_under_a_redirected_path_land_in_a_local_folder_and_leave_the_status_clean() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&project()));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let one = scratch.path("one");
    let mounted = rt.block_on(control.mount(up.mount(&one))).unwrap();
    let id = mounted.id.clone();
    assert!(mounted.redirections.is_empty(), "{mounted:?}");

    // Redirected, `target` is a link to a folder of the daemon's, made empty.
    let made = rt
        .block_on(control.redirect(redirect(&id, "target")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    assert!(!made.kept);
    let folder = node.join("redirections").join(&id).join("target");
    let given = made.redirection.as_option().unwrap();
    assert_eq!(given.path, "target");
    assert_eq!(Path::new(&given.folder), folder);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    let target = one.join("target");
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&target).unwrap(), folder);
    assert_eq!(links_in(&one), ["target"]);
    assert_eq!(
        names(&one),
        [".urd", "Cargo.toml", "README.md", "crates", "src", "target"]
    );
    assert_eq!(
        redirections_of(&rt, &daemon, &id),
        [("target".to_owned(), folder.display().to_string())]
    );
    // Asked again, it is kept as it is.
    let again = rt
        .block_on(control.redirect(redirect(&id, "target")))
        .unwrap();
    assert!(again.kept, "{again:?}");
    assert_eq!(again.redirection, made.redirection);
    // Each answer says the working copy as it is after it.
    let redirected = |workspace: Option<&pn::Workspace>| -> Vec<String> {
        let workspace = workspace.expect("the working copy");
        workspace
            .redirections
            .iter()
            .map(|r| r.path.clone())
            .collect()
    };
    assert_eq!(redirected(made.workspace.as_option()), ["target"]);
    assert_eq!(redirected(again.workspace.as_option()), ["target"]);

    // A build writes through the link: on the local disk, beside the mount.
    let overlay = node.join("workspaces").join(&id).join("overlay");
    let before = bytes_under(&overlay);
    let written = build_into(&target);
    assert!(written >= 8 << 20);
    let rlib = folder.join("debug").join("deps").join("libp-1.rlib");
    assert_eq!(fs::metadata(&rlib).unwrap().len(), 8 << 20);
    assert_eq!(
        fs::metadata(&rlib).unwrap().nlink(),
        2,
        "the hard link is the disk's"
    );
    assert_eq!(
        fs::read_link(folder.join("debug").join("latest")).unwrap(),
        Path::new("deps/libp-1.rlib")
    );
    assert!(!folder.join("debug").join("gone").exists());
    assert_eq!(
        fs::metadata(target.join("debug").join("libp.rlib"))
            .unwrap()
            .ino(),
        fs::metadata(&rlib).unwrap().ino(),
        "read through the link, the folder's own file"
    );
    let grown = bytes_under(&overlay).saturating_sub(before);
    assert!(grown < 256 << 10, "the changes grew {grown} bytes");
    let status = rt.block_on(control.status(&id, None)).unwrap();
    assert_eq!(status.changes, [], "{status:?}");

    // Nothing else is made there, nor moved there or away.
    assert_eq!(
        fs::create_dir(&target).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(
        symlink("elsewhere", &target).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    fs::write(one.join("moved"), b"m").unwrap();
    assert_eq!(
        fs::rename(one.join("moved"), &target).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        fs::rename(&target, one.join("elsewhere"))
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        fs::remove_dir(&target).unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
    fs::remove_file(one.join("moved")).unwrap();
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // A path the working copy holds anything at is refused: tracked, a file or a folder,
    // or made in it; and so are `.urd`, and a path inside or above a redirection.
    for (path, kind, named) in [
        ("src", pn::Refusal::REFUSAL_TRACKED, "src"),
        ("README.md", pn::Refusal::REFUSAL_TRACKED, "README.md"),
        ("crates/a/src", pn::Refusal::REFUSAL_TRACKED, "crates/a/src"),
        ("src/lib.rs/x", pn::Refusal::REFUSAL_TRACKED, "src/lib.rs/x"),
        (".urd", pn::Refusal::REFUSAL_RESERVED, ".urd"),
        (".urd/mine", pn::Refusal::REFUSAL_RESERVED, ".urd/mine"),
        ("target/debug", pn::Refusal::REFUSAL_OVERLAPS, "target"),
    ] {
        let refused = rt.block_on(control.redirect(redirect(&id, path))).unwrap();
        assert_eq!(
            refusal(refused.refused.as_option()),
            (kind, named.to_owned()),
            "{path}"
        );
        assert!(refused.redirection.as_option().is_none(), "{refused:?}");
        if path == ".urd" {
            assert_eq!(
                refused.refused.as_option().unwrap().message,
                ".urd is the mount's own: it may not be redirected"
            );
        }
    }
    fs::create_dir_all(one.join("scratch").join("deep")).unwrap();
    fs::write(one.join("scratch").join("deep").join("notes"), b"mine").unwrap();
    let refused = rt
        .block_on(control.redirect(redirect(&id, "scratch")))
        .unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_UNTRACKED, "scratch".to_owned())
    );
    // Removed, it can be: a tracked file removed can't.
    fs::remove_dir_all(one.join("scratch")).unwrap();
    let made = rt
        .block_on(control.redirect(redirect(&id, "scratch")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let refused = rt
        .block_on(control.redirect(redirect(&id, "scratch/x")))
        .unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_OVERLAPS, "scratch".to_owned())
    );
    fs::remove_file(one.join("README.md")).unwrap();
    let refused = rt
        .block_on(control.redirect(redirect(&id, "README.md")))
        .unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_TRACKED, "README.md".to_owned())
    );
    fs::write(one.join("README.md"), b"a project\n").unwrap();
    // A path above a redirection is refused too; one that is no path of a repository is
    // no argument.
    let made = rt
        .block_on(control.redirect(redirect(&id, "out/deep")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let refused = rt.block_on(control.redirect(redirect(&id, "out"))).unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_OVERLAPS, "out/deep".to_owned())
    );
    let wrong = rt
        .block_on(control.redirect(redirect(&id, "out/deep/..")))
        .unwrap_err();
    assert!(wrong.to_string().contains("out/deep/.."), "{wrong}");
    let made = rt
        .block_on(control.redirect(redirect(&id, "crates/a/target")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");

    // A redirection below the top: a link in its folder, and the folder's own.
    let nested = node
        .join("redirections")
        .join(&id)
        .join("crates")
        .join("a")
        .join("target");
    assert_eq!(fs::read_link(one.join("crates/a/target")).unwrap(), nested);
    assert_eq!(links_in(&one.join("crates").join("a")), ["target"]);
    fs::create_dir(one.join("crates/a/target/debug")).unwrap();
    fs::write(one.join("crates/a/target/debug/out"), b"built").unwrap();
    assert_eq!(
        fs::read(nested.join("debug").join("out")).unwrap(),
        b"built"
    );
    assert_eq!(
        fs::create_dir(one.join("crates/a/target"))
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    let status = rt.block_on(control.status(&id, None)).unwrap();
    assert_eq!(status.changes, [], "{status:?}");

    // A removal of the link, as `cargo clean` makes, empties the folder: the link stays.
    fs::remove_file(&target).unwrap();
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    fs::create_dir_all(target.join("debug")).unwrap();
    fs::write(target.join("debug").join("again"), b"again").unwrap();
    assert_eq!(
        fs::read(folder.join("debug").join("again")).unwrap(),
        b"again"
    );
    // A folder removed behind the mount is made again when the link is next followed.
    fs::remove_dir_all(&folder).unwrap();
    fs::create_dir_all(target.join("release")).unwrap();
    assert!(folder.join("release").is_dir());

    // No longer redirected: the link goes, the folder stays unless discarded.
    let gone = rt
        .block_on(control.unredirect(unredirect(&id, "crates/a/target", false)))
        .unwrap();
    assert!(gone.refused.as_option().is_none(), "{gone:?}");
    assert_eq!(
        gone.redirection.as_option().map(|r| r.path.as_str()),
        Some("crates/a/target")
    );
    assert!(
        !redirected(gone.workspace.as_option()).contains(&"crates/a/target".to_owned()),
        "{gone:?}"
    );
    assert!(!gone.discarded);
    assert_eq!(
        fs::symlink_metadata(one.join("crates/a/target"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        fs::read(nested.join("debug").join("out")).unwrap(),
        b"built"
    );
    let gone = rt
        .block_on(control.unredirect(unredirect(&id, "target", true)))
        .unwrap();
    assert!(gone.discarded, "{gone:?}");
    assert_eq!(
        fs::symlink_metadata(&target).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(!folder.exists());
    let refused = rt
        .block_on(control.unredirect(unredirect(&id, "target", false)))
        .unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_NOT_REDIRECTED, "target".to_owned())
    );
    // Made through the mount now, it is a change.
    fs::create_dir(&target).unwrap();
    fs::write(target.join("x"), b"x").unwrap();
    let status = rt.block_on(control.status(&id, None)).unwrap();
    let paths: Vec<&str> = status.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["target/x"]);

    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id.clone(),
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&one));
    rt.block_on(daemon.stop());
}

#[test]
fn a_redirection_outlives_a_restart_and_a_move_of_the_base_and_an_unmount_takes_its_folder() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-kept");
    let rt = runtime();
    let first = project();
    let up = rt.block_on(Upstream::start(&first));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let one = scratch.path("one");
    let mounted = rt.block_on(control.mount(up.mount(&one))).unwrap();
    let id = mounted.id.clone();
    for path in ["target", "crates/a/target"] {
        let made = rt.block_on(control.redirect(redirect(&id, path))).unwrap();
        assert!(made.refused.as_option().is_none(), "{made:?}");
    }
    let folder = node.join("redirections").join(&id).join("target");
    build_into(&one.join("target"));
    fs::write(one.join("crates/a/target/out"), b"built").unwrap();

    // The daemon stops and starts again: the links are there, to the same folders.
    rt.block_on(daemon.stop());
    assert!(!mounted_at(&one));
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let listed = rt.block_on(control.list()).unwrap();
    assert!(listed[0].mounted, "{listed:?}");
    let paths: Vec<&str> = listed[0]
        .redirections
        .iter()
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(paths, ["crates/a/target", "target"]);
    assert_eq!(fs::read_link(one.join("target")).unwrap(), folder);
    assert_eq!(
        fs::metadata(one.join("target/debug/deps/libp-1.rlib"))
            .unwrap()
            .len(),
        8 << 20
    );
    assert_eq!(fs::read(one.join("crates/a/target/out")).unwrap(), b"built");
    let status = rt.block_on(control.status(&id, None)).unwrap();
    assert_eq!(status.changes, [], "{status:?}");

    // The base moves to a tree that holds files under `target`: the link stays, the base's
    // files there out of sight, and nothing of them is a change.
    let mut second = first.clone();
    second.insert("src/new.rs".to_owned(), file(b"pub fn two() {}\n"));
    second.insert("target".to_owned(), BaseItem::Dir);
    second.insert("target/committed.txt".to_owned(), file(b"by mistake\n"));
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
    assert_eq!(
        fs::read(one.join("src/new.rs")).unwrap(),
        b"pub fn two() {}\n"
    );
    assert!(
        fs::symlink_metadata(one.join("target"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(one.join("target")).unwrap(), folder);
    assert!(!folder.join("committed.txt").exists());
    assert_eq!(fs::read(one.join("crates/a/target/out")).unwrap(), b"built");
    let status = rt.block_on(control.status(&id, None)).unwrap();
    assert_eq!(status.changes, [], "{status:?}");
    // No longer redirected, the path shows the base's files again.
    rt.block_on(control.unredirect(unredirect(&id, "target", false)))
        .unwrap();
    assert_eq!(
        fs::read(one.join("target").join("committed.txt")).unwrap(),
        b"by mistake\n"
    );
    assert!(folder.join("debug").is_dir(), "the folder is kept");

    // An unmount takes the folders of the working copy.
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id.clone(),
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&one));
    assert!(!node.join("redirections").join(&id).exists());
    rt.block_on(daemon.stop());
}

#[test]
fn a_redirected_path_shows_in_long_listings_below_a_folder_made_later_and_not_after_its_move() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-adapter");
    let source = MemSource::new();
    let mut kept = project();
    for n in 0..300 {
        kept.insert(format!("crates/m{n:03}"), BaseItem::Dir);
        kept.insert(format!("crates/m{n:03}/lib.rs"), file(b"x"));
    }
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let local = scratch.path("local");
    let redirections = Arc::new(Redirections::new(&local.join("trash"), SystemTime::now()));
    for path in ["out", "crates/out", "crates/new/out"] {
        let folder = local.join(path);
        fs::create_dir_all(&folder).unwrap();
        assert!(redirections.add(RepoPath::new(path).unwrap(), folder));
    }
    let options = ServeOptions {
        urd: Some(b"{}".to_vec()),
        redirections: Some(Arc::clone(&redirections)),
        ..ServeOptions::default()
    };
    let served = rt.block_on(place.serve(&top, options));

    // At the top, and in a long listing read in many answers, with attributes too.
    assert_eq!(links_in(&top), ["out"]);
    let listed = names(&top.join("crates"));
    assert_eq!(listed.len(), 302, "{listed:?}");
    assert_eq!(links_in(&top.join("crates")), ["out"]);
    for entry in fs::read_dir(top.join("crates")).unwrap() {
        let entry = entry.unwrap();
        let link = entry.file_name() == "out";
        assert_eq!(entry.metadata().unwrap().file_type().is_symlink(), link);
    }
    assert_eq!(
        fs::read_link(top.join("crates/out")).unwrap(),
        local.join("crates/out")
    );
    // Below a folder that is not there yet: shown once it is made.
    assert_eq!(
        fs::symlink_metadata(top.join("crates/new/out"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    fs::create_dir(top.join("crates").join("new")).unwrap();
    assert_eq!(
        fs::read_link(top.join("crates/new/out")).unwrap(),
        local.join("crates/new/out")
    );
    // A folder moved takes no link along: the link is of the path.
    fs::rename(
        top.join("crates").join("new"),
        top.join("crates").join("renamed"),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(1_100));
    assert_eq!(
        fs::symlink_metadata(top.join("crates/renamed/out"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    // Attributes of the link, and its own refusals.
    let meta = fs::symlink_metadata(top.join("out")).unwrap();
    assert_eq!(meta.len(), local.join("out").as_os_str().len() as u64);
    assert_eq!(meta.uid(), rustix::process::getuid().as_raw());
    let link = top.join("out");
    let touched = rustix::fs::utimensat(
        rustix::fs::CWD,
        &link,
        &rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            last_modification: rustix::fs::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        },
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    );
    assert_eq!(touched, Err(rustix::io::Errno::PERM));

    // Taken away while served, the link goes at once; given again, it is back.
    let path = RepoPath::new("out").unwrap();
    assert!(redirections.remove(&path).is_some());
    rt.block_on(served.forget_redirection(&path)).unwrap();
    assert_eq!(
        fs::symlink_metadata(&link).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(redirections.add(path.clone(), local.join("out")));
    rt.block_on(served.forget_redirection(&path)).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), local.join("out"));
    rt.block_on(served.unmount()).unwrap();
    assert!(!mounted_at(&top));
}

/// A workspace of [`project`] with a link `latest` to `src/lib.rs`, served at `top` with
/// the redirection of `target` to the folder `local/target`: as the daemon serves one.
fn served_with_a_link(
    rt: &tokio::runtime::Runtime,
    scratch: &Scratch,
) -> (
    Served<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>,
    PathBuf,
    PathBuf,
) {
    let source = MemSource::new();
    let mut kept = project();
    kept.insert("latest".to_owned(), BaseItem::Link(b"src/lib.rs".to_vec()));
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let local = scratch.path("local");
    let redirections = Arc::new(Redirections::new(&local.join("trash"), SystemTime::now()));
    let folder = local.join("target");
    assert!(redirections.add(RepoPath::new("target").unwrap(), folder.clone()));
    let options = ServeOptions {
        urd: Some(b"{}".to_vec()),
        redirections: Some(redirections),
        ..ServeOptions::default()
    };
    (rt.block_on(place.serve(&top, options)), top, folder)
}

/// The calls the adapter of `served` answered so far.
fn asked(served: &Served<RealEnv, MemSource, StoreOverlay<RealEnv, MemMeta>>) -> u64 {
    let stats = served.stats();
    stats.inline.load(Ordering::Relaxed) + stats.later.load(Ordering::Relaxed)
}

#[test]
fn the_kernel_keeps_the_target_of_a_link_and_a_redirection_s_folder_is_made_again_at_each_walk() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-links");
    let rt = runtime();
    let (served, top, folder) = served_with_a_link(&rt, &scratch);

    // A link of the working copy is read once: then the kernel follows it from what it
    // keeps, in a mount with redirections too.
    let link = top.join("latest");
    assert_eq!(fs::read(&link).unwrap(), b"pub fn one() {}\n");
    let before = asked(&served);
    for _ in 0..100 {
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("src/lib.rs"));
        assert!(fs::metadata(&link).unwrap().is_file());
    }
    let calls = asked(&served) - before;
    assert!(calls < 10, "{calls} calls for 200 follows of a link");

    // The link of a redirection: its folder, removed behind the mount after each follow,
    // is there again at the next walk through it.
    let target = top.join("target");
    for run in 0..20 {
        let made = target.join(format!("run{run}"));
        fs::create_dir_all(&made).unwrap();
        assert!(folder.join(format!("run{run}")).is_dir(), "run {run}");
        fs::remove_dir_all(&folder).unwrap();
        assert!(fs::metadata(&target).unwrap().is_dir(), "run {run}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "run {run}");
    }
    assert_eq!(fs::read_link(&target).unwrap(), folder);
    rt.block_on(served.unmount()).unwrap();
    assert!(!mounted_at(&top));
}

/// The time of one `stat` of `path`, which follows the link there: the median of 5 runs of
/// `count`.
fn follow_time(path: &Path, count: u32) -> Duration {
    let mut times: Vec<Duration> = (0..5)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..count {
                fs::metadata(path).unwrap();
            }
            start.elapsed() / count
        })
        .collect();
    times.sort();
    times[2]
}

#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn speed_of_following_a_link_of_the_working_copy_and_the_link_of_a_redirection() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-link-speed");
    let rt = runtime();
    let (served, top, _) = served_with_a_link(&rt, &scratch);
    fs::create_dir_all(top.join("target").join("debug")).unwrap();
    let count = 20_000;
    let link = follow_time(&top.join("latest"), count);
    let redirected = follow_time(&top.join("target").join("debug"), count);
    let file = follow_time(&top.join("src").join("lib.rs"), count);
    println!(
        "a stat, median of 5 runs of {count}: through a link of the working copy {link:?}, \
         through the link of a redirection {redirected:?}, of a file without a link {file:?}"
    );
    rt.block_on(served.unmount()).unwrap();
}

/// The rate of writing `bytes` in pieces of 1 MiB to a new file at `path`, then syncing it:
/// in MiB a second.
fn write_rate(path: &Path, bytes: usize) -> f64 {
    let piece = vec![0xa5_u8; 1 << 20];
    let start = Instant::now();
    let mut file = fs::File::create(path).unwrap();
    for _ in 0..bytes / piece.len() {
        file.write_all(&piece).unwrap();
    }
    file.sync_all().unwrap();
    let elapsed = start.elapsed();
    drop(file);
    fs::remove_file(path).unwrap();
    f64::from(u32::try_from(bytes >> 20).unwrap()) / elapsed.as_secs_f64()
}

/// The median of `rates`.
fn median(mut rates: Vec<f64>) -> f64 {
    rates.sort_by(f64::total_cmp);
    rates[rates.len() / 2]
}

#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn speed_of_writes_under_a_redirected_path_beside_the_disk_and_the_mount() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-speed");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&project()));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    let one = scratch.path("one");
    let mounted = rt.block_on(control.mount(up.mount(&one))).unwrap();
    let made = rt
        .block_on(control.redirect(redirect(&mounted.id, "target")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let direct: PathBuf = scratch.path("direct");
    fs::create_dir_all(&direct).unwrap();
    let bytes = 64 << 20;
    let (mut disk, mut redirected, mut mount) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..5 {
        disk.push(write_rate(&direct.join(format!("f{run}")), bytes));
        redirected.push(write_rate(
            &one.join("target").join(format!("f{run}")),
            bytes,
        ));
        mount.push(write_rate(&one.join(format!("f{run}")), bytes));
    }
    println!(
        "64 MiB written and synced, median of 5: the disk {:.0} MiB/s, a redirected path {:.0} \
         MiB/s, the mount {:.0} MiB/s",
        median(disk),
        median(redirected),
        median(mount)
    );
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: mounted.id.clone(),
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    rt.block_on(daemon.stop());
}

/// The record of the working copy `id` of the daemon of the folder `node`, as JSON.
fn record_of(node: &Path, id: &str) -> (PathBuf, serde_json::Value) {
    let path = node.join("workspaces").join(id).join("record.json");
    let record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (path, record)
}

#[test]
fn a_working_copy_that_is_not_mounted_is_redirected_in_its_record_and_shows_the_link_once_mounted()
{
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-unmounted");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&project()));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let one = scratch.path("one");
    let mounted = rt.block_on(daemon.control().mount(up.mount(&one))).unwrap();
    let id = mounted.id.clone();

    // The daemon keeps it, and can't mount it: its record names no tree.
    rt.block_on(daemon.stop());
    let (path, kept) = record_of(&node, &id);
    let mut broken = kept.clone();
    broken["root_tree"] = serde_json::Value::from("no id");
    fs::write(&path, serde_json::to_vec_pretty(&broken).unwrap()).unwrap();
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    assert!(!rt.block_on(control.list()).unwrap()[0].mounted);
    assert!(!mounted_at(&one));

    // Redirected all the same, in its record: its folder is made when it mounts.
    let made = rt
        .block_on(control.redirect(redirect(&id, "target")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let folder = node.join("redirections").join(&id).join("target");
    assert_eq!(
        made.redirection.as_option().unwrap().folder,
        folder.display().to_string()
    );
    assert!(!made.workspace.as_option().unwrap().mounted);
    assert!(!folder.exists());
    let again = rt
        .block_on(control.redirect(redirect(&id, "target")))
        .unwrap();
    assert!(again.kept, "{again:?}");
    for (path, kind, named) in [
        (".urd/x", pn::Refusal::REFUSAL_RESERVED, ".urd/x"),
        ("target/debug", pn::Refusal::REFUSAL_OVERLAPS, "target"),
    ] {
        let refused = rt.block_on(control.redirect(redirect(&id, path))).unwrap();
        assert_eq!(
            refusal(refused.refused.as_option()),
            (kind, named.to_owned()),
            "{path}"
        );
    }
    let made = rt.block_on(control.redirect(redirect(&id, "out"))).unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    let gone = rt
        .block_on(control.unredirect(unredirect(&id, "out", true)))
        .unwrap();
    assert!(gone.discarded, "{gone:?}");
    let refused = rt
        .block_on(control.unredirect(unredirect(&id, "out", false)))
        .unwrap();
    assert_eq!(
        refusal(refused.refused.as_option()),
        (pn::Refusal::REFUSAL_NOT_REDIRECTED, "out".to_owned())
    );
    assert_eq!(
        redirections_of(&rt, &daemon, &id),
        [("target".to_owned(), folder.display().to_string())]
    );
    let (_, held) = record_of(&node, &id);
    assert_eq!(
        held["redirections"],
        serde_json::json!(["target"]),
        "{held}"
    );

    // Its record mended, the daemon mounts it with the link, and makes the folder.
    rt.block_on(daemon.stop());
    let mut mended = held;
    mended["root_tree"] = kept["root_tree"].clone();
    fs::write(&path, serde_json::to_vec_pretty(&mended).unwrap()).unwrap();
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    assert!(rt.block_on(control.list()).unwrap()[0].mounted);
    assert!(folder.is_dir());
    assert_eq!(fs::read_link(one.join("target")).unwrap(), folder);
    fs::write(one.join("target").join("built"), b"built").unwrap();
    assert_eq!(fs::read(folder.join("built")).unwrap(), b"built");
    let status = rt.block_on(control.status(&id, None)).unwrap();
    assert_eq!(status.changes, [], "{status:?}");
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id.clone(),
        discard: true,
        ..Default::default()
    }))
    .unwrap();
    assert!(!mounted_at(&one));
    rt.block_on(daemon.stop());
}

/// Waits until `path` is gone, for at most ten seconds.
fn gone_soon(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} is still there",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_daemon_makes_the_folders_of_redirected_paths_and_removes_those_it_keeps_no_more() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("redirect-folders");
    let rt = runtime();
    let up = rt.block_on(Upstream::start(&project()));
    let node = scratch.path("node");
    let daemon = rt.block_on(Daemon::start(&node));
    let one = scratch.path("one");
    let id = rt
        .block_on(daemon.control().mount(up.mount(&one)))
        .unwrap()
        .id;
    let made = rt
        .block_on(daemon.control().redirect(redirect(&id, "target")))
        .unwrap();
    assert!(made.refused.as_option().is_none(), "{made:?}");
    rt.block_on(daemon.stop());

    // The folder of a redirected path, gone, is made again at the mount, before its link
    // is read; what an unmount that did not end left, and the trash, are removed.
    let redirections = node.join("redirections");
    let folder = redirections.join(&id).join("target");
    fs::remove_dir_all(&folder).unwrap();
    let left = redirections.join("0000000000000000");
    let trash = redirections.join(".trash");
    for at in [left.join("target"), trash.join("0123")] {
        fs::create_dir_all(at.join("debug")).unwrap();
        fs::write(at.join("debug").join("out"), b"built").unwrap();
    }
    let daemon = rt.block_on(Daemon::start(&node));
    let control = daemon.control();
    assert!(rt.block_on(control.list()).unwrap()[0].mounted);
    assert!(folder.is_dir(), "made at the mount");
    gone_soon(&left);
    gone_soon(&trash);

    // Discarded, a folder goes into the trash at once, and from there soon after.
    fs::write(folder.join("out"), b"built").unwrap();
    let gone = rt
        .block_on(control.unredirect(unredirect(&id, "target", true)))
        .unwrap();
    assert!(gone.discarded, "{gone:?}");
    assert!(!folder.exists());
    assert!(trash.is_dir(), "through the trash");
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_dir(&trash).unwrap().count() > 0 {
        assert!(Instant::now() < deadline, "the trash is never emptied");
        std::thread::sleep(Duration::from_millis(20));
    }
    rt.block_on(control.unmount(pn::UnmountRequest {
        workspace: id,
        ..Default::default()
    }))
    .unwrap();
    rt.block_on(daemon.stop());
}
