//! The `urd-privhelper` program: the privileged helper, run as root by systemd.
//!
//! ```text
//! urd-privhelper [--state-dir DIR] [--config FILE]
//! urd-privhelper --socket PATH --socket-gid GID [--state-dir DIR] [--config FILE]
//! ```
//!
//! Started by systemd's socket activation, it serves the socket systemd hands over
//! (`LISTEN_FDS`); with `--socket`, it makes the socket itself, owned by root and the
//! group `GID`, mode 0660. The state file lives in `DIR` (`/run/urd-privhelper` by
//! default, which the unit makes). The administrator's settings are read once, at the
//! start, from `FILE` (`/etc/urd/privhelper.toml` by default; none there allows nothing
//! more): a file it can't take stops the helper. The log goes to standard error, which
//! systemd sends to the journal.

use std::process::ExitCode;

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("urd-privhelper runs on Linux only: on this system, Urd works without its helper");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    match linux::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("urd-privhelper: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    use rustix::fs::Mode;
    use rustix::net::AddressFamily;
    use rustix::net::sockopt::{socket_acceptconn, socket_domain, socket_type};

    use urd_privhelper::config;
    use urd_privhelper::linux::LinuxSystem;
    use urd_privhelper::policy::{Helper, Limits};
    use urd_privhelper::server::{Server, ServerLimits, stderr_log};

    /// The state folder, which the unit makes (`RuntimeDirectory=urd-privhelper`).
    const STATE_DIR: &str = "/run/urd-privhelper";
    /// The first descriptor systemd passes (`SD_LISTEN_FDS_START`).
    const LISTEN_FDS_START: i32 = 3;

    const USAGE: &str = "usage: urd-privhelper [--state-dir DIR] [--config FILE]\n       \
                         urd-privhelper --socket PATH --socket-gid GID [--state-dir DIR] \
                         [--config FILE]";

    struct Args {
        state_dir: PathBuf,
        socket: Option<(PathBuf, u32)>,
        config: PathBuf,
    }

    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Args, String> {
        let mut state_dir = PathBuf::from(STATE_DIR);
        let mut config = PathBuf::from(config::PATH);
        let mut socket = None;
        let mut gid = None;
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{} takes a value\n{USAGE}", arg.display()))
            };
            match arg.to_str() {
                Some("--state-dir") => state_dir = PathBuf::from(value()?),
                Some("--config") => config = PathBuf::from(value()?),
                Some("--socket") => socket = Some(PathBuf::from(value()?)),
                Some("--socket-gid") => {
                    let v = value()?;
                    gid = Some(v.to_str().and_then(|s| s.parse::<u32>().ok()).ok_or_else(
                        || format!("--socket-gid takes a group id, not {}", v.display()),
                    )?);
                }
                _ => return Err(format!("unknown argument {}\n{USAGE}", arg.display())),
            }
        }
        let socket = match (socket, gid) {
            (Some(path), Some(gid)) => Some((path, gid)),
            (None, None) => None,
            _ => return Err(format!("--socket and --socket-gid go together\n{USAGE}")),
        };
        Ok(Args {
            state_dir,
            socket,
            config,
        })
    }

    pub(super) fn run() -> io::Result<()> {
        let args = parse(std::env::args_os().skip(1)).map_err(io::Error::other)?;
        if !rustix::process::geteuid().is_root() {
            return Err(io::Error::other("the helper runs as root"));
        }
        rustix::process::umask(Mode::from_raw_mode(0o077));
        let settings = config::read(&args.config)
            .map_err(|e| io::Error::other(format!("{}: {e}", args.config.display())))?
            .unwrap_or_default();
        let listener = match &args.socket {
            Some((path, gid)) => make_socket(path, *gid)
                .map_err(|e| context(&e, &format!("making the socket {}", path.display())))?,
            None => {
                systemd_socket().map_err(|e| context(&e, "taking the socket systemd passed"))?
            }
        };
        let system = LinuxSystem::new(Some(&args.state_dir)).map_err(|e| {
            context(
                &e,
                &format!("opening the state folder {}", args.state_dir.display()),
            )
        })?;
        let helper = Helper::new(system, Limits::default()).with_settings(settings);
        let log = stderr_log();
        if settings.allow_root {
            log(&format!(
                "allow_root is on ({}): FUSE mounts root may enter are made when asked",
                args.config.display()
            ));
        }
        for note in helper.take_notes() {
            log(&format!("note: {note}"));
        }
        log(&format!(
            "serving, {} mounts known from the state file",
            helper.records().len()
        ));
        let server = Server::new(helper, ServerLimits::default(), log);
        server
            .serve(&listener)
            .map_err(|e| context(&e, "taking connections"))
    }

    /// `e`, saying what failed.
    fn context(e: &io::Error, what: &str) -> io::Error {
        io::Error::new(e.kind(), format!("{what}: {e}"))
    }

    /// Makes the socket at `path`, root's and `gid`'s, mode 0660; refuses a path that
    /// exists.
    fn make_socket(path: &PathBuf, gid: u32) -> io::Result<UnixListener> {
        // The umask (077) keeps the socket root's alone until it is given to the group.
        let listener = UnixListener::bind(path)?;
        rustix::fs::chown(
            path,
            Some(rustix::process::Uid::ROOT),
            Some(rustix::process::Gid::from_raw(gid)),
        )?;
        rustix::fs::chmod(path, Mode::from_raw_mode(0o660))?;
        Ok(listener)
    }

    /// The socket systemd passed: one listening Unix stream socket, for this process.
    fn systemd_socket() -> io::Result<UnixListener> {
        let ours = std::env::var("LISTEN_PID")
            .ok()
            .and_then(|pid| pid.parse::<u32>().ok())
            == Some(std::process::id());
        let count = std::env::var("LISTEN_FDS").ok();
        if !ours || count.as_deref() != Some("1") {
            return Err(io::Error::other(format!(
                "no socket: start it with its systemd socket unit (one socket), or give \
                 --socket\n{USAGE}"
            )));
        }
        let fd = take_listen_fd();
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        if socket_domain(&fd)? != AddressFamily::UNIX
            || socket_type(&fd)? != rustix::net::SocketType::STREAM
            || !socket_acceptconn(&fd)?
        {
            return Err(io::Error::other(
                "the socket systemd passed is not a listening Unix stream socket",
            ));
        }
        Ok(UnixListener::from(fd))
    }

    /// Takes descriptor 3, which systemd passed (`LISTEN_PID` is this process, and
    /// `LISTEN_FDS` is 1).
    #[allow(
        unsafe_code,
        reason = "taking the descriptor systemd passes, which nothing else in the process owns"
    )]
    fn take_listen_fd() -> OwnedFd {
        use std::os::fd::FromRawFd as _;
        // SAFETY: systemd passed descriptor 3 to this process (`LISTEN_PID` and `LISTEN_FDS`
        // say so), and nothing else in the process opened or owns it: it is taken once,
        // here, before anything else opens a descriptor that could reuse it.
        unsafe { OwnedFd::from_raw_fd(LISTEN_FDS_START) }
    }
}
