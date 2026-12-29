//! The store on the real disk of the machine that runs the tests, in a temporary directory,
//! on tokio's multi-threaded runtime.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use urd_env::{EntryKind, Env, Fs, RealEnv};
use urd_segstore::{Options, Put, SegStore, Stats, StoreError, Stored, segment};
use urd_types::Hash;
use urd_types::frame::{self, HEADER_LEN, MAX_PAYLOAD_LEN, TRAILER_LEN};
use urd_types::object::ObjectType;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A new, empty directory under the system's temporary directory, removed by
/// [`remove_tree`].
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-segstore-");
    for byte in env.random_u64().unwrap().to_le_bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        let path = dir.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &path),
            EntryKind::File | EntryKind::Symlink | EntryKind::Other => {
                env.fs().remove_file(&path).unwrap();
            }
        }
    }
    env.fs().remove_dir(dir).unwrap();
}

/// Runs `test` with a fresh environment and the path of a store that doesn't exist yet,
/// on a runtime that is gone, with every file it opened, before the directory is removed.
fn with_store_dir<F, Fut>(test: F)
where
    F: FnOnce(RealEnv, PathBuf) -> Fut,
    Fut: Future<Output = ()>,
{
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let runtime = runtime();
    runtime.block_on(test(env.clone(), scratch.join("store")));
    drop(runtime);
    remove_tree(&env, &scratch);
}

/// An object: its type, bytes and id.
struct Object {
    ty: ObjectType,
    bytes: Vec<u8>,
    id: Hash,
}

impl Object {
    fn new(ty: ObjectType, bytes: &[u8]) -> Self {
        Self {
            ty,
            bytes: bytes.to_vec(),
            id: ty.hash(bytes),
        }
    }

    /// Object number `n` of `len` bytes, of a type that depends on `n`.
    fn numbered(n: u64, len: usize) -> Self {
        let ty = if n.is_multiple_of(2) {
            ObjectType::Content
        } else {
            ObjectType::Chunk
        };
        let seed = n.to_le_bytes();
        let bytes: Vec<u8> = (0..len)
            .map(|i| seed[i % 8].wrapping_add(u8::try_from(i % 251).unwrap()))
            .collect();
        Self::new(ty, &bytes)
    }

    async fn put<E: Env>(&self, store: &SegStore<E>) -> Result<Put, StoreError> {
        store.put(self.id, self.ty.tag(), &self.bytes).await
    }

    fn stored(&self) -> Stored {
        Stored {
            tag: self.ty.tag(),
            bytes: self.bytes.clone(),
        }
    }

    /// The length of its frame, as a store of the default options writes it: compressed if
    /// that saves at least an eighth of its bytes.
    fn frame_len(&self) -> u64 {
        let len = self.bytes.len();
        let limit = len - len.div_ceil(8);
        let payload = frame::compress(&self.bytes, Options::DEFAULT_ZSTD_LEVEL, limit)
            .map_or(len, |payload| payload.len());
        (HEADER_LEN + payload + TRAILER_LEN) as u64
    }

    /// The length of its frame with the object whole.
    fn whole_frame_len(&self) -> u64 {
        (HEADER_LEN + self.bytes.len() + TRAILER_LEN) as u64
    }
}

/// The names in `dir`.
fn names(env: &RealEnv, dir: &Path) -> Vec<String> {
    env.fs()
        .read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name.into_string().unwrap())
        .collect()
}

#[test]
fn objects_put_are_got_back_and_kept_across_a_reopen() {
    with_store_dir(|env, dir| async move {
        let objects = [
            Object::new(ObjectType::Content, b"hello"),
            Object::new(ObjectType::Chunk, &[7; 3000]),
            Object::new(ObjectType::Changeset, b""),
        ];
        let (store, report) = SegStore::open(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        assert_eq!(report.segments, 0);
        assert_eq!(store.stats(), Stats::default());
        for object in &objects {
            assert!(!store.contains(object.id).await.unwrap());
            assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
            assert!(store.contains(object.id).await.unwrap());
        }
        for object in &objects {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
        }
        let missing = Object::new(ObjectType::Content, b"missing");
        assert_eq!(store.get(missing.id).await.unwrap(), None);
        assert!(!store.contains(missing.id).await.unwrap());
        let bytes = 16 + objects.iter().map(Object::frame_len).sum::<u64>();
        let stats = Stats {
            objects: 3,
            segments: 1,
            bytes,
            whole: 16 + objects.iter().map(Object::whole_frame_len).sum::<u64>(),
        };
        // The run of 3,000 sevens is stored compressed.
        assert!(stats.whole > stats.bytes + 2_900, "{stats:?}");
        assert_eq!(store.stats(), stats);
        assert_eq!(names(&env, &dir), ["0000000000000001.seg"]);
        drop(store);

        let (store, report) = SegStore::open(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        assert_eq!(
            (report.segments, report.frames, report.objects, report.torn),
            (1, 3, 3, 0)
        );
        assert_eq!(report.damaged, []);
        assert_eq!(report.active, Some(1));
        assert_eq!(store.stats(), stats);
        for object in &objects {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        }
        // Appends go on in the same segment.
        assert_eq!(missing.put(&store).await.unwrap(), Put::Stored);
        assert_eq!(store.stats().segments, 1);
        assert_eq!(store.stats().bytes, bytes + missing.frame_len());
    });
}

#[test]
fn refused_puts_say_why_and_write_nothing() {
    with_store_dir(|env, dir| async move {
        let (store, _) = SegStore::open(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let object = Object::new(ObjectType::Content, b"bytes");
        let unknown = (0..=u8::MAX)
            .find(|&tag| ObjectType::from_tag(tag).is_none())
            .unwrap();
        assert!(matches!(
            store.put(object.id, unknown, &object.bytes).await,
            Err(StoreError::UnknownTag(tag)) if tag == unknown
        ));
        let other = Object::new(ObjectType::Content, b"other bytes");
        assert!(matches!(
            store.put(other.id, object.ty.tag(), &object.bytes).await,
            Err(StoreError::IdMismatch { id, actual }) if id == other.id && actual == object.id
        ));
        // The same bytes, hashed in the domain of another type.
        assert!(matches!(
            store
                .put(object.id, ObjectType::Chunk.tag(), &object.bytes)
                .await,
            Err(StoreError::IdMismatch { .. })
        ));
        let huge = vec![0; usize::try_from(MAX_PAYLOAD_LEN).unwrap() + 1];
        assert!(matches!(
            store.put(object.id, object.ty.tag(), &huge).await,
            Err(StoreError::TooLarge { len }) if len == huge.len() as u64
        ));
        assert_eq!(store.stats(), Stats::default());
        assert_eq!(names(&env, &dir), Vec::<String>::new());
        // The store still works.
        assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
    });
}

#[test]
fn small_segments_roll_over_and_reopen() {
    with_store_dir(|env, dir| async move {
        // Frames of 152 bytes: two fit in 400 bytes with the header, not three.
        let options = Options::default().with_segment_size(400);
        let objects: Vec<Object> = (0..9).map(|n| Object::numbered(n, 100)).collect();
        let (store, _) = SegStore::open(env.clone(), &dir, options.clone())
            .await
            .unwrap();
        for object in &objects {
            assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
        }
        let expected: Vec<String> = (1..=5).map(segment::file_name).collect();
        assert_eq!(names(&env, &dir), expected);
        assert_eq!(store.stats().segments, 5);
        assert_eq!(store.stats().bytes, 5 * 16 + 9 * 152);
        drop(store);

        let (store, report) = SegStore::open(env.clone(), &dir, options).await.unwrap();
        assert_eq!((report.segments, report.objects), (5, 9));
        assert_eq!(report.active, Some(5));
        for object in &objects {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        }
        // The last segment has room for one more.
        Object::numbered(9, 100).put(&store).await.unwrap();
        assert_eq!(store.stats().segments, 5);
        Object::numbered(10, 100).put(&store).await.unwrap();
        assert_eq!(store.stats().segments, 6);
    });
}

#[test]
fn many_tasks_put_and_get_at_once() {
    with_store_dir(|env, dir| async move {
        let options = Options::default().with_segment_size(8 << 10);
        let (store, _) = SegStore::open(env.clone(), &dir, options.clone())
            .await
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for task in 0..8_u64 {
            let store = store.clone();
            tasks.spawn(async move {
                for n in 0..20 {
                    // Each object is put by two tasks.
                    let object = Object::numbered(
                        (task / 2) * 100 + n,
                        50 + 30 * usize::try_from(n).unwrap(),
                    );
                    object.put(&store).await.unwrap();
                    assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        assert_eq!(store.stats().objects, 80);
        drop(store);
        let (store, report) = SegStore::open(env, &dir, options).await.unwrap();
        assert_eq!(report.objects, 80);
        assert_eq!(report.frames, 80, "every object is written once");
        assert_eq!(report.damaged, []);
        assert_eq!(store.stats().objects, 80);
    });
}
