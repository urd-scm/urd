//! The real implementation: the operating system, through `std`, tokio and `getrandom`.
//!
//! This is the only code of the workspace allowed to make the calls that `clippy.toml`
//! forbids everywhere else. Each place does so with a narrow `#[allow]`.
//!
//! # Differences between systems
//!
//! - **Positional I/O** uses `pread`/`pwrite` on Unix, and `ReadFile`/`WriteFile` at an
//!   offset on Windows, which also moves the handle's cursor: harmless, as nothing here uses
//!   the cursor.
//! - **Syncing**: `sync_data` is `fdatasync` on Linux, and `F_FULLFSYNC` on macOS (which,
//!   unlike its `fsync`, flushes the drive's cache). Both come from `std`.
//! - **Directories** are synced by opening them and syncing the handle on Unix. Windows has
//!   no such call, and its file system journals directory changes itself, so there
//!   [`Fs::sync_dir`] only checks that the directory exists.
//! - **Open files**: `std` opens files on Windows with every sharing mode, so a file that is
//!   open can still be removed or replaced, as on Unix.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::SystemTime;

use crate::{DirEntry, EntryKind, Env, Fs, Listener, Net, OpenOptions};

/// The real world.
///
/// Its listeners listen on the loopback address, `127.0.0.1`, unless told otherwise with
/// [`RealEnv::with_listen_ip`]: a server that forgets to choose stays out of reach of other
/// machines, rather than open to every network the machine is on.
#[derive(Clone, Debug)]
pub struct RealEnv {
    fs: RealFs,
    net: RealNet,
}

impl RealEnv {
    /// The real world; listeners listen on the loopback address only.
    pub fn new() -> Self {
        Self {
            fs: RealFs,
            net: RealNet {
                listen_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
        }
    }

    /// The same, with listeners on `ip`: for a server that other machines must reach, the
    /// address of the network to serve, or `0.0.0.0` for every IPv4 address of the machine.
    #[must_use]
    pub fn with_listen_ip(mut self, ip: IpAddr) -> Self {
        self.net.listen_ip = ip;
        self
    }
}

impl Default for RealEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Env for RealEnv {
    type Fs = RealFs;
    type Net = RealNet;

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where the wall clock is read"
    )]
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where the system's randomness is read"
    )]
    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        getrandom::fill(buf).map_err(io::Error::from)
    }

    fn fs(&self) -> &RealFs {
        &self.fs
    }

    fn net(&self) -> &RealNet {
        &self.net
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where blocking work leaves the async threads"
    )]
    async fn blocking<T, F>(&self, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        match tokio::task::spawn_blocking(work).await {
            Ok(value) => value,
            Err(error) => match error.try_into_panic() {
                Ok(payload) => std::panic::resume_unwind(payload),
                // Only cancelled when the runtime shuts down, and then this task is being
                // dropped too: it never resumes.
                Err(_) => std::future::pending().await,
            },
        }
    }
}

/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

/// A real open file.
#[derive(Debug)]
pub struct RealFile {
    #[allow(
        clippy::disallowed_types,
        reason = "the real implementation wraps std's file"
    )]
    file: std::fs::File,
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the real file system is where std::fs is called"
)]
impl Fs for RealFs {
    type File = RealFile;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<RealFile> {
        options.check()?;
        let file = std::fs::OpenOptions::new()
            .read(options.read)
            .write(options.write)
            .create(options.create)
            .create_new(options.create_new)
            .truncate(options.truncate)
            .open(path)?;
        // Some systems open a directory for reading; refuse it everywhere.
        if file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "a directory is not a file",
            ));
        }
        Ok(RealFile { file })
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let kind = if kind.is_file() {
                EntryKind::File
            } else if kind.is_dir() {
                EntryKind::Dir
            } else {
                EntryKind::Other
            };
            entries.push(DirEntry {
                name: entry.file_name(),
                kind,
            });
        }
        entries.sort_unstable();
        Ok(entries)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        if !std::fs::metadata(path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "only a directory can be synced as one",
            ));
        }
        #[cfg(unix)]
        std::fs::File::open(path)?.sync_all()?;
        Ok(())
    }
}

impl crate::File for RealFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            let (mut buf, mut offset) = (buf, offset);
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(&self.file, buf, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        buf = &buf[n..];
                        offset += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}

/// The real network: tokio's TCP.
#[derive(Clone, Debug)]
pub struct RealNet {
    listen_ip: IpAddr,
}

/// A real listening socket.
#[derive(Debug)]
pub struct RealListener {
    #[allow(
        clippy::disallowed_types,
        reason = "the real implementation wraps tokio's TCP"
    )]
    inner: tokio::net::TcpListener,
}

impl RealListener {
    /// The address and port it listens on.
    ///
    /// # Errors
    ///
    /// If the system fails.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the real network is where tokio's TCP is called"
)]
impl Net for RealNet {
    type Listener = RealListener;
    type Stream = tokio::net::TcpStream;

    async fn bind(&self, port: u16) -> io::Result<RealListener> {
        let inner = tokio::net::TcpListener::bind(SocketAddr::new(self.listen_ip, port)).await?;
        Ok(RealListener { inner })
    }

    async fn connect(&self, host: &str, port: u16) -> io::Result<tokio::net::TcpStream> {
        let stream = tokio::net::TcpStream::connect((host, port)).await?;
        // Messages are small requests and answers: send them at once.
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the real network is where tokio's TCP is called"
)]
impl Listener for RealListener {
    type Stream = tokio::net::TcpStream;

    async fn accept(&self) -> io::Result<(tokio::net::TcpStream, SocketAddr)> {
        let (stream, peer) = self.inner.accept().await?;
        stream.set_nodelay(true)?;
        Ok((stream, peer))
    }

    fn local_port(&self) -> io::Result<u16> {
        Ok(self.inner.local_addr()?.port())
    }
}
