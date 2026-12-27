//! The `urd-privhelper` program: the privileged helper, run as root by systemd.
//!
//! ```text
//! urd-privhelper [--state-dir DIR]
//! urd-privhelper --socket PATH --socket-gid GID [--state-dir DIR]
//! ```
//!
//! Started by systemd's socket activation, it serves the socket systemd hands over
//! (`LISTEN_FDS`); with `--socket`, it makes the socket itself, owned by root and the
//! group `GID`, mode 0660. The state file lives in `DIR` (`/run/urd-privhelper` by
//! default, which the unit makes). The log goes to standard error, which systemd sends to
//! the journal.

fn main() -> std::process::ExitCode {
    todo!()
}
