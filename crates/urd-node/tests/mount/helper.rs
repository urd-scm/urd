//! Mounts through Urd's privileged helper: against a fake helper that mounts through
//! `fusermount3` (present, refusing, unsupported, ending in the middle of a mount, absent),
//! and, where one runs (the helper's CI job), against the real one: reads passed through to
//! the files of the caches, the writes refused while they are open, and root let in.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use urd_fuse::MountOptions;
use urd_node::helper::HelperLink;
use urd_node::mount::{HelperUse, MountedBy, ServeOptions};
use urd_privhelper::fake::{Fake, Got, Step};
use urd_privhelper::protocol::{Refusal, Request, Response};
use urd_vfs::MemSource;

use crate::support::{
    BaseItem, Place, Scratch, build, can_mount, has_helper, kept, mounts_at, one_at_a_time, runtime,
};

/// 1 MiB of bytes that differ from one place to the next.
fn big() -> Vec<u8> {
    (0..1u32 << 20)
        .map(|i| u8::try_from((i * 7 + i / 4096) % 251).unwrap())
        .collect()
}

/// A base of a large file and a small one, served from `scratch`.
fn place(scratch: &Scratch) -> Place {
    let kept = kept(&[
        (
            "big".to_owned(),
            BaseItem::File {
                exec: false,
                data: big(),
            },
        ),
        (
            "small".to_owned(),
            BaseItem::File {
                exec: false,
                data: b"small\n".to_vec(),
            },
        ),
    ]);
    let source = MemSource::new();
    let base = build(&source, &kept);
    Place::new(&scratch.path("state"), source, base)
}

/// How the fake helper answers a mount.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mounts {
    /// Mounts through `fusermount3`, and hands the device over.
    Yes,
    /// Mounts through `fusermount3`, then ends the connection without answering.
    ThenDies,
    /// Refuses.
    Refuses,
    /// Says the system can't.
    Unsupported,
}

/// A fake helper that mounts as `mounts` says, never registers a backing file (as the
/// kernel refuses an unprivileged one), and unmounts through `fusermount3`.
fn fake(mounts: Mounts) -> (Arc<HelperLink>, Fake) {
    let mut mounted: Option<PathBuf> = None;
    let (client, fake) = Fake::serve(move |request| match request {
        Request::MountFuse { mountpoint, .. } => match mounts {
            Mounts::Refuses => Step::answer(Response::Refused {
                reason: Refusal::NotOwner,
                detail: "not the caller's".to_owned(),
            }),
            Mounts::Unsupported => Step::answer(Response::Unsupported {
                detail: "no new mount API".to_owned(),
            }),
            Mounts::Yes | Mounts::ThenDies => {
                let at = Path::new(OsStr::from_bytes(mountpoint.as_bytes())).to_path_buf();
                let options = MountOptions::new()
                    .fsname("urd")
                    .subtype("urd")
                    .default_permissions();
                let (mount, device) = urd_fuse::Mount::new(&at, &options).unwrap();
                mount.keep();
                mounted = Some(at);
                if mounts == Mounts::ThenDies {
                    drop(device);
                    Step::Die
                } else {
                    Step::Answer(Response::Mounted { handle: 7 }, Some(device))
                }
            }
        },
        Request::BackingOpen { .. } => Step::answer(Response::Failed {
            errno: rustix::io::Errno::PERM.raw_os_error(),
            detail: "FUSE_DEV_IOC_BACKING_OPEN".to_owned(),
        }),
        Request::Unmount => {
            if let Some(at) = mounted.take() {
                urd_fuse::mount::unmount(&at, true).unwrap();
            }
            Step::answer(Response::Done)
        }
        _ => Step::answer(Response::Refused {
            reason: Refusal::Limit,
            detail: "not in this test".to_owned(),
        }),
    });
    (HelperLink::from_client(client), fake)
}

/// The verbs the fake got, by name.
fn verbs(got: &[Got]) -> Vec<&'static str> {
    got.iter()
        .map(|got| match got.request {
            Request::MountFuse { .. } => "mount-fuse",
            Request::BackingOpen { .. } => "backing-open",
            Request::BackingClose { .. } => "backing-close",
            Request::Bind { .. } => "bind",
            Request::MountNfs { .. } => "mount-nfs",
            Request::Unmount => "unmount",
        })
        .collect()
}

fn options(helper: HelperUse) -> ServeOptions {
    ServeOptions {
        helper,
        passthrough_min: Some(64 << 10),
        ..ServeOptions::default()
    }
}

#[test]
fn a_mount_the_helper_makes_is_served_and_unmounted_through_it() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("helper-mounts");
    let place = place(&scratch);
    let top = scratch.path("top");
    let rt = runtime();
    let (link, fake) = fake(Mounts::Yes);
    let served = rt.block_on(place.serve(&top, options(HelperUse::Link(Arc::clone(&link)))));
    assert_eq!(served.mounted_by(), MountedBy::Helper);
    assert_eq!(fs::read(top.join("big")).unwrap(), big());
    assert_eq!(fs::read(top.join("small")).unwrap(), b"small\n");
    // The kernel refuses an unprivileged backing file: the daemon serves the reads.
    assert!(!served.passthrough());
    assert!(served.stats().reads.load(Ordering::Relaxed) > 0);
    rt.block_on(served.unmount()).unwrap();
    assert_eq!(mounts_at(&top), 0);
    let got = fake.got();
    let verbs = verbs(&got);
    assert_eq!(verbs.first(), Some(&"mount-fuse"));
    assert_eq!(verbs.last(), Some(&"unmount"));
    assert!(
        verbs.iter().filter(|verb| **verb == "backing-open").count() <= 1,
        "{verbs:?}: one try, then passthrough is off"
    );
    assert!(link.is_open());
}

#[test]
fn a_helper_that_refuses_or_can_t_leaves_the_mount_to_fusermount3() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    for mounts in [Mounts::Refuses, Mounts::Unsupported] {
        let scratch = Scratch::new("helper-refuses");
        let place = place(&scratch);
        let top = scratch.path("top");
        let rt = runtime();
        let (link, fake) = fake(mounts);
        let served = rt.block_on(place.serve(&top, options(HelperUse::Link(link))));
        assert_eq!(served.mounted_by(), MountedBy::Fusermount3);
        assert!(!served.passthrough());
        assert_eq!(fs::read(top.join("small")).unwrap(), b"small\n");
        rt.block_on(served.unmount()).unwrap();
        assert_eq!(mounts_at(&top), 0);
        assert_eq!(verbs(&fake.got()), ["mount-fuse"]);
    }
}

#[test]
fn a_helper_that_ends_in_the_middle_of_a_mount_leaves_no_mount_behind() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("helper-dies");
    let place = place(&scratch);
    let top = scratch.path("top");
    let rt = runtime();
    let (link, _fake) = fake(Mounts::ThenDies);
    let served = rt.block_on(place.serve(&top, options(HelperUse::Link(Arc::clone(&link)))));
    assert!(!link.is_open());
    assert_eq!(served.mounted_by(), MountedBy::Fusermount3);
    // The dead mount it left went: one mount, which answers.
    assert_eq!(mounts_at(&top), 1);
    assert_eq!(fs::read(top.join("small")).unwrap(), b"small\n");
    rt.block_on(served.unmount()).unwrap();
    assert_eq!(mounts_at(&top), 0);
}

#[test]
fn without_a_helper_fusermount3_mounts() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("helper-absent");
    let place = place(&scratch);
    let top = scratch.path("top");
    let rt = runtime();
    let served = rt.block_on(place.serve(&top, options(HelperUse::Off)));
    assert_eq!(served.mounted_by(), MountedBy::Fusermount3);
    assert!(!served.passthrough());
    assert!(served.passthrough_stats().is_none());
    assert_eq!(fs::read(top.join("big")).unwrap(), big());
    rt.block_on(served.unmount()).unwrap();
}

#[test]
fn a_mount_root_may_enter_is_the_helper_s_alone() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("helper-allow-root");
    let place = place(&scratch);
    let top = scratch.path("top");
    fs::create_dir_all(&top).unwrap();
    let rt = runtime();
    let vfs = Arc::new(rt.block_on(place.open()));
    // No helper: refused, nothing mounted.
    let without = ServeOptions {
        allow_root: true,
        ..options(HelperUse::Off)
    };
    let error = rt
        .block_on(urd_node::mount::Served::new(
            &place.env,
            Arc::clone(&vfs),
            &top,
            without,
        ))
        .err()
        .unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("helper"), "{error}");
    assert_eq!(mounts_at(&top), 0);
    // A helper that refuses: refused, nothing mounted, no fusermount3 mount.
    let (client, fake) = Fake::scripted(vec![Step::answer(Response::Refused {
        reason: Refusal::AllowRoot,
        detail: "allow_root is off".to_owned(),
    })]);
    let refused = ServeOptions {
        allow_root: true,
        ..options(HelperUse::Link(HelperLink::from_client(client)))
    };
    let error = rt
        .block_on(urd_node::mount::Served::new(&place.env, vfs, &top, refused))
        .err()
        .unwrap();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "{error}"
    );
    assert!(error.to_string().contains("allow_root"), "{error}");
    assert_eq!(mounts_at(&top), 0);
    assert!(matches!(
        fake.got()[0].request,
        Request::MountFuse {
            allow_root: true,
            ..
        }
    ));
}

/// The reads of a large file are passed through to the file of the cache, one
/// registration for the inode, and the daemon serves none of them; a write waits for the
/// readers, then goes through the daemon; the next readers read what it wrote.
#[test]
fn reads_of_large_files_are_passed_through_to_the_files_of_the_caches() {
    if !can_mount() || !has_helper() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("passthrough");
    let place = place(&scratch);
    let top = scratch.path("top");
    let rt = runtime();
    let served = rt.block_on(place.serve(&top, options(HelperUse::Auto)));
    assert_eq!(served.mounted_by(), MountedBy::Helper);
    assert!(served.passthrough(), "the kernel took passthrough");
    let stats = served.passthrough_stats().unwrap();
    let reads = served.stats().reads.load(Ordering::Relaxed);
    let mut first = fs::File::open(top.join("big")).unwrap();
    let mut second = fs::File::open(top.join("big")).unwrap();
    let mut bytes = Vec::new();
    first.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, big());
    bytes.clear();
    second.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, big());
    assert_eq!(stats.opens.load(Ordering::Relaxed), 2);
    assert_eq!(stats.registered.load(Ordering::Relaxed), 1, "one per inode");
    assert_eq!(
        served.stats().reads.load(Ordering::Relaxed),
        reads,
        "the daemon served no read of it"
    );
    eprintln!(
        "passthrough: {} opens, {} backing files registered",
        stats.opens.load(Ordering::Relaxed),
        stats.registered.load(Ordering::Relaxed)
    );
    // A small file is the daemon's.
    assert_eq!(fs::read(top.join("small")).unwrap(), b"small\n");
    assert!(served.stats().reads.load(Ordering::Relaxed) > reads);
    // A write while it is open is refused, as a running program's file is.
    let refused = fs::OpenOptions::new()
        .write(true)
        .open(top.join("big"))
        .unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(26), "{refused}");
    drop((first, second));
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .open(top.join("big"))
        .unwrap();
    writer.write_all(b"changed").unwrap();
    drop(writer);
    let mut changed = big();
    changed[..7].copy_from_slice(b"changed");
    assert_eq!(fs::read(top.join("big")).unwrap(), changed);
    assert!(
        stats.registered.load(Ordering::Relaxed) >= 2,
        "the overlay's file"
    );
    rt.block_on(served.unmount()).unwrap();
    assert_eq!(mounts_at(&top), 0);
}

/// Root reads a mount root may enter; another user gets `EACCES` (where the helper's
/// administrator allows it, and the run names another user).
#[test]
fn root_enters_a_mount_made_for_it_and_no_one_else_does() {
    if !can_mount() || !has_helper() {
        return;
    }
    let (Some(other), Some(_)) = (
        std::env::var_os("URD_PRIVHELPER_OTHER_USER"),
        std::env::var_os("URD_PRIVHELPER_ALLOW_ROOT").filter(|on| on == "1"),
    ) else {
        eprintln!("skipped: the run allows no mount root may enter, or names no other user");
        return;
    };
    let _one = one_at_a_time();
    let scratch = Scratch::new("allow-root");
    // The others reach the folder of the mount: only the mount refuses them.
    open_to_all(&scratch.0);
    let place = place(&scratch);
    let top = scratch.path("top");
    let rt = runtime();
    let served = rt.block_on(place.serve(
        &top,
        ServeOptions {
            allow_root: true,
            ..options(HelperUse::Auto)
        },
    ));
    assert_eq!(served.mounted_by(), MountedBy::Helper);
    let small = top.join("small");
    let root = Command::new("sudo")
        .args(["-n", "cat", "--"])
        .arg(&small)
        .output()
        .unwrap();
    assert!(root.status.success(), "{root:?}");
    assert_eq!(root.stdout, b"small\n");
    let refused = Command::new("sudo")
        .args(["-n", "-u"])
        .arg(&other)
        .args(["cat", "--"])
        .arg(&small)
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("Permission denied"),
        "{refused:?}"
    );
    rt.block_on(served.unmount()).unwrap();
}

/// Lets every user walk through `dir` and the folders above it that this user owns.
fn open_to_all(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut at = Some(dir);
    while let Some(folder) = at {
        if let Ok(meta) = fs::metadata(folder)
            && std::os::unix::fs::MetadataExt::uid(&meta) == rustix::process::getuid().as_raw()
        {
            let mode = meta.permissions().mode() | 0o011;
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(mode));
        }
        at = folder.parent();
    }
}
