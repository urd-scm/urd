//! What the core promises a backend beyond the answers the model test compares: numbers that
//! outlive a restart, no content fetched to show a tree, answers on the first poll, word of
//! what the kernel must forget, and lookups that ignore case.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use crate::support;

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

#[test]
fn handles_names_and_dot_dot_are_checked_and_the_totals_are_the_core_s_own() {
    let (source, base) = base(&[("d/e/f", file(b"f")), ("g", file(b"g"))]);
    let place = Place::new("checks", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let (d, e) = (
            walk(&vfs, "d").await.unwrap(),
            walk(&vfs, "d/e").await.unwrap(),
        );
        let (f, g) = (
            walk(&vfs, "d/e/f").await.unwrap(),
            walk(&vfs, "g").await.unwrap(),
        );

        // A name of the longest length is looked for; a longer one is refused.
        let longest = "n".repeat(255);
        assert_eq!(
            vfs.lookup(ROOT, longest.as_bytes()).await.err(),
            Some(Errno::NoEnt)
        );
        let longer = "n".repeat(256);
        let refused = vfs.lookup(ROOT, longer.as_bytes()).await.err();
        assert_eq!(refused, Some(Errno::NameTooLong));

        // `..` of the top is the top; of another directory, its directory.
        assert_eq!(vfs.lookup(ROOT, b"..").await.unwrap().attr.ino, ROOT);
        assert_eq!(vfs.lookup(e, b"..").await.unwrap().attr.ino, d);
        assert_eq!(vfs.lookup(d, b"..").await.unwrap().attr.ino, ROOT);

        // A handle is of one inode.
        let opened = vfs.open(f, OpenFlags::read_only()).await.unwrap();
        assert_eq!(vfs.read(g, opened.fh, 0, 8).await.err(), Some(Errno::BadF));
        assert_eq!(vfs.read(f, opened.fh, 0, 8).await.unwrap(), b"f");
        vfs.release(f, opened.fh).await.unwrap();

        // A file made to write only is not read through its handle.
        let write_only = OpenFlags {
            read: false,
            ..OpenFlags::read_write()
        };
        let (made, opened) = vfs.create(ROOT, b"w", 0o644, write_only).await.unwrap();
        let made = made.attr.ino;
        vfs.write(made, opened.fh, 0, b"w").await.unwrap();
        assert_eq!(
            vfs.read(made, opened.fh, 0, 8).await.err(),
            Some(Errno::BadF)
        );
        vfs.release(made, opened.fh).await.unwrap();

        // Each open directory has a handle of its own, which goes at its release.
        let first = vfs.opendir(d).await.unwrap();
        let second = vfs.opendir(e).await.unwrap();
        assert_ne!(first, second);
        let names = |fh| {
            let vfs = &vfs;
            async move {
                let mut names = Vec::new();
                let listed = vfs
                    .readdir(d, fh, 0, false, &mut |entry| {
                        names.push(entry.name.to_owned());
                        true
                    })
                    .await;
                listed.map(|()| names)
            }
        };
        assert_eq!(names(first).await, Ok(vec!["e".to_owned()]));
        vfs.releasedir(d, first).await.unwrap();
        assert_eq!(names(first).await, Err(Errno::BadF));
        vfs.releasedir(e, second).await.unwrap();

        let totals = vfs.statfs(ROOT).await.unwrap();
        assert_eq!(
            totals,
            urd_vfs::StatFs {
                block_size: 4096,
                blocks: 1 << 30,
                blocks_free: 1 << 29,
                blocks_available: 1 << 29,
                files: 1 << 30,
                files_free: 1 << 29,
                name_max: 255,
            }
        );
    });
    place.remove();
}

#[test]
fn a_change_of_the_entries_of_a_directory_changes_its_times() {
    let (source, base) = base(&[("a/x", file(b"x")), ("b/y", file(b"y"))]);
    let place = Place::new("dir-times", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let (a, b) = (
            walk(&vfs, "a").await.unwrap(),
            walk(&vfs, "b").await.unwrap(),
        );
        let created = vfs.getattr(a).await.unwrap().mtime;
        assert_eq!(vfs.getattr(b).await.unwrap().mtime, created);
        vfs.mkdir(a, b"made", 0o755).await.unwrap();
        let made = vfs.getattr(a).await.unwrap().mtime;
        assert!(made > created);
        // Moved from one directory to another: both change.
        vfs.rename(a, b"x", b, b"x", RenameFlags::default())
            .await
            .unwrap();
        assert!(vfs.getattr(a).await.unwrap().mtime > made);
        assert!(vfs.getattr(b).await.unwrap().mtime > made);
    });
    place.remove();
}

#[test]
fn the_times_writes_change_reach_the_record_at_a_flush_or_a_sync() {
    let (source, base) = base(&[("kept", file(b"kept"))]);
    let place = Place::new("write-times", source, base, Options::default());
    runtime().block_on(async {
        let written = async |vfs: &MemVfs, name: &[u8]| {
            let (entry, opened) = vfs
                .create(ROOT, name, 0o644, OpenFlags::read_write())
                .await
                .unwrap();
            let ino = entry.attr.ino;
            vfs.write(ino, opened.fh, 0, b"data").await.unwrap();
            let mtime = vfs.getattr(ino).await.unwrap().mtime;
            assert!(mtime > entry.attr.mtime);
            (ino, opened.fh, mtime)
        };
        // A flush, and nothing after: no release, no sync.
        let vfs = place.open().await;
        let (flushed, fh, flushed_at) = written(&vfs, b"flushed").await;
        vfs.flush(flushed, fh).await.unwrap();
        drop(vfs);
        let vfs = place.open().await;
        assert_eq!(vfs.getattr(flushed).await.unwrap().mtime, flushed_at);
        // A sync while the handle is open.
        let (synced, _, synced_at) = written(&vfs, b"synced").await;
        vfs.sync().await.unwrap();
        drop(vfs);
        let vfs = place.open().await;
        assert_eq!(vfs.getattr(synced).await.unwrap().mtime, synced_at);
    });
    place.remove();
}

#[test]
fn word_of_a_change_below_the_top_names_the_entry_in_its_directory_and_records_no_base_file() {
    let (source, base) = base(&[("a/b", file(b"b")), ("c", file(b"c"))]);
    let place = Place::new("notify-below", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let (a, b) = (
            walk(&vfs, "a").await.unwrap(),
            walk(&vfs, "a/b").await.unwrap(),
        );
        vfs.notify_changed(&RepoPath::new("a/b").unwrap())
            .await
            .unwrap();
        let invalidations = vfs.take_invalidations();
        let entry = Invalidation::Entry {
            parent: a,
            name: Name::new("b").unwrap(),
        };
        assert!(invalidations.contains(&entry), "{invalidations:?}");
        assert!(invalidations.contains(&Invalidation::Inode { ino: b }));
        // A file of the base, unchanged: the overlay holds no record of it.
        vfs.sync().await.unwrap();
        assert!(!vfs.is_changed(b));
        let snapshot = vfs.overlay().load().await.unwrap();
        assert!(!snapshot.nodes.contains_key(&b));
    });
    place.remove();
}

#[test]
fn trees_past_the_bound_are_let_go_but_those_a_directory_in_memory_holds() {
    let (source, base) = base(&[
        ("one/f", file(b"same")),
        ("two/f", file(b"same")),
        ("three/f", file(b"same")),
        ("other/g", file(b"g")),
        ("more/h", file(b"h")),
    ]);
    let options = Options {
        max_trees: 2,
        ..Options::default()
    };
    let place = Place::new("max-trees", source.clone(), base, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        // The tree of `one` read, then held by no directory in memory: each lookup forgotten.
        let (one, f) = (
            walk(&vfs, "one").await.unwrap(),
            walk(&vfs, "one/f").await.unwrap(),
        );
        vfs.forget(f, 1);
        vfs.forget(one, 2);
        // A tree past the bound: that of `one` goes.
        walk(&vfs, "other/g").await.unwrap();
        let before = source.node_reads();
        walk(&vfs, "two/f").await.unwrap();
        assert!(
            source.node_reads() > before,
            "the tree of `two`, that of `one`, read again"
        );
        // Another past the bound: those of `other` and `two`, in memory, stay.
        walk(&vfs, "more/h").await.unwrap();
        let before = source.node_reads();
        walk(&vfs, "three/f").await.unwrap();
        assert_eq!(
            source.node_reads(),
            before,
            "the tree of `three`, that of `two`, still in memory"
        );
    });
    place.remove();
}

#[test]
fn unchanged_inodes_past_the_bound_are_dropped_down_to_nine_tenths_of_it() {
    let source = MemSource::new();
    let items: Vec<(String, BaseItem)> = (0..400)
        .map(|n| (format!("d/f{n:03}"), file(b"f")))
        .collect();
    let (base, _) = build_base(&source, &items);
    let options = Options {
        max_clean_nodes: 100,
        ..Options::default()
    };
    let place = Place::new("sweep", source, base, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        let d = walk(&vfs, "d").await.unwrap();
        let lookup = async |n: usize| {
            let name = format!("f{n:03}");
            vfs.lookup(d, name.as_bytes()).await.unwrap().attr.ino
        };
        // Unchanged, and held: the bound, then nine tenths of it.
        let mut unchanged = 1;
        for n in 300..330 {
            lookup(n).await;
            unchanged += 1;
            assert_eq!(vfs.loaded_inodes(), 1 + unchanged, "the top, and those");
        }
        // Changed: d with the first; not counted any more.
        let mut changed = Vec::new();
        for n in 0..20 {
            let ino = lookup(n).await;
            let set = SetAttr {
                perm: Some(0o600),
                ..SetAttr::default()
            };
            vfs.setattr(ino, None, set).await.unwrap();
            changed.push(ino);
        }
        unchanged -= 1;
        // Removed, and forgotten: gone.
        for (n, ino) in changed.iter().enumerate().take(10) {
            vfs.unlink(d, format!("f{n:03}").as_bytes()).await.unwrap();
            vfs.forget(*ino, 1);
        }
        // Unchanged, looked up and forgotten: gone.
        for n in 200..210 {
            let ino = lookup(n).await;
            vfs.forget(ino, 1);
        }
        let held = 1 + 1 + 10;
        assert_eq!(vfs.loaded_inodes(), held + unchanged);
        for n in 30..200 {
            lookup(n).await;
            unchanged += 1;
            if unchanged > 100 {
                unchanged = 90;
            }
            assert_eq!(vfs.loaded_inodes(), held + unchanged, "after f{n:03}");
        }
    });
    place.remove();
}

#[test]
fn numbers_given_past_the_reserve_are_never_given_again_after_a_reopen() {
    let source = MemSource::new();
    // More entries than the numbers reserved at a time.
    let items: Vec<(String, BaseItem)> = (0..4200)
        .map(|n| (format!("wide/f{n:04}"), file(b"w")))
        .collect();
    let (base, _) = build_base(&source, &items);
    let place = Place::new("high-water", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let run = vfs.token().run;
        let wide = walk(&vfs, "wide").await.unwrap();
        let listed: Vec<u64> = list(&vfs, wide, false)
            .await
            .into_iter()
            .map(|(_, ino, _)| ino)
            .collect();
        assert_eq!(listed.len(), 4200);
        drop(vfs);
        let vfs = place.open().await;
        assert_eq!(
            vfs.token().run,
            run + 1,
            "a reopening is the journal's next run"
        );
        let fresh = vfs.mkdir(ROOT, b"fresh", 0o755).await.unwrap().attr.ino;
        assert!(
            listed.iter().all(|ino| *ino < fresh),
            "the number {fresh} was given before"
        );
    });
    place.remove();
}

#[test]
fn a_directory_removed_takes_its_block_of_numbers_with_it() {
    let (source, base) = base(&[("e/z", file(b"z")), ("k", file(b"k"))]);
    let place = Place::new("block-gone", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let e = walk(&vfs, "e").await.unwrap();
        assert_eq!(list(&vfs, e, false).await.len(), 1);
        let blocks = async || vfs.overlay().load().await.unwrap().blocks;
        assert!(blocks().await.contains_key(&e));
        vfs.unlink(e, b"z").await.unwrap();
        vfs.rmdir(ROOT, b"e").await.unwrap();
        assert!(!blocks().await.contains_key(&e));
    });
    place.remove();
}
