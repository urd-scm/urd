//! Every check of [`Helper`], against a fake system: a tree of paths with owners, types and
//! filesystems, a table of mounts, listening sockets, FUSE connections with backing files,
//! and a state file, all in memory. The fake records the calls that act, so that a test
//! can tell a refusal acted on nothing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::mountinfo::MountEntry;

const ME: Caller = Caller {
    uid: 1000,
    gid: 1000,
    pid: 42,
};
const YOU: Caller = Caller {
    uid: 1001,
    gid: 1001,
    pid: 43,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    Dir,
    File,
    Link,
    Fifo,
}

#[derive(Clone, Copy, Debug)]
struct Node {
    kind: NodeKind,
    uid: u32,
    mode: u32,
}

#[derive(Debug)]
enum FakeFd {
    /// The object at a path, on the mount that covers it when it is used.
    Path(Vec<u8>),
    /// The FUSE device of the mount with this id.
    Device(u64),
    /// The root of the mount with this id.
    Root(u64),
}

#[derive(Default)]
struct FakeState {
    nodes: BTreeMap<Vec<u8>, Node>,
    mounts: Vec<MountEntry>,
    /// The mounts taken out of the table, whose roots still name them.
    detached: Vec<MountEntry>,
    next_mnt: u64,
    next_minor: u32,
    listeners: BTreeMap<u16, Vec<Listener>>,
    /// Backing ids registered, by FUSE mount id.
    backing: BTreeMap<u64, BTreeSet<u32>>,
    next_backing: u32,
    no_passthrough: bool,
    /// How many times the mount table was read.
    mounts_read: usize,
    /// A mount made lands at this path instead (its folder was renamed meanwhile).
    moved: Option<Vec<u8>>,
    /// Mounting fails with this.
    mount_error: Option<Errno>,
    /// While an NFS mount is made, the listeners on this port become these (the caller's
    /// server stopped and another took its port, or another user's started beside it).
    listeners_during_mount: Option<(u16, Vec<Listener>)>,
    state_file: Option<Vec<u8>>,
    /// The calls that act: mounts, binds, detaches, registrations.
    calls: Vec<String>,
    /// The paths opened.
    opened: Vec<Vec<u8>>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<FakeState>>);

impl Fake {
    /// A system with `/` on ext4, a few folders and files of each user, the kernel's
    /// filesystems, an NFS mount and a FUSE mount the helper didn't make.
    fn new() -> Fake {
        let mut s = FakeState {
            next_mnt: 100,
            next_minor: 100,
            next_backing: 1,
            ..FakeState::default()
        };
        s.mounts.push(entry(1, 0, (259, 3), b"/", "ext4", "rw"));
        s.mounts
            .push(entry(2, 1, (0, 21), b"/proc", "proc", "rw,nosuid,nodev"));
        s.mounts
            .push(entry(3, 1, (0, 22), b"/dev/shm", "tmpfs", "rw"));
        s.mounts.push(entry(4, 1, (0, 23), b"/net", "nfs", "rw"));
        s.mounts
            .push(entry(5, 1, (0, 24), b"/home/me/sshfs", "fuse.sshfs", "rw"));
        s.mounts
            .push(entry(6, 1, (0, 25), b"/home/me/other", "ext4", "rw"));
        let dirs: &[(&str, u32)] = &[
            ("/home", 0),
            ("/home/me", 1000),
            ("/home/me/wc", 1000),
            ("/home/me/wc2", 1000),
            ("/home/me/full", 1000),
            ("/home/me/src", 1000),
            ("/home/me/sshfs", 1000),
            ("/home/me/other", 1000),
            ("/home/you", 1001),
            ("/home/you/wc", 1001),
            ("/home/you/src", 1001),
            ("/tmp", 0),
            ("/etc", 0),
            ("/etc/mine", 1000),
            ("/proc", 0),
            ("/proc/42", 1000),
            ("/dev", 0),
            ("/dev/shm", 0),
            ("/dev/shm/mine", 1000),
            ("/run", 0),
            ("/run/user", 0),
            ("/run/user/1000", 1000),
            ("/var", 0),
            ("/var/lib", 0),
            ("/var/lib/mine", 1000),
            ("/var/home", 0),
            ("/var/home/me", 1000),
            ("/net", 0),
            ("/net/x", 1000),
        ];
        for (path, uid) in dirs {
            s.nodes
                .insert(path.as_bytes().to_vec(), node(NodeKind::Dir, *uid, 0o755));
        }
        let others: &[(&str, NodeKind, u32, u32)] = &[
            ("/home/me/full/f", NodeKind::File, 1000, 0o644),
            ("/home/me/file", NodeKind::File, 1000, 0o644),
            ("/home/me/setuid", NodeKind::File, 1000, 0o4755),
            ("/home/me/setgid", NodeKind::File, 1000, 0o2755),
            ("/home/me/fifo", NodeKind::Fifo, 1000, 0o644),
            ("/home/me/link", NodeKind::Link, 1000, 0o777),
            ("/home/me/sshfs/f", NodeKind::File, 1000, 0o644),
            ("/home/you/file", NodeKind::File, 1001, 0o644),
            ("/dev/shm/mine/f", NodeKind::File, 1000, 0o644),
            ("/net/x/f", NodeKind::File, 1000, 0o644),
            ("/etc/passwd", NodeKind::File, 0, 0o644),
        ];
        for (path, kind, uid, mode) in others {
            s.nodes
                .insert(path.as_bytes().to_vec(), node(*kind, *uid, *mode));
        }
        Fake(Arc::new(Mutex::new(s)))
    }

    fn s(&self) -> MutexGuard<'_, FakeState> {
        self.0.lock().unwrap()
    }

    fn fd(path: &str) -> FakeFd {
        FakeFd::Path(path.as_bytes().to_vec())
    }

    fn calls(&self) -> Vec<String> {
        self.s().calls.clone()
    }

    fn mount_at(&self, path: &str) -> Option<MountEntry> {
        self.s()
            .mounts
            .iter()
            .rev()
            .find(|m| m.mount_point == path.as_bytes())
            .cloned()
    }

    fn listen(&self, port: u16, loopback: bool, uid: u32) {
        self.s()
            .listeners
            .entry(port)
            .or_default()
            .push(Listener { loopback, uid });
    }

    /// Unmounts behind the helper's back, as root would.
    fn unmount_behind(&self, mnt_id: u64) {
        self.s().remove_mount(mnt_id);
    }

    /// Mounts behind the helper's back, as another program would.
    fn mount_behind(&self, mnt_id: u64, dev: (u32, u32), path: &str, fstype: &str) {
        self.s()
            .mounts
            .push(entry(mnt_id, 1, dev, path.as_bytes(), fstype, "rw"));
    }
}

fn node(kind: NodeKind, uid: u32, mode: u32) -> Node {
    Node { kind, uid, mode }
}

fn entry(
    mnt_id: u64,
    parent: u64,
    dev: (u32, u32),
    mount_point: &[u8],
    fstype: &str,
    options: &str,
) -> MountEntry {
    MountEntry {
        mnt_id,
        parent,
        dev,
        root: b"/".to_vec(),
        mount_point: mount_point.to_vec(),
        options: options.to_owned(),
        fstype: fstype.to_owned(),
        source: b"x".to_vec(),
        super_options: b"rw".to_vec(),
    }
}

fn is_under(path: &[u8], prefix: &[u8]) -> bool {
    prefix == b"/"
        || path == prefix
        || (path.starts_with(prefix) && path.get(prefix.len()) == Some(&b'/'))
}

impl FakeState {
    /// The mount that covers `path`: the last made of those whose mount point is it or
    /// one of its folders.
    fn mount_of(&self, path: &[u8]) -> &MountEntry {
        self.mounts
            .iter()
            .filter(|m| is_under(path, &m.mount_point))
            .max_by_key(|m| (m.mount_point.len(), m.mnt_id))
            .unwrap()
    }

    /// Mounts at `at` (or where `moved` says), under the mount that covers it there.
    fn new_mount(
        &mut self,
        dev: Option<(u32, u32)>,
        at: &[u8],
        fstype: &str,
    ) -> Result<u64, Errno> {
        if let Some(e) = self.mount_error {
            return Err(e);
        }
        let id = self.next_mnt;
        self.next_mnt += 1;
        let dev = dev.unwrap_or_else(|| {
            self.next_minor += 1;
            (0, self.next_minor)
        });
        let at = self.moved.clone().unwrap_or_else(|| at.to_vec());
        let parent = self.mount_of(&at).mnt_id;
        self.mounts
            .push(entry(id, parent, dev, &at, fstype, "rw,nosuid,nodev"));
        Ok(id)
    }

    /// Takes the mount `id` and those inside it out of the table.
    fn remove_mount(&mut self, id: u64) {
        let mut gone = vec![id];
        let mut i = 0;
        while i < gone.len() {
            let parent = gone[i];
            gone.extend(
                self.mounts
                    .iter()
                    .filter(|m| m.parent == parent)
                    .map(|m| m.mnt_id),
            );
            i += 1;
        }
        let (out, kept) = std::mem::take(&mut self.mounts)
            .into_iter()
            .partition(|m| gone.contains(&m.mnt_id));
        self.mounts = kept;
        self.detached.extend::<Vec<MountEntry>>(out);
    }

    fn mount_id_of(&self, fd: &FakeFd) -> u64 {
        match fd {
            FakeFd::Path(p) => self.mount_of(p).mnt_id,
            FakeFd::Root(id) | FakeFd::Device(id) => *id,
        }
    }
}

impl System for Fake {
    type Fd = FakeFd;

    fn open_root(&self) -> Result<FakeFd, Errno> {
        self.s().opened.push(b"/".to_vec());
        Ok(FakeFd::Path(b"/".to_vec()))
    }

    fn open_child(&self, dir: &FakeFd, name: &[u8]) -> Result<FakeFd, Errno> {
        let mut s = self.s();
        let FakeFd::Path(p) = dir else {
            return Err(Errno::BADF);
        };
        assert!(!name.is_empty() && !name.contains(&b'/'), "one component");
        // The walk never looks a name up in a filesystem that isn't local.
        let fstype = s.mount_of(p).fstype.clone();
        assert!(
            LOCAL_FILESYSTEMS.contains(&fstype.as_str()),
            "a lookup in {fstype}: {}",
            String::from_utf8_lossy(p)
        );
        let mut child = if p == b"/" { Vec::new() } else { p.clone() };
        child.push(b'/');
        child.extend_from_slice(name);
        s.opened.push(child.clone());
        if s.mount_of(&child).mount_point == child {
            // A mount on it: the walk lands on the mount's root.
            return Ok(FakeFd::Path(child));
        }
        match s.nodes.get(&child) {
            None => Err(Errno::NOENT),
            Some(n) if n.kind == NodeKind::Link => Err(Errno::LOOP),
            Some(n) if n.kind != NodeKind::Dir => Err(Errno::NOTDIR),
            Some(_) => Ok(FakeFd::Path(child)),
        }
    }

    fn identify(&self, fd: &FakeFd) -> Result<Ident, Errno> {
        let s = self.s();
        match fd {
            FakeFd::Path(p) => {
                let m = s.mount_of(p);
                Ok(Ident {
                    mnt_id: m.mnt_id,
                    dev: m.dev,
                    mount_root: m.mount_point == *p,
                })
            }
            FakeFd::Root(id) => {
                // The root of a detached mount still names it.
                let m = s
                    .mounts
                    .iter()
                    .chain(&s.detached)
                    .find(|m| m.mnt_id == *id)
                    .ok_or(Errno::NOENT)?;
                Ok(Ident {
                    mnt_id: m.mnt_id,
                    dev: m.dev,
                    mount_root: true,
                })
            }
            FakeFd::Device(_) => Err(Errno::BADF),
        }
    }

    fn stat(&self, fd: &FakeFd) -> Result<Stat, Errno> {
        let s = self.s();
        let FakeFd::Path(p) = fd else {
            return Err(Errno::BADF);
        };
        if s.mount_of(p).fstype.starts_with("fuse") && !s.nodes.contains_key(p) {
            return Err(Errno::ACCES);
        }
        let n = s.nodes.get(p).ok_or(Errno::NOENT)?;
        Ok(Stat {
            kind: match n.kind {
                NodeKind::Dir => FileType::Dir,
                NodeKind::File => FileType::File,
                NodeKind::Link | NodeKind::Fifo => FileType::Other,
            },
            uid: n.uid,
            mode: n.mode,
        })
    }

    fn mounts(&self) -> Result<Vec<MountEntry>, Errno> {
        let mut s = self.s();
        s.mounts_read += 1;
        Ok(s.mounts.clone())
    }

    fn filesystem(&self, fd: &FakeFd) -> Result<Filesystem, Errno> {
        let s = self.s();
        let FakeFd::Path(p) = fd else {
            return Err(Errno::BADF);
        };
        let fstype = s.mount_of(p).fstype.clone();
        Ok(
            match LOCAL_FILESYSTEMS.iter().find(|local| **local == fstype) {
                Some(local) => Filesystem::Local(local),
                None => Filesystem::Other(fstype),
            },
        )
    }

    fn listeners(&self, port: u16) -> Result<Vec<Listener>, Errno> {
        Ok(self.s().listeners.get(&port).cloned().unwrap_or_default())
    }

    fn mount_fuse(
        &self,
        at: &FakeFd,
        uid: u32,
        gid: u32,
        allow_other: bool,
    ) -> Result<(FakeFd, FakeFd), Errno> {
        let mut s = self.s();
        let FakeFd::Path(p) = at else {
            return Err(Errno::BADF);
        };
        let id = s.new_mount(None, p, FUSE_TYPE)?;
        let other = if allow_other { " allow_other" } else { "" };
        s.calls.push(format!(
            "mount-fuse {} uid={uid} gid={gid}{other} id={id}",
            String::from_utf8_lossy(p)
        ));
        Ok((FakeFd::Device(id), FakeFd::Root(id)))
    }

    fn mount_nfs(&self, at: &FakeFd, port: u16) -> Result<FakeFd, Errno> {
        let mut s = self.s();
        let FakeFd::Path(p) = at else {
            return Err(Errno::BADF);
        };
        let id = s.new_mount(None, p, NFS_TYPE)?;
        if let Some((port, listeners)) = s.listeners_during_mount.take() {
            s.listeners.insert(port, listeners);
        }
        s.calls.push(format!(
            "mount-nfs {} port={port} id={id}",
            String::from_utf8_lossy(p)
        ));
        Ok(FakeFd::Root(id))
    }

    fn bind(&self, source: &FakeFd, target: &FakeFd) -> Result<FakeFd, Errno> {
        let mut s = self.s();
        let (FakeFd::Path(src), FakeFd::Path(tgt)) = (source, target) else {
            return Err(Errno::BADF);
        };
        let dev = s.mount_of(src).dev;
        let fstype = s.mount_of(src).fstype.clone();
        let id = s.new_mount(Some(dev), tgt, &fstype)?;
        s.calls.push(format!(
            "bind {} {} id={id}",
            String::from_utf8_lossy(src),
            String::from_utf8_lossy(tgt)
        ));
        Ok(FakeFd::Root(id))
    }

    fn detach(&self, root: &FakeFd) -> Result<(), Errno> {
        let mut s = self.s();
        let id = s.mount_id_of(root);
        s.remove_mount(id);
        s.calls.push(format!("detach id={id}"));
        Ok(())
    }

    fn backing_open(&self, device: &FakeFd, file: &FakeFd) -> Result<u32, Errno> {
        let mut s = self.s();
        let (FakeFd::Device(conn), FakeFd::Path(p)) = (device, file) else {
            return Err(Errno::BADF);
        };
        if s.no_passthrough {
            return Err(Errno::NOTTY);
        }
        let id = s.next_backing;
        s.next_backing += 1;
        s.backing.entry(*conn).or_default().insert(id);
        s.calls.push(format!(
            "backing-open conn={conn} {} id={id}",
            String::from_utf8_lossy(p)
        ));
        Ok(id)
    }

    fn backing_close(&self, device: &FakeFd, id: u32) -> Result<(), Errno> {
        let mut s = self.s();
        let FakeFd::Device(conn) = device else {
            return Err(Errno::BADF);
        };
        if !s.backing.entry(*conn).or_default().remove(&id) {
            return Err(Errno::NOENT);
        }
        s.calls.push(format!("backing-close conn={conn} id={id}"));
        Ok(())
    }

    fn load_state(&self) -> Result<Option<Vec<u8>>, Errno> {
        Ok(self.s().state_file.clone())
    }

    fn save_state(&self, bytes: &[u8]) -> Result<(), Errno> {
        self.s().state_file = Some(bytes.to_vec());
        Ok(())
    }
}

fn path(p: &str) -> CheckedPath {
    CheckedPath::new(p.as_bytes()).unwrap()
}

fn helper() -> (Fake, Helper<Fake>) {
    let fake = Fake::new();
    (fake.clone(), Helper::new(fake, Limits::default()))
}

fn refused<T: fmt::Debug>(result: Result<T, Answer>) -> Refusal {
    match result {
        Err(Answer::Refused(r, detail)) => {
            assert!(!detail.is_empty(), "a refusal says what it found");
            r
        }
        other => panic!("not a refusal: {other:?}"),
    }
}

/// Mounts FUSE at `at` for the connection's caller: the handle and the mount's id.
fn mount(h: &Helper<Fake>, conn: &mut Connection<FakeFd>, at: &str) -> (u32, u64) {
    let (handle, device) = h.mount_fuse(conn, &path(at), false).unwrap();
    let FakeFd::Device(id) = device else {
        panic!("{device:?}")
    };
    (handle, *id)
}

#[test]
fn root_is_refused() {
    let (_, h) = helper();
    let root = Caller {
        uid: 0,
        gid: 0,
        pid: 1,
    };
    assert_eq!(refused(h.connect(root)), Refusal::RootCaller);
    // Root's group alone is no reason.
    let user_in_root_group = Caller {
        uid: 1000,
        gid: 0,
        pid: 1,
    };
    assert!(h.connect(user_in_root_group).is_ok());
}

#[test]
fn mounts_fuse_for_the_caller_with_its_ids() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, id) = mount(&h, &mut conn, "/home/me/wc");
    assert_eq!(
        fake.calls(),
        vec![format!("mount-fuse /home/me/wc uid=1000 gid=1000 id={id}")]
    );
    let m = fake.mount_at("/home/me/wc").unwrap();
    assert_eq!(m.fstype, FUSE_TYPE);
    let records = h.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].uid, 1000);
    assert_eq!(records[0].kind, Kind::Fuse);
    assert_eq!(records[0].mnt_id, id);
    assert_eq!(records[0].dev, m.dev);
    assert_eq!(records[0].mount_point, b"/home/me/wc");
    // Remembered in the state file.
    let saved = fake.s().state_file.clone().unwrap();
    assert_eq!(state::decode(&saved).unwrap(), records);
    // A second mount, another handle.
    let (handle2, _) = mount(&h, &mut conn, "/home/me/wc2");
    assert_ne!(handle, handle2);
}

#[test]
fn a_mount_point_through_a_link_is_refused() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/link"), false)),
        Refusal::Link
    );
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/link/x"), false)),
        Refusal::Link
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn a_mount_point_that_is_not_a_folder_is_refused() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/file"), false)),
        Refusal::NotDirectory
    );
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/file/x"), false)),
        Refusal::NotDirectory
    );
    assert!(matches!(
        h.mount_fuse(&mut conn, &path("/home/me/missing"), false),
        Err(Answer::Failed(Errno::NOENT, _))
    ));
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn a_mount_point_of_another_user_is_refused() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    for other in ["/home/you/wc", "/tmp", "/home"] {
        assert_eq!(
            refused(h.mount_fuse(&mut conn, &path(other), false)),
            Refusal::NotOwner,
            "{other}"
        );
    }
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn a_mount_point_that_holds_files_is_taken() {
    // As `fusermount3` takes one: the files are the caller's own, hidden from itself (a
    // daemon keeps a marker there, which says the working copy is not mounted).
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (_, id) = mount(&h, &mut conn, "/home/me/full");
    assert_eq!(
        fake.calls(),
        vec![format!(
            "mount-fuse /home/me/full uid=1000 gid=1000 id={id}"
        )]
    );
}

#[test]
fn allow_root_is_refused_unless_the_administrator_allows_it() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/wc"), true)),
        Refusal::AllowRoot
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
    assert_eq!(h.records().len(), 0);

    let fake = Fake::new();
    let h =
        Helper::new(fake.clone(), Limits::default()).with_settings(Settings { allow_root: true });
    let mut conn = h.connect(ME).unwrap();
    let (_, device) = h.mount_fuse(&mut conn, &path("/home/me/wc"), true).unwrap();
    let FakeFd::Device(id) = device else {
        panic!("{device:?}")
    };
    let id = *id;
    // Without the flag, as before.
    let (_, id2) = mount(&h, &mut conn, "/home/me/wc2");
    assert_eq!(
        fake.calls(),
        vec![
            format!("mount-fuse /home/me/wc uid=1000 gid=1000 allow_other id={id}"),
            format!("mount-fuse /home/me/wc2 uid=1000 gid=1000 id={id2}"),
        ]
    );
}

#[test]
fn the_system_s_places_are_refused_before_anything_is_opened() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    for place in [
        "/etc/mine",
        "/proc/42",
        "/dev/shm/mine",
        "/run/user/1000",
        "/var/lib/mine",
        "/usr/x",
        "/sys/x",
        "/boot/x",
        "/nix/x",
    ] {
        assert_eq!(
            refused(h.mount_fuse(&mut conn, &path(place), false)),
            Refusal::Forbidden,
            "{place}"
        );
        assert_eq!(
            refused(h.mount_nfs(&conn, 20490, &path(place))),
            Refusal::Forbidden,
            "{place}"
        );
        assert_eq!(
            refused(h.bind(&conn, &path(place), &Fake::fd("/home/me/wc"))),
            Refusal::Forbidden,
            "{place}"
        );
    }
    assert!(fake.s().opened.is_empty(), "{:?}", fake.s().opened);
    assert_eq!(fake.calls(), Vec::<String>::new());
    // A name that only starts like one is not under it; a folder of /var that isn't the
    // system's is fine.
    assert!(!is_forbidden(&path("/etcetera")));
    assert!(!is_forbidden(&path("/var/home/me")));
    assert!(!is_forbidden(&path("/home/me/etc")));
    assert!(is_forbidden(&path("/etc")));
    for place in FORBIDDEN {
        assert!(is_forbidden(&path(place)), "{place}");
    }
}

#[test]
fn a_mount_point_on_a_filesystem_the_helper_does_not_act_on_is_refused() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    // On NFS (whose server might never answer).
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/net/x"), false)),
        Refusal::FileSystem
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn a_mount_point_with_a_mount_on_it_is_refused() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    // Another filesystem mounted there, owned by the caller.
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/other"), false)),
        Refusal::MountRoot
    );
    // The helper's own mount, made again at the same place.
    mount(&h, &mut conn, "/home/me/wc");
    let again = h.mount_fuse(&mut conn, &path("/home/me/wc"), false);
    assert!(matches!(
        refused(again),
        Refusal::MountRoot | Refusal::FileSystem
    ));
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn a_mount_that_lands_elsewhere_is_undone() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    // The folder was renamed between the check and the mount.
    fake.s().moved = Some(b"/home/me/elsewhere".to_vec());
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/wc"), false)),
        Refusal::Moved
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].starts_with("detach"), "{calls:?}");
    assert!(fake.mount_at("/home/me/elsewhere").is_none());
    assert_eq!(h.records(), Vec::<Record>::new());
    // The same for NFS.
    fake.listen(20490, true, 1000);
    assert_eq!(
        refused(h.mount_nfs(&conn, 20490, &path("/home/me/wc"))),
        Refusal::Moved
    );
    assert!(fake.mount_at("/home/me/elsewhere").is_none());
    assert_eq!(h.records(), Vec::<Record>::new());
}

#[test]
fn a_mount_the_system_refuses_is_a_failure_and_frees_its_place() {
    let (fake, h) = helper();
    let limits = Limits {
        mounts_per_user: 1,
        ..Limits::default()
    };
    let h2 = Helper::new(fake.clone(), limits);
    let mut conn = h2.connect(ME).unwrap();
    fake.s().mount_error = Some(Errno::PERM);
    assert!(matches!(
        h2.mount_fuse(&mut conn, &path("/home/me/wc"), false),
        Err(Answer::Failed(Errno::PERM, _))
    ));
    fake.s().mount_error = None;
    // The place reserved for the failed mount is free again.
    mount(&h2, &mut conn, "/home/me/wc");
    drop(h);
}

#[test]
fn mounts_per_user_are_limited() {
    let fake = Fake::new();
    for i in 0..4 {
        fake.s().nodes.insert(
            format!("/home/me/mount{i}").into_bytes(),
            node(NodeKind::Dir, 1000, 0o755),
        );
    }
    let limits = Limits {
        mounts_per_user: 3,
        ..Limits::default()
    };
    let h = Helper::new(fake.clone(), limits);
    let mut conn = h.connect(ME).unwrap();
    for i in 0..3 {
        mount(&h, &mut conn, &format!("/home/me/mount{i}"));
    }
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/mount3"), false)),
        Refusal::Limit
    );
    fake.listen(20490, true, 1000);
    assert_eq!(
        refused(h.mount_nfs(&conn, 20490, &path("/home/me/mount3"))),
        Refusal::Limit
    );
    // Another user has their own count.
    let mut yours = h.connect(YOU).unwrap();
    mount(&h, &mut yours, "/home/you/wc");
    // A mount gone frees a place: unmounted through the helper, or behind its back.
    h.unmount(&conn, &Fake::fd("/home/me/mount0")).unwrap();
    mount(&h, &mut conn, "/home/me/mount3");
    let first = fake.mount_at("/home/me/mount1").unwrap();
    fake.unmount_behind(first.mnt_id);
    mount(&h, &mut conn, "/home/me/mount1");
}

#[test]
fn handles_per_connection_are_limited() {
    let fake = Fake::new();
    let limits = Limits {
        handles_per_connection: 1,
        ..Limits::default()
    };
    let h = Helper::new(fake, limits);
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    assert_eq!(
        refused(h.mount_fuse(&mut conn, &path("/home/me/wc2"), false)),
        Refusal::Limit
    );
    // Another connection has its own.
    let mut other = h.connect(ME).unwrap();
    mount(&h, &mut other, "/home/me/wc2");
}

#[test]
fn unmounts_the_caller_s_mount_and_only_it() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (_, id) = mount(&h, &mut conn, "/home/me/wc");
    let yours = h.connect(YOU).unwrap();
    // Another user may not, by the mount point or by the mount's root.
    assert_eq!(
        refused(h.unmount(&yours, &Fake::fd("/home/me/wc"))),
        Refusal::NotYourMount
    );
    assert_eq!(
        refused(h.unmount(&yours, &FakeFd::Root(id))),
        Refusal::NotYourMount
    );
    assert!(fake.mount_at("/home/me/wc").is_some());
    // A folder inside the mount is not its root.
    assert_eq!(
        refused(h.unmount(&conn, &Fake::fd("/home/me/wc/x"))),
        Refusal::NotMountRoot
    );
    // The caller may.
    h.unmount(&conn, &Fake::fd("/home/me/wc")).unwrap();
    assert!(fake.mount_at("/home/me/wc").is_none());
    assert_eq!(h.records(), Vec::<Record>::new());
    assert_eq!(fake.calls().last().unwrap(), &format!("detach id={id}"));
    // Once gone, it is not the helper's any more.
    assert_eq!(
        refused(h.unmount(&conn, &FakeFd::Root(id))),
        Refusal::NotHelperMount
    );
}

#[test]
fn mounts_the_helper_did_not_make_are_not_unmounted() {
    let (fake, h) = helper();
    let conn = h.connect(ME).unwrap();
    for other in ["/home/me/sshfs", "/home/me/other", "/proc", "/net"] {
        assert_eq!(
            refused(h.unmount(&conn, &Fake::fd(other))),
            Refusal::NotHelperMount,
            "{other}"
        );
    }
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn a_mount_id_given_again_to_another_mount_is_not_the_helper_s() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (_, id) = mount(&h, &mut conn, "/home/me/wc");
    let m = fake.mount_at("/home/me/wc").unwrap();
    // Root unmounts it; the kernel gives its id and device to another user's mount.
    fake.unmount_behind(id);
    fake.mount_behind(id, m.dev, "/home/you/wc", FUSE_TYPE);
    let yours = h.connect(YOU).unwrap();
    assert_eq!(
        refused(h.unmount(&yours, &Fake::fd("/home/you/wc"))),
        Refusal::NotHelperMount
    );
    assert_eq!(
        refused(h.unmount(&conn, &Fake::fd("/home/you/wc"))),
        Refusal::NotHelperMount
    );
    assert!(fake.mount_at("/home/you/wc").is_some());
    assert_eq!(h.records(), Vec::<Record>::new());
}

#[test]
fn registers_backing_files_of_the_caller_on_its_own_mounts() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, id) = mount(&h, &mut conn, "/home/me/wc");
    let b = h
        .backing_open(&mut conn, handle, &Fake::fd("/home/me/file"))
        .unwrap();
    assert_eq!(conn.backing(), 1);
    assert!(fake.s().backing[&id].contains(&b));
    // Files on tmpfs are fine.
    h.backing_open(&mut conn, handle, &Fake::fd("/dev/shm/mine/f"))
        .unwrap();
    h.backing_close(&mut conn, handle, b).unwrap();
    assert_eq!(conn.backing(), 1);
    assert!(!fake.s().backing[&id].contains(&b));
    // Closed once only.
    assert_eq!(
        refused(h.backing_close(&mut conn, handle, b)),
        Refusal::UnknownBacking
    );
}

#[test]
fn a_backing_file_is_checked_without_reading_the_mount_table() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, _) = mount(&h, &mut conn, "/home/me/wc");
    let read = fake.s().mounts_read;
    // On a block device's filesystem: its superblock says.
    h.backing_open(&mut conn, handle, &Fake::fd("/home/me/file"))
        .unwrap();
    assert_eq!(
        fake.s().mounts_read,
        read,
        "one statfs, not the whole table"
    );
    // On an anonymous device, which a user's server may stand behind: the table says.
    assert_eq!(
        refused(h.backing_open(&mut conn, handle, &Fake::fd("/net/x/f"))),
        Refusal::FileSystem
    );
    h.backing_open(&mut conn, handle, &Fake::fd("/dev/shm/mine/f"))
        .unwrap();
    assert_eq!(fake.s().mounts_read, read + 2);
}

#[test]
fn backing_files_are_refused_unless_regular_owned_and_local() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, _) = mount(&h, &mut conn, "/home/me/wc");
    let cases = [
        ("/home/you/file", Refusal::NotOwner),
        ("/etc/passwd", Refusal::NotOwner),
        ("/home/me/wc2", Refusal::NotRegularFile),
        ("/home/me/fifo", Refusal::NotRegularFile),
        ("/home/me/setuid", Refusal::SetId),
        ("/home/me/setgid", Refusal::SetId),
        ("/net/x/f", Refusal::FileSystem),
        ("/home/me/sshfs/f", Refusal::FileSystem),
    ];
    for (file, why) in cases {
        assert_eq!(
            refused(h.backing_open(&mut conn, handle, &Fake::fd(file))),
            why,
            "{file}"
        );
    }
    assert_eq!(conn.backing(), 0);
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn backing_files_need_a_handle_of_this_connection() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, _) = mount(&h, &mut conn, "/home/me/wc");
    let file = Fake::fd("/home/me/file");
    assert_eq!(
        refused(h.backing_open(&mut conn, handle + 1, &file)),
        Refusal::UnknownHandle
    );
    // Another connection of the same user doesn't hold it.
    let mut other = h.connect(ME).unwrap();
    assert_eq!(
        refused(h.backing_open(&mut other, handle, &file)),
        Refusal::UnknownHandle
    );
    let b = h.backing_open(&mut conn, handle, &file).unwrap();
    assert_eq!(
        refused(h.backing_close(&mut other, handle, b)),
        Refusal::UnknownHandle
    );
    // An id of another mount of this connection.
    let (handle2, _) = mount(&h, &mut conn, "/home/me/wc2");
    assert_eq!(
        refused(h.backing_close(&mut conn, handle2, b)),
        Refusal::UnknownBacking
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.starts_with("backing-close"))
            .count(),
        0
    );
}

#[test]
fn backing_files_per_connection_are_limited() {
    let fake = Fake::new();
    let limits = Limits {
        backing_per_connection: 2,
        ..Limits::default()
    };
    let h = Helper::new(fake, limits);
    let mut conn = h.connect(ME).unwrap();
    let (handle, _) = mount(&h, &mut conn, "/home/me/wc");
    let file = Fake::fd("/home/me/file");
    let b = h.backing_open(&mut conn, handle, &file).unwrap();
    h.backing_open(&mut conn, handle, &file).unwrap();
    assert_eq!(
        refused(h.backing_open(&mut conn, handle, &file)),
        Refusal::Limit
    );
    h.backing_close(&mut conn, handle, b).unwrap();
    h.backing_open(&mut conn, handle, &file).unwrap();
}

#[test]
fn a_kernel_without_passthrough_is_unsupported() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, _) = mount(&h, &mut conn, "/home/me/wc");
    fake.s().no_passthrough = true;
    assert!(matches!(
        h.backing_open(&mut conn, handle, &Fake::fd("/home/me/file")),
        Err(Answer::Unsupported(_))
    ));
    assert_eq!(conn.backing(), 0);
}

#[test]
fn a_connection_that_ends_unregisters_its_backing_files() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (handle, id) = mount(&h, &mut conn, "/home/me/wc");
    let (handle2, id2) = mount(&h, &mut conn, "/home/me/wc2");
    let file = Fake::fd("/home/me/file");
    h.backing_open(&mut conn, handle, &file).unwrap();
    h.backing_open(&mut conn, handle, &file).unwrap();
    h.backing_open(&mut conn, handle2, &file).unwrap();
    h.disconnect(conn);
    assert!(fake.s().backing[&id].is_empty());
    assert!(fake.s().backing[&id2].is_empty());
    // The mounts stay, for an unmount from another connection.
    assert_eq!(h.records().len(), 2);
    let conn = h.connect(ME).unwrap();
    h.unmount(&conn, &Fake::fd("/home/me/wc")).unwrap();
}

#[test]
fn binds_a_folder_of_the_caller_into_its_mount() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    let (_, fuse) = mount(&h, &mut conn, "/home/me/wc");
    h.bind(
        &conn,
        &path("/home/me/src"),
        &Fake::fd("/home/me/wc/target"),
    )
    .unwrap();
    let b = fake.mount_at("/home/me/wc/target").unwrap();
    assert_eq!(b.parent, fuse);
    let records = h.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].kind, Kind::Bind);
    assert_eq!(records[1].parent, fuse);
    assert_eq!(records[1].mount_point, b"/home/me/wc/target");
    // It is unmounted as the helper's.
    h.unmount(&conn, &Fake::fd("/home/me/wc/target")).unwrap();
    assert!(fake.mount_at("/home/me/wc/target").is_none());
    assert_eq!(h.records().len(), 1);
}

#[test]
fn binds_go_with_their_mount() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    h.bind(&conn, &path("/home/me/src"), &Fake::fd("/home/me/wc/a"))
        .unwrap();
    h.bind(&conn, &path("/home/me/src"), &Fake::fd("/home/me/wc/b"))
        .unwrap();
    assert_eq!(h.records().len(), 3);
    h.unmount(&conn, &Fake::fd("/home/me/wc")).unwrap();
    assert_eq!(h.records(), Vec::<Record>::new());
    assert!(fake.mount_at("/home/me/wc/a").is_none());
}

#[test]
fn bind_sources_are_checked_as_mount_points_are() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    let target = Fake::fd("/home/me/wc/t");
    let cases = [
        ("/home/me/link", Refusal::Link),
        ("/home/me/file", Refusal::NotDirectory),
        ("/home/you/src", Refusal::NotOwner),
        ("/net/x", Refusal::FileSystem),
        ("/etc/mine", Refusal::Forbidden),
    ];
    for (source, why) in cases {
        assert_eq!(
            refused(h.bind(&conn, &path(source), &target)),
            why,
            "{source}"
        );
    }
    assert_eq!(fake.calls().len(), 1);
    // A source that isn't empty is fine.
    h.bind(&conn, &path("/home/me/full"), &target).unwrap();
}

#[test]
fn bind_targets_must_lie_inside_the_caller_s_mount() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    let mut yours = h.connect(YOU).unwrap();
    mount(&h, &mut yours, "/home/you/wc");
    let src = path("/home/me/src");
    assert_eq!(
        refused(h.bind(&conn, &src, &Fake::fd("/home/you/wc/t"))),
        Refusal::NotYourMount
    );
    for outside in ["/home/me/wc2", "/home/me/sshfs/t", "/home/me/other/t"] {
        assert_eq!(
            refused(h.bind(&conn, &src, &Fake::fd(outside))),
            Refusal::NotHelperMount,
            "{outside}"
        );
    }
    // Not over the mount's root itself.
    assert_eq!(
        refused(h.bind(&conn, &src, &Fake::fd("/home/me/wc"))),
        Refusal::MountRoot
    );
    // Not inside a bind (only directly inside a FUSE or NFS mount of the helper).
    h.bind(&conn, &src, &Fake::fd("/home/me/wc/t")).unwrap();
    assert_eq!(
        refused(h.bind(&conn, &src, &Fake::fd("/home/me/wc/t/deeper"))),
        Refusal::NotHelperMount
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.starts_with("bind"))
            .count(),
        1
    );
}

#[test]
fn a_bind_that_lands_elsewhere_is_undone() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    // The kernel put it under another mount (the target moved meanwhile).
    fake.s().moved = Some(b"/home/me/wc2".to_vec());
    assert_eq!(
        refused(h.bind(&conn, &path("/home/me/src"), &Fake::fd("/home/me/wc/t"))),
        Refusal::Moved
    );
    assert!(fake.mount_at("/home/me/wc2").is_none());
    assert_eq!(h.records().len(), 1);
}

#[test]
fn binds_per_user_are_limited() {
    let fake = Fake::new();
    let limits = Limits {
        binds_per_user: 2,
        ..Limits::default()
    };
    let h = Helper::new(fake, limits);
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    let src = path("/home/me/src");
    h.bind(&conn, &src, &Fake::fd("/home/me/wc/a")).unwrap();
    h.bind(&conn, &src, &Fake::fd("/home/me/wc/b")).unwrap();
    assert_eq!(
        refused(h.bind(&conn, &src, &Fake::fd("/home/me/wc/c"))),
        Refusal::Limit
    );
    h.unmount(&conn, &Fake::fd("/home/me/wc/a")).unwrap();
    h.bind(&conn, &src, &Fake::fd("/home/me/wc/c")).unwrap();
}

#[test]
fn mounts_the_caller_s_nfs_server_of_the_loopback() {
    let (fake, h) = helper();
    let conn = h.connect(ME).unwrap();
    fake.listen(20490, true, 1000);
    h.mount_nfs(&conn, 20490, &path("/home/me/wc")).unwrap();
    let m = fake.mount_at("/home/me/wc").unwrap();
    assert_eq!(m.fstype, NFS_TYPE);
    let records = h.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, Kind::Nfs);
    assert!(fake.calls()[0].starts_with("mount-nfs /home/me/wc port=20490"));
    // A bind inside it, and the unmount.
    h.bind(&conn, &path("/home/me/src"), &Fake::fd("/home/me/wc/t"))
        .unwrap();
    h.unmount(&conn, &Fake::fd("/home/me/wc")).unwrap();
    assert_eq!(h.records(), Vec::<Record>::new());
}

#[test]
fn nfs_ports_are_checked() {
    let (fake, h) = helper();
    let conn = h.connect(ME).unwrap();
    let at = path("/home/me/wc");
    // A privileged port, even one the caller would listen on.
    fake.listen(1023, true, 1000);
    assert_eq!(refused(h.mount_nfs(&conn, 1023, &at)), Refusal::Port);
    assert_eq!(refused(h.mount_nfs(&conn, 0, &at)), Refusal::Port);
    // The system's own NFS server, on its usual port.
    fake.listen(2049, true, 0);
    assert_eq!(refused(h.mount_nfs(&conn, 2049, &at)), Refusal::PortOwner);
    // Nothing listens.
    assert_eq!(refused(h.mount_nfs(&conn, 20490, &at)), Refusal::Port);
    // Another user's server.
    fake.listen(20491, true, 1001);
    assert_eq!(refused(h.mount_nfs(&conn, 20491, &at)), Refusal::PortOwner);
    // The caller's, beside another user's on the same port.
    fake.listen(20492, true, 1000);
    fake.listen(20492, false, 1001);
    assert_eq!(refused(h.mount_nfs(&conn, 20492, &at)), Refusal::PortOwner);
    // The caller's, but not on the loopback.
    fake.listen(20493, false, 1000);
    assert_eq!(refused(h.mount_nfs(&conn, 20493, &at)), Refusal::Port);
    assert_eq!(fake.calls(), Vec::<String>::new());
    // The mount point's checks are those of FUSE.
    fake.listen(20494, true, 1000);
    assert_eq!(
        refused(h.mount_nfs(&conn, 20494, &path("/home/me/link"))),
        Refusal::Link
    );
    assert_eq!(
        refused(h.mount_nfs(&conn, 20494, &path("/home/you/wc"))),
        Refusal::NotOwner
    );
    assert_eq!(
        refused(h.mount_nfs(&conn, 20494, &path("/home/me/other"))),
        Refusal::MountRoot
    );
    assert_eq!(
        refused(h.mount_nfs(&conn, 20494, &path("/net/x"))),
        Refusal::FileSystem
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn an_nfs_port_that_changes_hands_during_the_mount_is_undone() {
    let (fake, h) = helper();
    let conn = h.connect(ME).unwrap();
    let at = path("/home/me/wc");
    let undone = |fake: &Fake, refusal: Refusal, port: u16, during: Vec<Listener>| {
        fake.s().calls.clear();
        fake.s().listeners_during_mount = Some((port, during));
        assert_eq!(refused(h.mount_nfs(&conn, port, &at)), refusal);
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].starts_with("mount-nfs /home/me/wc"), "{calls:?}");
        assert!(calls[1].starts_with("detach"), "{calls:?}");
        assert!(fake.mount_at("/home/me/wc").is_none());
        assert_eq!(h.records(), Vec::<Record>::new());
    };
    // The caller's server stopped and another user's took its port.
    fake.listen(20490, true, 1000);
    let theirs = Listener {
        loopback: true,
        uid: 1001,
    };
    undone(&fake, Refusal::PortOwner, 20490, vec![theirs]);
    // Another user's server started beside the caller's, on another address.
    fake.listen(20491, true, 1000);
    let mine = Listener {
        loopback: true,
        uid: 1000,
    };
    let theirs_too = Listener {
        loopback: false,
        uid: 1001,
    };
    undone(&fake, Refusal::PortOwner, 20491, vec![mine, theirs_too]);
    // Nothing listens on the port any more.
    fake.listen(20492, true, 1000);
    undone(&fake, Refusal::Port, 20492, Vec::new());
    // A port that stays the caller's is mounted.
    fake.listen(20493, true, 1000);
    fake.s().calls.clear();
    fake.s().listeners_during_mount = Some((20493, vec![mine]));
    h.mount_nfs(&conn, 20493, &at).unwrap();
    assert_eq!(h.records().len(), 1);
    assert_eq!(fake.calls().len(), 1, "{:?}", fake.calls());
}

#[test]
fn a_restarted_helper_knows_its_mounts_again() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    mount(&h, &mut conn, "/home/me/wc2");
    h.bind(&conn, &path("/home/me/src"), &Fake::fd("/home/me/wc/t"))
        .unwrap();
    drop(conn);
    drop(h);
    // One goes away while the helper is down.
    let wc2 = fake.mount_at("/home/me/wc2").unwrap();
    fake.unmount_behind(wc2.mnt_id);
    let h = Helper::new(fake.clone(), Limits::default());
    let conn = h.connect(ME).unwrap();
    let yours = h.connect(YOU).unwrap();
    assert_eq!(
        refused(h.unmount(&yours, &Fake::fd("/home/me/wc"))),
        Refusal::NotYourMount
    );
    // Its folder is a plain folder again.
    assert_eq!(
        refused(h.unmount(&conn, &Fake::fd("/home/me/wc2"))),
        Refusal::NotMountRoot
    );
    h.unmount(&conn, &Fake::fd("/home/me/wc/t")).unwrap();
    h.unmount(&conn, &Fake::fd("/home/me/wc")).unwrap();
    assert_eq!(h.records(), Vec::<Record>::new());
    let saved = fake.s().state_file.clone().unwrap();
    assert_eq!(state::decode(&saved).unwrap(), Vec::<Record>::new());
}

#[test]
fn a_state_file_that_does_not_read_is_ignored() {
    let (fake, h) = helper();
    let mut conn = h.connect(ME).unwrap();
    mount(&h, &mut conn, "/home/me/wc");
    drop(conn);
    drop(h);
    fake.s()
        .state_file
        .as_mut()
        .unwrap()
        .extend_from_slice(b"garbage\n");
    let h = Helper::new(fake.clone(), Limits::default());
    assert_eq!(h.records(), Vec::<Record>::new());
    let conn = h.connect(ME).unwrap();
    // Rather than guess, the helper refuses to unmount what it can't vouch for.
    assert_eq!(
        refused(h.unmount(&conn, &Fake::fd("/home/me/wc"))),
        Refusal::NotHelperMount
    );
}
