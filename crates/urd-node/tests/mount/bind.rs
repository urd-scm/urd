//! Redirections bound by Urd's privileged helper: an empty folder in the mount, on which
//! the helper binds the local folder after the mount; a link, as without the helper, where
//! it can't. Against a fake helper, and, where one runs, the real one.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use urd_fuse::MountOptions;
use urd_node::helper::HelperLink;
use urd_node::mount::{HelperUse, MountedBy, Redirections, ServeOptions};
use urd_privhelper::fake::{Fake, Step};
use urd_privhelper::protocol::{Refusal, Request, Response};
use urd_types::path::RepoPath;
use urd_vfs::MemSource;

use crate::support::{
    BaseItem, Place, Scratch, build, can_mount, has_helper, kept, mounts_at, one_at_a_time, runtime,
};

fn place(scratch: &Scratch) -> Place {
    let kept = kept(&[(
        "src/main.rs".to_owned(),
        BaseItem::File {
            exec: false,
            data: b"fn main() {}\n".to_vec(),
        },
    )]);
    let source = MemSource::new();
    let base = build(&source, &kept);
    Place::new(&scratch.path("state"), source, base)
}

/// Redirections of `target` (bound) and `out` (a link), to folders under `local`.
fn redirections(local: &Path) -> Arc<Redirections> {
    let redirections = Arc::new(Redirections::new(&local.join("trash"), SystemTime::now()));
    let target = local.join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("built"), b"built\n").unwrap();
    assert!(redirections.add_bound(RepoPath::new("target").unwrap(), target));
    assert!(redirections.add(RepoPath::new("out").unwrap(), local.join("out")));
    redirections
}

/// A fake helper that mounts through `fusermount3`, answers binds as `binds` says (without
/// binding anything), and unmounts.
fn fake(binds: bool) -> (Arc<HelperLink>, Fake) {
    let mut mounted: Option<PathBuf> = None;
    let (client, fake) = Fake::serve(move |request| match request {
        Request::MountFuse { mountpoint, .. } => {
            let at = Path::new(OsStr::from_bytes(mountpoint.as_bytes())).to_path_buf();
            let options = MountOptions::new().subtype("urd").default_permissions();
            let (mount, device) = urd_fuse::Mount::new(&at, &options).unwrap();
            mount.keep();
            mounted = Some(at);
            Step::Answer(Response::Mounted { handle: 1 }, Some(device))
        }
        Request::Bind { .. } if binds => Step::answer(Response::Done),
        Request::Bind { .. } => Step::answer(Response::Refused {
            reason: Refusal::NotHelperMount,
            detail: "not inside a mount of the caller's".to_owned(),
        }),
        Request::Unmount => {
            if let Some(at) = mounted.take() {
                urd_fuse::mount::unmount(&at, true).unwrap();
            }
            Step::answer(Response::Done)
        }
        _ => Step::answer(Response::Unsupported {
            detail: "not in this test".to_owned(),
        }),
    });
    (HelperLink::from_client(client), fake)
}

#[test]
fn a_bound_redirection_is_an_empty_folder_the_helper_binds_after_the_mount() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("bind-fake");
    let place = place(&scratch);
    let top = scratch.path("top");
    let local = scratch.path("local");
    let redirections = redirections(&local);
    let rt = runtime();
    let (link, fake) = fake(true);
    let served = rt.block_on(place.serve(
        &top,
        ServeOptions {
            redirections: Some(Arc::clone(&redirections)),
            helper: HelperUse::Link(link),
            ..ServeOptions::default()
        },
    ));
    assert_eq!(served.mounted_by(), MountedBy::Helper);
    let shown = fs::symlink_metadata(top.join("target")).unwrap();
    assert!(shown.is_dir(), "{shown:?}");
    assert_eq!(fs::read_dir(top.join("target")).unwrap().count(), 0);
    assert!(fs::symlink_metadata(top.join("out")).unwrap().is_symlink());
    let listed: Vec<(String, bool)> = fs::read_dir(&top)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.file_type().unwrap().is_dir())
        })
        .filter(|(name, _)| name == "target" || name == "out")
        .collect();
    assert_eq!(
        listed,
        [("out".to_owned(), false), ("target".to_owned(), true)]
    );
    assert!(redirections.is_bound(&RepoPath::new("target").unwrap()));
    let binds: Vec<Vec<u8>> = fake
        .got()
        .into_iter()
        .filter_map(|got| match got.request {
            Request::Bind { source } => {
                assert_eq!(got.fds, 1, "the target goes with it");
                Some(source.as_bytes().to_vec())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        binds,
        [local.join("target").as_os_str().as_bytes().to_vec()]
    );
    rt.block_on(served.unmount()).unwrap();
    assert_eq!(mounts_at(&top), 0);
}

#[test]
fn a_bind_the_helper_refuses_or_no_helper_makes_a_link() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    for helper in [None, Some(false)] {
        let scratch = Scratch::new("bind-refused");
        let place = place(&scratch);
        let top = scratch.path("top");
        let local = scratch.path("local");
        let redirections = redirections(&local);
        let rt = runtime();
        let helper = match helper {
            None => HelperUse::Off,
            Some(binds) => HelperUse::Link(fake(binds).0),
        };
        let served = rt.block_on(place.serve(
            &top,
            ServeOptions {
                redirections: Some(Arc::clone(&redirections)),
                helper,
                ..ServeOptions::default()
            },
        ));
        assert_eq!(
            fs::read_link(top.join("target")).unwrap(),
            local.join("target")
        );
        assert_eq!(fs::read(top.join("target/built")).unwrap(), b"built\n");
        assert!(!redirections.is_bound(&RepoPath::new("target").unwrap()));
        assert!(redirections.asked_bound(&RepoPath::new("target").unwrap()));
        rt.block_on(served.unmount()).unwrap();
    }
}

/// With the real helper: the folder is bound, so that what resolves real paths sees an
/// ordinary folder of the mount; it goes with the mount.
#[test]
fn the_helper_binds_a_redirected_folder_into_the_mount() {
    if !can_mount() || !has_helper() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("bind");
    let place = place(&scratch);
    let top = scratch.path("top");
    let local = scratch.path("local");
    let redirections = redirections(&local);
    let rt = runtime();
    let served = rt.block_on(place.serve(
        &top,
        ServeOptions {
            redirections: Some(Arc::clone(&redirections)),
            ..ServeOptions::default()
        },
    ));
    assert_eq!(served.mounted_by(), MountedBy::Helper);
    let target = top.join("target");
    assert_eq!(mounts_at(&target), 1);
    assert_eq!(fs::read(target.join("built")).unwrap(), b"built\n");
    assert_eq!(fs::canonicalize(&target).unwrap(), target);
    fs::write(target.join("more"), b"more\n").unwrap();
    assert_eq!(fs::read(local.join("target/more")).unwrap(), b"more\n");
    // Not in the working copy.
    let status = rt.block_on(served.vfs().status()).unwrap();
    assert!(status.changes.is_empty(), "{:?}", status.changes);
    rt.block_on(served.unmount()).unwrap();
    assert_eq!(mounts_at(&target), 0);
    assert_eq!(mounts_at(&top), 0);
}
