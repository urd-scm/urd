//! A generated tree: 100 top directories of 99 subdirectories each (10,000 directories),
//! ten files in each of them (100,000 files), and one large file; its contents come from a
//! seed, so nothing is stored. The second snapshot changes a few thousand paths of the
//! first, of every kind of change: contents with and without a new size, files removed and
//! added, directories removed and added, a file become a directory, the executable bit.

use std::io::{self, Write};
use std::sync::Arc;

use crate::api::Kind;
use crate::tree::{Contents, DirNode, FileNode, Node, Snapshot, Source};

/// The shape of a generated tree.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// Top directories.
    pub top: u32,
    /// Subdirectories of each top directory.
    pub sub: u32,
    /// Files in every directory but the top one.
    pub files: u32,
    /// Size of `big/blob.bin`, in bytes (0 for none).
    pub big: u64,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            top: 100,
            sub: 99,
            files: 10,
            big: 1 << 30,
        }
    }
}

/// A fast deterministic generator (SplitMix64).
#[derive(Clone, Copy, Debug)]
pub struct Rng(pub u64);

impl Rng {
    /// The next value.
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn mix(a: u64, b: u64) -> u64 {
    Rng(a ^ b.wrapping_mul(0xD6E8_FEB8_6659_FD93)).next()
}

fn key(seed: u64, size: u64) -> [u8; 32] {
    let mut k = [0u8; 32];
    k[..8].copy_from_slice(&seed.to_le_bytes());
    k[8..16].copy_from_slice(&size.to_le_bytes());
    k[16] = 0x5e;
    k
}

/// What happens to a file in the second snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Same,
    NewSize,
    SameSize,
    Removed,
    ToDir,
    ToExec,
}

fn fate(path_seed: u64) -> Fate {
    // Out of 100,000 files: about 1,000 with a new size, 200 rewritten at the same size,
    // 200 removed, 20 become directories, 20 become executables.
    match mix(path_seed, 7) % 100_000 {
        0..1000 => Fate::NewSize,
        1000..1200 => Fate::SameSize,
        1200..1400 => Fate::Removed,
        1400..1420 => Fate::ToDir,
        1420..1440 => Fate::ToExec,
        _ => Fate::Same,
    }
}

fn small_size(seed: u64) -> u64 {
    // Mostly small source files: 64 B to 16 KiB.
    64 + mix(seed, 3) % 16_320
}

fn file(seed: u64, version: u64, f: Fate) -> Option<Node> {
    let base = small_size(seed);
    let (cseed, size, kind) = match (version, f) {
        (0, _) | (_, Fate::Same) => (seed, base, Kind::File),
        (_, Fate::NewSize) => (mix(seed, 11), small_size(mix(seed, 11)), Kind::File),
        (_, Fate::SameSize) => (mix(seed, 13), base, Kind::File),
        (_, Fate::ToExec) => (seed, base, Kind::Exec),
        (_, Fate::Removed) => return None,
        (_, Fate::ToDir) => {
            return Some(Node::Dir(dir_of(
                vec![(
                    "inner.txt".into(),
                    Node::File(FileNode {
                        key: key(mix(seed, 17), 100),
                        size: 100,
                        kind: Kind::File,
                    }),
                )],
                seed,
            )));
        }
    };
    Some(Node::File(FileNode {
        key: key(cseed, size),
        size,
        kind,
    }))
}

/// A directory of `children` (sorted here), with an id hashed from them.
fn dir_of(mut children: Vec<(Box<str>, Node)>, salt: u64) -> Arc<DirNode> {
    children.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h: u64 = mix(0x1234, salt);
    let mut h2: u64 = 0x9876;
    for (name, node) in &children {
        for b in name.bytes() {
            h = mix(h, u64::from(b));
        }
        let part = match node {
            Node::Dir(d) => u64::from_le_bytes(d.id[..8].try_into().unwrap_or_default()),
            Node::File(f) => {
                mix(u64::from_le_bytes(f.key[..8].try_into().unwrap_or_default()), f.size)
                    ^ (f.kind as u64)
            }
        };
        h = mix(h, part);
        h2 = mix(h2, h);
    }
    let mut id = [0u8; 32];
    id[..8].copy_from_slice(&h.to_le_bytes());
    id[8..16].copy_from_slice(&h2.to_le_bytes());
    Arc::new(DirNode { id, children })
}

fn leaf(seed: u64, version: u64, files: u32) -> Arc<DirNode> {
    let mut children = Vec::new();
    for i in 0..files {
        let s = mix(seed, u64::from(i) + 1000);
        let f = fate(s);
        if let Some(node) = file(s, version, f) {
            children.push((format!("f{i:02}.rs").into_boxed_str(), node));
        }
    }
    if version == 1 && mix(seed, 23) % 500 == 0 {
        // About 20 directories gain a file.
        let s = mix(seed, 29);
        children.push((
            "added.rs".into(),
            Node::File(FileNode {
                key: key(s, small_size(s)),
                size: small_size(s),
                kind: Kind::File,
            }),
        ));
    }
    dir_of(children, seed)
}

/// The snapshot `version` (0 or 1) of the tree of `shape`.
pub fn snapshot(shape: Shape, version: u64) -> Snapshot {
    let mut top = Vec::new();
    for t in 0..shape.top {
        let tseed = mix(42, u64::from(t));
        let mut children: Vec<(Box<str>, Node)> = Vec::new();
        for s in 0..shape.sub {
            let sseed = mix(tseed, u64::from(s));
            // About 10 subdirectories vanish in the second snapshot, and about 10 appear.
            if version == 1 && mix(sseed, 31) % 1000 == 0 {
                continue;
            }
            children.push((
                format!("s{s:02}").into_boxed_str(),
                Node::Dir(leaf(sseed, version, shape.files)),
            ));
            if version == 1 && mix(sseed, 37) % 1000 == 0 {
                children.push((
                    format!("s{s:02}-new").into_boxed_str(),
                    Node::Dir(leaf(mix(sseed, 41), 0, shape.files)),
                ));
            }
        }
        for i in 0..shape.files {
            let fs = mix(tseed, u64::from(i) + 5000);
            if let Some(node) = file(fs, version, fate(fs)) {
                children.push((format!("top{i:02}.md").into_boxed_str(), node));
            }
        }
        top.push((format!("d{t:02}").into_boxed_str(), Node::Dir(dir_of(children, tseed))));
    }
    if shape.big > 0 {
        let big = FileNode {
            key: key(0xB16, shape.big),
            size: shape.big,
            kind: Kind::File,
        };
        top.push(("big".into(), Node::Dir(dir_of(vec![("blob.bin".into(), Node::File(big))], 9))));
    }
    Snapshot {
        name: format!("synthetic-v{version}"),
        root: dir_of(top, 1),
        time: 1_766_620_800,
    }
}

/// The contents of generated files: a stream from the seed in the key.
#[derive(Debug, Default)]
pub struct SynthContents;

impl Contents for SynthContents {
    fn write_to(&self, file: &FileNode, out: &mut dyn Write) -> io::Result<()> {
        let seed = u64::from_le_bytes(file.key[..8].try_into().unwrap_or_default());
        let mut rng = Rng(seed);
        let mut left = file.size;
        let mut buf = vec![0u8; 1 << 20];
        while left > 0 {
            let n = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
            for chunk in buf[..n].chunks_mut(8) {
                let v = rng.next().to_le_bytes();
                chunk.copy_from_slice(&v[..chunk.len()]);
            }
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        Ok(())
    }
}

/// The generated source: the two snapshots of `shape`.
pub fn source(shape: Shape) -> Source {
    Source {
        snapshots: vec![Arc::new(snapshot(shape, 0)), Arc::new(snapshot(shape, 1))],
        contents: Arc::new(SynthContents),
    }
}
