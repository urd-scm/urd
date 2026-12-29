//! What the tests in the simulation share: objects, and a simulated machine that runs
//! scripts in its one host.

#![allow(dead_code, reason = "each test crate uses a part of the support")]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{DirSync, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_segstore::{Put, SegStore, StoreError, Stored, segment};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

pub(crate) mod trial;

/// The name of the simulated machine.
pub(crate) const HOST: &str = "h";

/// The directory of the store on it.
pub(crate) const DIR: &str = "/store";

/// The path of the segment `number` of the store.
pub(crate) fn segment_path(number: u64) -> PathBuf {
    Path::new(DIR).join(segment::file_name(number))
}

/// An object: its type, bytes and id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Object {
    pub(crate) ty: ObjectType,
    pub(crate) bytes: Vec<u8>,
    pub(crate) id: Hash,
}

impl Object {
    pub(crate) fn new(ty: ObjectType, bytes: &[u8]) -> Self {
        Self {
            ty,
            bytes: bytes.to_vec(),
            id: ty.hash(bytes),
        }
    }

    /// Object number `n`, of `len` bytes, of a type that depends on `n`.
    pub(crate) fn numbered(n: u64, len: usize) -> Self {
        let ty = if n.is_multiple_of(2) {
            ObjectType::Content
        } else {
            ObjectType::Chunk
        };
        // A simple generator, so that every byte depends on `n`.
        let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let bytes: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        Self::new(ty, &bytes)
    }

    pub(crate) async fn put<E: Env>(&self, store: &SegStore<E>) -> Result<Put, StoreError> {
        store.put(self.id, self.ty.tag(), &self.bytes).await
    }

    /// What a get returns of it.
    pub(crate) fn stored(&self) -> Stored {
        Stored {
            tag: self.ty.tag(),
            bytes: self.bytes.clone(),
        }
    }

    /// Its frame.
    pub(crate) fn frame(&self) -> Vec<u8> {
        let frame = Frame {
            id: self.id,
            tag: self.ty.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(self.bytes.len()).unwrap(),
            payload: &self.bytes,
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out
    }
}

/// The bytes of segment `number`: its header, then `parts`.
pub(crate) fn segment_bytes(number: u64, parts: &[&[u8]]) -> Vec<u8> {
    let mut bytes = segment::header(number).to_vec();
    for part in parts {
        bytes.extend_from_slice(part);
    }
    bytes
}

/// Writes `bytes` to the file at `path`, durably, creating its directory if need be.
pub(crate) async fn write_file(env: &SimEnv, path: PathBuf, bytes: Vec<u8>) -> io::Result<()> {
    let fs = env.fs().clone();
    env.blocking(move || {
        let dir = path.parent().unwrap();
        fs.create_dir_all(dir)?;
        fs.sync_dir(Path::new("/"))?;
        let file = fs.open(&path, &OpenOptions::create())?;
        file.set_len(0)?;
        file.write_all_at(&bytes, 0)?;
        file.sync_data()?;
        fs.sync_dir(dir)
    })
    .await
}

/// A disk whose operations take 100 µs, and syncs `sync`.
pub(crate) fn disk_with_syncs_of(sync: Duration) -> DiskFaults {
    DiskFaults {
        min_sync_latency: sync,
        max_sync_latency: sync,
        ..DiskFaults::default()
    }
}

type Script = Box<dyn FnOnce(SimEnv) -> Pin<Box<dyn Future<Output = ()>>>>;

/// A simulated machine whose one process runs the scripts it is given, one after the
/// other, until it restarts. What a script leaves running, such as a store's writer task,
/// keeps running between scripts.
pub(crate) struct Machine {
    pub(crate) sim: Sim<'static>,
    next: Rc<RefCell<Option<Script>>>,
    done: Rc<Cell<bool>>,
}

impl Machine {
    pub(crate) fn new(seed: u64, faults: DiskFaults) -> Self {
        Self::with_dir_sync(seed, faults, DirSync::Journal)
    }

    /// A machine whose disk has `faults`, and whose directory syncs work as `dir_sync` says.
    pub(crate) fn with_dir_sync(seed: u64, faults: DiskFaults, dir_sync: DirSync) -> Self {
        let mut sim = SimBuilder::new(seed)
            .duration(Duration::from_hours(24))
            .dir_sync(dir_sync)
            .build();
        let next: Rc<RefCell<Option<Script>>> = Rc::default();
        let done = Rc::new(Cell::new(false));
        let (take, finished) = (next.clone(), done.clone());
        sim.host(HOST, move |env| {
            let (take, finished) = (take.clone(), finished.clone());
            async move {
                loop {
                    let script = take.borrow_mut().take();
                    if let Some(script) = script {
                        script(env.clone()).await;
                        finished.set(true);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        })
        .unwrap();
        sim.set_disk_faults(HOST, faults).unwrap();
        Self { sim, next, done }
    }

    /// Runs `script` in the machine's process, and returns what it returns.
    pub(crate) fn run<T, F, Fut>(&mut self, script: F) -> T
    where
        F: FnOnce(SimEnv) -> Fut + 'static,
        Fut: Future<Output = T> + 'static,
        T: 'static,
    {
        let out = Rc::new(RefCell::new(None));
        let put = out.clone();
        *self.next.borrow_mut() = Some(Box::new(move |env| {
            Box::pin(async move {
                let value = script(env).await;
                *put.borrow_mut() = Some(value);
            })
        }));
        self.done.set(false);
        let deadline = self.sim.elapsed() + Duration::from_secs(3600);
        while !self.done.get() {
            assert!(self.sim.elapsed() < deadline, "the script never ends");
            self.sim.step().unwrap();
        }
        out.take().unwrap()
    }

    /// Restarts the process: the disk keeps everything, synced or not.
    pub(crate) fn restart(&mut self) {
        self.sim.restart(HOST).unwrap();
    }

    /// Cuts the power, then starts the machine again.
    pub(crate) fn crash(&mut self) {
        self.sim.crash(HOST).unwrap();
        self.sim.restart(HOST).unwrap();
    }

    pub(crate) fn set_faults(&mut self, faults: DiskFaults) {
        self.sim.set_disk_faults(HOST, faults).unwrap();
    }

    /// What the file at `path` holds now.
    pub(crate) fn file(&self, path: &Path) -> Option<Vec<u8>> {
        self.sim.read_file(HOST, path).unwrap()
    }

    /// The trace lines of the machine's disk, from event `from` on.
    pub(crate) fn disk_events(&self, from: usize) -> Vec<String> {
        self.sim
            .trace()
            .events()
            .iter()
            .skip(from)
            .filter(|event| event.host == HOST)
            .map(|event| event.detail.clone())
            .collect()
    }

    /// The number of events in the trace so far.
    pub(crate) fn events(&self) -> usize {
        self.sim.trace().len()
    }
}
