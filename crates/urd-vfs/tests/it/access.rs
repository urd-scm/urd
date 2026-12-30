//! What a caller may do to an inode ([`access`], [`Vfs::access`]), for a backend whose
//! kernel asks, as an NFS client does: the inodes belong to the daemon's user, their modes
//! are as the workspace keeps them, and the answer is what the kernel would give a caller
//! for an inode of that owner and mode.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use std::time::UNIX_EPOCH;

use support::{BaseItem, Place, build_base, runtime};
use urd_vfs::{
    Access, Attr, Caller, Errno, Kind, Lookups, MemSource, OpenFlags, Options, Owner, ROOT,
    RequestFs, SetAttr, access,
};

const OWNER: Owner = Owner {
    uid: 1000,
    gid: 100,
};

fn attr(kind: Kind, perm: u16) -> Attr {
    Attr {
        ino: 5,
        kind,
        size: 0,
        perm,
        nlink: 1,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        atime: UNIX_EPOCH,
    }
}

/// The callers: the owner, one of its group by its group, one by a group it is in besides,
/// another, and root.
fn callers() -> Vec<(&'static str, Caller<'static>)> {
    vec![
        (
            "owner",
            Caller {
                uid: 1000,
                gid: 7,
                groups: &[],
            },
        ),
        (
            "group",
            Caller {
                uid: 1001,
                gid: 100,
                groups: &[],
            },
        ),
        (
            "groups",
            Caller {
                uid: 1002,
                gid: 7,
                groups: &[3, 100],
            },
        ),
        (
            "other",
            Caller {
                uid: 1003,
                gid: 7,
                groups: &[3],
            },
        ),
        (
            "root",
            Caller {
                uid: 0,
                gid: 0,
                groups: &[],
            },
        ),
    ]
}

/// What the kernel gives, written from its rules: the class of the caller picks three bits
/// of the mode, root passes but for executing a file that no one may execute, and each right
/// asks what the kernel's server asks of the inode for it.
fn expected(kind: Kind, perm: u16, who: &str) -> Access {
    let bits = match who {
        "owner" => perm >> 6,
        "group" | "groups" => perm >> 3,
        _ => perm,
    } & 0o7;
    let root = who == "root";
    let (r, w) = (root || bits & 4 != 0, root || bits & 2 != 0);
    let x = if root {
        kind == Kind::Dir || perm & 0o111 != 0
    } else {
        bits & 1 != 0
    };
    let mut out = Access::default();
    let mut grant = |right: Access, ok: bool| {
        if ok {
            out = out | right;
        }
    };
    match kind {
        Kind::Dir => {
            grant(Access::READ, r);
            grant(Access::LOOKUP, x);
            grant(Access::MODIFY, w && x);
            grant(Access::EXTEND, w && x);
            grant(Access::DELETE, w && x);
        }
        Kind::File | Kind::Symlink => {
            grant(Access::READ, r);
            grant(Access::MODIFY, w);
            grant(Access::EXTEND, w);
            grant(Access::EXECUTE, x);
        }
    }
    out
}

#[test]
fn access_gives_what_the_kernel_would_for_every_mode_and_class_of_caller() {
    for kind in [Kind::File, Kind::Dir, Kind::Symlink] {
        for perm in 0..=0o777_u16 {
            for (who, caller) in callers() {
                let got = access(&attr(kind, perm), OWNER, &caller, Access::ALL);
                assert_eq!(
                    got,
                    expected(kind, perm, who),
                    "{kind:?} {perm:o}, the {who}"
                );
                // Only what is asked is answered.
                for want in [
                    Access::READ,
                    Access::LOOKUP | Access::DELETE,
                    Access::EXECUTE,
                ] {
                    assert_eq!(
                        access(&attr(kind, perm), OWNER, &caller, want),
                        got & want,
                        "{kind:?} {perm:o}, the {who}, asked {want:?}"
                    );
                }
            }
        }
    }
    // A few by hand.
    let other = &callers()[3].1;
    let root = &callers()[4].1;
    let all = |kind, perm, caller| access(&attr(kind, perm), OWNER, caller, Access::ALL);
    assert_eq!(all(Kind::File, 0o644, other), Access::READ);
    assert_eq!(all(Kind::Dir, 0o755, other), Access::READ | Access::LOOKUP);
    assert_eq!(
        all(Kind::File, 0o644, root),
        Access::READ | Access::MODIFY | Access::EXTEND
    );
    assert_eq!(
        all(Kind::File, 0o100, root),
        Access::ALL & !Access::LOOKUP & !Access::DELETE
    );
    assert_eq!(all(Kind::Dir, 0o000, root), Access::ALL & !Access::EXECUTE);
    assert_eq!(
        all(Kind::Dir, 0o300, &callers()[0].1),
        Access::LOOKUP | Access::MODIFY | Access::EXTEND | Access::DELETE
    );
    assert_eq!(
        (Access::ALL.0, Access::READ.0, Access::EXECUTE.0),
        (0x3f, 1, 0x20)
    );
    // Rights joined keep each once.
    assert_eq!(Access::READ | Access::READ, Access::READ);
    assert_eq!(Access::ALL | Access::LOOKUP, Access::ALL);
}

/// For the owner's class, what the kernel of this machine gives the user running the test,
/// on files and directories of its own.
#[cfg(unix)]
#[test]
#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "what is asked is the kernel of this machine itself, through its files"
)]
fn access_for_the_owner_is_what_this_kernel_gives() {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use urd_env::RealEnv;

    let env = RealEnv::new();
    let dir = support::scratch_dir(&env, "access-kernel");
    let uid = fs::metadata(&dir).unwrap().uid();
    if uid == 0 {
        // Root passes the kernel's checks.
        support::remove_tree(&env, &dir);
        return;
    }
    let me = Caller {
        uid,
        gid: fs::metadata(&dir).unwrap().gid(),
        groups: &[],
    };
    let owner = Owner { uid, gid: me.gid };
    for perm in [
        0o000_u16, 0o100, 0o200, 0o300, 0o400, 0o500, 0o600, 0o700, 0o077, 0o755,
    ] {
        let what = format!("{perm:o}");
        // A file.
        let file = dir.join(format!("file-{perm:o}"));
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(u32::from(perm))).unwrap();
        let got = access(&attr(Kind::File, perm), owner, &me, Access::ALL);
        let read = fs::File::open(&file).is_ok();
        let write = fs::OpenOptions::new().write(true).open(&file).is_ok();
        assert_eq!(got.contains(Access::READ), read, "file {what}: read");
        assert_eq!(got.contains(Access::MODIFY), write, "file {what}: write");
        assert_eq!(got.contains(Access::EXTEND), write, "file {what}: write");
        assert_eq!(
            got.contains(Access::EXECUTE),
            perm & 0o100 != 0,
            "file {what}: execute"
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        // A directory, with an entry.
        let sub = dir.join(format!("dir-{perm:o}"));
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("in"), b"x").unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(u32::from(perm))).unwrap();
        let got = access(&attr(Kind::Dir, perm), owner, &me, Access::ALL);
        let list = fs::read_dir(&sub).is_ok();
        let look = fs::metadata(sub.join("in")).is_ok();
        let make = fs::write(sub.join("new"), b"x").is_ok();
        let remove = make && fs::remove_file(sub.join("new")).is_ok();
        assert_eq!(got.contains(Access::READ), list, "dir {what}: list");
        assert_eq!(got.contains(Access::LOOKUP), look, "dir {what}: look up");
        assert_eq!(got.contains(Access::EXTEND), make, "dir {what}: make");
        assert_eq!(got.contains(Access::MODIFY), make, "dir {what}: make");
        assert_eq!(got.contains(Access::DELETE), remove, "dir {what}: remove");
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    }
    support::remove_tree(&env, &dir);
}

#[test]
fn vfs_access_answers_with_the_attributes_and_estale_for_a_removed_inode() {
    let source = MemSource::new();
    let (base, _) = build_base(
        &source,
        &[
            (
                "file".to_owned(),
                BaseItem::File {
                    exec: true,
                    data: b"x".to_vec(),
                },
            ),
            (
                "dir/in".to_owned(),
                BaseItem::File {
                    exec: false,
                    data: b"y".to_vec(),
                },
            ),
        ],
    );
    let options = Options {
        lookups: Lookups::Uncounted,
        ..Options::default()
    };
    let place = Place::new("access-vfs", source, base, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        let me = Caller {
            uid: 1000,
            gid: 100,
            groups: &[],
        };
        let other = Caller {
            uid: 1003,
            gid: 7,
            groups: &[],
        };
        let file = vfs.lookup(ROOT, b"file").await.unwrap().attr.ino;
        let (attr, got) = vfs.access(file, OWNER, &me, Access::ALL).await.unwrap();
        assert_eq!(attr, vfs.getattr(file).await.unwrap());
        assert_eq!(got, access(&attr, OWNER, &me, Access::ALL));
        assert!(got.contains(Access::READ | Access::MODIFY | Access::EXECUTE));
        // A change of mode shows.
        vfs.setattr(
            file,
            None,
            SetAttr {
                perm: Some(0o604),
                ..SetAttr::default()
            },
        )
        .await
        .unwrap();
        let (_, got) = vfs.access(file, OWNER, &other, Access::ALL).await.unwrap();
        assert_eq!(got, Access::READ);
        let (_, got) = vfs.access(file, OWNER, &me, Access::EXECUTE).await.unwrap();
        assert_eq!(got, Access::default());
        let dir = vfs.lookup(ROOT, b"dir").await.unwrap().attr.ino;
        let (attr, got) = vfs.access(dir, OWNER, &me, Access::ALL).await.unwrap();
        assert_eq!(attr.kind, Kind::Dir);
        assert_eq!(got, Access::ALL & !Access::EXECUTE);
        // A file made, then removed.
        let (entry, opened) = vfs
            .create(dir, b"new", 0o600, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        let (_, got) = vfs
            .access(entry.attr.ino, OWNER, &other, Access::ALL)
            .await
            .unwrap();
        assert_eq!(got, Access::default());
        vfs.unlink(dir, b"new").await.unwrap();
        assert_eq!(
            vfs.access(entry.attr.ino, OWNER, &me, Access::ALL).await,
            Err(Errno::Stale)
        );
    });
    place.remove();
}
