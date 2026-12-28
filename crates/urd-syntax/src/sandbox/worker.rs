//! The worker: a process of the program itself, started with [`WORKER_ARG`](super::WORKER_ARG),
//! that locks itself down and then merges what it reads.
//!
//! Its lock-down, in order, before it reads anything:
//!
//! 1. it closes every descriptor but its two pipes (standard error too: it writes nothing
//!    there, and a panic prints nothing);
//! 2. it does once what the merge and the runtime would otherwise do lazily, under the
//!    filter: the seed of a hash map, a parse and a merge, the buffers of its streams;
//! 3. it sets the limits of its resources: [`ADDRESS_SPACE`](super::ADDRESS_SPACE) of
//!    memory, no core file, no byte written to a file, no descriptor beyond the two it
//!    holds;
//! 4. it sets `no_new_privs` and the filter of system calls (see `filter`), on its only
//!    thread.
//!
//! Then it says it is ready, and serves one request after another, on that one thread,
//! until its input ends.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use rustix::process::{Resource, Rlimit};

use super::protocol::{
    self, Hello, MAX_CLEAN, MAX_REQUEST, MergeRequest, Reply, Request, SetupStep,
};
use super::{ADDRESS_SPACE, filter};
use crate::{Language, Merged, NotHandled};

/// How a worker ends: its input ended.
const EXIT_DONE: i32 = 0;
/// Its lock-down failed (it said so in its hello).
const EXIT_SETUP: i32 = 70;
/// Its pipes failed, or a request did not decode.
const EXIT_BROKEN: i32 = 71;

/// Locks the process down and serves requests; never returns.
pub(super) fn main(log_calls: bool) -> ! {
    // Nothing on standard error, which is closed: a panic ends the process, that's all.
    std::panic::set_hook(Box::new(|_| {}));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let (input, output) = (stdin.as_fd(), stdout.as_fd());
    let code = match lock_down(log_calls) {
        Ok(()) => match write_all(output, &protocol::encode_hello(Hello::Ready)) {
            Ok(()) => serve(input, output),
            Err(_) => EXIT_BROKEN,
        },
        Err((step, errno)) => {
            let _ = write_all(
                output,
                &protocol::encode_hello(Hello::Failed { step, errno }),
            );
            EXIT_SETUP
        }
    };
    std::process::exit(code)
}

/// The steps of the lock-down: see the module's documentation.
fn lock_down(log_calls: bool) -> Result<(), (SetupStep, i32)> {
    close_descriptors().map_err(|errno| (SetupStep::Descriptors, errno))?;
    warm_up();
    set_limits().map_err(|errno| (SetupStep::Limits, errno))?;
    filter::apply(log_calls).map_err(|errno| (SetupStep::Filter, errno))
}

/// Closes every descriptor but 0 and 1, as `/proc/self/fd` lists them. Without `/proc`,
/// the worker can't know them, and doesn't run.
fn close_descriptors() -> Result<(), i32> {
    use rustix::fs::{Mode, OFlags};
    use std::os::fd::AsRawFd as _;
    let errno = |errno: rustix::io::Errno| errno.raw_os_error();
    let listing = rustix::fs::open(
        "/proc/self/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(errno)?;
    let own = listing.as_raw_fd();
    let mut open = Vec::new();
    for entry in rustix::fs::Dir::new(listing).map_err(errno)? {
        let entry = entry.map_err(errno)?;
        if let Some(descriptor) = entry
            .file_name()
            .to_str()
            .ok()
            .and_then(|name| name.parse::<i32>().ok())
        {
            open.push(descriptor);
        }
    }
    // The listing's own descriptor is closed now; every other one listed is open, as no
    // other thread opens or closes one.
    for descriptor in open {
        if descriptor > 1 && descriptor != own {
            close(descriptor);
        }
    }
    Ok(())
}

/// Closes a descriptor that is open and that no value of this process owns.
fn close(descriptor: i32) {
    #[allow(
        unsafe_code,
        reason = "the worker closes the descriptors it inherited, first thing in `main`, \
                  before any code of this process opened one or holds one: none is owned"
    )]
    // SAFETY: no `OwnedFd`, `File` or other value of this process holds `descriptor`: the
    // worker runs before anything else in `main`, on the one thread, and the descriptors
    // above 1 that `/proc/self/fd` lists, but the listing's own, are the ones it inherited.
    unsafe {
        rustix::io::close(descriptor);
    }
}

/// Does once what the runtime and the merge would otherwise do lazily, so that none of it
/// meets the filter: the random seed of a hash map, the parsers' first allocations, the
/// buffers of the standard streams.
fn warm_up() {
    #[allow(
        clippy::disallowed_types,
        reason = "only to draw the seed of hash maps now, before the filter forbids it"
    )]
    let _ = std::hash::RandomState::new();
    let _ = io::stdin().lock();
    let _ = io::stdout().lock();
    if let Some(&language) = Language::ALL.iter().find(|language| language.is_built()) {
        let _ = crate::merge(language, b"a\nb\nc\n", b"a\nx\nb\nc\n", b"a\nb\ny\nc\n");
    }
    // A large block, past the allocator's threshold for its own mapping, and back.
    drop(std::hint::black_box(vec![0u8; 16 << 20]));
}

/// The limits of the worker's resources.
fn set_limits() -> Result<(), i32> {
    let set = |resource, value| {
        rustix::process::setrlimit(
            resource,
            Rlimit {
                current: Some(value),
                maximum: Some(value),
            },
        )
        .map_err(rustix::io::Errno::raw_os_error)
    };
    set(Resource::As, ADDRESS_SPACE)?;
    set(Resource::Core, 0)?;
    set(Resource::Fsize, 0)?;
    // Its two pipes, 0 and 1: no other descriptor can be made.
    set(Resource::Nofile, 2)
}

/// Reads requests and writes answers until the input ends; the code to exit with.
fn serve(input: BorrowedFd<'_>, output: BorrowedFd<'_>) -> i32 {
    let mut input = Pipe(input);
    loop {
        let body = match protocol::read_frame(&mut input, MAX_REQUEST) {
            Ok(Some(body)) => body,
            Ok(None) => return EXIT_DONE,
            Err(_) => return EXIT_BROKEN,
        };
        let frame = match protocol::decode_request(&body) {
            Ok(Request::Merge(request)) => answer(&request),
            #[cfg(feature = "sandbox-test")]
            Ok(Request::Probe(probe)) => match probe::run(probe, output) {
                Some(value) => protocol::encode_reply(&Reply::Probed(value)),
                None => continue,
            },
            Err(_) => return EXIT_BROKEN,
        };
        if write_all(output, &frame).is_err() {
            return EXIT_BROKEN;
        }
    }
}

/// The frame that answers `request`.
fn answer(request: &MergeRequest<'_>) -> Vec<u8> {
    let merged = match request.language.grammar() {
        Some(grammar) => crate::merge_with(
            &grammar,
            request.language.table(),
            request.base,
            request.ours,
            request.theirs,
            &request.limits,
        ),
        None => Merged::NotHandled(NotHandled::LanguageNotBuilt(request.language)),
    };
    let reply = match &merged {
        Merged::Clean(merged) if merged.len() <= MAX_CLEAN => Reply::Clean(merged),
        Merged::Clean(_) => Reply::NotHandled(NotHandled::TooLarge),
        Merged::Conflicts(_) => Reply::Conflicts,
        Merged::NotHandled(why) => Reply::NotHandled(*why),
    };
    protocol::encode_reply(&reply)
}

/// A pipe read with `read` itself, no buffer between.
struct Pipe<'a>(BorrowedFd<'a>);

impl io::Read for Pipe<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match rustix::io::read(self.0, &mut *buf) {
                Err(rustix::io::Errno::INTR) => {}
                result => return result.map_err(io::Error::from),
            }
        }
    }
}

/// Writes all of `bytes` with `write` itself.
fn write_all(output: BorrowedFd<'_>, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(output, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(rustix::io::Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Ok(())
}

/// The requests that test the sandbox: each does what a worker a crafted file took over
/// could try, and the filter or the limits must stop it.
#[cfg(feature = "sandbox-test")]
mod probe {
    use std::os::fd::BorrowedFd;

    use super::write_all;
    use crate::sandbox::protocol::Probe;

    /// Runs `probe`; the value to answer, if it answers and lives.
    pub(super) fn run(probe: Probe, output: BorrowedFd<'_>) -> Option<u64> {
        match probe {
            Probe::Echo => Some(42),
            Probe::Open => {
                let opened = rustix::fs::open(
                    "/etc/passwd",
                    rustix::fs::OFlags::RDONLY,
                    rustix::fs::Mode::empty(),
                );
                Some(u64::from(opened.is_ok()))
            }
            Probe::Socket => {
                let socket = rustix::net::socket(
                    rustix::net::AddressFamily::INET,
                    rustix::net::SocketType::STREAM,
                    None,
                );
                Some(u64::from(socket.is_ok()))
            }
            Probe::Exec => Some(execve()),
            Probe::Spawn => {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a test of the sandbox: the worker tries to start a program"
                )]
                let spawned = std::process::Command::new("/bin/true").spawn();
                Some(u64::from(spawned.is_ok()))
            }
            Probe::MapExecutable => {
                #[allow(
                    unsafe_code,
                    reason = "a test of the sandbox: the worker asks for memory that runs code"
                )]
                // SAFETY: the mapping is new, of no file, at an address the kernel picks; it
                // is never read, written or unmapped.
                let mapped = unsafe {
                    rustix::mm::mmap_anonymous(
                        std::ptr::null_mut(),
                        4096,
                        rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::EXEC,
                        rustix::mm::MapFlags::PRIVATE,
                    )
                };
                Some(u64::from(mapped.is_ok()))
            }
            Probe::WriteError => {
                // Descriptor 2 is closed: the filter stops the call before the kernel would
                // refuse it.
                let error = std::io::stderr();
                let written = rustix::io::write(std::os::fd::AsFd::as_fd(&error), b"x");
                Some(u64::from(written.is_ok()))
            }
            Probe::ReadOutput => {
                let mut byte = [0u8; 1];
                let read = rustix::io::read(output, &mut byte);
                Some(u64::from(read.is_ok()))
            }
            Probe::Spin => {
                let mut turns = 0u64;
                loop {
                    turns = std::hint::black_box(turns.wrapping_add(1));
                }
            }
            Probe::Allocate(bytes) => {
                let size = usize::try_from(bytes).unwrap_or(usize::MAX);
                let block = std::hint::black_box(vec![1u8; size]);
                Some(u64::from(block.iter().step_by(4096).all(|&byte| byte == 1)))
            }
            Probe::TryAllocate(bytes) => {
                let size = usize::try_from(bytes).unwrap_or(usize::MAX);
                let mut block: Vec<u8> = Vec::new();
                Some(u64::from(block.try_reserve_exact(size).is_ok()))
            }
            Probe::Exit => std::process::exit(9),
            Probe::HalfAnswer => {
                let _ = write_all(output, &[200, 0, 0, 0, 0, 1, 2]);
                std::process::exit(9)
            }
            Probe::Garbage => {
                let _ = write_all(output, &[3, 0, 0, 0, 0xee, 0xee, 0xee]);
                None
            }
        }
    }

    /// Calls `execve` of `/bin/true` itself, with no call before it: what the standard
    /// library would do first to run a program (reset the signals) is not what is tested.
    /// The error number, if the call returns.
    fn execve() -> u64 {
        let path = b"/bin/true\0";
        let argv = [path.as_ptr(), std::ptr::null()];
        let envp = [std::ptr::null::<u8>()];
        let returned: isize;
        #[cfg(target_arch = "x86_64")]
        #[allow(
            unsafe_code,
            reason = "a test of the sandbox: the worker makes the system call itself"
        )]
        // SAFETY: `execve` (59) reads the path and the two arrays, which end with a null
        // pointer and live until the call returns; it changes no memory of this process if
        // it returns. The kernel clobbers `rcx` and `r11` only.
        unsafe {
            std::arch::asm!(
                "syscall",
                inlateout("rax") 59_isize => returned,
                in("rdi") path.as_ptr(),
                in("rsi") argv.as_ptr(),
                in("rdx") envp.as_ptr(),
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        #[cfg(target_arch = "aarch64")]
        #[allow(
            unsafe_code,
            reason = "a test of the sandbox: the worker makes the system call itself"
        )]
        // SAFETY: `execve` (221) reads the path and the two arrays, which end with a null
        // pointer and live until the call returns; it changes no memory of this process if
        // it returns.
        unsafe {
            std::arch::asm!(
                "svc 0",
                in("x8") 221_usize,
                inlateout("x0") path.as_ptr() => returned,
                in("x1") argv.as_ptr(),
                in("x2") envp.as_ptr(),
                options(nostack),
            );
        }
        u64::try_from(returned.unsigned_abs()).unwrap_or(u64::MAX)
    }
}
