//! Each procedure of NFS and MOUNT version 3 answered over a connection of the loopback, as
//! RFC 1813 says, for a workspace on the real disk; and the calls refused.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which panic on a failure"
)]

use crate::support;

use support::client::{Client, Denied, How, Set};
use support::{Place, SALT, USER, dir, exec, file, link, runtime};
use urd_env::RealEnv;
use urd_nfs::Options;
use urd_nfs::proto::{MOUNT_PROGRAM, NFS_PROGRAM, Status, fsf, ftype, mount_procs, procs};
use urd_nfs::xdr::{Dec, Enc};
use urd_vfs::ROOT;

const VERIFIER: u64 = 0x0123_4567_89ab_cdef;

fn code(status: Status) -> u32 {
    status.code()
}

fn base() -> Vec<(String, support::BaseItem)> {
    vec![
        file("a.txt", b"hello"),
        exec("run.sh", b"#!/bin/sh\n"),
        link("ln", "a.txt"),
        file("d/x", b"x"),
        dir("empty"),
    ]
}

type TestClient = Client<urd_env::StreamOf<RealEnv>>;

#[test]
fn mount_gives_the_handle_of_the_top_and_its_other_procedures_answer() {
    let place = Place::new("mount", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        assert_eq!(top, running.server.root_handle().to_vec());
        assert_eq!(top.len(), 16, "the salt, then the inode");
        assert_eq!(top[..8], SALT.to_be_bytes());
        assert_eq!(top[8..], ROOT.to_be_bytes());

        // NULL of both programs, without credentials.
        client.auth = None;
        assert_eq!(client.null().await.unwrap(), Ok(Vec::new()));
        assert_eq!(
            client
                .call(MOUNT_PROGRAM, mount_procs::NULL, &[])
                .await
                .unwrap(),
            Ok(Vec::new())
        );
        client.auth = Some(urd_nfs::rpc::AuthSys::new(USER.uid, USER.gid, &[]));

        // EXPORT lists `/`, DUMP nobody, UMNT and UMNTALL answer nothing.
        let export = client
            .call(MOUNT_PROGRAM, mount_procs::EXPORT, &[])
            .await
            .unwrap()
            .unwrap();
        let mut dec = Dec::new(&export);
        assert!(dec.bool().unwrap());
        assert_eq!(dec.opaque(1024).unwrap(), b"/");
        assert!(!dec.bool().unwrap(), "no groups");
        assert!(!dec.bool().unwrap(), "one export");
        let dump = client
            .call(MOUNT_PROGRAM, mount_procs::DUMP, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dump, 0u32.to_be_bytes());
        let mut path = Enc::new();
        path.opaque(b"/");
        let umnt = client
            .call(MOUNT_PROGRAM, mount_procs::UMNT, path.as_bytes())
            .await
            .unwrap();
        assert_eq!(umnt, Ok(Vec::new()));
        running.stop().await;
    });
    place.remove();
}

#[test]
fn getattr_lookup_read_and_readlink_give_the_base() {
    let place = Place::new("read", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();

        let (status, attr) = client.getattr(&top).await.unwrap();
        assert_eq!(status, 0);
        let attr = attr.unwrap();
        assert_eq!(attr.kind, ftype::DIR);
        assert_eq!((attr.uid, attr.gid), (USER.uid, USER.gid));
        assert_eq!(attr.fileid, ROOT);
        assert_eq!(attr.fsid, SALT);

        let (status, found, at) = client.lookup_full(&top, b"a.txt").await.unwrap();
        assert_eq!(status, 0);
        let (fh, attr) = found.unwrap();
        let attr = attr.unwrap();
        assert_eq!((attr.kind, attr.mode, attr.size), (ftype::REG, 0o644, 5));
        assert_eq!(at.map(|at| at.fileid), Some(ROOT));
        assert_eq!(fh[..8], SALT.to_be_bytes());
        assert_eq!(fh[8..], attr.fileid.to_be_bytes());

        assert_eq!(
            client.read(&fh, 0, 4096).await.unwrap(),
            (0, b"hello".to_vec(), true)
        );
        assert_eq!(
            client.read(&fh, 1, 2).await.unwrap(),
            (0, b"el".to_vec(), false)
        );
        assert_eq!(
            client.read(&fh, 9, 10).await.unwrap(),
            (0, Vec::new(), true),
            "past the end"
        );

        let run = client.find(&top, "run.sh").await;
        let (_, attr) = client.getattr(&run).await.unwrap();
        assert_eq!(attr.unwrap().mode, 0o755);

        let ln = client.find(&top, "ln").await;
        let (_, attr) = client.getattr(&ln).await.unwrap();
        assert_eq!(attr.unwrap().kind, ftype::LNK);
        assert_eq!(client.readlink(&ln).await.unwrap(), (0, b"a.txt".to_vec()));
        assert_eq!(client.readlink(&fh).await.unwrap().0, code(Status::Inval));

        let (status, found, at) = client.lookup_full(&top, b"missing").await.unwrap();
        assert_eq!((status, found), (code(Status::NoEnt), None));
        assert!(at.is_some(), "the directory's attributes");
        assert_eq!(
            client.lookup(&fh, b"x").await.unwrap().0,
            code(Status::NotDir)
        );
        let (status, d) = client.walk(&top, "d/x").await.unwrap();
        assert_eq!(status, 0);
        assert_eq!(client.read_all(&d.unwrap(), 1).await.unwrap(), b"x");

        let d = client.find(&top, "d").await;
        assert_eq!(client.read(&d, 0, 10).await.unwrap().0, code(Status::IsDir));
        running.stop().await;
    });
    place.remove();
}

#[test]
fn writes_commits_and_changes_of_attributes_answer_with_their_attributes() {
    let place = Place::new("write", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();

        let (status, fh, attr) = client
            .create(
                &top,
                b"new",
                How::Unchecked {
                    mode: 0o600,
                    truncate: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(status, 0);
        let fh = fh.unwrap();
        let attr = attr.unwrap();
        assert_eq!((attr.kind, attr.mode, attr.size), (ftype::REG, 0o600, 0));

        // An unstable write carries the verifier of the server's start.
        assert_eq!(
            client.write(&fh, 0, b"abc", 0).await.unwrap(),
            (0, 3, 0, VERIFIER)
        );
        // A stable one is made durable before its answer.
        assert_eq!(
            client.write(&fh, 3, b"def", 2).await.unwrap(),
            (0, 3, 2, VERIFIER)
        );
        assert_eq!(
            client.write(&fh, 6, b"g", 1).await.unwrap().2,
            2,
            "data sync answered as file sync"
        );
        assert_eq!(client.read_all(&fh, 2).await.unwrap(), b"abcdefg");
        assert_eq!(client.commit(&fh).await.unwrap(), (0, VERIFIER));

        // SETATTR: size, mode, times; another owner refused; a guard that doesn't match.
        let (status, attr) = client
            .setattr(
                &fh,
                Set {
                    size: Some(2),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!((status, attr.unwrap().size), (0, 2));
        let (status, attr) = client
            .setattr(
                &fh,
                Set {
                    mode: Some(0o640),
                    mtime: Some((100_000, 500)),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        let attr = attr.unwrap();
        assert_eq!((status, attr.mode, attr.mtime), (0, 0o640, (100_000, 500)));
        let (status, _) = client
            .setattr(
                &fh,
                Set {
                    uid: Some(0),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, code(Status::Perm));
        let (status, _) = client
            .setattr(
                &fh,
                Set {
                    mode: Some(0o600),
                    guard: Some((1, 0)),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, code(Status::NotSync));
        let ctime = client.getattr(&fh).await.unwrap().1.unwrap().ctime;
        let (status, _) = client
            .setattr(
                &fh,
                Set {
                    mode: Some(0o600),
                    guard: Some(ctime),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, 0);
        running.stop().await;
    });
    place.remove();
}

#[test]
fn changes_of_names_answer_with_their_attributes() {
    let place = Place::new("names", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let (status, fh, _) = client
            .create(&top, b"new", How::Guarded { mode: 0o644 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let fh = fh.unwrap();
        assert_eq!(client.write(&fh, 0, b"ab", 0).await.unwrap().0, 0);

        // MKDIR, SYMLINK, RENAME, REMOVE, RMDIR.
        let (status, sub, attr) = client.mkdir(&top, b"sub", 0o750).await.unwrap();
        assert_eq!(status, 0);
        let sub = sub.unwrap();
        assert_eq!(
            attr.map(|attr| (attr.kind, attr.mode)),
            Some((ftype::DIR, 0o750))
        );
        assert_eq!(
            client.mkdir(&top, b"sub", 0o750).await.unwrap().0,
            code(Status::Exist)
        );
        let (status, s, _) = client.symlink(&top, b"s", b"new").await.unwrap();
        assert_eq!(status, 0);
        assert_eq!(
            client.readlink(&s.unwrap()).await.unwrap(),
            (0, b"new".to_vec())
        );
        assert_eq!(
            client.rename(&top, b"new", &sub, b"moved").await.unwrap(),
            0
        );
        assert_eq!(
            client.lookup(&top, b"new").await.unwrap().0,
            code(Status::NoEnt)
        );
        assert_eq!(
            client.find(&sub, "moved").await,
            fh,
            "the handle moves along"
        );
        assert_eq!(client.read_all(&fh, 1024).await.unwrap(), b"ab");
        assert_eq!(
            client.rmdir(&top, b"sub").await.unwrap(),
            code(Status::NotEmpty)
        );
        assert_eq!(client.remove(&sub, b"moved").await.unwrap(), 0);
        assert_eq!(client.remove(&top, b"s").await.unwrap(), 0);
        assert_eq!(client.rmdir(&top, b"sub").await.unwrap(), 0);
        assert_eq!(
            client.rmdir(&top, b"a.txt").await.unwrap(),
            code(Status::NotDir)
        );
        assert_eq!(
            client.remove(&top, b"missing").await.unwrap(),
            code(Status::NoEnt)
        );

        // A rename over a file replaces it.
        assert_eq!(client.rename(&top, b"ln", &top, b"a.txt").await.unwrap(), 0);
        let a = client.find(&top, "a.txt").await;
        assert_eq!(client.readlink(&a).await.unwrap(), (0, b"a.txt".to_vec()));
        running.stop().await;
    });
    place.remove();
}

#[test]
fn create_makes_a_file_as_asked_and_devices_and_hard_links_are_not_made() {
    let place = Place::new("create", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let a = client.find(&top, "a.txt").await;

        // CREATE guarded refuses a name taken; unchecked truncates; exclusive sent twice
        // with one verifier makes one file.
        assert_eq!(
            client
                .create(&top, b"run.sh", How::Guarded { mode: 0o644 })
                .await
                .unwrap()
                .0,
            code(Status::Exist)
        );
        let (status, _, attr) = client
            .create(
                &top,
                b"run.sh",
                How::Unchecked {
                    mode: 0o644,
                    truncate: true,
                },
            )
            .await
            .unwrap();
        assert_eq!((status, attr.map(|attr| attr.size)), (0, Some(0)));
        let (status, once, _) = client
            .create(&top, b"excl", How::Exclusive { verf: 77 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let (status, twice, _) = client
            .create(&top, b"excl", How::Exclusive { verf: 77 })
            .await
            .unwrap();
        assert_eq!((status, twice), (0, once));
        assert_eq!(
            client
                .create(&top, b"excl", How::Exclusive { verf: 78 })
                .await
                .unwrap()
                .0,
            code(Status::Exist)
        );

        // No devices, no hard links.
        assert_eq!(
            client.mknod(&top, b"fifo").await.unwrap(),
            code(Status::NotSupp)
        );
        let d = client.find(&top, "d").await;
        assert_eq!(
            client.link(&a, &d, b"hard").await.unwrap(),
            code(Status::NotSupp)
        );
        running.stop().await;
    });
    place.remove();
}

#[test]
fn access_answers_by_the_mode_and_the_caller() {
    const READ: u32 = 0x01;
    const LOOKUP: u32 = 0x02;
    const MODIFY: u32 = 0x04;
    const EXTEND: u32 = 0x08;
    const DELETE: u32 = 0x10;
    const EXECUTE: u32 = 0x20;
    const ALL: u32 = 0x3f;
    let place = Place::new("access", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let a = client.find(&top, "a.txt").await;
        let run = client.find(&top, "run.sh").await;
        assert_eq!(
            client.access(&a, ALL).await.unwrap(),
            (0, READ | MODIFY | EXTEND)
        );
        assert_eq!(
            client.access(&run, ALL).await.unwrap(),
            (0, READ | MODIFY | EXTEND | EXECUTE)
        );
        assert_eq!(
            client.access(&top, ALL).await.unwrap(),
            (0, READ | LOOKUP | MODIFY | EXTEND | DELETE)
        );
        assert_eq!(client.access(&a, READ).await.unwrap(), (0, READ));
        let (status, _) = client
            .setattr(
                &a,
                Set {
                    mode: Some(0o444),
                    ..Set::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(status, 0);
        assert_eq!(client.access(&a, ALL).await.unwrap(), (0, READ));

        // Root is the owner here.
        let mut root = running.client_as(0, 0).await;
        assert_eq!(root.access(&run, ALL).await.unwrap().0, 0);
        running.stop().await;
    });
    place.remove();
}

#[test]
fn fsstat_fsinfo_and_pathconf_describe_the_file_system() {
    let place = Place::new("fsinfo", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let (status, sizes, properties) = client.fsinfo(&top).await.unwrap();
        assert_eq!(status, 0);
        assert_eq!(sizes[0], 1 << 20, "rtmax");
        assert_eq!(sizes[3], 1 << 20, "wtmax");
        assert_eq!(properties & fsf::LINK, 0, "no hard links");
        assert_ne!(properties & fsf::SYMLINK, 0);
        assert_ne!(properties & fsf::CANSETTIME, 0);
        let (status, links, name, flags) = client.pathconf(&top).await.unwrap();
        assert_eq!((status, links, name), (0, 1, 255));
        assert_eq!(flags, [true, true, false, true]);
        let (status, totals) = client.fsstat(&top).await.unwrap();
        assert_eq!(status, 0);
        assert!(
            totals[0] >= totals[1] && totals[1] >= totals[2],
            "{totals:?}"
        );
        running.stop().await;
    });
    place.remove();
}

#[test]
fn a_handle_of_another_workspace_or_of_an_inode_gone_is_stale() {
    let place = Place::new("stale", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        let mut other = top.clone();
        other[0] ^= 1;
        assert_eq!(client.getattr(&other).await.unwrap().0, code(Status::Stale));
        assert_eq!(
            client.getattr(&top[..12]).await.unwrap().0,
            code(Status::BadHandle)
        );
        let mut unknown = top.clone();
        unknown[8..].copy_from_slice(&(1u64 << 40).to_be_bytes());
        assert_eq!(
            client.getattr(&unknown).await.unwrap().0,
            code(Status::Stale)
        );
        let a = client.find(&top, "a.txt").await;
        assert_eq!(client.remove(&top, b"a.txt").await.unwrap(), 0);
        assert_eq!(client.getattr(&a).await.unwrap().0, code(Status::Stale));
        assert_eq!(client.read(&a, 0, 1).await.unwrap().0, code(Status::Stale));
        let d = client.find(&top, "d").await;
        assert_eq!(client.remove(&d, b"x").await.unwrap(), 0);
        assert_eq!(client.rmdir(&top, b"d").await.unwrap(), 0);
        assert_eq!(
            client.lookup(&d, b"x").await.unwrap().0,
            code(Status::Stale)
        );
        running.stop().await;
    });
    place.remove();
}

#[test]
fn calls_of_another_user_are_refused_and_root_is_taken_as_the_owner() {
    let place = Place::new("auth", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut owner = running.client().await;
        let top = owner.mount().await.unwrap();

        let mut stranger = running.client_as(USER.uid + 1, USER.gid).await;
        let mut args = Enc::new();
        args.opaque(&top);
        assert_eq!(
            stranger
                .call(NFS_PROGRAM, procs::GETATTR, args.as_bytes())
                .await
                .unwrap(),
            Err(Denied::Auth(5)),
            "AUTH_TOOWEAK"
        );
        assert_eq!(stranger.null().await.unwrap(), Ok(Vec::new()), "a ping");
        stranger.auth = None;
        assert_eq!(
            stranger
                .call(NFS_PROGRAM, procs::GETATTR, args.as_bytes())
                .await
                .unwrap(),
            Err(Denied::Auth(5))
        );
        let mut path = Enc::new();
        path.opaque(b"/");
        assert_eq!(
            stranger
                .call(MOUNT_PROGRAM, mount_procs::MNT, path.as_bytes())
                .await
                .unwrap(),
            Err(Denied::Auth(5)),
            "no handle to a stranger"
        );

        let mut root = running.client_as(0, 0).await;
        let (status, _, attr) = root
            .create(&top, b"by-root", How::Guarded { mode: 0o644 })
            .await
            .unwrap();
        assert_eq!(status, 0);
        let attr = attr.unwrap();
        assert_eq!((attr.uid, attr.gid), (USER.uid, USER.gid));
        running.stop().await;
    });
    place.remove();
}

/// The reply of a raw call of `proc_` of version `vers` of `prog`.
async fn raw(client: &mut TestClient, prog: u32, vers: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
    let record = client.record(prog, vers, proc_, args);
    client.exchange(&record).await.unwrap()
}

#[test]
fn calls_of_other_programs_versions_or_procedures_and_bad_arguments_are_refused() {
    let place = Place::new("refused", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();

        let reply = raw(&mut client, 100_004, 3, 0, &[]).await;
        assert_eq!(client.answer(&reply).unwrap(), Err(Denied::Accept(1)));

        let reply = raw(&mut client, NFS_PROGRAM, 2, 0, &[]).await;
        assert_eq!(client.answer(&reply).unwrap(), Err(Denied::Accept(2)));
        // The versions it has: 3 to 3.
        assert_eq!(reply[reply.len() - 8..], [0, 0, 0, 3, 0, 0, 0, 3]);

        let reply = raw(&mut client, NFS_PROGRAM, 3, 22, &[]).await;
        assert_eq!(client.answer(&reply).unwrap(), Err(Denied::Accept(3)));

        let mut args = Enc::new();
        args.opaque(&top);
        let truncated = &args.as_bytes()[..args.len() - 4];
        assert_eq!(
            client
                .call(NFS_PROGRAM, procs::GETATTR, truncated)
                .await
                .unwrap(),
            Err(Denied::Accept(4)),
            "GARBAGE_ARGS"
        );
        let mut long = Enc::new();
        long.opaque(&[7; 65]);
        assert_eq!(
            client
                .call(NFS_PROGRAM, procs::GETATTR, long.as_bytes())
                .await
                .unwrap(),
            Err(Denied::Accept(4)),
            "a handle longer than NFS allows"
        );

        // RPC version 3.
        let mut record = client.record(NFS_PROGRAM, 3, 0, &[]);
        record[8..12].copy_from_slice(&3u32.to_be_bytes());
        let reply = client.exchange(&record).await.unwrap();
        assert_eq!(client.answer(&reply).unwrap(), Err(Denied::RpcMismatch));

        // The connection still serves.
        assert_eq!(client.getattr(&top).await.unwrap().0, 0);
        running.stop().await;
    });
    place.remove();
}

#[test]
fn urd_at_the_top_is_shown_read_only_and_hidden_folders_are_left_out() {
    let mut items = base();
    items.push(file("secret/inside", b"s"));
    let place = Place::new("shown", &items);
    runtime().block_on(async {
        let mut options = Options::new(USER);
        options.urd = Some(b"workspace = \"w\"\n".to_vec());
        options
            .hidden
            .entry(ROOT)
            .or_default()
            .insert(b"secret".to_vec());
        let running = place.start(VERIFIER, options).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();

        let urd = client.find(&top, ".urd").await;
        let (_, attr) = client.getattr(&urd).await.unwrap();
        assert_eq!(
            attr.map(|attr| (attr.kind, attr.mode)),
            Some((ftype::DIR, 0o555))
        );
        let mount = client.find(&urd, "mount").await;
        assert_eq!(
            client.read_all(&mount, 4096).await.unwrap(),
            b"workspace = \"w\"\n"
        );
        let (_, attr) = client.getattr(&mount).await.unwrap();
        assert_eq!(attr.map(|attr| attr.mode), Some(0o444));
        let (status, ..) = client.write(&mount, 0, b"x", 0).await.unwrap();
        assert_eq!(status, code(Status::Access));
        assert_eq!(
            client
                .create(&urd, b"more", How::Guarded { mode: 0o644 })
                .await
                .unwrap()
                .0,
            code(Status::Access)
        );
        assert_eq!(
            client
                .create(&top, b".urd", How::Guarded { mode: 0o644 })
                .await
                .unwrap()
                .0,
            code(Status::Exist)
        );
        assert_eq!(
            client.rmdir(&top, b".urd").await.unwrap(),
            code(Status::Perm)
        );
        assert_eq!(
            client
                .rename(&top, b".urd", &top, b"elsewhere")
                .await
                .unwrap(),
            code(Status::Perm)
        );
        let names: Vec<Vec<u8>> = client
            .list(&urd, true, 4096)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, [b".".to_vec(), b"..".to_vec(), b"mount".to_vec()]);

        // `secret` is not there, and can't be made.
        assert_eq!(
            client.lookup(&top, b"secret").await.unwrap().0,
            code(Status::NoEnt)
        );
        assert_eq!(
            client.mkdir(&top, b"secret", 0o755).await.unwrap().0,
            code(Status::Access)
        );
        let mut names: Vec<Vec<u8>> = client
            .list(&top, false, 4096)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        let want: Vec<&[u8]> = vec![
            b".", b"..", b".urd", b"a.txt", b"d", b"empty", b"ln", b"run.sh",
        ];
        assert_eq!(names, want);
        running.stop().await;
    });
    place.remove();
}

#[test]
fn calls_that_need_no_fetch_are_answered_where_they_are_read() {
    let place = Place::new("inline", &base());
    runtime().block_on(async {
        let running = place.start(VERIFIER, Options::new(USER)).await;
        let mut client = running.client().await;
        let top = client.mount().await.unwrap();
        for _ in 0..10 {
            assert_eq!(client.getattr(&top).await.unwrap().0, 0);
            assert_eq!(client.lookup(&top, b"a.txt").await.unwrap().0, 0);
        }
        let stats = running.server.stats();
        let inline = stats.inline.load(std::sync::atomic::Ordering::Relaxed);
        assert!(inline >= 20, "{inline} calls answered inline");
        assert_eq!(
            stats.procs[procs::GETATTR as usize].load(std::sync::atomic::Ordering::Relaxed),
            10
        );
        running.stop().await;
    });
    place.remove();
}
