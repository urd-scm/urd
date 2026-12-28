//! The adapter answering a kernel the test plays, without a mount: requests written as the
//! kernel writes them on a fake device, and the answers read back field by field. So the
//! offset each listing starts at, the room each answer has and the references the kernel
//! takes are the test's to choose.

use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use urd_env::RealEnv;
use urd_fuse::abi::{self, Wire as _, fattr, init_flags, opcode};
use urd_fuse::init::Config;
use urd_fuse::{Connection, Running, Session};
use urd_node::mount::{
    Adapter, Hidden, Invalidator, LOWEST_LINK_INO, Redirections, Stats, URD_DIR_INO, URD_FILE_INO,
};
use urd_types::path::RepoPath;
use urd_vfs::{MemSource, ROOT};

use crate::kernel::{Args, FakeKernel, request_from};
use crate::support::{BaseItem, MemVfs, Place, Scratch, build, kept, runtime};

/// How long the test waits for an answer: past it, the adapter gave none.
const PATIENCE: Duration = Duration::from_secs(10);

/// The `unique` of INIT.
const INIT_UNIQUE: u64 = 1;

/// `S_IFDIR`, `S_IFREG` and `S_IFLNK`, and the mask of the type bits.
const DIR: u32 = 0o040_000;
const FILE: u32 = 0o100_000;
const LINK: u32 = 0o120_000;
const TYPE: u32 = 0o170_000;

/// The errors the kernel is answered with, as their numbers.
const EPERM: i32 = -1;
const EEXIST: i32 = -17;
const ENOTDIR: i32 = -20;
const EACCES: i32 = -13;

/// The bytes of INIT from a kernel at `7.minor` that offers every flag it knows.
fn init_request(minor: u32) -> Vec<u8> {
    let flags: u64 = ((1 << 30) - 1) | init_flags::INIT_EXT;
    let mut args = Args::new();
    args.u32(7).u32(minor).u32(0x2_0000);
    #[allow(clippy::cast_possible_truncation, reason = "the low half")]
    args.u32(flags as u32);
    if minor >= 36 {
        args.u32((flags >> 32) as u32);
        for _ in 0..11 {
            args.u32(0);
        }
    }
    request_from(opcode::INIT, INIT_UNIQUE, 0, &args, &Args::new())
}

/// What the test serves: a base, the names left out at the top, and the redirected paths.
struct Setup {
    base: Vec<(String, BaseItem)>,
    urd: bool,
    hidden: Vec<&'static str>,
    links: Vec<&'static str>,
}

fn file(data: &str) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.as_bytes().to_vec(),
    }
}

impl Setup {
    /// A base with files of names short and long, a folder left out, an entry named as the
    /// mount's own folder, and one named as a link at the top; `out` and `zz` redirected at
    /// the top, `crates/a/target` below it.
    fn project() -> Self {
        let base = [
            ("a", file("a\n")),
            ("b-a-rather-long-name-for-a-file", file("b\n")),
            ("c", file("c\n")),
            ("crates/a/lib.rs", file("pub fn a() {}\n")),
            ("crates/a/longer-name-than-most.rs", file("x\n")),
            ("crates/a/z", file("z\n")),
            ("x/target", file("not the link\n")),
            ("secret/key", file("hidden\n")),
            (".urd/theirs", file("the base's\n")),
            ("zz", file("behind the link\n")),
        ];
        Self {
            base: base
                .into_iter()
                .map(|(path, item)| (path.to_owned(), item))
                .collect(),
            urd: true,
            hidden: vec!["secret"],
            links: vec!["out", "zz", "crates/a/target"],
        }
    }
}

/// An adapter served on a fake device, and the kernel's side of it.
struct Kernel {
    fake: FakeKernel,
    vfs: Arc<MemVfs>,
    stats: Arc<Stats>,
    connection: Connection,
    /// The folder of each redirected path, by path.
    folders: BTreeMap<String, PathBuf>,
    unique: u64,
    _running: Running,
    _rt: tokio::runtime::Runtime,
    _scratch: Scratch,
}

impl Kernel {
    /// Serves `setup` to a kernel at `7.minor`, past INIT.
    fn start(minor: u32, setup: Setup) -> Self {
        let scratch = Scratch::new("adapter");
        let rt = runtime();
        let source = MemSource::new();
        let base = build(&source, &kept(&setup.base));
        let place = Place::new(&scratch.path("ws"), source, base);
        let vfs = Arc::new(rt.block_on(place.open()));
        let mut hidden = Hidden::new();
        for name in setup.hidden {
            hidden
                .entry(ROOT)
                .or_default()
                .insert(name.as_bytes().to_vec());
        }
        let redirections = Arc::new(Redirections::new(
            &scratch.path("trash"),
            SystemTime::UNIX_EPOCH,
        ));
        let mut folders = BTreeMap::new();
        for path in setup.links {
            let folder = scratch.path(&format!("folders/{}", path.replace('/', "-")));
            fs::create_dir_all(&folder).unwrap();
            redirections.add(RepoPath::new(path).unwrap(), folder.clone());
            folders.insert(path.to_owned(), folder);
        }
        let urd = setup.urd.then(|| b"the mount's own file\n".to_vec());
        let adapter = Adapter::new(
            &RealEnv::new(),
            Arc::clone(&vfs),
            rt.handle().clone(),
            urd,
            hidden,
        )
        .with_redirections(redirections);
        let stats = adapter.stats();
        let (fake, fd) = FakeKernel::new();
        fake.send(&init_request(minor));
        let config = Config {
            threads: NonZeroUsize::new(1),
            ..Config::default()
        }
        .with(init_flags::DO_READDIRPLUS)
        .with(init_flags::READDIRPLUS_AUTO);
        let session = Session::new(fd, &config).unwrap();
        let (error, _) = fake.reply(INIT_UNIQUE);
        assert_eq!(error, 0);
        let connection = session.connection();
        let running = session.spawn(adapter).unwrap();
        Self {
            fake,
            vfs,
            stats,
            connection,
            folders,
            unique: INIT_UNIQUE,
            _running: running,
            _rt: rt,
            _scratch: scratch,
        }
    }

    /// Sends a request that is answered.
    fn send(&mut self, op: u32, node: u64, args: &Args) -> u64 {
        self.unique += 1;
        self.fake
            .send(&request_from(op, self.unique, node, args, &Args::new()));
        self.unique
    }

    /// Waits for a message, at most [`PATIENCE`].
    fn wait(&self, what: &str) {
        let start = Instant::now();
        while !self.fake.pending() {
            assert!(start.elapsed() < PATIENCE, "no answer to {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Makes a request, and gives the error and the body of its answer.
    fn call(&mut self, op: u32, node: u64, args: &Args) -> (i32, Vec<u8>) {
        let unique = self.send(op, node, args);
        self.wait(&format!("the request {op} on {node}"));
        self.fake.reply(unique)
    }

    /// Makes a request that is answered with nothing but success.
    fn ok(&mut self, op: u32, node: u64, args: &Args) {
        let (error, body) = self.call(op, node, args);
        assert_eq!((error, body.len()), (0, 0), "the request {op} on {node}");
    }

    /// Sends FORGET, which has no answer.
    fn forget(&mut self, node: u64, nlookup: u64) {
        let mut args = Args::new();
        args.bytes(&abi::ForgetIn { nlookup }.to_bytes());
        self.send(opcode::FORGET, node, &args);
    }

    /// Waits until the requests sent were taken: the worker answers in order, so once a
    /// STATFS sent after them is answered.
    fn settle(&mut self) {
        let (error, _) = self.call(opcode::STATFS, ROOT, &Args::new());
        assert_eq!(error, 0);
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<abi::EntryOut, i32> {
        let mut args = Args::new();
        args.name(name);
        match self.call(opcode::LOOKUP, parent, &args) {
            (0, body) => Ok(abi::EntryOut::get(&body)),
            (error, _) => Err(error),
        }
    }

    fn opendir(&mut self, ino: u64) -> Result<u64, i32> {
        let mut args = Args::new();
        args.bytes(&abi::OpenIn::default().to_bytes());
        match self.call(opcode::OPENDIR, ino, &args) {
            (0, body) => Ok(abi::OpenOut::get(&body).fh),
            (error, _) => Err(error),
        }
    }

    fn read_args(fh: u64, offset: u64, size: usize) -> Args {
        let mut args = Args::new();
        args.bytes(
            &abi::ReadIn {
                fh,
                offset,
                size: u32::try_from(size).unwrap(),
                ..abi::ReadIn::default()
            }
            .to_bytes(),
        );
        args
    }

    /// The entries of a READDIR of `ino` at `offset` in `size` bytes: each with its node,
    /// the offset after it, its type and its name.
    fn readdir(&mut self, ino: u64, fh: u64, offset: u64, size: usize) -> Vec<Plain> {
        let (error, body) = self.call(opcode::READDIR, ino, &Self::read_args(fh, offset, size));
        assert_eq!(error, 0, "READDIR of {ino} at {offset}");
        assert!(body.len() <= size, "an answer past the size asked");
        let mut entries = Vec::new();
        let mut at = 0;
        while at < body.len() {
            let dirent = abi::Dirent::get(&body[at..]);
            let len = dirent.namelen as usize;
            let name = &body[at + abi::Dirent::SIZE..at + abi::Dirent::SIZE + len];
            entries.push(Plain {
                ino: dirent.ino,
                off: dirent.off,
                typ: dirent.typ,
                name: String::from_utf8(name.to_vec()).unwrap(),
            });
            at += abi::dirent_size(len);
        }
        entries
    }

    /// The entries of a READDIRPLUS of `ino` at `offset` in `size` bytes.
    fn readdirplus(&mut self, ino: u64, fh: u64, offset: u64, size: usize) -> Vec<Plus> {
        let (error, body) = self.call(opcode::READDIRPLUS, ino, &Self::read_args(fh, offset, size));
        assert_eq!(error, 0, "READDIRPLUS of {ino} at {offset}");
        assert!(body.len() <= size, "an answer past the size asked");
        let mut entries = Vec::new();
        let mut at = 0;
        while at < body.len() {
            let plus = abi::Direntplus::get(&body[at..]);
            let len = plus.dirent.namelen as usize;
            let name = &body[at + abi::Direntplus::SIZE..at + abi::Direntplus::SIZE + len];
            entries.push(Plus {
                entry: plus.entry_out,
                off: plus.dirent.off,
                name: String::from_utf8(name.to_vec()).unwrap(),
            });
            at += abi::direntplus_size(len);
        }
        entries
    }

    /// The node of the folder at `path`, looked up from the top.
    fn folder(&mut self, path: &str) -> u64 {
        let mut ino = ROOT;
        for name in path.split('/') {
            ino = self.lookup(ino, name).unwrap().nodeid;
        }
        ino
    }

    fn mkdir(&mut self, parent: u64, name: &str) -> Result<abi::EntryOut, i32> {
        let mut args = Args::new();
        args.bytes(
            &abi::MkdirIn {
                mode: 0o755,
                umask: 0,
            }
            .to_bytes(),
        );
        args.name(name);
        match self.call(opcode::MKDIR, parent, &args) {
            (0, body) => Ok(abi::EntryOut::get(&body)),
            (error, _) => Err(error),
        }
    }

    fn mknod(&mut self, parent: u64, name: &str, mode: u32) -> Result<abi::EntryOut, i32> {
        let mut args = Args::new();
        args.bytes(
            &abi::MknodIn {
                mode,
                ..abi::MknodIn::default()
            }
            .to_bytes(),
        );
        args.name(name);
        match self.call(opcode::MKNOD, parent, &args) {
            (0, body) => Ok(abi::EntryOut::get(&body)),
            (error, _) => Err(error),
        }
    }

    fn unlink(&mut self, parent: u64, name: &str) -> i32 {
        let mut args = Args::new();
        args.name(name);
        self.call(opcode::UNLINK, parent, &args).0
    }

    fn rename(&mut self, parent: u64, name: &str, new_parent: u64, new_name: &str) -> i32 {
        let mut args = Args::new();
        args.bytes(
            &abi::Rename2In {
                newdir: new_parent,
                ..abi::Rename2In::default()
            }
            .to_bytes(),
        );
        args.name(name).name(new_name);
        self.call(opcode::RENAME2, parent, &args).0
    }

    fn setattr(&mut self, ino: u64, set: abi::SetattrIn) -> i32 {
        let mut args = Args::new();
        args.bytes(&set.to_bytes());
        self.call(opcode::SETATTR, ino, &args).0
    }

    /// The names and offsets of a listing of the folder `ino` whole, with attributes if
    /// `plus`; the kernel gives back at once each reference it takes.
    fn list(
        &mut self,
        ino: u64,
        fh: u64,
        offset: u64,
        size: usize,
        plus: bool,
    ) -> Vec<(String, u64)> {
        if plus {
            let answer = self.readdirplus(ino, fh, offset, size);
            for entry in &answer {
                let node = entry.entry.nodeid;
                if node != 0 && node < LOWEST_LINK_INO {
                    self.forget(node, 1);
                }
            }
            answer.into_iter().map(|e| (e.name, e.off)).collect()
        } else {
            let answer = self.readdir(ino, fh, offset, size);
            answer.into_iter().map(|e| (e.name, e.off)).collect()
        }
    }

    /// Lists the folder `ino` from the offset of each of its entries in answers of each of
    /// `sizes` bytes, with attributes if `plus`: checks that each answer holds the entries
    /// after the offset, as many as fit and no more, each with the offset of the next.
    fn answers(&mut self, ino: u64, expected: &[&str], sizes: &[usize], plus: bool) {
        let size_of = |name: &str| {
            if plus {
                abi::direntplus_size(name.len())
            } else {
                abi::dirent_size(name.len())
            }
        };
        let fh = self.opendir(ino).unwrap();
        let whole = self.list(ino, fh, 0, 1 << 16, plus);
        let names: Vec<&str> = whole.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, expected, "plus: {plus}");
        assert!(
            whole.windows(2).all(|pair| pair[0].1 < pair[1].1),
            "{whole:?}"
        );
        for at in 0..=whole.len() {
            let start = if at == 0 { 0 } else { whole[at - 1].1 };
            for &size in sizes {
                let mut used = 0;
                let want: Vec<(String, u64)> = whole[at..]
                    .iter()
                    .take_while(|(name, _)| {
                        used += size_of(name);
                        used <= size
                    })
                    .cloned()
                    .collect();
                let got = self.list(ino, fh, start, size, plus);
                assert_eq!(got, want, "from {start} in {size} bytes, plus: {plus}");
            }
        }
        self.ok(opcode::RELEASEDIR, ino, &release(fh));
    }
}

/// An entry of READDIR.
#[derive(Debug)]
struct Plain {
    ino: u64,
    off: u64,
    typ: u32,
    name: String,
}

/// An entry of READDIRPLUS.
#[derive(Debug)]
struct Plus {
    entry: abi::EntryOut,
    off: u64,
    name: String,
}

fn release(fh: u64) -> Args {
    let mut args = Args::new();
    args.bytes(
        &abi::ReleaseIn {
            fh,
            ..abi::ReleaseIn::default()
        }
        .to_bytes(),
    );
    args
}

/// What the top of [`Setup::project`] lists: `.` and `..`, `.urd`, the links in the order
/// of their names, then the core's entries but those left out or hidden by a link.
const TOP: [&str; 10] = [
    ".",
    "..",
    ".urd",
    "out",
    "zz",
    "a",
    "b-a-rather-long-name-for-a-file",
    "c",
    "crates",
    "x",
];

/// What `crates/a` lists: its link first.
const CRATES_A: [&str; 6] = [
    ".",
    "..",
    "target",
    "lib.rs",
    "longer-name-than-most.rs",
    "z",
];

#[test]
fn a_listing_goes_on_from_each_offset_the_kernel_gives_and_fills_each_answer() {
    let mut kernel = Kernel::start(46, Setup::project());
    let loaded = kernel.vfs.loaded_inodes();
    let fh = kernel.opendir(ROOT).unwrap();

    // The entries the mount adds first, each with the offset of the next; then the core's.
    let whole = kernel.readdir(ROOT, fh, 0, 4096);
    let names: Vec<&str> = whole.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, TOP);
    let offs: Vec<u64> = whole.iter().map(|e| e.off).collect();
    assert_eq!(offs[..5], [1, 2, 3, 4, 5]);
    let kinds: Vec<(u64, u32)> = whole.iter().map(|e| (e.ino, e.typ)).collect();
    assert_eq!(kinds[..3], [(ROOT, 4), (ROOT, 4), (URD_DIR_INO, 4)]);
    assert!(
        kinds[3..5]
            .iter()
            .all(|&(ino, typ)| ino >= LOWEST_LINK_INO && typ == 10)
    );
    assert!(
        kinds[5..]
            .iter()
            .all(|&(ino, _)| ino != 0 && ino < LOWEST_LINK_INO)
    );
    kernel.ok(opcode::RELEASEDIR, ROOT, &release(fh));

    // With attributes: `.` and `..` name no node, `.urd` and the links theirs.
    let fh = kernel.opendir(ROOT).unwrap();
    let answer = kernel.readdirplus(ROOT, fh, 0, 4096);
    let names: Vec<&str> = answer.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, TOP, "with attributes");
    for (n, entry) in answer.iter().enumerate() {
        assert_eq!(entry.off, offs[n]);
        let (node, mode) = (entry.entry.nodeid, entry.entry.attr.mode);
        match n {
            0 | 1 => {
                assert_eq!((node, entry.entry.attr.ino, mode & TYPE), (0, ROOT, DIR));
            }
            2 => assert_eq!((node, mode & TYPE), (URD_DIR_INO, DIR)),
            3 | 4 => {
                assert!(node >= LOWEST_LINK_INO, "{entry:?}");
                assert_eq!(mode & TYPE, LINK);
            }
            _ => {
                assert!(node != 0 && node < LOWEST_LINK_INO, "{entry:?}");
                kernel.forget(node, 1);
            }
        }
    }
    kernel.ok(opcode::RELEASEDIR, ROOT, &release(fh));

    // Whatever room each answer has, from each offset, it holds every entry that fits
    // and no more: at the top, and in a folder with a link below the top.
    let crates_a = kernel.folder("crates/a");
    let plain: Vec<usize> = (56..=400).step_by(8).chain([4096]).collect();
    let plus: Vec<usize> = (184..=1200).step_by(8).chain([4096]).collect();
    kernel.answers(ROOT, &TOP, &plain, false);
    kernel.answers(crates_a, &CRATES_A, &plain, false);
    kernel.answers(ROOT, &TOP, &plus, true);
    kernel.answers(crates_a, &CRATES_A, &plus, true);
    kernel.forget(crates_a, 1);
    let crates = kernel.lookup(ROOT, "crates").unwrap().nodeid;
    kernel.forget(crates, 2);
    kernel.settle();
    assert_eq!(
        kernel.vfs.loaded_inodes(),
        loaded,
        "each reference the kernel took is given back"
    );
}

#[test]
fn the_mount_s_own_folder_lists_its_file_from_each_offset() {
    let mut kernel = Kernel::start(46, Setup::project());
    let expected = [
        (URD_DIR_INO, ".", 4),
        (ROOT, "..", 4),
        (URD_FILE_INO, "mount", 8),
    ];
    let fh = kernel.opendir(URD_DIR_INO).unwrap();
    for start in 0..=expected.len() {
        let answer = kernel.readdir(URD_DIR_INO, fh, start as u64, 4096);
        let got: Vec<(u64, &str, u32, u64)> = answer
            .iter()
            .map(|e| (e.ino, e.name.as_str(), e.typ, e.off))
            .collect();
        let want: Vec<(u64, &str, u32, u64)> = expected[start..]
            .iter()
            .enumerate()
            .map(|(n, &(ino, name, typ))| (ino, name, typ, (start + n) as u64 + 1))
            .collect();
        assert_eq!(got, want, "from {start}");
        let plus = kernel.readdirplus(URD_DIR_INO, fh, start as u64, 4096);
        let got: Vec<(u64, &str, u64)> = plus
            .iter()
            .map(|e| (e.entry.attr.ino, e.name.as_str(), e.off))
            .collect();
        let want: Vec<(u64, &str, u64)> = expected[start..]
            .iter()
            .enumerate()
            .map(|(n, &(_, name, _))| {
                let ino = if name == "mount" {
                    URD_FILE_INO
                } else {
                    URD_DIR_INO
                };
                (ino, name, (start + n) as u64 + 1)
            })
            .collect();
        assert_eq!(got, want, "from {start}, with attributes");
    }
    // One entry at a time.
    let one = kernel.readdir(URD_DIR_INO, fh, 0, 32);
    assert_eq!(one.len(), 1);
    let one = kernel.readdirplus(URD_DIR_INO, fh, 1, 160);
    assert_eq!(one.len(), 1);
    kernel.ok(opcode::RELEASEDIR, URD_DIR_INO, &release(fh));

    // Its file, and itself by `.`; nothing else.
    assert_eq!(
        kernel.lookup(URD_DIR_INO, "mount").unwrap().nodeid,
        URD_FILE_INO
    );
    assert_eq!(kernel.lookup(URD_DIR_INO, ".").unwrap().nodeid, URD_DIR_INO);
    let absent = kernel.lookup(URD_DIR_INO, "other").unwrap();
    assert_eq!(absent.nodeid, 0, "{absent:?}");
    assert_eq!(kernel.lookup(URD_FILE_INO, "x"), Err(ENOTDIR));
    // It opens as a folder, its file as none, nor a link.
    assert_eq!(kernel.opendir(URD_DIR_INO), Ok(0));
    assert_eq!(kernel.opendir(URD_FILE_INO), Err(ENOTDIR));
    let link = kernel.lookup(ROOT, "out").unwrap().nodeid;
    assert_eq!(kernel.opendir(link), Err(ENOTDIR));
}

#[test]
fn each_reference_the_kernel_gives_back_is_given_to_the_core_and_one_it_never_took_too() {
    let mut kernel = Kernel::start(46, Setup::project());
    let loaded = kernel.vfs.loaded_inodes();
    let a = kernel.lookup(ROOT, "a").unwrap().nodeid;
    let again = kernel.lookup(ROOT, "a").unwrap().nodeid;
    assert_eq!(a, again);
    let c = kernel.lookup(ROOT, "c").unwrap().nodeid;
    assert_eq!(kernel.vfs.loaded_inodes(), loaded + 2);
    assert!(kernel.stats.inline.load(Ordering::Relaxed) >= 3);

    // FORGET of the nodes the mount adds is no one's.
    let link = kernel.lookup(ROOT, "out").unwrap().nodeid;
    kernel.forget(URD_DIR_INO, 1);
    kernel.forget(link, 1);
    kernel.forget(a, 1);
    kernel.settle();
    assert_eq!(
        kernel.vfs.loaded_inodes(),
        loaded + 2,
        "one of two given back"
    );
    kernel.forget(a, 1);
    kernel.settle();
    assert_eq!(kernel.vfs.loaded_inodes(), loaded + 1);

    // BATCH_FORGET.
    let b = kernel
        .lookup(ROOT, "b-a-rather-long-name-for-a-file")
        .unwrap()
        .nodeid;
    let mut args = Args::new();
    args.bytes(&abi::BatchForgetIn { count: 4, dummy: 0 }.to_bytes());
    for (node, nlookup) in [(c, 1), (URD_FILE_INO, 1), (link, 1), (b, 1)] {
        args.bytes(
            &abi::ForgetOne {
                nodeid: node,
                nlookup,
            }
            .to_bytes(),
        );
    }
    kernel.send(opcode::BATCH_FORGET, 0, &args);
    kernel.settle();
    assert_eq!(kernel.vfs.loaded_inodes(), loaded);

    // An answer the kernel did not take: its reference is given back at once.
    kernel.fake.stop_taking_replies();
    let mut args = Args::new();
    args.name("c");
    kernel.send(opcode::LOOKUP, ROOT, &args);
    let start = Instant::now();
    while kernel.stats.lost.load(Ordering::Relaxed) == 0 {
        assert!(start.elapsed() < PATIENCE, "the lost answer was not noted");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(kernel.vfs.loaded_inodes(), loaded);
}

#[test]
fn nothing_is_made_where_the_mount_shows_its_own_or_a_link_and_only_regular_files() {
    let mut kernel = Kernel::start(46, Setup::project());
    assert_eq!(kernel.mkdir(URD_DIR_INO, "x"), Err(EACCES));
    assert_eq!(kernel.mkdir(ROOT, ".urd"), Err(EEXIST));
    assert_eq!(kernel.mkdir(ROOT, "secret"), Err(EACCES));
    assert_eq!(kernel.mkdir(ROOT, "out"), Err(EEXIST), "a link at the top");
    let crates_a = kernel.folder("crates/a");
    assert_eq!(
        kernel.mkdir(crates_a, "target"),
        Err(EEXIST),
        "a link below"
    );
    let made = kernel.mkdir(crates_a, "new").unwrap();
    assert_eq!(made.attr.mode & TYPE, DIR);

    // MKNOD makes regular files alone, once.
    assert_eq!(kernel.mknod(ROOT, "fifo", 0o010_644), Err(EPERM));
    let made = kernel.mknod(ROOT, "made", FILE | 0o644).unwrap();
    assert_eq!(made.attr.mode, FILE | 0o644);
    assert_eq!(kernel.mknod(ROOT, "made", FILE | 0o644), Err(EEXIST));
    assert_eq!(kernel.mknod(crates_a, "target", FILE | 0o644), Err(EEXIST));

    // A link is neither moved away nor replaced.
    assert_eq!(kernel.rename(crates_a, "target", ROOT, "moved"), EPERM);
    assert_eq!(kernel.rename(ROOT, "a", crates_a, "target"), EPERM);
    assert_eq!(kernel.rename(ROOT, "a", ROOT, "moved"), 0);

    // The owner of every node is the daemon's user: no other may be given.
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let file = kernel.lookup(ROOT, "c").unwrap().nodeid;
    let set = |valid, uid, gid| abi::SetattrIn {
        valid,
        uid,
        gid,
        ..abi::SetattrIn::default()
    };
    assert_eq!(kernel.setattr(file, set(fattr::UID, uid + 1, 0)), EPERM);
    assert_eq!(kernel.setattr(file, set(fattr::GID, 0, gid + 1)), EPERM);
    assert_eq!(
        kernel.setattr(file, set(fattr::UID | fattr::GID, uid, gid)),
        0
    );
}

#[test]
fn a_link_removed_is_emptied_in_its_place_and_only_where_its_folder_is() {
    let mut kernel = Kernel::start(46, Setup::project());
    let marker = |kernel: &Kernel, path: &str| kernel.folders[path].join("built");
    for path in ["out", "crates/a/target"] {
        fs::write(marker(&kernel, path), b"output").unwrap();
    }

    // A file of the name of a link below the top, in another folder, is removed as any.
    let x = kernel.folder("x");
    assert_eq!(kernel.unlink(x, "target"), 0);
    assert_eq!(kernel.lookup(x, "target").unwrap().nodeid, 0, "gone");
    assert!(
        marker(&kernel, "crates/a/target").exists(),
        "the link's folder holds on"
    );

    // The link at the top: its folder emptied, and there.
    assert_eq!(kernel.unlink(ROOT, "out"), 0);
    assert!(kernel.folders["out"].is_dir());
    assert!(!marker(&kernel, "out").exists());
    // A link whose folder went behind the mount: made again.
    fs::remove_dir_all(&kernel.folders["zz"]).unwrap();
    assert_eq!(kernel.unlink(ROOT, "zz"), 0);
    assert!(kernel.folders["zz"].is_dir());
    let crates_a = kernel.folder("crates/a");
    assert_eq!(kernel.unlink(crates_a, "target"), 0);
    assert!(kernel.folders["crates/a/target"].is_dir());
    assert!(!marker(&kernel, "crates/a/target").exists());
}

#[test]
fn a_flush_a_release_of_a_folder_and_a_statfs_are_answered() {
    let mut kernel = Kernel::start(46, Setup::project());
    let file = kernel.lookup(ROOT, "a").unwrap().nodeid;
    let mut args = Args::new();
    args.bytes(&abi::OpenIn::default().to_bytes());
    let (error, body) = kernel.call(opcode::OPEN, file, &args);
    assert_eq!(error, 0);
    let fh = abi::OpenOut::get(&body).fh;
    let mut flush = Args::new();
    flush.bytes(
        &abi::FlushIn {
            fh,
            ..abi::FlushIn::default()
        }
        .to_bytes(),
    );
    kernel.ok(opcode::FLUSH, file, &flush);
    kernel.ok(opcode::RELEASE, file, &release(fh));
    let folder = kernel.folder("crates");
    let fh = kernel.opendir(folder).unwrap();
    kernel.ok(opcode::RELEASEDIR, folder, &release(fh));
    let (error, body) = kernel.call(opcode::STATFS, ROOT, &Args::new());
    assert_eq!(error, 0);
    let st = abi::StatfsOut::get(&body).st;
    assert!(st.namelen > 0 && st.bsize > 0, "{st:?}");
}

#[test]
fn the_kernel_s_epoch_is_raised_from_the_version_that_takes_it() {
    let kernel = Kernel::start(46, Setup::project());
    let stats = Arc::new(Stats::default());
    let invalidator = Invalidator::new(kernel.connection.clone(), Arc::clone(&stats));
    assert!(invalidator.inc_epoch().unwrap());
    kernel.wait("the notification");
    let message = kernel.fake.recv();
    let header = abi::OutHeader::get(&message);
    assert_eq!(
        (header.unique, header.error),
        (0, 8),
        "FUSE_NOTIFY_INC_EPOCH"
    );
    assert_eq!(stats.invalidations.load(Ordering::Relaxed), 1);
    // A kernel that takes nothing more: a failure.
    kernel.fake.stop_taking_replies();
    assert!(invalidator.inc_epoch().is_err());

    // Before 7.44, nothing is sent, and that is no failure.
    let old = Kernel::start(31, Setup::project());
    let stats = Arc::new(Stats::default());
    let invalidator = Invalidator::new(old.connection.clone(), Arc::clone(&stats));
    assert!(!invalidator.inc_epoch().unwrap());
    assert!(!old.fake.pending());
    assert_eq!(stats.invalidations.load(Ordering::Relaxed), 0);
}
