//! The bases served: a generated tree and the one it moves to, a tree of the repository's own
//! history read through `git`, and small random trees for the model check.
//!
//! A base is named by a spec: `gen`, `gen-next`, `git:<rev>`, or `model:<seed>:<cases>`.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::Name;
use urd_types::tree::{Entry, Tree};
use urd_vfs::MemSource;

/// What a base holds at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A file, executable or not, and its bytes.
    File { exec: bool, data: Arc<[u8]> },
    /// A link and its target.
    Link(Vec<u8>),
    /// A directory.
    Dir,
}

/// A base: its items by path, `/` between names, with every directory above an item.
pub type Items = BTreeMap<String, Item>;

/// The folders of the generated tree: `TOP` folders of `MID` folders of `FILES` files.
pub const TOP: usize = 20;
pub const MID: usize = 100;
pub const FILES: usize = 10;
/// The large file of the generated tree, at its top.
pub const BIG: &str = "big.bin";
pub const BIG_LEN: usize = 256 << 20;

/// A generator of numbers from a seed: xorshift64*.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        self.fill(&mut buf);
        buf
    }
}

/// Text-like bytes of `len`, from `seed`.
fn text(seed: u64, len: usize) -> Arc<[u8]> {
    let mut rng = Rng::new(seed);
    let mut data: Vec<u8> = (0..len)
        .map(|_| b"abcdefghijklmnopqrstuvwxyz      "[rng.below(32) as usize])
        .collect();
    for at in (63..len).step_by(64) {
        data[at] = b'\n';
    }
    data.into()
}

fn file(path: &str, seed: u64, len: usize) -> (String, Item) {
    (
        path.to_owned(),
        Item::File {
            exec: false,
            data: text(seed, len),
        },
    )
}

/// The path of the generated tree's file `f` of folder `m` of folder `t`.
pub fn gen_path(t: usize, m: usize, f: usize) -> String {
    format!("top{t:02}/s{m:03}/f{f}.txt")
}

/// The generated tree: 20,000 small files in 2,000 folders (100–8,100 bytes), 20 links, and
/// one large file of 256 MiB.
pub fn generated(big: bool) -> Items {
    let mut items = Items::new();
    let mut rng = Rng::new(7);
    for t in 0..TOP {
        items.insert(format!("top{t:02}"), Item::Dir);
        for m in 0..MID {
            items.insert(format!("top{t:02}/s{m:03}"), Item::Dir);
            for f in 0..FILES {
                let len = 100 + rng.below(8000) as usize;
                let (path, item) = file(&gen_path(t, m, f), rng.next_u64(), len);
                items.insert(path, item);
            }
        }
    }
    for k in 0..20 {
        items.insert(
            format!("top00/s000/link{k}"),
            Item::Link(format!("f{}.txt", k % FILES).into_bytes()),
        );
    }
    if big {
        let mut data = vec![0; BIG_LEN];
        Rng::new(11).fill(&mut data);
        items.insert(
            BIG.to_owned(),
            Item::File {
                exec: false,
                data: data.into(),
            },
        );
    }
    items
}

/// The tree the generated tree moves to: 100 files rewritten with as many bytes, 50 grown,
/// 25 removed, 25 added, 10 made executable, 5 made folders, 5 links retargeted, 5 new
/// folders of 3 files, and 2 folders removed.
pub fn generated_next(mut items: Items) -> Items {
    let mut rng = Rng::new(99);
    let pick = |rng: &mut Rng| {
        let t = rng.below(TOP as u64 - 2) as usize;
        let m = rng.below(MID as u64) as usize;
        let f = rng.below(FILES as u64) as usize;
        gen_path(t, m, f)
    };
    let mut touched = std::collections::BTreeSet::new();
    let fresh = |rng: &mut Rng, touched: &mut std::collections::BTreeSet<String>| loop {
        let path = pick(rng);
        if touched.insert(path.clone()) {
            return path;
        }
    };
    for _ in 0..100 {
        let path = fresh(&mut rng, &mut touched);
        if let Some(Item::File { data, .. }) = items.get(&path) {
            let len = data.len();
            let item = file(&path, rng.next_u64(), len).1;
            items.insert(path, item);
        }
    }
    for _ in 0..50 {
        let path = fresh(&mut rng, &mut touched);
        if let Some(Item::File { data, .. }) = items.get(&path) {
            let len = data.len() + 1 + rng.below(4000) as usize;
            let item = file(&path, rng.next_u64(), len).1;
            items.insert(path, item);
        }
    }
    for _ in 0..25 {
        let path = fresh(&mut rng, &mut touched);
        items.remove(&path);
    }
    for k in 0..25 {
        let path = fresh(&mut rng, &mut touched);
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned();
        let (path, item) = file(&format!("{dir}/n{k}.txt"), rng.next_u64(), 500);
        items.insert(path, item);
    }
    for _ in 0..10 {
        let path = fresh(&mut rng, &mut touched);
        if let Some(Item::File { exec, .. }) = items.get_mut(&path) {
            *exec = true;
        }
    }
    for _ in 0..5 {
        let path = fresh(&mut rng, &mut touched);
        items.insert(path.clone(), Item::Dir);
        let (inner, item) = file(&format!("{path}/inner.txt"), rng.next_u64(), 300);
        items.insert(inner, item);
    }
    for k in 0..5 {
        items.insert(
            format!("top00/s000/link{k}"),
            Item::Link(format!("f{}.txt", (k + 5) % FILES).into_bytes()),
        );
    }
    for k in 0..5 {
        let dir = format!("top01/new{k}");
        items.insert(dir.clone(), Item::Dir);
        for f in 0..3 {
            let (path, item) = file(&format!("{dir}/g{f}.txt"), rng.next_u64(), 700);
            items.insert(path, item);
        }
    }
    for dir in ["top18/s099", "top19/s098"] {
        let below = format!("{dir}/");
        items.retain(|path, _| path != dir && !path.starts_with(&below));
    }
    items
}

/// The tree of the commit `rev` of the repository at `repo`, read through `git`: its files,
/// executables and links (submodules left out).
pub fn git(repo: &Path, rev: &str) -> io::Result<Items> {
    let listing = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-tree", "-r", "-z", "--full-tree", rev])
        .output()?;
    if !listing.status.success() {
        return Err(io::Error::other(format!(
            "git ls-tree {rev}: {}",
            String::from_utf8_lossy(&listing.stderr)
        )));
    }
    let mut wanted = Vec::new();
    for record in listing.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let Some((head, path)) = text.split_once('\t') else {
            continue;
        };
        let mut fields = head.split(' ');
        let (mode, kind, oid) = (fields.next(), fields.next(), fields.next());
        if kind != Some("blob") {
            continue;
        }
        wanted.push((
            mode.unwrap_or_default().to_owned(),
            oid.unwrap_or_default().to_owned(),
            path.to_owned(),
        ));
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    let oids: Vec<String> = wanted.iter().map(|(_, oid, _)| oid.clone()).collect();
    let feeder = std::thread::spawn(move || -> io::Result<()> {
        for oid in oids {
            writeln!(stdin, "{oid}")?;
        }
        Ok(())
    });
    let mut out = BufReader::new(child.stdout.take().expect("piped"));
    let mut items = Items::new();
    for (mode, _, path) in &wanted {
        let mut header = String::new();
        out.read_line(&mut header)?;
        let size: usize = header
            .split(' ')
            .nth(2)
            .and_then(|size| size.trim().parse().ok())
            .ok_or_else(|| io::Error::other(format!("git cat-file: {header}")))?;
        let mut data = vec![0; size + 1];
        out.read_exact(&mut data)?;
        data.truncate(size);
        let names: Vec<&str> = path.split('/').collect();
        for depth in 1..names.len() {
            items.insert(names[..depth].join("/"), Item::Dir);
        }
        let item = if mode == "120000" {
            Item::Link(data)
        } else {
            Item::File {
                exec: mode == "100755",
                data: data.into(),
            }
        };
        items.insert(path.clone(), item);
    }
    feeder
        .join()
        .map_err(|_| io::Error::other("the feeder of git panicked"))??;
    child.wait()?;
    Ok(items)
}

/// The names the model check's paths are made of.
pub const NAMES: [&str; 4] = ["a", "b", "c", "d"];

/// `cases` small random bases side by side, `case-NNN/` each, from `seed`: what the model
/// check runs on, one case per folder.
pub fn model(seed: u64, cases: usize) -> Items {
    let mut items = Items::new();
    for case in 0..cases {
        let top = format!("case-{case:03}");
        items.insert(top.clone(), Item::Dir);
        let mut rng = Rng::new(seed ^ (case as u64 + 1).wrapping_mul(0x1234_5678_9abc));
        let count = rng.below(20);
        let mut kept: BTreeMap<String, Item> = BTreeMap::new();
        'items: for _ in 0..count {
            let depth = 1 + rng.below(3) as usize;
            let names: Vec<&str> = (0..depth).map(|_| *rng.pick(&NAMES)).collect();
            let path = names.join("/");
            let item = match rng.below(7) {
                0 => Item::Link(rng.pick(&NAMES).as_bytes().to_vec()),
                1 => Item::Dir,
                _ => {
                    let len = if rng.below(5) == 0 {
                        65_000 + rng.below(5_000) as usize
                    } else {
                        rng.below(64) as usize
                    };
                    Item::File {
                        exec: rng.below(2) == 0,
                        data: rng.bytes(len).into(),
                    }
                }
            };
            for depth in 1..names.len() {
                match kept.get(&names[..depth].join("/")) {
                    Some(Item::Dir) | None => {}
                    Some(_) => continue 'items,
                }
            }
            if kept.contains_key(&path) {
                continue;
            }
            let below = format!("{path}/");
            if item != Item::Dir && kept.keys().any(|key| key.starts_with(&below)) {
                continue;
            }
            for depth in 1..names.len() {
                kept.insert(names[..depth].join("/"), Item::Dir);
            }
            kept.insert(path, item);
        }
        for (path, item) in kept {
            items.insert(format!("{top}/{path}"), item);
        }
    }
    items
}

/// The base a spec names; `repo` is where `git:` specs read.
pub fn load(spec: &str, repo: &Path) -> io::Result<Items> {
    if spec == "gen" {
        Ok(generated(true))
    } else if spec == "gen-small" {
        Ok(generated(false))
    } else if spec == "wide" {
        // One folder of 5,000 small files, and one of 100 folders of 10.
        let mut items = Items::new();
        items.insert("wide".into(), Item::Dir);
        for k in 0..5000 {
            items.insert(
                format!("wide/entry-{k:05}.txt"),
                Item::File {
                    exec: false,
                    data: Arc::from(&b"x\n"[..]),
                },
            );
        }
        items.insert("deep".into(), Item::Dir);
        for d in 0..100 {
            items.insert(format!("deep/d{d:03}"), Item::Dir);
            for f in 0..10 {
                items.insert(
                    format!("deep/d{d:03}/f{f}.txt"),
                    Item::File {
                        exec: false,
                        data: Arc::from(&b"y\n"[..]),
                    },
                );
            }
        }
        Ok(items)
    } else if spec == "gen-small-next" {
        Ok(generated_next(generated(false)))
    } else if spec == "gen-next" {
        Ok(generated_next(generated(true)))
    } else if let Some(rev) = spec.strip_prefix("git:") {
        git(repo, rev)
    } else if let Some(rest) = spec.strip_prefix("model:") {
        let (seed, cases) = rest.split_once(':').unwrap_or((rest, "16"));
        let seed = seed.parse().map_err(io::Error::other)?;
        let cases = cases.parse().map_err(io::Error::other)?;
        Ok(model(seed, cases))
    } else {
        Err(io::Error::other(format!("no base is named {spec}")))
    }
}

/// Builds the tree of `items` into `source`, and gives its id.
pub fn build(source: &MemSource, items: &Items) -> TreeId {
    build_dir(source, items, "")
}

fn build_dir(source: &MemSource, items: &Items, dir: &str) -> TreeId {
    let mut tree = Tree::default();
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    for (path, item) in items.range(prefix.clone()..) {
        let Some(rest) = path.strip_prefix(&prefix) else {
            break;
        };
        if rest.contains('/') {
            continue;
        }
        let name = Name::new(rest).expect("a name of a repository");
        let entry = match item {
            Item::File { exec, data } => Entry::File {
                content: put(source, data),
                size: data.len() as u64,
                kind: if *exec {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                },
            },
            Item::Link(target) => Entry::File {
                content: put(source, target),
                size: target.len() as u64,
                kind: FileKind::Symlink,
            },
            Item::Dir => {
                let sub = build_dir(source, items, path);
                let rollup = Tree::read(sub, |hash| {
                    use urd_vfs::Source as _;
                    poll_now(source.tree_node(hash)).ok().flatten()
                })
                .expect("the tree just built")
                .rollup();
                Entry::Dir { tree: sub, rollup }
            }
        };
        tree.entries.insert(name, entry);
    }
    tree.build(|object| source.put_node(object))
}

fn put(source: &MemSource, data: &[u8]) -> ContentId {
    source.put_content(data)
}

/// The output of a future that completes on its first poll.
pub fn poll_now<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut context) {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => panic!("the future did not complete on its first poll"),
    }
}

/// Writes `items` in the folder `top`, as a working copy holds them: files 0644 (0755 for an
/// executable), folders 0755.
pub fn materialize(top: &Path, items: &Items) -> io::Result<()> {
    std::fs::create_dir_all(top)?;
    for (path, item) in items {
        let at = top.join(path);
        match item {
            Item::Dir => std::fs::create_dir_all(&at)?,
            Item::File { exec, data } => {
                std::fs::write(&at, data)?;
                let mode = if *exec { 0o755 } else { 0o644 };
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode))?;
            }
            Item::Link(target) => {
                use std::os::unix::ffi::OsStrExt;
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), &at)?;
            }
        }
    }
    Ok(())
}

/// The paths whose item differs between `before` and `after`, or that only one holds.
pub fn changed(before: &Items, after: &Items) -> Vec<String> {
    let mut paths: Vec<&String> = before.keys().chain(after.keys()).collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}
