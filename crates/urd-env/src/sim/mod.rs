//! The deterministic simulation (feature `sim`): a whole cluster in one thread, on a fake
//! network, fake disks and a fake clock, all decided by one seed.
//!
//! [`Sim`] wraps a `turmoil` simulation. turmoil runs each host on its own paused tokio
//! runtime and steps them in turn, so `tokio::time` is simulated time, and it simulates TCP
//! between named hosts. This module adds what code reaches through [`Env`]: a disk per host
//! (see [`DiskFaults`] for its promises and faults), a random stream per host, a wall clock,
//! and a [`Trace`] of every event that crosses the door.
//!
//! ```
//! use std::io;
//! use urd_env::Env;
//! use urd_env::sim::Sim;
//!
//! let mut sim = Sim::new(42);
//! sim.host("server", |env| async move {
//!     // serve, forever; this runs again after each restart
//!     std::future::pending::<io::Result<()>>().await
//! })?;
//! sim.client("client", |env| async move {
//!     let _id = env.random_u64()?;
//!     Ok(())
//! })?;
//! sim.run()?;
//! sim.crash("server")?;
//! let trace = sim.trace();
//! assert!(!trace.is_empty());
//! # Ok::<(), urd_env::sim::SimError>(())
//! ```
//!
//! Between steps, a test may crash and restart hosts, split and heal the network, and change
//! a disk's faults: a seeded "nemesis" that uses [`Sim::rng`] does so reproducibly.
//!
//! # What stays deterministic
//!
//! The simulation is the same for the same seed, byte for byte, as long as the code under
//! test reaches the outside world only through [`Env`] (the workspace's `clippy.toml`
//! checks most of it) and also:
//! - writes `tokio::select!` with `biased;`, since tokio picks the first branch at random,
//!   from a seed that only tokio's unstable features can fix;
//! - never uses `tokio::sync::watch`, whose channel wakes its waiters in an order drawn
//!   from that same seed, so that two tasks waiting on one channel wake in a different
//!   order from one run to the next. clippy forbids it; nothing else in `tokio::sync`
//!   draws a random number, so `tokio::sync::Notify` and the other channels are safe;
//! - never iterates a hash map or set seeded by the system where the order shows. clippy
//!   forbids std's `HashMap`, `HashSet` and `RandomState`, but it does not see the maps of
//!   other crates, nor one that a dependency hands back;
//! - never reads `tokio::time::Instant` values as absolute times, only differences;
//! - as a server of hyper, dates each answer from [`Env::now`]: hyper writes the `date` of
//!   the system's clock in each answer that has none, in bytes whose length changes with
//!   the time;
//! - gives hyper's HTTP/2 tokio's timer (`hyper_util::rt::TokioTimer`): without one, hyper
//!   times by the system's clock the pings that size a connection's windows, which
//!   connectrpc's servers do by default, and a server of connectrpc installs one only
//!   with an interval of keepalive.
//!
//! Two uses of the system's clock are left in the network's stack, which a run rarely
//! reaches: connectrpc counts the time limits of calls by it, so a limit that could end a
//! call within a run makes the run depend on the real time it took (keep the limits of calls
//! longer than any call of a run); and h2 forgets a stream it reset one real second later,
//! after which a frame of that stream is refused rather than dropped, so a run that stalls a
//! whole real second there may differ.
//!
//! # What the simulation does not model
//!
//! A bug that needs one of these to show will not be found here:
//! - **Blocking work is one indivisible step for other tasks.** [`Env::blocking`] runs its
//!   work inline, from start to end, so two pieces of blocking work never interleave, other
//!   tasks see all of a work at once, and races between them, or between them and async
//!   tasks, are not explored. Only a crash sees a work under way: it cuts the work where
//!   its disk time had got to (see [`DiskFaults`]).
//! - **The file system logs its changes in order.** A crash keeps the changes to
//!   directories (all of them, or each directory's, see [`DirSync`]), and each file's
//!   changes of length, as a prefix of the order they were made in, as every journaling
//!   file system does. A file system without a journal can leave more, such as a file
//!   longer than any of its writes made it with what they wrote lost, or a rename half
//!   done; it is not simulated.
//! - **No real parallelism.** Everything runs on one thread; interleavings happen only at
//!   `.await` points.
//! - **By default, one journal per host for directory changes** ([`DirSync::Journal`]), as
//!   ext4 and XFS keep. A sync of one directory makes durable every earlier change, to any
//!   directory, so a later sync of another directory can hide a missing sync of the first.
//!   [`DirSync::Own`], chosen with [`SimBuilder::dir_sync`], makes a sync cover its own
//!   directory only, as [`Fs::sync_dir`](crate::Fs::sync_dir) promises and a file system
//!   that does not order the changes of different directories gives, and shows such a bug:
//!   a new directory whose parent was never synced may vanish at a crash with all it holds.
//! - **A write is torn only as a prefix**, at a sector boundary: never as scattered sectors.
//! - **A failed sync leaves its data pending**, so a later sync that succeeds still makes it
//!   durable. A real kernel may drop that data after the failure, and report the next sync
//!   as a success.
//! - **Disk time passes only inside blocking work.** File operations made outside
//!   [`Env::blocking`] take no simulated time.
//! - **A crashed host's sockets close cleanly**: the other ends see the end of the stream at
//!   once, where after a real power cut they would wait for a timeout.
//! - **TCP never retransmits.** A segment lost to a partition stalls its stream for good,
//!   without an error.
//! - **Names are case-sensitive**, and compared byte for byte, as on Linux: a clash between
//!   names that differ only by case, as on macOS or Windows, never happens.
//! - **One wall clock for all hosts.** [`Env::now`] is the same on every host and never
//!   jumps: no clock skew, no clock step. So a file's modification time never goes back
//!   without a crash, where a real one follows the clock when it steps back.
//! - **`sync_data` makes the modification times of what it syncs durable.** A real
//!   `fdatasync` need not: after a crash, a real file may have its synced content and an
//!   older time.
//! - **A directory keeps its modification time across a crash**, the latest, even when the
//!   crash undoes changes to its entries; a real one may go back.
//! - **The executable bit is durable once its directory is synced**, as with a journal
//!   that commits in order. A real file system promises nothing for it (see
//!   [`Fs::set_executable`](crate::Fs::set_executable)), so nothing may rely on this.
//! - **Links are neither to files nor to directories.** On Windows they are one or the
//!   other, and one whose target became the other kind doesn't work; here it does.
//! - **Links are always allowed**: the simulation never refuses one for want of a
//!   privilege, as Windows does.
//! - **No permissions but the executable bit**, no owners: every file can be read and
//!   written, and changing the bit never fails for want of a right.
//! - **A trailing slash is not seen**: paths are taken component by component, so `link/`
//!   is `link`, where Unix would follow a link there.
//! - **A lock is released the moment its process ends.** Windows may take a moment to
//!   release the locks of a process that ended without dropping them, so a lock may stay
//!   refused there a little after a crash.
//! - **Every host has a disk of its own**, so two hosts never contend for a lock: no
//!   network file system is modelled, where a lock may hold on one machine only.
//! - **A lock file removed or renamed while locked keeps its lock**, as on Unix: the lock is
//!   on the file, and a new file at the name has locks of its own. The contract promises
//!   nothing there (see [`Fs::try_lock`](crate::Fs::try_lock)).
//! - **A locked file can still be read and written** by anyone, where Windows forbids it
//!   while another handle holds the lock. A lock file holds no content, so this never shows
//!   in code that keeps to the contract.
//! - **No machine sleeps.** A host runs, restarts its software, or loses its power. A real
//!   machine that sleeps and wakes keeps its boot and what it had not synced, as a host that
//!   runs on does, but its clocks jump forward when it wakes.
//! - **Only a power loss changes a boot.** On Windows a logoff changes it too, without
//!   losing any write.
//! - **The file systems of a disk share one journal.** A sync of one, by
//!   [`Fs::sync_fs`](crate::Fs::sync_fs), makes every change of the disk durable, those of
//!   the others included; a real one syncs its own. Nothing may rely on it.
//! - **A file's id is never given again**, even after the file is gone. A real file system
//!   gives a removed file's id to a later file, so a matching id says nothing on its own
//!   (see [`Metadata::id`](crate::Metadata::id)); here code that wrongly trusts it is never
//!   caught.
//!
//! # File locks
//!
//! Locks are memory of the host, not of its disk: a table from a file (the file, not its
//! name) to the locks held on it. A crash, a restart and the end of the host's software
//! empty it; the lock file itself is a file like any other, and a crash may lose its
//! creation. Taking a lock costs the time of a plain operation and fails as an
//! [`Fs::open`](crate::Fs::open) that creates the file does. The trace shows each try,
//! whether it was taken or refused, and each release.
//!
//! # Boots
//!
//! Each host has a boot ([`Env::boot`]): a function of the seed, the host's name and the
//! number of power losses it had. So [`Sim::crash`] changes it, and nothing else does: not a
//! restart of its software, not the end of it. Reading it draws from no random stream and
//! traces nothing, so it changes no run. [`SimBuilder::boot_ids`] makes systems that can't
//! tell their boot.
//!
//! # File ids
//!
//! The id of an entry ([`Metadata::id`](crate::Metadata::id)) is the number of its host and
//! the number of the entry on the host's disk. An entry keeps it while it exists, through a
//! crash too, and no other entry ever gets it. [`SimBuilder::file_ids`] makes disks that give
//! no ids, as some file systems.
//!
//! # File systems
//!
//! Each host's disk is a file system of its own
//! ([`Metadata::file_system`](crate::Metadata::file_system)). [`SimFs::mount`] makes an empty
//! directory the root of another, so that code that tells file systems apart can be tested;
//! a rename across fails, as on a real system. The file systems of one disk share its clock
//! and its syncs. [`Fs::sync_fs`](crate::Fs::sync_fs) syncs the whole disk;
//! [`SimBuilder::sync_fs`] makes systems that can't, as macOS and Windows.
//!
//! # Links
//!
//! The disks make symbolic links. [`SimFs::refuse_links`] makes a host's system refuse them
//! from then on, with the error of Windows for a user without the privilege to make them, so
//! that code that writes a link another way where the system makes none can be tested on
//! every system.

mod disk;
mod fs;
mod locks;
mod net;
mod rng;
mod trace;
mod work;

use std::fmt;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

pub use disk::{CrashMode, DirSync, DiskFaults, LINK_LIMIT, SECTOR_SIZE, ZERO_TAIL_CHANCE};
pub use fs::{SimFile, SimFs, SimLock};
pub use net::{SimListener, SimNet, SimStream};
pub use rng::SimRng;
pub use trace::{Event, EventKind, Trace};

use crate::{Boot, Env};
use disk::{Cost, Disk, SyncPoint, Syncs};
use locks::{Holder, Locks};
use work::Works;

/// Why a simulation failed, or a harness call was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimError {
    /// No host or client has this name.
    UnknownHost(String),
    /// A host or client already has this name.
    DuplicateHost(String),
    /// The name is a client's, and clients can't crash or restart.
    NotAHost(String),
    /// The simulation failed: a client returned an error, some software panicked, or the
    /// clients didn't finish in the simulated time allowed.
    Failed(String),
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownHost(name) => write!(f, "no host named {name:?}"),
            Self::DuplicateHost(name) => write!(f, "a host named {name:?} exists already"),
            Self::NotAHost(name) => write!(f, "{name:?} is a client, not a host"),
            Self::Failed(why) => write!(f, "the simulation failed: {why}"),
        }
    }
}

impl std::error::Error for SimError {}

/// The state of a simulation that its hosts' environments share.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent settings, each of something a real system may lack"
)]
struct State {
    seed: u64,
    epoch: SystemTime,
    /// What the disks round modification times down to.
    mtime_granularity: Duration,
    /// Whether the disks keep an executable bit.
    executable_bit: bool,
    /// Whether the hosts' systems tell their boot.
    boot_ids: bool,
    /// Whether the disks give ids to their files.
    file_ids: bool,
    /// Whether the disks sync a whole file system.
    sync_fs: bool,
    /// What a sync of a directory makes durable on the disks.
    dir_sync: DirSync,
    hosts: Vec<HostState>,
    trace: Trace,
    /// The simulated time at the last step, for events outside any host's turn.
    harness_elapsed: Duration,
    /// Set while the harness calls into turmoil, when turmoil's own clock of a host can't be
    /// trusted (a restarting host has a new runtime, with a new clock).
    in_harness: bool,
}

struct HostState {
    name: String,
    is_client: bool,
    random: SimRng,
    disk_rng: SimRng,
    /// The disk's choices of modification times at a crash: a stream of their own, so that
    /// they shift none of the disk's other choices.
    times_rng: SimRng,
    disk: Disk,
    faults: DiskFaults,
    /// Bumped at each crash and boot, to refuse the handles of a previous life.
    generation: u64,
    /// How many times its power was cut: each starts a new boot (see [`Env::boot`]).
    power_losses: u64,
    /// The blocking work that runs, and the work that sleeps its disk time: see
    /// [`Env::blocking`].
    works: Works,
    /// Set while turmoil drops the host's runtime.
    tearing_down: bool,
    /// The file locks of this life: memory of the process, gone with it.
    locks: Locks,
}

impl HostState {
    /// Ends this life of the host: its handles go stale, and its locks are released.
    /// Returns those, in the order they were taken, for the trace. The process is gone, not
    /// the machine, so its blocking work in flight had issued its operations, and its syncs
    /// hold. A crash takes that work before, to cut it.
    #[must_use]
    fn end_life(&mut self) -> Vec<(u64, Holder)> {
        self.generation += 1;
        self.works.finish_all(&mut self.disk);
        self.locks.release_all()
    }
}

impl State {
    /// The current simulated time.
    fn time(&self) -> Duration {
        if self.in_harness {
            return self.harness_elapsed;
        }
        // Inside a host's turn, turmoil knows the time to the nanosecond; outside, it is the
        // time of the last step.
        turmoil::sim_elapsed().unwrap_or(self.harness_elapsed)
    }

    /// Ends this life of the host `id`, and traces the locks it released.
    fn end_life(&mut self, id: usize) {
        let released = self.hosts.get_mut(id).map(HostState::end_life);
        self.record_released(id, released.unwrap_or_default());
    }

    /// Ends this life of the host `id` because its software returned. turmoil never runs
    /// its runtime again until a restart, which drops it: the tasks it spawned are frozen,
    /// and the files and locks they hold count as released from now on.
    fn exit(&mut self, id: usize) {
        self.end_life(id);
        if let Some(host) = self.hosts.get_mut(id) {
            host.disk.close_all();
        }
    }

    /// Traces the locks that the end of a life of the host `id` released.
    fn record_released(&mut self, id: usize, released: Vec<(u64, Holder)>) {
        for (number, Holder { kind, path }) in released {
            let detail = format!(
                "unlock {} {} #{number}: the process ended",
                path.display(),
                locks::word(kind)
            );
            self.record(id, EventKind::Disk, detail);
        }
    }

    fn record(&mut self, host: usize, kind: EventKind, detail: String) {
        let at = self.time();
        let name = self
            .hosts
            .get(host)
            .map_or_else(String::new, |h| h.name.clone());
        self.trace.push(Event {
            at,
            host: name,
            kind,
            detail,
        });
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    // A panic while holding the lock leaves the state as consistent as any panic does; the
    // simulation reports the panic itself.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a host's environment holds: the shared state, which host, and which life of it.
#[derive(Clone)]
pub(crate) struct HostHandle {
    shared: Shared,
    host: usize,
    generation: u64,
}

impl fmt::Debug for HostHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHandle")
            .field("host", &self.host)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// What a disk operation works on.
pub(crate) struct DiskCtx<'a> {
    disk: &'a mut Disk,
    /// The host's file locks.
    locks: &'a mut Locks,
    rng: &'a mut SimRng,
    faults: &'a DiskFaults,
    /// The sync the operation made, which takes effect when it returns.
    synced: Option<SyncPoint>,
    injected: bool,
}

impl DiskCtx<'_> {
    /// Makes `point` durable when the operation returns: at once outside blocking work,
    /// once its time has passed inside.
    fn sync(&mut self, point: SyncPoint) {
        self.synced = Some(point);
    }

    fn inject(&mut self, probability: f64, what: &'static str) -> io::Result<()> {
        if probability > 0.0 && self.rng.chance(probability) {
            self.injected = true;
            return Err(io::Error::other(what));
        }
        Ok(())
    }

    fn inject_read(&mut self) -> io::Result<()> {
        self.inject(self.faults.read_error, "injected read fault")
    }

    fn inject_write(&mut self) -> io::Result<()> {
        self.inject(self.faults.write_error, "injected write fault")
    }

    fn inject_sync(&mut self) -> io::Result<()> {
        self.inject(self.faults.sync_error, "injected sync fault")
    }
}

fn stale() -> io::Error {
    io::Error::other("the host crashed or restarted since this handle was made")
}

impl HostHandle {
    /// Whether turmoil is dropping the runtime of this host.
    fn tearing_down(&self) -> bool {
        lock(&self.shared)
            .hosts
            .get(self.host)
            .is_some_and(|h| h.tearing_down)
    }

    fn is_current(&self) -> bool {
        let state = lock(&self.shared);
        state
            .hosts
            .get(self.host)
            .is_some_and(|h| h.generation == self.generation)
    }

    fn record(&self, kind: EventKind, detail: String) {
        lock(&self.shared).record(self.host, kind, detail);
    }

    /// Runs the disk operation `op`, which costs `cost`: refuses a stale handle, charges the
    /// operation's latency, and traces it.
    fn disk<T>(
        &self,
        cost: Cost,
        describe: impl FnOnce() -> String,
        op: impl FnOnce(&mut DiskCtx<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        self.disk_told(cost, describe, op, |_| "ok".to_owned())
    }

    /// The same, and `tell` says in the trace what a success gave.
    fn disk_told<T>(
        &self,
        cost: Cost,
        describe: impl FnOnce() -> String,
        op: impl FnOnce(&mut DiskCtx<'_>) -> io::Result<T>,
        tell: impl FnOnce(&T) -> String,
    ) -> io::Result<T> {
        let mut guard = lock(&self.shared);
        let state = &mut *guard;
        let now = state.epoch + state.time();
        let Some(host) = state.hosts.get_mut(self.host) else {
            return Err(stale());
        };
        if host.generation != self.generation {
            drop(guard);
            self.record(EventKind::Disk, format!("{} -> stale handle", describe()));
            return Err(stale());
        }
        host.disk.set_now(now);
        let number = host.disk.begin();
        // Only blocking work sleeps: outside it, an operation takes no simulated time.
        let latency = host.works.is_running().then(|| {
            let (min, max) = host.faults.latency(cost);
            host.disk_rng.duration(min, max)
        });
        let mut ctx = DiskCtx {
            disk: &mut host.disk,
            locks: &mut host.locks,
            rng: &mut host.disk_rng,
            faults: &host.faults,
            synced: None,
            injected: false,
        };
        let result = op(&mut ctx);
        let (injected, synced) = (ctx.injected, ctx.synced);
        match latency {
            Some(latency) => host.works.record(number, latency, synced),
            None => {
                if let Some(point) = synced {
                    host.works.commit(&mut host.disk, point);
                }
            }
        }
        let kind = if injected {
            EventKind::Fault
        } else {
            EventKind::Disk
        };
        let detail = match &result {
            Ok(value) => format!("{} -> {}", describe(), tell(value)),
            Err(e) => format!("{} -> {:?}: {e}", describe(), e.kind()),
        };
        state.record(self.host, kind, detail);
        result
    }

    /// Forgets an open handle of the file `node`, if this life of the host still runs.
    fn close(&self, node: u64) {
        let mut state = lock(&self.shared);
        if let Some(host) = state.hosts.get_mut(self.host)
            && host.generation == self.generation
        {
            host.disk.close(node);
        }
    }

    /// Releases the lock `number` of the file `node`, if this life of the host still runs,
    /// and closes the file. While the host is torn down, it only closes the file: the end of
    /// the life releases the locks, in the order they were taken, where the order of the
    /// drops is tokio's.
    fn unlock(&self, node: u64, number: u64) {
        let mut guard = lock(&self.shared);
        let state = &mut *guard;
        let Some(host) = state.hosts.get_mut(self.host) else {
            return;
        };
        if host.generation != self.generation {
            return;
        }
        host.disk.close(node);
        if host.tearing_down {
            return;
        }
        if let Some(Holder { kind, path }) = host.locks.release(node, number) {
            let detail = format!("unlock {} {} #{number}", path.display(), locks::word(kind));
            state.record(self.host, EventKind::Disk, detail);
        }
    }

    /// The host of this life, if it still runs.
    fn with_host<R>(&self, f: impl FnOnce(&mut HostState) -> R) -> Option<R> {
        let mut state = lock(&self.shared);
        state
            .hosts
            .get_mut(self.host)
            .filter(|h| h.generation == self.generation)
            .map(f)
    }

    /// Runs `work` as blocking work: its operations take time, and its syncs wait for
    /// [`Self::finish_blocking`]. Returns its value, and its number and disk time, to sleep.
    fn run_blocking<T>(&self, work: impl FnOnce() -> T) -> (T, Option<(u64, Duration)>) {
        struct Running<'a>(&'a HostHandle);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                // The work still runs here only if it panicked: what it did is done.
                self.0.with_host(|h| h.works.abandon(&mut h.disk));
            }
        }
        let now = lock(&self.shared).time();
        self.with_host(|h| h.works.begin(now));
        let running = Running(self);
        let value = work();
        let slept = self.with_host(|h| h.works.sleep()).flatten();
        drop(running);
        (value, slept)
    }

    /// The blocking work `id` slept its disk time and returns: its syncs take effect, if
    /// the host hasn't crashed meanwhile.
    fn finish_blocking(&self, id: u64) {
        self.with_host(|h| h.works.wake(id, &mut h.disk));
    }
}

/// The environment of one simulated host or client.
///
/// Every host gets a fresh one each time it boots. It stops working when the host crashes
/// or restarts.
#[derive(Clone, Debug)]
pub struct SimEnv {
    fs: SimFs,
    net: SimNet,
}

impl SimEnv {
    /// A new life of `host`.
    fn boot(shared: &Shared, host: usize) -> Self {
        let generation = {
            let mut state = lock(shared);
            state.end_life(host);
            let generation = state.hosts.get(host).map_or(0, |h| h.generation);
            state.record(host, EventKind::Host, format!("boot {generation}"));
            generation
        };
        let handle = HostHandle {
            shared: shared.clone(),
            host,
            generation,
        };
        Self {
            fs: SimFs {
                host: handle.clone(),
            },
            net: SimNet {
                host: handle,
                sockets: Arc::default(),
            },
        }
    }

    fn handle(&self) -> &HostHandle {
        &self.fs.host
    }

    /// The name of this host.
    pub fn host_name(&self) -> String {
        let state = lock(&self.handle().shared);
        state
            .hosts
            .get(self.handle().host)
            .map_or_else(String::new, |h| h.name.clone())
    }
}

impl Env for SimEnv {
    type Fs = SimFs;
    type Net = SimNet;

    /// The simulation's epoch plus the simulated time.
    fn now(&self) -> SystemTime {
        let mut state = lock(&self.handle().shared);
        let now = state.epoch + state.time();
        state.record(self.handle().host, EventKind::Clock, "now".to_owned());
        now
    }

    /// The next bytes of the host's own random stream, derived from the seed and the host's
    /// name.
    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        let mut guard = lock(&self.handle().shared);
        let state = &mut *guard;
        match state.hosts.get_mut(self.handle().host) {
            Some(host) if host.generation == self.handle().generation => {
                host.random.fill(buf);
            }
            _ => return Err(stale()),
        }
        let detail = format!("{} bytes {}", buf.len(), trace::short_hex(buf, 16));
        state.record(self.handle().host, EventKind::Random, detail);
        Ok(())
    }

    /// Derived from the seed, the host's name and the number of power losses it had, without
    /// drawing from any stream or tracing anything.
    fn boot(&self) -> io::Result<Boot> {
        let state = lock(&self.handle().shared);
        let host = state
            .hosts
            .get(self.handle().host)
            .filter(|h| h.generation == self.handle().generation)
            .ok_or_else(stale)?;
        if !state.boot_ids {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this simulated system keeps no identity of its boot",
            ));
        }
        let label = format!("host {} boot {}", host.name, host.power_losses);
        let mut bytes = [0; 16];
        SimRng::derive(state.seed, &label).fill(&mut bytes);
        Ok(Boot::from_bytes(bytes))
    }

    fn fs(&self) -> &SimFs {
        &self.fs
    }

    fn net(&self) -> &SimNet {
        &self.net
    }

    /// Runs `work` inline, then sleeps for the latency of the disk operations it made, one
    /// after the other. Other tasks see all of it at once. Its syncs take effect when the
    /// call returns, after the sleep; a crash during the sleep cuts the work where its time
    /// had got to: the operations before were issued, and the syncs among them had
    /// returned; the others never were.
    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let handle = self.handle().clone();
        async move {
            let (value, slept) = handle.run_blocking(work);
            match slept {
                Some((_, due)) if !due.is_zero() => tokio::time::sleep(due).await,
                _ => tokio::task::yield_now().await,
            }
            if let Some((id, _)) = slept {
                handle.finish_blocking(id);
            }
            value
        }
    }
}

/// What a tick is a whole multiple of: the resolution of tokio's timers.
const TICK_UNIT: Duration = Duration::from_millis(1);

/// Settings of a simulation, other than what its hosts do.
#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent settings, each of something a real system may lack"
)]
pub struct SimBuilder {
    seed: u64,
    tick: Duration,
    duration: Duration,
    min_latency: Duration,
    max_latency: Duration,
    epoch: SystemTime,
    random_order: bool,
    mtime_granularity: Duration,
    executable_bit: bool,
    boot_ids: bool,
    file_ids: bool,
    sync_fs: bool,
    dir_sync: DirSync,
}

impl SimBuilder {
    /// The defaults: a tick of 1 ms, at most 60 simulated seconds for [`Sim::run`], network
    /// latencies of 1 to 5 ms, an epoch of 2026-01-01 00:00:00 UTC, disks with modification
    /// times to the nanosecond, an executable bit, file ids, one journal for directory
    /// changes and a sync of the whole file system, and systems that tell their boot.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            tick: Duration::from_millis(1),
            duration: Duration::from_secs(60),
            min_latency: Duration::from_millis(1),
            max_latency: Duration::from_millis(5),
            // 2026-01-01 00:00:00 UTC.
            epoch: SystemTime::UNIX_EPOCH + Duration::from_hours(490_896),
            random_order: false,
            mtime_granularity: Duration::from_nanos(1),
            executable_bit: true,
            boot_ids: true,
            file_ids: true,
            sync_fs: true,
            dir_sync: DirSync::Journal,
        }
    }

    /// How much simulated time each step lasts. Messages arrive on step boundaries.
    ///
    /// A tick is a whole number of milliseconds, 1 ms or more: [`SimBuilder::build`] refuses
    /// any other. Each host runs on tokio's clock, whose timers count in whole milliseconds:
    /// in a step of 100 µs, a host's timer would still move that clock 1 ms, ten times as
    /// far as [`Sim::elapsed`] and the host's [`Env::now`] move.
    #[must_use]
    pub fn tick(mut self, tick: Duration) -> Self {
        self.tick = tick;
        self
    }

    /// How long [`Sim::run`] may last, in simulated time, before it fails.
    #[must_use]
    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    /// The range of a message's latency. The seed picks each one.
    #[must_use]
    pub fn latency(mut self, min: Duration, max: Duration) -> Self {
        self.min_latency = min;
        self.max_latency = max.max(min);
        self
    }

    /// The wall-clock time at the start.
    #[must_use]
    pub fn epoch(mut self, epoch: SystemTime) -> Self {
        self.epoch = epoch;
        self
    }

    /// Runs the hosts of each step in an order the seed picks, rather than the order they
    /// were added in, to explore more interleavings.
    #[must_use]
    pub fn random_order(mut self, on: bool) -> Self {
        self.random_order = on;
        self
    }

    /// The resolution of the modification times the disks keep: each is the wall-clock time
    /// rounded down to a multiple of `granularity`, counted from the Unix epoch. 1 ns by
    /// default; a zero counts as 1 ns. One second, as some file systems keep, lets two
    /// different contents of the same length have the same time.
    #[must_use]
    pub fn mtime_granularity(mut self, granularity: Duration) -> Self {
        self.mtime_granularity = granularity;
        self
    }

    /// Whether the disks keep the modes of Unix (the default), an executable bit and private
    /// directories, or none, as on Windows: then
    /// [`Metadata::executable`](crate::Metadata::executable) and
    /// [`Metadata::private`](crate::Metadata::private) are always `None`, and
    /// [`Fs::set_executable`](crate::Fs::set_executable) and
    /// [`Fs::make_dir_private`](crate::Fs::make_dir_private) change nothing.
    #[must_use]
    pub fn executable_bit(mut self, on: bool) -> Self {
        self.executable_bit = on;
        self
    }

    /// Whether the hosts' systems tell their boot ([`Env::boot`]), as Linux, macOS and Windows
    /// do (the default), or not, as other systems: then [`Env::boot`] fails with
    /// [`io::ErrorKind::Unsupported`], so that a caller's way around it can be tried.
    #[must_use]
    pub fn boot_ids(mut self, on: bool) -> Self {
        self.boot_ids = on;
        self
    }

    /// Whether the disks give ids to their files ([`Metadata::id`](crate::Metadata::id)), as
    /// most file systems do (the default), or not: then every id is `None`.
    #[must_use]
    pub fn file_ids(mut self, on: bool) -> Self {
        self.file_ids = on;
        self
    }

    /// Whether the disks sync a whole file system ([`Fs::sync_fs`](crate::Fs::sync_fs)), as
    /// Linux does (the default), or not, as macOS and Windows: then it fails with
    /// [`io::ErrorKind::Unsupported`], so that a caller's way around it can be tried.
    #[must_use]
    pub fn sync_fs(mut self, on: bool) -> Self {
        self.sync_fs = on;
        self
    }

    /// What a sync of a directory makes durable on the disks, and so what a crash may undo
    /// of the changes to directories: with [`DirSync::Journal`] (the default), every change
    /// before it, as one ordered journal does; with [`DirSync::Own`], only the changes of
    /// its own directory, as [`Fs::sync_dir`](crate::Fs::sync_dir) promises, so that a
    /// store that forgets to sync a parent directory loses what it made below it.
    #[must_use]
    pub fn dir_sync(mut self, dir_sync: DirSync) -> Self {
        self.dir_sync = dir_sync;
        self
    }

    /// The simulation.
    ///
    /// # Panics
    ///
    /// If the tick is not a whole number of milliseconds, 1 ms or more (see
    /// [`SimBuilder::tick`]): the hosts' clocks could not follow it.
    pub fn build<'a>(self) -> Sim<'a> {
        let whole_millis =
            self.tick >= TICK_UNIT && self.tick.as_nanos().is_multiple_of(TICK_UNIT.as_nanos());
        assert!(
            whole_millis,
            "a tick of {:?}: a simulation's tick must be whole milliseconds, 1 ms or more, as \
             tokio's timers count, or the hosts' clocks drift from the simulated time",
            self.tick
        );
        let mut builder = turmoil::Builder::new();
        builder
            .rng_seed(self.seed)
            // turmoil's default epoch is the real time: never leave it.
            .epoch(self.epoch)
            .simulation_duration(self.duration)
            .tick_duration(self.tick)
            .min_message_latency(self.min_latency)
            .max_message_latency(self.max_latency);
        if self.random_order {
            builder.enable_random_order();
        }
        let state = State {
            seed: self.seed,
            epoch: self.epoch,
            mtime_granularity: self.mtime_granularity,
            executable_bit: self.executable_bit,
            boot_ids: self.boot_ids,
            file_ids: self.file_ids,
            sync_fs: self.sync_fs,
            dir_sync: self.dir_sync,
            hosts: Vec::new(),
            trace: Trace::default(),
            harness_elapsed: Duration::ZERO,
            in_harness: false,
        };
        Sim {
            inner: builder.build(),
            shared: Arc::new(Mutex::new(state)),
        }
    }
}

/// A simulation: hosts, clients, and the network and disks between them.
///
/// Hosts are servers: their software runs again when they restart. Clients run once, and the
/// simulation [runs](Sim::run) until they are all done. Both have an [`SimEnv`].
pub struct Sim<'a> {
    inner: turmoil::Sim<'a>,
    shared: Shared,
}

impl fmt::Debug for Sim<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sim")
            .field("seed", &lock(&self.shared).seed)
            .field("elapsed", &self.inner.elapsed())
            .finish_non_exhaustive()
    }
}

impl<'a> Sim<'a> {
    /// A simulation with the default settings of [`SimBuilder::new`].
    pub fn new(seed: u64) -> Self {
        SimBuilder::new(seed).build()
    }

    /// The seed.
    pub fn seed(&self) -> u64 {
        lock(&self.shared).seed
    }

    /// Runs `call` on turmoil with the harness's clock in force.
    fn harness<R>(&mut self, call: impl FnOnce(&mut turmoil::Sim<'a>) -> R) -> R {
        lock(&self.shared).in_harness = true;
        let result = call(&mut self.inner);
        lock(&self.shared).in_harness = false;
        result
    }

    /// Runs `call`, which drops the runtime of the host `id`, with the host marked as torn
    /// down: its sockets close in a fixed order (see [`SimNet`]).
    fn tear_down(&mut self, id: usize, call: impl FnOnce(&mut turmoil::Sim<'a>)) {
        lock(&self.shared).hosts[id].tearing_down = true;
        self.harness(call);
        lock(&self.shared).hosts[id].tearing_down = false;
    }

    fn register(&mut self, name: &str, is_client: bool) -> Result<usize, SimError> {
        let mut state = lock(&self.shared);
        if state.hosts.iter().any(|h| h.name == name) {
            return Err(SimError::DuplicateHost(name.to_owned()));
        }
        let seed = state.seed;
        // The host's number tells its disk from the others.
        let device = u64::try_from(state.hosts.len()).unwrap_or(u64::MAX);
        let disk = Disk::new(
            state.epoch + state.time(),
            state.mtime_granularity,
            state.executable_bit,
            device,
            state.file_ids,
            Syncs {
                dir: state.dir_sync,
                file_system: state.sync_fs,
            },
        );
        state.hosts.push(HostState {
            name: name.to_owned(),
            is_client,
            random: SimRng::derive(seed, &format!("host {name} random")),
            disk_rng: SimRng::derive(seed, &format!("host {name} disk")),
            times_rng: SimRng::derive(seed, &format!("host {name} disk times")),
            disk,
            faults: DiskFaults::default(),
            generation: 0,
            power_losses: 0,
            works: Works::default(),
            tearing_down: false,
            locks: Locks::default(),
        });
        Ok(state.hosts.len() - 1)
    }

    fn find(&self, name: &str) -> Result<usize, SimError> {
        lock(&self.shared)
            .hosts
            .iter()
            .position(|h| h.name == name)
            .ok_or_else(|| SimError::UnknownHost(name.to_owned()))
    }

    fn find_host(&self, name: &str) -> Result<usize, SimError> {
        let id = self.find(name)?;
        if lock(&self.shared).hosts[id].is_client {
            return Err(SimError::NotAHost(name.to_owned()));
        }
        Ok(id)
    }

    fn record(&self, host: usize, kind: EventKind, detail: String) {
        lock(&self.shared).record(host, kind, detail);
    }

    /// Adds a host named `name`. Its software is `software`, called with a fresh
    /// environment at each boot: now, and after each restart.
    ///
    /// If the software returns, the host stops, as a process that exits: the tasks it
    /// spawned never run again, and its environment goes stale. An error is traced, and
    /// doesn't fail the simulation. A panic does.
    ///
    /// # Errors
    ///
    /// [`SimError::DuplicateHost`] if the name is taken.
    pub fn host<F, Fut>(&mut self, name: &str, software: F) -> Result<(), SimError>
    where
        F: Fn(SimEnv) -> Fut + 'a,
        Fut: Future<Output = io::Result<()>> + 'static,
    {
        let id = self.register(name, false)?;
        let shared = self.shared.clone();
        self.harness(|inner| {
            inner.host(name, move || {
                let work = software(SimEnv::boot(&shared, id));
                let shared = shared.clone();
                async move {
                    let detail = match work.await {
                        Ok(()) => "exit ok".to_owned(),
                        Err(e) => format!("exit with error: {e}"),
                    };
                    let mut state = lock(&shared);
                    state.record(id, EventKind::Host, detail);
                    state.exit(id);
                    Ok(())
                }
            });
        });
        Ok(())
    }

    /// Adds a client named `name`, which runs `software` once. [`Sim::run`] runs until every
    /// client is done.
    ///
    /// # Errors
    ///
    /// [`SimError::DuplicateHost`] if the name is taken.
    pub fn client<F, Fut>(&mut self, name: &str, software: F) -> Result<(), SimError>
    where
        F: FnOnce(SimEnv) -> Fut,
        Fut: Future<Output = io::Result<()>> + 'static,
    {
        let id = self.register(name, true)?;
        let shared = self.shared.clone();
        let label = name.to_owned();
        self.harness(|inner| {
            let work = software(SimEnv::boot(&shared, id));
            inner.client(name, async move {
                let result = work.await;
                let detail = match &result {
                    Ok(()) => "exit ok".to_owned(),
                    Err(e) => format!("exit with error: {e}"),
                };
                let mut state = lock(&shared);
                state.record(id, EventKind::Host, detail);
                state.exit(id);
                result.map_err(|e| format!("client {label}: {e}").into())
            });
        });
        Ok(())
    }

    /// Runs one step: the network delivers what is due, then each running host and client
    /// runs for one tick. Returns whether every client is done.
    ///
    /// # Errors
    ///
    /// [`SimError::Failed`] if a client failed, software panicked, or the clients ran past
    /// the simulation's duration.
    pub fn step(&mut self) -> Result<bool, SimError> {
        let result = self.inner.step();
        lock(&self.shared).harness_elapsed = self.inner.elapsed();
        result.map_err(|e| SimError::Failed(e.to_string()))
    }

    /// Steps until every client is done.
    ///
    /// # Errors
    ///
    /// As [`Sim::step`].
    pub fn run(&mut self) -> Result<(), SimError> {
        while !self.step()? {}
        Ok(())
    }

    /// Steps for `duration` of simulated time.
    ///
    /// # Errors
    ///
    /// As [`Sim::step`].
    pub fn run_for(&mut self, duration: Duration) -> Result<(), SimError> {
        let end = self.elapsed() + duration;
        while self.elapsed() < end {
            self.step()?;
        }
        Ok(())
    }

    /// The simulated time since the start.
    pub fn elapsed(&self) -> Duration {
        self.inner.elapsed()
    }

    /// Whether the software of `name` runs: not crashed, not exited.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn is_running(&mut self, name: &str) -> Result<bool, SimError> {
        self.find(name)?;
        Ok(self.inner.is_host_running(name))
    }

    /// Cuts the power of the host `name`: its software stops, its connections drop, its
    /// blocking work in flight is cut where its disk time had got to, and its disk keeps
    /// what is durable and what the seed lets survive of the rest (see [`DiskFaults`]). It
    /// stays down until [`Sim::restart`].
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`], or [`SimError::NotAHost`] for a client.
    pub fn crash(&mut self, name: &str) -> Result<(), SimError> {
        let id = self.find_host(name)?;
        self.tear_down(id, |inner| inner.crash(name));
        let mut guard = lock(&self.shared);
        let state = &mut *guard;
        let now = state.time();
        let host = &mut state.hosts[id];
        host.power_losses += 1;
        // Taken before the end of the life, which would let it finish: a crash cuts the
        // blocking work in flight.
        let works = host.works.take();
        let released = host.end_life();
        let mode = host.faults.crash_mode;
        let (never_issued, mut report) = work::cut(works, now, &mut host.disk);
        report.push(
            host.disk
                .crash(&never_issued, &mut host.disk_rng, &mut host.times_rng, mode),
        );
        let detail = format!("power loss: {}", report.join("; "));
        state.record(id, EventKind::Fault, detail);
        state.record_released(id, released);
        Ok(())
    }

    /// Starts the software of the host `name` again. On a running host, this is a process
    /// restart: the disk keeps everything, synced or not, and the blocking work in flight
    /// had done its operations, its syncs included.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`], or [`SimError::NotAHost`] for a client.
    pub fn restart(&mut self, name: &str) -> Result<(), SimError> {
        let id = self.find_host(name)?;
        self.record(id, EventKind::Fault, "restart".to_owned());
        self.tear_down(id, |inner| inner.bounce(name));
        Ok(())
    }

    fn pair(&self, a: &str, b: &str) -> Result<usize, SimError> {
        let id = self.find(a)?;
        self.find(b)?;
        Ok(id)
    }

    /// Splits the network between `a` and `b`: messages between them, including those in
    /// flight, are lost.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn partition(&mut self, a: &str, b: &str) -> Result<(), SimError> {
        let id = self.pair(a, b)?;
        self.inner.partition(a, b);
        self.record(id, EventKind::Fault, format!("partition {a} {b}"));
        Ok(())
    }

    /// Heals the network between `a` and `b`.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn repair(&mut self, a: &str, b: &str) -> Result<(), SimError> {
        let id = self.pair(a, b)?;
        self.inner.repair(a, b);
        self.record(id, EventKind::Fault, format!("repair {a} {b}"));
        Ok(())
    }

    /// Holds the messages between `a` and `b`, including those in flight, until
    /// [`Sim::release`].
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn hold(&mut self, a: &str, b: &str) -> Result<(), SimError> {
        let id = self.pair(a, b)?;
        self.inner.hold(a, b);
        self.record(id, EventKind::Fault, format!("hold {a} {b}"));
        Ok(())
    }

    /// Delivers the messages held between `a` and `b`, and stops holding them.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn release(&mut self, a: &str, b: &str) -> Result<(), SimError> {
        let id = self.pair(a, b)?;
        self.inner.release(a, b);
        self.record(id, EventKind::Fault, format!("release {a} {b}"));
        Ok(())
    }

    /// Sets the faults of the disk of `name`, from now on.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn set_disk_faults(&mut self, name: &str, faults: DiskFaults) -> Result<(), SimError> {
        let id = self.find(name)?;
        let mut state = lock(&self.shared);
        let detail = format!("disk faults {faults}");
        state.hosts[id].faults = faults;
        state.record(id, EventKind::Fault, detail);
        Ok(())
    }

    /// The faults of the disk of `name`.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn disk_faults(&self, name: &str) -> Result<DiskFaults, SimError> {
        let id = self.find(name)?;
        Ok(lock(&self.shared).hosts[id].faults.clone())
    }

    /// Silently corrupts the file at `path` on the disk of `name`: flips one byte of its
    /// durable data, chosen by the seed, and returns its offset. `None` if there is no such
    /// file, or it is empty.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn corrupt(&mut self, name: &str, path: &Path) -> Result<Option<u64>, SimError> {
        let id = self.find(name)?;
        let mut guard = lock(&self.shared);
        let state = &mut *guard;
        let host = &mut state.hosts[id];
        let offset = host.disk.corrupt(path, &mut host.disk_rng);
        let detail = match offset {
            Some(offset) => format!("corrupt {} @{offset}", path.display()),
            None => format!("corrupt {}: nothing to corrupt", path.display()),
        };
        state.record(id, EventKind::Fault, detail);
        Ok(offset)
    }

    /// What the host `name` would read in the file at `path` now, or `None` if there is no
    /// such file. For tests to inspect a disk; not traced, and never faulty.
    ///
    /// # Errors
    ///
    /// [`SimError::UnknownHost`].
    pub fn read_file(&self, name: &str, path: &Path) -> Result<Option<Vec<u8>>, SimError> {
        let id = self.find(name)?;
        Ok(lock(&self.shared).hosts[id].disk.read_file(path))
    }

    /// A random stream for the test itself, such as a nemesis's choices, derived from the
    /// seed and `purpose`. The same purpose gives the same stream.
    pub fn rng(&self, purpose: &str) -> SimRng {
        SimRng::derive(self.seed(), &format!("test {purpose}"))
    }

    /// The trace so far.
    pub fn trace(&self) -> Trace {
        lock(&self.shared).trace.clone()
    }
}
