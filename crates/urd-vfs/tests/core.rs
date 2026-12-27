//! What the core promises a backend beyond the answers the model test compares: numbers that
//! outlive a restart, no content fetched to show a tree, answers on the first poll, word of
//! what the kernel must forget, and lookups that ignore case.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

mod support;

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use support::{BaseItem, MemVfs, Place, build_base, content, now, poll_once, runtime};
use urd_env::{Env, File as _, Fs, OpenOptions, RealEnv};
use urd_meta::MemMeta;
use urd_types::Hash;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_vfs::{
    Errno, FileCache, Invalidation, JournalKind, Kind, MemSource, OpenFlags, Options, Overlay,
    ROOT, RenameFlags, RequestFs, SetAttr, Snapshot, Source, StateOp, StoreOverlay, Vfs, VfsError,
};

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

fn base(items: &[(&str, BaseItem)]) -> (MemSource, TreeId) {
    let source = MemSource::new();
    let items: Vec<(String, BaseItem)> = items
        .iter()
        .map(|(path, item)| ((*path).to_owned(), item.clone()))
        .collect();
    let (base, _) = build_base(&source, &items);
    (source, base)
}

async fn walk<V: RequestFs>(vfs: &V, path: &str) -> Result<u64, Errno> {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await?.attr.ino;
    }
    Ok(ino)
}

/// The names of the directory `ino`, with their numbers and kinds, read in one listing.
async fn list<V: RequestFs>(vfs: &V, ino: u64, plus: bool) -> Vec<(String, u64, Kind)> {
    let fh = vfs.opendir(ino).await.unwrap();
    let mut entries = Vec::new();
    vfs.readdir(ino, fh, 0, plus, &mut |entry| {
        entries.push((entry.name.to_owned(), entry.ino, entry.kind));
        true
    })
    .await
    .unwrap();
    vfs.releasedir(ino, fh).await.unwrap();
    entries
}

#[test]
fn inode_numbers_stay_the_same_after_a_reopen_and_none_is_given_again() {
    let (source, base) = base(&[
        ("a/b/c.txt", file(b"c")),
        ("a/d.txt", file(b"d")),
        ("e/f/g", file(b"g")),
        ("top", file(b"t")),
    ]);
    let place = Place::new("restart", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let b = walk(&vfs, "a/b").await.unwrap();
        let (entry, opened) = vfs
            .create(b, b"new", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        vfs.write(entry.attr.ino, opened.fh, 0, b"new")
            .await
            .unwrap();
        vfs.release(entry.attr.ino, opened.fh).await.unwrap();
        let a = walk(&vfs, "a").await.unwrap();
        let e = walk(&vfs, "e").await.unwrap();
        vfs.rename(e, b"f", a, b"f2", RenameFlags::default())
            .await
            .unwrap();
        let mut numbers = BTreeMap::new();
        for path in [
            "a",
            "a/b",
            "a/b/c.txt",
            "a/b/new",
            "a/d.txt",
            "a/f2",
            "a/f2/g",
            "e",
            "top",
        ] {
            numbers.insert(path, walk(&vfs, path).await.unwrap());
        }
        vfs.sync().await.unwrap();
        drop(vfs);

        // A kernel that kept its inodes across the restart asks by number, before any
        // lookup.
        let vfs = place.open().await;
        for (path, ino) in &numbers {
            let attr = vfs.getattr(*ino).await.unwrap();
            assert_eq!(attr.ino, *ino, "{path}");
        }
        for (path, ino) in &numbers {
            assert_eq!(walk(&vfs, path).await.unwrap(), *ino, "{path}");
        }
        let fresh = vfs.mkdir(ROOT, b"fresh", 0o755).await.unwrap().attr.ino;
        assert!(
            !numbers.values().any(|ino| *ino == fresh),
            "the number {fresh} was given again"
        );
    });
    place.remove();
}

#[test]
fn lookup_getattr_and_readdir_show_a_tree_without_fetching_any_content() {
    let (source, base) = base(&[
        ("src/main.rs", file(b"fn main() {}")),
        ("src/lib/mod.rs", file(b"mod x;")),
        ("README", file(b"readme")),
        ("guide/a/b/c.md", file(b"c")),
        ("bin/run", BaseItem::Link(b"../src/main.rs".to_vec())),
    ]);
    let place = Place::new("no-fetch", source.clone(), base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let mut dirs = vec![ROOT];
        let mut seen = 0;
        while let Some(dir) = dirs.pop() {
            for plus in [false, true] {
                for (name, ino, kind) in list(&vfs, dir, plus).await {
                    let entry = vfs.lookup(dir, name.as_bytes()).await.unwrap();
                    assert_eq!(entry.attr.ino, ino);
                    assert_eq!(vfs.getattr(ino).await.unwrap().kind, kind);
                    if kind == Kind::Dir && !plus {
                        dirs.push(ino);
                    }
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, 2 * 11);
        assert!(source.node_reads() > 0);
        assert_eq!(source.content_reads(), 0, "a content was fetched");

        // Opening a file fetches its content, once.
        let readme = walk(&vfs, "README").await.unwrap();
        for _ in 0..2 {
            let opened = vfs.open(readme, OpenFlags::read_only()).await.unwrap();
            vfs.release(readme, opened.fh).await.unwrap();
        }
        assert_eq!(source.content_reads(), 1);
    });
    place.remove();
}

/// A source whose trees come at once and whose contents never do.
#[derive(Clone)]
struct Stalled(MemSource);

impl Source for Stalled {
    fn tree_node(&self, hash: Hash) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        self.0.tree_node(hash)
    }

    fn content(&self, _id: ContentId) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        std::future::pending()
    }
}

type StalledVfs = Vfs<RealEnv, Stalled, StoreOverlay<RealEnv, MemMeta>>;

async fn open_stalled(place: &Place) -> StalledVfs {
    let overlay = StoreOverlay::new(place.env.clone(), &place.dir.join("ws"), place.meta.clone())
        .await
        .unwrap();
    let cache = FileCache::open(place.env.clone(), &place.dir.join("cache"))
        .await
        .unwrap();
    Vfs::open(
        place.env.clone(),
        Stalled(place.source.clone()),
        overlay,
        cache,
        place.base,
        place.options.clone(),
    )
    .await
    .unwrap()
}

#[test]
fn a_call_with_nothing_to_fetch_completes_on_its_first_poll() {
    let (source, base) = base(&[
        ("dir/file", file(b"base content")),
        ("dir/sub/deeper", file(b"deeper")),
        ("dir/gone", file(b"gone")),
        ("link", BaseItem::Link(b"dir".to_vec())),
    ]);
    let place = Place::new("first-poll", source, base, Options::default());
    runtime().block_on(async {
        let vfs = open_stalled(&place).await;
        let rw = OpenFlags::read_write();
        let dir = now(vfs.lookup(ROOT, b"dir")).unwrap().attr.ino;
        let base_file = now(vfs.lookup(dir, b"file")).unwrap().attr.ino;
        let link = now(vfs.lookup(ROOT, b"link")).unwrap().attr.ino;
        assert_eq!(now(vfs.getattr(base_file)).unwrap().size, 12);
        let fh = now(vfs.opendir(dir)).unwrap();
        let mut names = Vec::new();
        now(vfs.readdir(dir, fh, 0, true, &mut |entry| {
            names.push(entry.name.to_owned());
            true
        }))
        .unwrap();
        assert_eq!(names, ["file", "gone", "sub"]);
        now(vfs.releasedir(dir, fh)).unwrap();
        now(vfs.statfs(ROOT)).unwrap();

        // A file of the base wants its content to be read or written: a fetch, which waits.
        assert!(poll_once(vfs.open(base_file, OpenFlags::read_only())).is_none());
        assert!(poll_once(vfs.open(base_file, rw)).is_none());
        assert!(poll_once(vfs.readlink(link)).is_none());
        // Not to be cut to nothing.
        let truncate = OpenFlags {
            truncate: true,
            ..OpenFlags::read_write()
        };
        let opened = now(vfs.open(base_file, truncate)).unwrap();
        now(vfs.write(base_file, opened.fh, 0, b"new")).unwrap();
        assert_eq!(now(vfs.read(base_file, opened.fh, 0, 64)).unwrap(), b"new");
        now(vfs.flush(base_file, opened.fh)).unwrap();
        now(vfs.release(base_file, opened.fh)).unwrap();

        let (entry, opened) = now(vfs.create(dir, b"made", 0o600, rw)).unwrap();
        let made = entry.attr.ino;
        now(vfs.write(made, opened.fh, 0, b"made here")).unwrap();
        assert_eq!(now(vfs.read(made, opened.fh, 5, 64)).unwrap(), b"here");
        now(vfs.release(made, opened.fh)).unwrap();
        let resize = SetAttr {
            size: Some(4),
            perm: Some(0o640),
            ..SetAttr::default()
        };
        assert_eq!(now(vfs.setattr(made, None, resize)).unwrap().size, 4);
        let sub = now(vfs.mkdir(dir, b"new-dir", 0o755)).unwrap().attr.ino;
        now(vfs.symlink(sub, b"to", b"../made")).unwrap();
        let to = now(vfs.lookup(sub, b"to")).unwrap().attr.ino;
        assert_eq!(now(vfs.readlink(to)).unwrap(), b"../made");
        now(vfs.rename(dir, b"made", sub, b"moved", RenameFlags::default())).unwrap();
        now(vfs.unlink(dir, b"gone")).unwrap();
        now(vfs.unlink(sub, b"to")).unwrap();
        now(vfs.unlink(sub, b"moved")).unwrap();
        now(vfs.rmdir(dir, b"new-dir")).unwrap();
        vfs.forget(made, 1);
    });
    place.remove();
}

#[test]
fn a_path_changed_behind_the_core_is_looked_at_again_and_named_to_invalidate() {
    let (source, base) = base(&[("kept", file(b"kept"))]);
    let place = Place::new("notify", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let (entry, opened) = vfs
            .create(ROOT, b"f", 0o644, OpenFlags::read_write())
            .await
            .unwrap();
        let ino = entry.attr.ino;
        vfs.write(ino, opened.fh, 0, b"a").await.unwrap();
        vfs.release(ino, opened.fh).await.unwrap();
        let status = vfs.status().await.unwrap();
        assert_eq!(status.changes.len(), 1);
        assert_eq!(
            status.changes[0].after.as_ref().unwrap().content,
            content(b"a")
        );
        assert_eq!(vfs.take_invalidations(), []);

        // A backend let the kernel write the overlay's file itself.
        let path = vfs.overlay().file_path(ino).unwrap();
        let file = place
            .env
            .fs()
            .open(&path, &OpenOptions::read_write())
            .unwrap();
        file.write_all_at(b"bbb", 0).unwrap();
        drop(file);
        // The core didn't see it.
        let status = vfs.status().await.unwrap();
        assert_eq!(
            status.changes[0].after.as_ref().unwrap().content,
            content(b"a")
        );

        let token = vfs.token();
        vfs.notify_changed(&RepoPath::new("f").unwrap())
            .await
            .unwrap();
        let invalidations = vfs.take_invalidations();
        assert!(invalidations.contains(&Invalidation::Entry {
            parent: ROOT,
            name: Name::new("f").unwrap(),
        }));
        assert!(invalidations.contains(&Invalidation::Inode { ino }));
        assert_eq!(vfs.getattr(ino).await.unwrap().size, 3);
        let status = vfs.status().await.unwrap();
        let after = status.changes[0].after.as_ref().unwrap();
        assert_eq!((after.content, after.size), (content(b"bbb"), 3));
        let since = vfs.since(token);
        assert!(since.complete);
        assert_eq!(since.entries.len(), 1);
        assert_eq!(since.entries[0].kind, JournalKind::Notified);
        assert_eq!(since.entries[0].path.as_str(), "f");
    });
    place.remove();
}

#[test]
fn a_copy_while_a_handle_passes_reads_through_names_the_inode_to_invalidate() {
    let (source, base) = base(&[("f", file(b"base"))]);
    let place = Place::new("passthrough", source, base, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let ino = walk(&vfs, "f").await.unwrap();
        let reading = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        let backing = reading.backing.clone().unwrap();
        assert!(reading.keep_cache);
        assert_eq!(
            place.env.fs().metadata(&backing).unwrap().len,
            4,
            "the file to pass reads through is the cache's"
        );
        assert_eq!(vfs.take_invalidations(), []);

        let writing = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
        assert_eq!(writing.backing, None);
        assert_eq!(vfs.take_invalidations(), [Invalidation::Inode { ino }]);
        vfs.write(ino, writing.fh, 0, b"B").await.unwrap();
        // The handle opened before reads the overlay's file now.
        assert_eq!(vfs.read(ino, reading.fh, 0, 16).await.unwrap(), b"Base");
    });
    place.remove();
}

#[test]
fn an_open_tells_the_content_s_length() {
    let (source, base) = base(&[("f", file(b"base"))]);
    let place = Place::new("open-length", source, base, Options::default());
    runtime().block_on(async {
        let vfs: MemVfs = place.open().await;
        let ino = walk(&vfs, "f").await.unwrap();
        // The base's content, as the backend decides on passing reads through by it.
        let reading = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        assert_eq!(reading.size, 4);
        let writing = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
        assert_eq!(writing.size, 4);
        vfs.write(ino, writing.fh, 4, b" and more").await.unwrap();
        // The overlay's, as it is at the open.
        let again = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        assert_eq!(again.size, 13);
        assert_eq!(again.size, vfs.getattr(ino).await.unwrap().size);
        let truncating = OpenFlags {
            truncate: true,
            ..OpenFlags::read_write()
        };
        assert_eq!(vfs.open(ino, truncating).await.unwrap().size, 0);
    });
    place.remove();
}

#[test]
fn a_content_is_let_go_at_the_last_release_and_fetched_again_once_evicted() {
    let (source, base) = base(&[("f", file(b"base"))]);
    let place = Place::new("let-go", source.clone(), base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let ino = walk(&vfs, "f").await.unwrap();
        let cached = vfs.cache().path(content(b"base"));
        let first = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        let second = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        assert_eq!(source.content_reads(), 1);
        vfs.release(ino, first.fh).await.unwrap();

        // Evicted while a handle is open: the handle reads on from the file it opened.
        place.env.fs().remove_file(&cached).unwrap();
        for _ in 0..2 {
            assert_eq!(vfs.read(ino, second.fh, 0, 16).await.unwrap(), b"base");
        }
        assert_eq!(source.content_reads(), 1);
        vfs.release(ino, second.fh).await.unwrap();

        // Opened again once the last handle let it go, it is fetched again into the cache.
        let third = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        assert_eq!(
            source.content_reads(),
            2,
            "the content was not fetched again"
        );
        assert_eq!(place.env.fs().metadata(&cached).unwrap().len, 4);
        assert_eq!(vfs.read(ino, third.fh, 0, 16).await.unwrap(), b"base");
        vfs.release(ino, third.fh).await.unwrap();
    });
    place.remove();
}

/// The overlay of a place, whose first copy finds the file to copy gone: the janitor
/// evicted it from the cache in the instant between the core's look and the copy.
struct EvictingOverlay {
    inner: StoreOverlay<RealEnv, MemMeta>,
    env: RealEnv,
    evicted: AtomicBool,
}

impl Overlay for EvictingOverlay {
    type File = <StoreOverlay<RealEnv, MemMeta> as Overlay>::File;

    fn load(&self) -> impl Future<Output = Result<Snapshot, VfsError>> + Send {
        self.inner.load()
    }

    fn apply(&self, ops: Vec<StateOp>) -> io::Result<()> {
        self.inner.apply(ops)
    }

    fn sync(&self) -> impl Future<Output = io::Result<()>> + Send {
        self.inner.sync()
    }

    fn create_file(&self, ino: u64) -> io::Result<Self::File> {
        self.inner.create_file(ino)
    }

    fn copy_file(&self, ino: u64, from: &Path) -> io::Result<Self::File> {
        if !self.evicted.swap(true, Ordering::SeqCst) {
            self.env.fs().remove_file(from)?;
        }
        self.inner.copy_file(ino, from)
    }

    fn open_file(&self, ino: u64) -> io::Result<Self::File> {
        self.inner.open_file(ino)
    }

    fn remove_file(&self, ino: u64) -> io::Result<()> {
        self.inner.remove_file(ino)
    }

    fn files(&self) -> io::Result<Vec<u64>> {
        self.inner.files()
    }

    fn file_path(&self, ino: u64) -> Option<PathBuf> {
        self.inner.file_path(ino)
    }
}

#[test]
fn a_copy_of_a_content_evicted_in_the_same_instant_fetches_it_again() {
    let (source, base) = base(&[("f", file(b"base"))]);
    let place = Place::new("evicted-copy", source.clone(), base, Options::default());
    runtime().block_on(async {
        let overlay = EvictingOverlay {
            inner: StoreOverlay::new(place.env.clone(), &place.dir.join("ws"), place.meta.clone())
                .await
                .unwrap(),
            env: place.env.clone(),
            evicted: AtomicBool::new(false),
        };
        let cache = FileCache::open(place.env.clone(), &place.dir.join("cache"))
            .await
            .unwrap();
        let vfs = Vfs::open(
            place.env.clone(),
            source.clone(),
            overlay,
            cache,
            base,
            Options::default(),
        )
        .await
        .unwrap();
        let ino = walk(&vfs, "f").await.unwrap();
        // Read and closed: in the cache, and no handle holds it, so the janitor may take it.
        let reading = vfs.open(ino, OpenFlags::read_only()).await.unwrap();
        assert_eq!(vfs.read(ino, reading.fh, 0, 16).await.unwrap(), b"base");
        vfs.release(ino, reading.fh).await.unwrap();
        assert_eq!(source.content_reads(), 1);

        let writing = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
        assert!(vfs.overlay().evicted.load(Ordering::SeqCst));
        assert_eq!(
            source.content_reads(),
            2,
            "the content was not fetched again"
        );
        assert_eq!(vfs.read(ino, writing.fh, 0, 16).await.unwrap(), b"base");
        vfs.write(ino, writing.fh, 0, b"B").await.unwrap();
        assert_eq!(vfs.read(ino, writing.fh, 0, 16).await.unwrap(), b"Base");
        vfs.release(ino, writing.fh).await.unwrap();
        let status = vfs.status().await.unwrap();
        let after = status.changes[0].after.as_ref().unwrap();
        assert_eq!((after.content, after.size), (content(b"Base"), 4));
    });
    place.remove();
}

#[test]
fn lookups_that_ignore_case_find_an_entry_whatever_its_case() {
    let items = [("Readme.md", file(b"readme")), ("Guide/a.txt", file(b"a"))];
    let (source, base_id) = base(&items);
    let options = Options {
        case_insensitive: true,
        ..Options::default()
    };
    let place = Place::new("ignore-case", source, base_id, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        let readme = walk(&vfs, "Readme.md").await.unwrap();
        assert_eq!(walk(&vfs, "README.MD").await.unwrap(), readme);
        assert_eq!(
            walk(&vfs, "guide/A.TXT").await,
            walk(&vfs, "Guide/a.txt").await
        );

        // A name made where an entry folds to it is that entry.
        let (entry, opened) = vfs
            .create(ROOT, b"readme.md", 0o644, OpenFlags::read_only())
            .await
            .unwrap();
        assert_eq!(entry.attr.ino, readme);
        vfs.release(readme, opened.fh).await.unwrap();
        let exclusive = OpenFlags {
            exclusive: true,
            ..OpenFlags::read_write()
        };
        assert_eq!(
            vfs.create(ROOT, b"README.md", 0o644, exclusive)
                .await
                .unwrap_err(),
            Errno::Exist
        );
        assert_eq!(
            vfs.mkdir(ROOT, b"guide", 0o755).await.unwrap_err(),
            Errno::Exist
        );

        // A rename that changes the case alone renames the entry.
        vfs.rename(
            ROOT,
            b"readme.md",
            ROOT,
            b"README.md",
            RenameFlags::default(),
        )
        .await
        .unwrap();
        let names: Vec<(String, u64)> = list(&vfs, ROOT, false)
            .await
            .into_iter()
            .map(|(name, ino, _)| (name, ino))
            .collect();
        assert_eq!(
            names,
            [
                ("Guide".to_owned(), walk(&vfs, "Guide").await.unwrap()),
                ("README.md".to_owned(), readme)
            ]
        );
    });
    place.remove();

    // Without the option, case counts.
    let (source, base_id) = base(&items);
    let place = Place::new("with-case", source, base_id, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        assert_eq!(walk(&vfs, "README.MD").await, Err(Errno::NoEnt));
        vfs.mkdir(ROOT, b"guide", 0o755).await.unwrap();
    });
    place.remove();
}
